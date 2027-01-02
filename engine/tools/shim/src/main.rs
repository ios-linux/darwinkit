//! Tiny zero-dependency native executable trampoline (`darwinkit-shim.exe`).
//!
//! Replaces `#!/bin/sh` wrapper scripts on Windows where `CreateProcessW` cannot
//! execute shebangs directly and `.cmd` wrappers corrupt quoting. Also provides
//! private DLL isolation (`bin\xtool.exe` -> `..\xtool\xtool.exe`) so host tools
//! on `PATH` never load private Swift/OpenSSL DLLs.
//!
//! Lookup order when invoked as `<dir>\<stem>.exe`:
//! 1. If `<dir>\<stem>.shim` exists, parse UTF-8 key=value lines:
//!    - `mode=passthrough|ld64_lld|bitcode_strip` (default: `passthrough`)
//!    - `target=<abs or dir-relative executable path>`
//!    - `arg=<prefix argument>` (repeatable)
//!    - `env=<KEY>=<VALUE>` (repeatable)
//! 2. Otherwise, if invoked directly as `darwinkit-shim --write <dest> ...`,
//!    copies itself to `<dest>` and writes the matching `<stem>.shim` sidecar.

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Passthrough,
    Ld64Lld,
    ClangDarwin,
    BitcodeStrip,
    Noop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShimConfig {
    mode: Mode,
    target: Option<String>,
    args: Vec<String>,
    envs: Vec<(String, String)>,
}

impl Default for ShimConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Passthrough,
            target: None,
            args: Vec::new(),
            envs: Vec::new(),
        }
    }
}

fn parse_shim_config(text: &str) -> Result<ShimConfig, String> {
    let mut cfg = ShimConfig::default();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("malformed shim config line: {line}"));
        };
        match k.trim() {
            "mode" => {
                cfg.mode = match v.trim() {
                    "passthrough" => Mode::Passthrough,
                    "ld64_lld" => Mode::Ld64Lld,
                    "clang_darwin" => Mode::ClangDarwin,
                    "bitcode_strip" => Mode::BitcodeStrip,
                    "noop" => Mode::Noop,
                    other => return Err(format!("unknown shim mode: {other}")),
                };
            }
            "target" => cfg.target = Some(v.to_string()),
            "arg" => cfg.args.push(v.to_string()),
            "env" => {
                if let Some((ek, ev)) = v.split_once('=') {
                    cfg.envs.push((ek.to_string(), ev.to_string()));
                } else {
                    return Err(format!("malformed env entry in shim config: {v}"));
                }
            }
            other => return Err(format!("unknown shim config key: {other}")),
        }
    }
    Ok(cfg)
}

fn resolve_target(base_dir: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        base_dir.join(p)
    }
}

fn sidecar_path(exe_path: &Path) -> PathBuf {
    let stem = exe_path
        .file_stem()
        .unwrap_or_else(|| exe_path.as_os_str());
    let mut name = stem.to_os_string();
    name.push(".shim");
    exe_path.with_file_name(name)
}

fn status_to_code(code: Option<i32>) -> i32 {
    code.unwrap_or(1)
}

fn run_child(target: &Path, prefix_args: &[String], user_args: &[OsString], envs: &[(String, String)]) -> i32 {
    let build_cmd = || {
        let mut cmd = Command::new(target);
        cmd.args(prefix_args);
        cmd.args(user_args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    };
    match build_cmd().status() {
        Ok(status) => status_to_code(status.code()),
        Err(e) if cfg!(windows) && e.raw_os_error() == Some(6) => {
            // llbuild / ninja on Windows can pass an invalid/closed STD_INPUT_HANDLE (ERROR_INVALID_HANDLE = 6).
            match build_cmd().stdin(Stdio::null()).output() {
                Ok(out) => {
                    let _ = std::io::stdout().write_all(&out.stdout);
                    let _ = std::io::stderr().write_all(&out.stderr);
                    status_to_code(out.status.code())
                }
                Err(e2) => {
                    eprintln!("darwinkit-shim: failed to exec {}: {e2}", target.display());
                    127
                }
            }
        }
        Err(e) => {
            eprintln!("darwinkit-shim: failed to exec {}: {e}", target.display());
            127
        }
    }
}

fn find_arg_value(args: &[OsString], flag: &str) -> Option<OsString> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().cloned();
        }
    }
    None
}

fn read_rsp_text(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&u16s));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&u16s));
    }
    // Heuristic for BOM-less UTF-16LE (common in Windows LLVM response files)
    if bytes.len() >= 4 && bytes.len() % 2 == 0 && bytes[1] == 0 && bytes[3] == 0 {
        let u16s: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&u16s));
    }
    let s = String::from_utf8_lossy(&bytes);
    Some(s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_string())
}

fn tokenize_rsp(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has_token = false;
    let mut in_quote: Option<char> = None;
    let mut chars = content.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            } else if c == '\\' && q == '"' {
                match chars.peek().copied() {
                    Some('"') => {
                        chars.next();
                        cur.push('"');
                    }
                    Some('\\') => {
                        chars.next();
                        cur.push('\\');
                    }
                    _ => cur.push('\\'),
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            in_quote = Some(c);
            has_token = true;
        } else if c == '\\' {
            // lld/MachO parses @responsefile with llvm::cl::TokenizeGNUCommandLine on all
            // hosts: outside quotes, '\' escapes any following character.
            has_token = true;
            if let Some(next) = chars.next() {
                cur.push(next);
            } else {
                cur.push('\\');
            }
        } else if c.is_whitespace() {
            if has_token {
                out.push(std::mem::take(&mut cur));
                has_token = false;
            }
        } else {
            cur.push(c);
            has_token = true;
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

fn resolve_rsp_path(rsp: &str, base_dir: Option<&Path>) -> PathBuf {
    let p = Path::new(rsp);
    if p.is_relative() {
        if let Some(base) = base_dir {
            return base.join(p);
        }
    }
    p.to_path_buf()
}

fn collect_effective_tokens_inner(
    args: &[String],
    base_dir: Option<&Path>,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    for s in args {
        if depth < 4 {
            if let Some(rsp) = s.strip_prefix('@') {
                if !rsp.is_empty() {
                    let rsp_path = resolve_rsp_path(rsp, base_dir);
                    if rsp_path.is_file() {
                        let key = fs::canonicalize(&rsp_path).unwrap_or_else(|_| rsp_path.clone());
                        if !seen.contains(&key) {
                            if let Some(content) = read_rsp_text(&rsp_path) {
                                seen.insert(key);
                                let nested = tokenize_rsp(&content);
                                collect_effective_tokens_inner(
                                    &nested,
                                    rsp_path.parent(),
                                    depth + 1,
                                    seen,
                                    out,
                                );
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push(s.clone());
    }
}

fn collect_effective_tokens(user_args: &[OsString]) -> Vec<String> {
    let raw: Vec<String> = user_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut out = Vec::with_capacity(raw.len());
    let mut seen = HashSet::new();
    collect_effective_tokens_inner(&raw, None, 0, &mut seen, &mut out);
    out
}

fn lookup_cfg_or_env(cfg: &ShimConfig, key: &str) -> Option<String> {
    if let Some((_, v)) = cfg.envs.iter().rev().find(|(k, _)| k == key) {
        if !v.trim().is_empty() {
            return Some(v.clone());
        }
    }
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn infer_apple_dev(apple_usr: Option<&Path>) -> Option<PathBuf> {
    if let Ok(xcode_app) = env::var("XCODE_APP") {
        let trimmed = xcode_app.trim();
        if !trimmed.is_empty() {
            let cand = PathBuf::from(trimmed).join("Contents").join("Developer");
            if cand.is_dir() {
                return Some(cand);
            }
        }
    }
    let usr = apple_usr?;
    let tc_dir = usr.parent()?;
    let toolchains = tc_dir.parent()?;
    let dev = toolchains.parent()?;
    let tc_name = tc_dir.file_name()?.to_string_lossy().to_ascii_lowercase();
    let tcs_name = toolchains.file_name()?.to_string_lossy().to_ascii_lowercase();
    if tc_name.ends_with(".xctoolchain") && tcs_name == "toolchains" {
        return Some(dev.to_path_buf());
    }
    None
}

fn is_non_apple_sdk(p: &Path) -> bool {
    let name_low = p
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let full_low = p.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    name_low.starts_with("windows") || full_low.contains("/windows.platform/")
}

fn swift_subdir_to_plat_name(swift_plat: &str) -> Option<&'static str> {
    match swift_plat {
        "iphoneos" => Some("iPhoneOS"),
        "iphonesimulator" => Some("iPhoneSimulator"),
        "macosx" => Some("MacOSX"),
        "appletvos" => Some("AppleTVOS"),
        "appletvsimulator" => Some("AppleTVSimulator"),
        "watchos" => Some("WatchOS"),
        "watchsimulator" => Some("WatchSimulator"),
        "xros" => Some("XROS"),
        "xrsimulator" => Some("XRSimulator"),
        _ => None,
    }
}

fn sdkroot_conflicts_with_platform(sdkroot: &Path, swift_plat: Option<&str>) -> bool {
    let Some(plat) = swift_plat else {
        return false;
    };
    if let Some(want_name) = swift_subdir_to_plat_name(plat) {
        if sdkroot_matches_platform(Some(sdkroot), want_name) {
            return false;
        }
    }
    for (other_sub, other_name) in [
        ("iphoneos", "iPhoneOS"),
        ("iphonesimulator", "iPhoneSimulator"),
        ("macosx", "MacOSX"),
        ("appletvos", "AppleTVOS"),
        ("appletvsimulator", "AppleTVSimulator"),
        ("watchos", "WatchOS"),
        ("watchsimulator", "WatchSimulator"),
        ("xros", "XROS"),
        ("xrsimulator", "XRSimulator"),
    ] {
        if other_sub != plat && sdkroot_matches_platform(Some(sdkroot), other_name) {
            return true;
        }
    }
    false
}

fn detect_sdkroot(tokens: &[String], swift_plat: Option<&str>) -> Option<PathBuf> {
    let mut i = 0;
    while i < tokens.len() {
        if (tokens[i] == "-syslibroot" || tokens[i] == "-isysroot") && i + 1 < tokens.len() {
            let p = PathBuf::from(&tokens[i + 1]);
            if p.is_dir() && !is_non_apple_sdk(&p) {
                return Some(p);
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    let plat_env_keys: &[&str] = match swift_plat {
        Some("iphoneos") => &["XTOOL_IOS_SDKROOT", "IPHONEOS_SDKROOT", "IPHONEOS_SDK"],
        Some("iphonesimulator") => &[
            "XTOOL_IOS_SIMULATOR_SDKROOT",
            "IPHONESIMULATOR_SDKROOT",
            "IPHONESIMULATOR_SDK",
        ],
        Some("macosx") => &["XTOOL_MACOS_SDKROOT", "MACOSX_SDKROOT", "MACOS_SDKROOT"],
        _ => &[],
    };
    for key in plat_env_keys {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_dir() && !is_non_apple_sdk(&p) {
                    return Some(p);
                }
            }
        }
    }
    for key in ["XTOOL_APPLE_SDKROOT", "SDKROOT"] {
        if let Ok(sdk) = env::var(key) {
            let trimmed = sdk.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.is_dir() && !is_non_apple_sdk(&p) && !sdkroot_conflicts_with_platform(&p, swift_plat) {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn map_platform_to_swift_subdir(plat: &str) -> Option<&'static str> {
    match plat.trim().to_ascii_lowercase().as_str() {
        "ios" | "iphoneos" | "2" => Some("iphoneos"),
        "ios-simulator" | "ios_simulator" | "iphonesimulator" | "7" => Some("iphonesimulator"),
        "macos" | "macosx" | "1" => Some("macosx"),
        "tvos" | "appletvos" | "3" => Some("appletvos"),
        "tvos-simulator" | "tvos_simulator" | "appletvsimulator" | "8" => Some("appletvsimulator"),
        "watchos" | "4" => Some("watchos"),
        "watchos-simulator" | "watchos_simulator" | "watchsimulator" | "9" => {
            Some("watchsimulator")
        }
        "xros" | "visionos" | "11" => Some("xros"),
        "xros-simulator" | "xros_simulator" | "visionos-simulator" | "visionos_simulator"
        | "xrsimulator" | "12" => Some("xrsimulator"),
        _ => None,
    }
}

fn detect_swift_platform(tokens: &[String], sdkroot: Option<&Path>) -> Option<&'static str> {
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i] == "-platform_version" && i + 1 < tokens.len() {
            if let Some(mapped) = map_platform_to_swift_subdir(&tokens[i + 1]) {
                return Some(mapped);
            }
            i += 2;
            continue;
        }
        match tokens[i].as_str() {
            "-ios_simulator_version_min" => return Some("iphonesimulator"),
            "-iphoneos_version_min" | "-ios_version_min" => return Some("iphoneos"),
            "-macos_version_min" | "-macosx_version_min" => return Some("macosx"),
            "-tvos_simulator_version_min" => return Some("appletvsimulator"),
            "-tvos_version_min" => return Some("appletvos"),
            "-watchos_simulator_version_min" => return Some("watchsimulator"),
            "-watchos_version_min" => return Some("watchos"),
            "-xros_simulator_version_min" => return Some("xrsimulator"),
            "-xros_version_min" => return Some("xros"),
            _ => {}
        }
        i += 1;
    }
    if let Some(sdk) = sdkroot {
        let low = sdk.to_string_lossy().to_ascii_lowercase();
        for (hint, mapped) in [
            ("iphonesimulator", "iphonesimulator"),
            ("iphoneos", "iphoneos"),
            ("appletvsimulator", "appletvsimulator"),
            ("appletvos", "appletvos"),
            ("watchsimulator", "watchsimulator"),
            ("watchos", "watchos"),
            ("xrsimulator", "xrsimulator"),
            ("xros", "xros"),
            ("macosx", "macosx"),
        ] {
            if low.contains(hint) {
                return Some(mapped);
            }
        }
    }
    None
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

fn strip_win_verbatim_prefix(s: &str) -> String {
    if let Some(unc) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
    {
        format!("//{unc}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

fn strip_win_verbatim_path(p: &Path) -> PathBuf {
    let raw = p.to_string_lossy();
    if let Some(unc) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

/// Resolves the shim executable path and its `.shim` sidecar.
/// Checks `sidecar_path(exe_path)` FIRST so alias symlinks (`foo.exe -> darwinkit-shim.exe` with
/// `foo.shim` beside `foo.exe`) keep working, and falls back to the canonicalized executable path
/// (stripping Windows `\\?\` verbatim prefixes) ONLY on miss so WinGet `Links\xtool.exe` symlinks
/// locate `<package>\bin\xtool.shim`.
fn resolve_exe_and_sidecar(exe_path: &Path) -> (PathBuf, PathBuf) {
    let direct = sidecar_path(exe_path);
    if direct.is_file() {
        return (exe_path.to_path_buf(), direct);
    }
    if let Ok(canon_raw) = fs::canonicalize(exe_path) {
        let canon = strip_win_verbatim_path(&canon_raw);
        if canon != exe_path {
            let canon_sidecar = sidecar_path(&canon);
            if canon_sidecar.is_file() {
                return (canon, canon_sidecar);
            }
        }
    }
    (exe_path.to_path_buf(), direct)
}

fn format_path_for_ld(p: &Path) -> String {
    let raw = p.to_string_lossy();
    if cfg!(windows) {
        strip_win_verbatim_prefix(&raw).replace('\\', "/")
    } else {
        raw.into_owned()
    }
}

fn strip_xcode_dev_prefix(norm: &str) -> Option<&str> {
    let low = norm.to_ascii_lowercase();
    if let Some(after_apps) = low.strip_prefix("/applications/xcode") {
        let slash = after_apps.find('/')?;
        let rest_orig = &norm["/applications/xcode".len() + slash..];
        let rest_low = rest_orig.to_ascii_lowercase();
        if rest_low.starts_with("/contents/developer/") {
            return Some(&rest_orig["/contents/developer/".len()..]);
        }
    }
    None
}

fn strip_clt_prefix(norm: &str) -> Option<&str> {
    let low = norm.to_ascii_lowercase();
    let prefix = "/library/developer/commandlinetools/";
    if low.starts_with(prefix) {
        return Some(&norm[prefix.len()..]);
    }
    None
}

fn strip_versioned_swift_lib(sub: &str) -> Option<&str> {
    let low = sub.to_ascii_lowercase();
    let rest = low.strip_prefix("lib/swift-")?;
    let slash = rest.find('/')?;
    let ver = &rest[..slash];
    if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        let off = "lib/swift-".len() + slash + 1;
        return Some(&sub[off..]);
    }
    None
}

fn sdkroot_matches_platform(sdkroot: Option<&Path>, plat_name: &str) -> bool {
    let Some(sdk) = sdkroot else {
        return false;
    };
    let want = plat_name.to_ascii_lowercase();
    if let Some(name) = sdk.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) {
        if let Some(rem) = name.strip_prefix(&want) {
            if rem == ".sdk"
                || (rem.ends_with(".sdk") && rem.as_bytes().first().is_some_and(|b| b.is_ascii_digit()))
            {
                return true;
            }
        }
    }
    let norm = sdk.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    norm.contains(&format!("/{want}.platform/"))
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len() {
        let split = s.len() - suffix.len();
        if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
            return Some(&s[..split]);
        }
    }
    None
}

fn sdk_version_sort_key(p: &Path) -> (Vec<u32>, String) {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let low = name.to_ascii_lowercase();
    let nums = if let Some(stem) = strip_suffix_ignore_ascii_case(&low, ".sdk") {
        let ver_start = stem
            .char_indices()
            .rev()
            .find(|&(_, c)| !c.is_ascii_digit() && c != '.')
            .map(|(idx, c)| idx + c.len_utf8())
            .unwrap_or(0);
        let ver_str = &stem[ver_start..];
        if ver_str.chars().any(|c| c.is_ascii_digit()) {
            ver_str
                .split('.')
                .filter_map(|part| part.parse::<u32>().ok())
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    (nums, low)
}

fn find_staged_sdk_in_dev(apple_dev: Option<&Path>, plat_name: &str) -> Option<PathBuf> {
    let sdks_dir = apple_dev?
        .join("Platforms")
        .join(format!("{plat_name}.platform"))
        .join("Developer")
        .join("SDKs");
    let rd = fs::read_dir(&sdks_dir).ok()?;
    let mut versioned: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name().is_some_and(|n| {
                    let s = n.to_string_lossy();
                    s.to_ascii_lowercase().ends_with(".sdk") && s.chars().any(|c| c.is_ascii_digit())
                })
        })
        .collect();
    versioned.sort_by_key(|p| sdk_version_sort_key(p));
    if let Some(last) = versioned.pop() {
        return Some(last);
    }
    let plain = sdks_dir.join(format!("{plat_name}.sdk"));
    plain.is_dir().then_some(plain)
}

fn rewrite_xcode_path(
    raw_path: &str,
    sdkroot: Option<&Path>,
    apple_usr: Option<&Path>,
    toolchain_dest: Option<&Path>,
    apple_dev: Option<&Path>,
) -> String {
    let norm = raw_path.replace('\\', "/");
    if let Some(rel) = strip_xcode_dev_prefix(&norm) {
        let rel_low = rel.to_ascii_lowercase();
        if rel_low.starts_with("toolchains/") {
            let after_tc = &rel["toolchains/".len()..];
            if let Some(slash) = after_tc.find('/') {
                let tc_seg = &after_tc[..slash];
                let after_seg = &after_tc[slash + 1..];
                if tc_seg.to_ascii_lowercase().ends_with(".xctoolchain")
                    && after_seg.to_ascii_lowercase().starts_with("usr/")
                {
                    let sub = &after_seg[4..];
                    let sub_low = sub.to_ascii_lowercase();
                    let mut candidates: Vec<PathBuf> = Vec::new();
                    if let Some(usr) = apple_usr {
                        candidates.push(join_rel(usr, sub));
                    }
                    if let Some(dest) = toolchain_dest {
                        if sub_low.starts_with("lib/swift") || sub_low.starts_with("lib/clang") {
                            candidates.push(join_rel(dest, sub));
                        }
                    }
                    if let Some(swift_rest) = strip_versioned_swift_lib(sub) {
                        if let Some(dest) = toolchain_dest {
                            candidates.push(join_rel(&dest.join("lib").join("swift"), swift_rest));
                        }
                        if let Some(usr) = apple_usr {
                            candidates.push(join_rel(&usr.join("lib").join("swift"), swift_rest));
                        }
                    }
                    for cand in &candidates {
                        if cand.exists() {
                            return format_path_for_ld(cand);
                        }
                    }
                    if let Some(first) = candidates.first() {
                        return format_path_for_ld(first);
                    }
                    return raw_path.to_string();
                }
            }
        }
        if rel_low.starts_with("platforms/") {
            let after_plats = &rel["platforms/".len()..];
            if let Some(plat_slash) = after_plats.find('/') {
                let plat_seg = &after_plats[..plat_slash];
                let plat_rest = &after_plats[plat_slash + 1..];
                if let Some(plat_name) = strip_suffix_ignore_ascii_case(plat_seg, ".platform") {
                    let plat_rest_low = plat_rest.to_ascii_lowercase();
                    if plat_rest_low.starts_with("developer/sdks/") {
                        let after_sdks = &plat_rest["developer/sdks/".len()..];
                        let (sdk_seg, sub) = match after_sdks.find('/') {
                            Some(s) => (&after_sdks[..s], &after_sdks[s + 1..]),
                            None => (after_sdks, ""),
                        };
                        if sdk_seg.to_ascii_lowercase().ends_with(".sdk") {
                            let matches_active = sdkroot_matches_platform(sdkroot, plat_name);
                            if matches_active {
                                if let Some(sdk) = sdkroot {
                                    let cand = join_rel(sdk, sub);
                                    if cand.exists() {
                                        return format_path_for_ld(&cand);
                                    }
                                }
                            }
                            if let Some(staged) = find_staged_sdk_in_dev(apple_dev, plat_name) {
                                let cand = join_rel(&staged, sub);
                                if cand.exists() {
                                    return format_path_for_ld(&cand);
                                }
                            }
                            if matches_active {
                                if let Some(sdk) = sdkroot {
                                    return format_path_for_ld(&join_rel(sdk, sub));
                                }
                            }
                            return raw_path.to_string();
                        }
                    }
                    if let Some(dev) = apple_dev {
                        let cand = join_rel(
                            &dev.join("Platforms").join(format!("{plat_name}.platform")),
                            plat_rest,
                        );
                        if cand.exists() {
                            return format_path_for_ld(&cand);
                        }
                    }
                }
            }
        }
        if let Some(dev) = apple_dev {
            let cand = join_rel(dev, rel);
            if cand.exists() {
                return format_path_for_ld(&cand);
            }
        }
        return raw_path.to_string();
    }

    if let Some(rel) = strip_clt_prefix(&norm) {
        let rel_low = rel.to_ascii_lowercase();
        if rel_low.starts_with("usr/") {
            let sub = &rel[4..];
            if let Some(usr) = apple_usr {
                let cand = join_rel(usr, sub);
                if cand.exists() {
                    return format_path_for_ld(&cand);
                }
            }
            if let Some(swift_rest) = strip_versioned_swift_lib(sub) {
                for base in [toolchain_dest, apple_usr].into_iter().flatten() {
                    let cand = join_rel(&base.join("lib").join("swift"), swift_rest);
                    if cand.exists() {
                        return format_path_for_ld(&cand);
                    }
                }
            }
        }
        if rel_low.starts_with("sdks/") {
            let after_sdks = &rel[5..];
            let (sdk_seg, sub) = match after_sdks.find('/') {
                Some(s) => (&after_sdks[..s], &after_sdks[s + 1..]),
                None => (after_sdks, ""),
            };
            if let Some(stem_raw) = strip_suffix_ignore_ascii_case(sdk_seg, ".sdk") {
                let plat_stem = stem_raw.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
                if sdkroot_matches_platform(sdkroot, plat_stem) {
                    if let Some(sdk) = sdkroot {
                        let cand = join_rel(sdk, sub);
                        if cand.exists() {
                            return format_path_for_ld(&cand);
                        }
                    }
                }
            }
        }
    }

    raw_path.to_string()
}

fn format_rsp_token(token: &str) -> String {
    // lld/MachO (ld64.lld) expands @responsefile using cl::TokenizeGNUCommandLine on all hosts
    // (including Windows), so backslashes must always be quoted & escaped.
    if !token.is_empty()
        && !token
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '\\')
    {
        return token.to_string();
    }
    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn write_exclusive_temp_rsp(
    tokens: &[String],
    temp_dir: &Path,
    temp_files: &mut Vec<PathBuf>,
) -> Option<PathBuf> {
    let body = tokens
        .iter()
        .map(|t| format_rsp_token(t))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = RSP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = temp_dir.join(format!("dk-ld-{pid}-{nanos:x}-{seq}.rsp"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp_path) {
            Ok(mut f) => {
                if f.write_all(body.as_bytes()).is_ok() {
                    temp_files.push(tmp_path.clone());
                    return Some(tmp_path);
                }
                let _ = fs::remove_file(&tmp_path);
                return None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn is_rewrite_value_flag(arg: &str) -> bool {
    matches!(arg, "-L" | "-F" | "-syslibroot" | "-isysroot" | "-force_load")
}

fn is_probe_invocation(tokens: &[String]) -> bool {
    tokens.is_empty()
        || tokens
            .iter()
            .any(|t| matches!(t.as_str(), "--version" | "-v" | "-V" | "--help" | "-h"))
}

#[allow(clippy::too_many_arguments)]
fn rewrite_arg_slice_recursive(
    args: &[String],
    sdkroot: Option<&Path>,
    apple_usr: Option<&Path>,
    toolchain_dest: Option<&Path>,
    apple_dev: Option<&Path>,
    temp_dir: &Path,
    temp_files: &mut Vec<PathBuf>,
    depth: usize,
    seen: &HashSet<PathBuf>,
    base_dir: Option<&Path>,
) -> (Vec<String>, bool) {
    let mut out = Vec::with_capacity(args.len());
    let mut rel_rsp_fixups: Vec<(usize, String)> = Vec::new();
    let mut changed = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if is_rewrite_value_flag(arg) && i + 1 < args.len() {
            let nxt = &args[i + 1];
            let rw = rewrite_xcode_path(nxt, sdkroot, apple_usr, toolchain_dest, apple_dev);
            if rw != *nxt {
                changed = true;
            }
            out.push(arg.clone());
            out.push(rw);
            i += 2;
            continue;
        }
        if arg.len() > 2 && (arg.starts_with("-L") || arg.starts_with("-F")) {
            let (prefix, val) = arg.split_at(2);
            let rw = rewrite_xcode_path(val, sdkroot, apple_usr, toolchain_dest, apple_dev);
            if rw != val {
                changed = true;
            }
            out.push(format!("{prefix}{rw}"));
            i += 1;
            continue;
        }
        if let Some(rsp) = arg.strip_prefix('@') {
            if !rsp.is_empty() {
                let rsp_path = resolve_rsp_path(rsp, base_dir);
                if rsp_path.is_file() {
                    let key = fs::canonicalize(&rsp_path).unwrap_or_else(|_| rsp_path.clone());
                    if depth < 4 {
                        if !seen.contains(&key) {
                            if let Some(content) = read_rsp_text(&rsp_path) {
                                let mut branch_seen = seen.clone();
                                branch_seen.insert(key.clone());
                                let rsp_tokens = tokenize_rsp(&content);
                                let (new_tokens, rsp_changed) = rewrite_arg_slice_recursive(
                                    &rsp_tokens,
                                    sdkroot,
                                    apple_usr,
                                    toolchain_dest,
                                    apple_dev,
                                    temp_dir,
                                    temp_files,
                                    depth + 1,
                                    &branch_seen,
                                    rsp_path.parent(),
                                );
                                if rsp_changed {
                                    if let Some(tmp_path) =
                                        write_exclusive_temp_rsp(&new_tokens, temp_dir, temp_files)
                                    {
                                        out.push(format!("@{}", format_path_for_ld(&tmp_path)));
                                        changed = true;
                                        i += 1;
                                        continue;
                                    }
                                } else if depth > 0 && Path::new(rsp).is_relative() {
                                    // Preserve relative nested @rsp if this outer @rsp gets relocated to temp.
                                    rel_rsp_fixups
                                        .push((out.len(), format!("@{}", format_path_for_ld(&key))));
                                }
                            }
                        }
                    } else if depth > 0 && Path::new(rsp).is_relative() {
                        // Even at max recursion depth, absolutize relative @rsp when outer @rsp relocates.
                        rel_rsp_fixups.push((out.len(), format!("@{}", format_path_for_ld(&key))));
                    }
                }
            }
        }
        if !arg.starts_with('-') && !arg.starts_with('@') {
            let rw = rewrite_xcode_path(arg, sdkroot, apple_usr, toolchain_dest, apple_dev);
            if rw != *arg {
                changed = true;
                out.push(rw);
                i += 1;
                continue;
            }
        }
        out.push(arg.clone());
        i += 1;
    }
    if changed && depth > 0 {
        for (idx, abs_tok) in rel_rsp_fixups {
            out[idx] = abs_tok;
        }
    }
    (out, changed)
}

fn normalize_dir_key(p: &Path) -> String {
    let canon = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let raw = canon.to_string_lossy();
    let s = if cfg!(windows) {
        strip_win_verbatim_prefix(&raw).replace('\\', "/").to_ascii_lowercase()
    } else {
        raw.replace('\\', "/")
    };
    s
}

fn collect_existing_lib_dirs(tokens: &[String]) -> HashSet<String> {
    let mut dirs = HashSet::new();
    let mut i = 0;
    while i < tokens.len() {
        let val = if tokens[i] == "-L" && i + 1 < tokens.len() {
            let v = &tokens[i + 1];
            i += 2;
            v
        } else if tokens[i].len() > 2 && tokens[i].starts_with("-L") {
            let v = &tokens[i][2..];
            i += 1;
            v
        } else {
            i += 1;
            continue;
        };
        dirs.insert(normalize_dir_key(Path::new(val)));
    }
    dirs
}

struct TempFileGuard(Vec<PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

static RSP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
fn transform_ld_args(
    base_dir: &Path,
    cfg: &ShimConfig,
    user_args: &[OsString],
    tokens: &[String],
    relocatable: bool,
) -> (Vec<OsString>, Vec<String>, TempFileGuard) {
    transform_ld_args_in(base_dir, cfg, user_args, tokens, relocatable, &env::temp_dir())
}

fn transform_ld_args_in(
    base_dir: &Path,
    cfg: &ShimConfig,
    user_args: &[OsString],
    tokens: &[String],
    relocatable: bool,
    temp_dir: &Path,
) -> (Vec<OsString>, Vec<String>, TempFileGuard) {
    let apple_usr = lookup_cfg_or_env(cfg, "DARWINKIT_APPLE_TOOLCHAIN_USR").map(PathBuf::from);
    let toolchain_dest = lookup_cfg_or_env(cfg, "DARWINKIT_APPLE_TOOLCHAIN_DEST")
        .map(PathBuf::from)
        .or_else(|| {
            base_dir
                .parent()
                .filter(|p| p.join("lib").join("swift").is_dir())
                .map(Path::to_path_buf)
        });
    let swift_plat_tokens = detect_swift_platform(tokens, None);
    let mut sdkroot = detect_sdkroot(tokens, swift_plat_tokens);
    let mut swift_plat = swift_plat_tokens.or_else(|| detect_swift_platform(tokens, sdkroot.as_deref()));
    let apple_dev = infer_apple_dev(apple_usr.as_deref());

    let raw_strs: Vec<String> = user_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut temp_files = Vec::new();
    let seen = HashSet::new();
    let (rewritten_strs, _) = rewrite_arg_slice_recursive(
        &raw_strs,
        sdkroot.as_deref(),
        apple_usr.as_deref(),
        toolchain_dest.as_deref(),
        apple_dev.as_deref(),
        temp_dir,
        &mut temp_files,
        0,
        &seen,
        None,
    );
    let mut rewritten: Vec<OsString> = rewritten_strs
        .into_iter()
        .enumerate()
        .map(|(idx, s)| {
            if idx < user_args.len() && s == raw_strs[idx] {
                user_args[idx].clone()
            } else {
                OsString::from(s)
            }
        })
        .collect();

    let mut effective_after = collect_effective_tokens(&rewritten);
    if !relocatable && !is_probe_invocation(&effective_after) {
        if let Some(refreshed) = detect_sdkroot(&effective_after, swift_plat) {
            sdkroot = Some(refreshed);
        }
        if swift_plat.is_none() {
            swift_plat = detect_swift_platform(&effective_after, sdkroot.as_deref());
        }
        let mut existing_libs = collect_existing_lib_dirs(&effective_after);
        let mut swift_candidates: Vec<PathBuf> = Vec::new();
        if let Some(sdk) = sdkroot.as_deref() {
            swift_candidates.push(sdk.join("usr").join("lib").join("swift"));
        }
        if let Some(plat) = swift_plat {
            let mut added_plat = false;
            if let Some(dest) = toolchain_dest.as_deref() {
                let p = dest.join("lib").join("swift").join(plat);
                if p.is_dir() {
                    swift_candidates.push(p);
                    added_plat = true;
                }
            }
            if !added_plat {
                if let Some(usr) = apple_usr.as_deref() {
                    let p = usr.join("lib").join("swift").join(plat);
                    if p.is_dir() {
                        swift_candidates.push(p);
                    }
                }
            }
        }
        for cand in swift_candidates {
            if !cand.is_dir() {
                continue;
            }
            let key = normalize_dir_key(&cand);
            if existing_libs.insert(key) {
                let flag = format!("-L{}", format_path_for_ld(&cand));
                rewritten.push(OsString::from(&flag));
                effective_after.push(flag);
            }
        }
    }

    (rewritten, effective_after, TempFileGuard(temp_files))
}

fn read_sdk_version(sdk: &Path, fallback: &str) -> String {
    let settings = sdk.join("SDKSettings.json");
    if let Ok(text) = fs::read_to_string(&settings) {
        if let Some(pos) = text.find("\"Version\"") {
            let rest = &text[pos + 9..];
            if let Some(colon) = rest.find(':') {
                let after = rest[colon + 1..].trim_start();
                if let Some(q) = after.strip_prefix('"') {
                    if let Some(end) = q.find('"') {
                        let v = &q[..end];
                        if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') {
                            return v.to_string();
                        }
                    }
                }
            }
        }
    }
    fallback.to_string()
}

fn infer_platform_version(base_dir: &Path, tokens: &[String]) -> Option<(String, String, String)> {
    // Scan args (including expanded @rsp files) for an Apple .sdk path or platform hint
    // to infer (platform, min_os_version, sdk_version) when Windows swift-driver omits -platform_version.
    let mut sdk_path: Option<PathBuf> = None;
    for s in tokens {
        let trimmed = s
            .strip_prefix("-L")
            .or_else(|| s.strip_prefix("-F"))
            .unwrap_or(s);
        let lower = trimmed.to_ascii_lowercase();
        if let Some(idx) = lower.find(".sdk") {
            let candidate = PathBuf::from(&trimmed[..idx + 4]);
            if candidate.is_dir() {
                sdk_path = Some(candidate);
                break;
            }
            if sdk_path.is_none() {
                sdk_path = Some(candidate);
            }
        }
    }
    let hint = sdk_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| tokens.join(" ").to_lowercase());
    let (platform, plat_dir, default_min) = if tokens.iter().any(|s| s == "-ios_simulator_version_min") {
        ("ios-simulator", "iPhoneSimulator", "17.0")
    } else if tokens.iter().any(|s| s == "-ios_version_min" || s == "-iphoneos_version_min") {
        ("ios", "iPhoneOS", "17.0")
    } else if tokens.iter().any(|s| s == "-macos_version_min" || s == "-macosx_version_min") {
        ("macos", "MacOSX", "13.0")
    } else if tokens.iter().any(|s| s == "-watchos_simulator_version_min") {
        ("watchos-simulator", "WatchSimulator", "10.0")
    } else if tokens.iter().any(|s| s == "-watchos_version_min") {
        ("watchos", "WatchOS", "10.0")
    } else if tokens.iter().any(|s| s == "-tvos_simulator_version_min") {
        ("tvos-simulator", "AppleTVSimulator", "17.0")
    } else if tokens.iter().any(|s| s == "-tvos_version_min") {
        ("tvos", "AppleTVOS", "17.0")
    } else if tokens.iter().any(|s| s == "-xros_simulator_version_min") {
        ("xros-simulator", "XRSimulator", "1.0")
    } else if tokens.iter().any(|s| s == "-xros_version_min") {
        ("xros", "XROS", "1.0")
    } else if hint.contains("iphonesimulator") {
        ("ios-simulator", "iPhoneSimulator", "17.0")
    } else if hint.contains("iphoneos") {
        ("ios", "iPhoneOS", "17.0")
    } else if hint.contains("macosx") {
        ("macos", "MacOSX", "13.0")
    } else if hint.contains("watchsimulator") {
        ("watchos-simulator", "WatchSimulator", "10.0")
    } else if hint.contains("watchos") {
        ("watchos", "WatchOS", "10.0")
    } else if hint.contains("appletvsimulator") {
        ("tvos-simulator", "AppleTVSimulator", "17.0")
    } else if hint.contains("appletvos") {
        ("tvos", "AppleTVOS", "17.0")
    } else if hint.contains("xrsimulator") {
        ("xros-simulator", "XRSimulator", "1.0")
    } else if hint.contains("xros") {
        ("xros", "XROS", "1.0")
    } else {
        return None;
    };
    let min_ver = tokens
        .windows(2)
        .find(|w| w[0].ends_with("_version_min"))
        .map(|w| w[1].as_str())
        .unwrap_or(default_min);
    let sdk_ver = if let Some(sdk) = sdk_path.as_deref() {
        read_sdk_version(sdk, min_ver)
    } else if let Some(bundle_root) = base_dir.parent().and_then(|p| p.parent()) {
        let sdks_dir = bundle_root
            .join("Developer")
            .join("Platforms")
            .join(format!("{plat_dir}.platform"))
            .join("Developer")
            .join("SDKs");
        let found = fs::read_dir(&sdks_dir)
            .ok()
            .and_then(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().is_some_and(|e| e == "sdk") && p.join("SDKSettings.json").is_file())
            });
        found
            .as_deref()
            .map(|p| read_sdk_version(p, min_ver))
            .unwrap_or_else(|| min_ver.to_string())
    } else {
        min_ver.to_string()
    };
    Some((platform.to_string(), min_ver.to_string(), sdk_ver))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RelocatableArchivePlan {
    filelists: Vec<OsString>,
    extra_inputs: Vec<OsString>,
    output: Option<OsString>,
    dep_info: Option<OsString>,
}

/// Number of value tokens following a multi-argument ld64/ld64.lld flag (excluding
/// `-filelist`, `-o`, and `-dependency_info`, which are extracted explicitly).
///
/// Cross-checked against LLVM `lld/MachO/Options.td`, Apple `ld64` `Options.cpp`,
/// and Xcode `ld(1)` so that 0-arg flags (such as `-application_extension`,
/// `-preload`, `-twolevel_namespace`, `-flat_namespace`, `-O`, `--time-trace`,
/// `-reproducible`, `-trace_symbol_layout`, and `-trace_implicit_libraries`)
/// never swallow a following positional object file.
fn ld64_flag_value_arity(flag: &str) -> usize {
    match flag {
        // 4 value tokens (5 tokens total)
        "-rename_section" => 4,
        // 3 value tokens (4 tokens total)
        "-platform_version" | "-sectcreate" | "-segcreate" | "-segprot" | "-sectalign"
        | "-sectorder" => 3,
        // 2 value tokens (3 tokens total)
        "-segaddr"
        | "-alias"
        | "-rename_segment"
        | "-move_to_ro_segment"
        | "-move_to_rw_segment"
        | "-add_empty_section"
        | "-seg_page_size"
        | "-sectobjectsymbols"
        | "-section_order" => 2,
        // 1 value token (2 tokens total)
        "-arch"
        | "-syslibroot"
        | "-isysroot"
        | "-Xlinker"
        | "-iframework"
        | "-resource-dir"
        | "-target"
        | "-L"
        | "-F"
        | "-l"
        | "-weak-l"
        | "-reexport-l"
        | "-upward-l"
        | "-needed-l"
        | "-lazy-l"
        | "-hidden-l"
        | "-merge-l"
        | "-force-l"
        | "-assert-weak-l"
        | "-delay-l"
        | "-framework"
        | "-weak_framework"
        | "-reexport_framework"
        | "-upward_framework"
        | "-needed_framework"
        | "-lazy_framework"
        | "-merge_framework"
        | "-assert_weak_framework"
        | "-delay_framework"
        | "-weak_library"
        | "-reexport_library"
        | "-upward_library"
        | "-needed_library"
        | "-lazy_library"
        | "-merge_library"
        | "-assert_weak_library"
        | "-delay_library"
        | "-force_load"
        | "-load_hidden"
        | "-image_suffix"
        | "-install_name"
        | "-dylib_install_name"
        | "-dylinker_install_name"
        | "-compatibility_version"
        | "-dylib_compatibility_version"
        | "-current_version"
        | "-dylib_current_version"
        | "-source_version"
        | "-umbrella"
        | "-allowable_client"
        | "-client_name"
        | "-sub_library"
        | "-sub_umbrella"
        | "-dylib_file"
        | "-bundle_loader"
        | "-executable_path"
        | "-final_output"
        | "-exported_symbols_list"
        | "-unexported_symbols_list"
        | "-reexported_symbols_list"
        | "-exported_symbol"
        | "-unexported_symbol"
        | "-exported_symbols_order"
        | "-non_global_symbols_strip_list"
        | "-non_global_symbols_no_strip_list"
        | "-force_symbols_weak_list"
        | "-force_symbols_not_weak_list"
        | "-force_symbols_coalesce_list"
        | "-force_symbol_weak"
        | "-force_symbol_not_weak"
        | "-interposable_list"
        | "-alias_list"
        | "-keep_duplicate"
        | "-keep_duplicates_list"
        | "-poison_symbol"
        | "-poison_symbols_list"
        | "-dirty_data_list"
        | "-order_file"
        | "-u"
        | "-U"
        | "-e"
        | "-init"
        | "-why_live"
        | "-A"
        | "-Y"
        | "-objc_abi_version"
        | "-objc_class_ro_signing_mismatch"
        | "-undefined"
        | "-multiply_defined"
        | "-multiply_defined_unused"
        | "-weak_reference_mismatches"
        | "-deployment_target_mismatches"
        | "-arch_variant_lto_cache_mismatch"
        | "-duplicate_symbols"
        | "-read_only_relocs"
        | "-sect_diff_relocs"
        | "-unaligned_pointers"
        | "-commons"
        | "-oso_prefix"
        | "-dyld_env"
        | "-add_ast_path"
        | "-add_linker_option"
        | "-dtrace"
        | "-map"
        | "-dot"
        | "-trace_symbol_layout_file"
        | "-trace_implicit_library"
        | "-memory_layout_file"
        | "-snapshot_dir"
        | "-kext_objects_dir"
        | "-object_path_lto"
        | "-cache_path_lto"
        | "-cache_path_lto_size"
        | "-prune_interval_lto"
        | "-prune_after_lto"
        | "-max_relative_cache_size_lto"
        | "-lto_library"
        | "-mllvm"
        | "-mcpu"
        | "-bitcode_symbol_map"
        | "-bitcode_process_mode"
        | "-icf"
        | "--icf"
        | "-threads"
        | "--threads"
        | "-repro"
        | "--reproduce"
        | "-time-trace-granularity"
        | "--time-trace-granularity"
        | "--codegen-data-generate-path"
        | "--ignore-auto-link-option"
        | "--irpgo-profile"
        | "--irpgo-profile-sort"
        | "--load-pass-plugin"
        | "--pass-plugin-arg"
        | "-sdk_version"
        | "-ios_version_min"
        | "-iphoneos_version_min"
        | "-ios_simulator_version_min"
        | "-macos_version_min"
        | "-macosx_version_min"
        | "-maccatalyst_version_min"
        | "-iosmac_version_min"
        | "-uikitformac_version_min"
        | "-tvos_version_min"
        | "-tvos_simulator_version_min"
        | "-watchos_version_min"
        | "-watchos_simulator_version_min"
        | "-xros_version_min"
        | "-xros_simulator_version_min"
        | "-visionos_version_min"
        | "-visionos_simulator_version_min"
        | "-bridgeos_version_min"
        | "-driverkit_version_min"
        | "-rpath"
        | "-seg1addr"
        | "-image_base"
        | "-seg_addr_table"
        | "-seg_addr_table_filename"
        | "-segs_read_only_addr"
        | "-segs_read_write_addr"
        | "-pagezero_size"
        | "-stack_addr"
        | "-stack_size"
        | "-max_default_common_align"
        | "-segment_order"
        | "-headerpad"
        | "-segalign" => 1,
        _ => 0,
    }
}

fn parse_relocatable_archive_plan(
    user_args: &[OsString],
    tokens: &[String],
) -> RelocatableArchivePlan {
    let mut plan = RelocatableArchivePlan {
        filelists: Vec::new(),
        extra_inputs: Vec::new(),
        output: find_arg_value(user_args, "-o"),
        dep_info: find_arg_value(user_args, "-dependency_info"),
    };
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        match tok {
            "-filelist" if idx + 1 < tokens.len() => {
                plan.filelists.push(OsString::from(&tokens[idx + 1]));
                idx += 2;
            }
            "-o" if idx + 1 < tokens.len() => {
                if plan.output.is_none() {
                    plan.output = Some(OsString::from(&tokens[idx + 1]));
                }
                idx += 2;
            }
            "-dependency_info" if idx + 1 < tokens.len() => {
                if plan.dep_info.is_none() {
                    plan.dep_info = Some(OsString::from(&tokens[idx + 1]));
                }
                idx += 2;
            }
            _ => {
                let arity = ld64_flag_value_arity(tok);
                if arity > 0 {
                    idx = (idx + 1 + arity).min(tokens.len());
                } else if !tok.starts_with('-') {
                    plan.extra_inputs.push(OsString::from(tok));
                    idx += 1;
                } else {
                    idx += 1;
                }
            }
        }
    }
    plan
}

fn run_ld64_lld(base_dir: &Path, cfg: &ShimConfig, user_args: &[OsString]) -> i32 {
    run_ld64_lld_in(base_dir, cfg, user_args, &env::temp_dir())
}

fn run_ld64_lld_in(
    base_dir: &Path,
    cfg: &ShimConfig,
    user_args: &[OsString],
    temp_dir: &Path,
) -> i32 {
    let tokens = collect_effective_tokens(user_args);
    let relocatable = tokens.iter().any(|a| a == "-r");
    if relocatable {
        let plan = parse_relocatable_archive_plan(user_args, &tokens);
        // Only divert Swift/xtool static-archive `-r -filelist <list> -o <out>` merges to
        // libtool/llvm-lib; standard relocatable object links (`ld -r a.o b.o -o out.o`)
        // fall through to ld64.lld (parity with Linux ld_wrapper.py).
        if !plan.filelists.is_empty() {
            let Some(output) = plan.output else {
                eprintln!("darwinkit-shim (ld64.lld -r -filelist): missing -o");
                return 2;
            };
            // Prefer Apple-flag-compatible `libtool` before `llvm-lib`.
            let lib_candidates = [
                base_dir.join("libtool.exe"),
                base_dir.join("libtool"),
                base_dir.join("llvm-lib.exe"),
                base_dir.join("llvm-lib"),
            ];
            let Some(librarian) = lib_candidates.into_iter().find(|p| p.is_file()) else {
                eprintln!(
                    "darwinkit-shim (ld64.lld -r): could not find libtool/llvm-lib in {}",
                    base_dir.display()
                );
                return 127;
            };
            let mut lib_args: Vec<OsString> = vec![OsString::from("-static")];
            for fl in plan.filelists {
                lib_args.push(OsString::from("-filelist"));
                lib_args.push(fl);
            }
            lib_args.extend(plan.extra_inputs);
            if let Some(d) = plan.dep_info {
                lib_args.push(OsString::from("-dependency_info"));
                lib_args.push(d);
            }
            lib_args.push(OsString::from("-o"));
            lib_args.push(output);
            return run_child(&librarian, &[], &lib_args, &cfg.envs);
        }
    }

    let target = cfg
        .target
        .as_deref()
        .map(|t| resolve_target(base_dir, t))
        .unwrap_or_else(|| {
            let exe = base_dir.join("orig").join("ld64.lld.exe");
            if exe.is_file() {
                exe
            } else {
                base_dir.join("orig").join("ld64.lld")
            }
        });
    // Rewrite hardcoded macOS Xcode.app paths and append staged Swift runtime/overlay paths (#74).
    let (transformed_args, post_tokens, _rsp_guard) =
        transform_ld_args_in(base_dir, cfg, user_args, &tokens, relocatable, temp_dir);

    // LLVM lld/MachO requires -platform_version and ignores legacy *_version_min flags.
    let has_platform = post_tokens.iter().any(|s| s == "-platform_version");
    let code = if !relocatable && !has_platform && !is_probe_invocation(&post_tokens) {
        if let Some((plat, min_ver, sdk_ver)) = infer_platform_version(base_dir, &post_tokens) {
            let mut augmented: Vec<OsString> = Vec::with_capacity(transformed_args.len() + 4);
            augmented.push(OsString::from("-platform_version"));
            augmented.push(OsString::from(plat));
            augmented.push(OsString::from(min_ver));
            augmented.push(OsString::from(sdk_ver));
            augmented.extend(transformed_args.iter().cloned());
            run_child(&target, &cfg.args, &augmented, &cfg.envs)
        } else {
            run_child(&target, &cfg.args, &transformed_args, &cfg.envs)
        }
    } else {
        run_child(&target, &cfg.args, &transformed_args, &cfg.envs)
    };
    if code != 0 {
        eprintln!(
            "darwinkit-shim (ld64_lld): target={} exited {} (has_platform={}, raw_args={}, tokens={})",
            target.display(),
            code,
            has_platform,
            transformed_args.len(),
            tokens.len()
        );
    }
    // `_rsp_guard` drops cleanly here on return before `main()` exits.
    code
}

fn run_clang_darwin(base_dir: &Path, cfg: &ShimConfig, user_args: &[OsString]) -> i32 {
    let Some(ref raw_target) = cfg.target else {
        eprintln!("darwinkit-shim (clang_darwin): missing target=");
        return 2;
    };
    let target = resolve_target(base_dir, raw_target);
    let ld_exe = {
        let exe = base_dir.join("ld64.lld.exe");
        if exe.is_file() {
            Some(exe)
        } else {
            let posix = base_dir.join("ld64.lld");
            posix.is_file().then_some(posix)
        }
    };
    let ld_path_arg = ld_exe.as_ref().map(|p| format!("--ld-path={}", p.display()));
    let mut rewritten: Vec<OsString> = Vec::with_capacity(user_args.len() + 1);
    for a in user_args {
        if a == "-fuse-ld=lld" {
            if let Some(ref arg) = ld_path_arg {
                rewritten.push(OsString::from(arg));
                continue;
            }
        }
        rewritten.push(a.clone());
    }
    run_child(&target, &cfg.args, &rewritten, &cfg.envs)
}

fn run_bitcode_strip(user_args: &[OsString]) -> i32 {
    let mut input: Option<OsString> = None;
    let mut output: Option<OsString> = None;
    let mut i = 0;
    while i < user_args.len() {
        let s = user_args[i].to_string_lossy();
        if s == "-o" {
            if let Some(v) = user_args.get(i + 1) {
                output = Some(v.clone());
            }
            i += 2;
            continue;
        }
        if s.starts_with('-') {
            i += 1;
            continue;
        }
        if input.is_none() {
            input = Some(user_args[i].clone());
        }
        i += 1;
    }
    let (Some(inp), Some(out)) = (input, output) else {
        eprintln!("bitcode_strip: expected <input> -o <output>");
        return 2;
    };
    let out_path = PathBuf::from(&out);
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("bitcode_strip: mkdir {}: {e}", parent.display());
            return 1;
        }
    }
    if let (Ok(a), Ok(b)) = (fs::canonicalize(&inp), fs::canonicalize(&out_path)) {
        if a == b {
            return 0;
        }
    }
    if out_path.exists() {
        let _ = fs::remove_file(&out_path);
    }
    if let Err(e) = fs::copy(&inp, &out_path) {
        eprintln!(
            "bitcode_strip: copy {} -> {}: {e}",
            Path::new(&inp).display(),
            out_path.display()
        );
        return 1;
    }
    0
}

fn write_shim_command(self_exe: &Path, args: &[OsString]) -> i32 {
    let mut dest: Option<PathBuf> = None;
    let mut mode = String::from("passthrough");
    let mut target: Option<String> = None;
    let mut extra_args: Vec<String> = Vec::new();
    let mut extra_envs: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].to_string_lossy();
        match a.as_ref() {
            "--write" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-shim: --write requires a path");
                    return 2;
                };
                dest = Some(PathBuf::from(v));
                i += 2;
            }
            "--mode" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-shim: --mode requires a value");
                    return 2;
                };
                mode = v.to_string_lossy().into_owned();
                i += 2;
            }
            "--target" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-shim: --target requires a value");
                    return 2;
                };
                target = Some(v.to_string_lossy().into_owned());
                i += 2;
            }
            "--arg" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-shim: --arg requires a value");
                    return 2;
                };
                extra_args.push(v.to_string_lossy().into_owned());
                i += 2;
            }
            "--env" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-shim: --env requires a KEY=VALUE");
                    return 2;
                };
                extra_envs.push(v.to_string_lossy().into_owned());
                i += 2;
            }
            other => {
                eprintln!("darwinkit-shim: unexpected argument {other}");
                return 2;
            }
        }
    }
    let Some(dest) = dest else {
        eprintln!("usage: darwinkit-shim --write <dest> [--mode passthrough|ld64_lld|clang_darwin|bitcode_strip|noop] [--target <path>] [--arg <v>]... [--env <K=V>]...");
        return 2;
    };
    if !matches!(
        mode.as_str(),
        "passthrough" | "ld64_lld" | "clang_darwin" | "bitcode_strip" | "noop"
    ) {
        eprintln!("darwinkit-shim: unknown shim mode '{mode}'");
        return 2;
    }
    let has_newline = |s: &str| s.contains('\n') || s.contains('\r');
    if target.as_deref().is_some_and(has_newline)
        || extra_args.iter().any(|s| has_newline(s))
        || extra_envs.iter().any(|s| has_newline(s))
    {
        eprintln!("darwinkit-shim: config values must not contain CR/LF newlines");
        return 2;
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("darwinkit-shim: mkdir {}: {e}", parent.display());
            return 1;
        }
    }
    let mut body = format!("mode={mode}\n");
    if let Some(t) = target {
        body.push_str(&format!("target={t}\n"));
    }
    for a in extra_args {
        body.push_str(&format!("arg={a}\n"));
    }
    for e in extra_envs {
        body.push_str(&format!("env={e}\n"));
    }
    let sidecar = sidecar_path(&dest);
    if let Err(e) = fs::write(&sidecar, body.as_bytes()) {
        eprintln!("darwinkit-shim: write {}: {e}", sidecar.display());
        return 1;
    }
    let self_canon = fs::canonicalize(self_exe)
        .map(|p| strip_win_verbatim_path(&p))
        .unwrap_or_else(|_| self_exe.to_path_buf());
    let dest_is_self = fs::canonicalize(&dest)
        .map(|p| strip_win_verbatim_path(&p) == self_canon)
        .unwrap_or(false);
    if !dest_is_self {
        if let Err(e) = fs::copy(&self_canon, &dest) {
            eprintln!(
                "darwinkit-shim: copy {} -> {}: {e}",
                self_canon.display(),
                dest.display()
            );
            return 1;
        }
    }
    0
}

fn run_main() -> i32 {
    let raw_exe_path = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("darwinkit-shim: current_exe failed: {e}");
            return 1;
        }
    };
    let user_args: Vec<OsString> = env::args_os().skip(1).collect();
    let (exe_path, sidecar) = resolve_exe_and_sidecar(&raw_exe_path);

    if sidecar.is_file() {
        let text = match fs::read_to_string(&sidecar) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("darwinkit-shim: reading {}: {e}", sidecar.display());
                return 1;
            }
        };
        let cfg = match parse_shim_config(&text) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("darwinkit-shim: {}: {e}", sidecar.display());
                return 1;
            }
        };
        let base_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
        return match cfg.mode {
            Mode::Noop => 0,
            Mode::BitcodeStrip => run_bitcode_strip(&user_args),
            Mode::Ld64Lld => run_ld64_lld(base_dir, &cfg, &user_args),
            Mode::ClangDarwin => run_clang_darwin(base_dir, &cfg, &user_args),
            Mode::Passthrough => {
                let Some(ref raw_target) = cfg.target else {
                    eprintln!("darwinkit-shim: {} missing target=", sidecar.display());
                    return 2;
                };
                let target = resolve_target(base_dir, raw_target);
                run_child(&target, &cfg.args, &user_args, &cfg.envs)
            }
        };
    }

    if user_args.first().is_some_and(|a| a == "--write") {
        return write_shim_command(&raw_exe_path, &user_args);
    }
    if user_args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("darwinkit-shim {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    eprintln!(
        "darwinkit-shim: no sidecar config at {} (or pass --write <dest> ...)",
        sidecar.display()
    );
    2
}

fn main() -> ExitCode {
    let code = run_main();
    if code == 0 {
        return ExitCode::from(0);
    }
    // Preserve non-zero / negative Windows NTSTATUS crash codes AFTER all Drop guards
    // (including TempFileGuard for rewritten @.rsp files) have executed in `run_main()`.
    #[cfg(windows)]
    std::process::exit(code);
    #[cfg(not(windows))]
    {
        let byte = (code as u32 & 0xFF) as u8;
        ExitCode::from(if byte == 0 { 1 } else { byte })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shim_config_and_crlf() {
        let txt = "# comment\r\nmode=passthrough\r\ntarget=..\\xtool\\xtool.exe\r\narg=dev\r\narg=build\r\nenv=FOO=bar=baz\r\n";
        let cfg = parse_shim_config(txt).unwrap();
        assert_eq!(cfg.mode, Mode::Passthrough);
        assert_eq!(cfg.target.as_deref(), Some("..\\xtool\\xtool.exe"));
        assert_eq!(cfg.args, vec!["dev", "build"]);
        assert_eq!(cfg.envs, vec![("FOO".to_string(), "bar=baz".to_string())]);
    }

    #[test]
    fn bitcode_strip_copies_input_to_output() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-bs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.dylib");
        let dst = dir.join("sub/out.dylib");
        fs::write(&src, b"\xcf\xfa\xed\xfehello").unwrap();
        let args = vec![
            src.as_os_str().to_os_string(),
            OsString::from("-r"),
            OsString::from("-o"),
            dst.as_os_str().to_os_string(),
        ];
        assert_eq!(run_bitcode_strip(&args), 0);
        assert_eq!(fs::read(&dst).unwrap(), b"\xcf\xfa\xed\xfehello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_win_verbatim_path_handles_drive_and_unc() {
        assert_eq!(
            strip_win_verbatim_path(Path::new(r"\\?\C:\Users\dev\xtool.exe")),
            PathBuf::from(r"C:\Users\dev\xtool.exe")
        );
        assert_eq!(
            strip_win_verbatim_path(Path::new(r"\\?\UNC\server\share\bin\xtool.exe")),
            PathBuf::from(r"\\server\share\bin\xtool.exe")
        );
        assert_eq!(
            strip_win_verbatim_path(Path::new(r"\\?\unc\server\share\bin\xtool.exe")),
            PathBuf::from(r"\\server\share\bin\xtool.exe")
        );
        assert_eq!(
            strip_win_verbatim_path(Path::new("/opt/darwinkit/bin/xtool")),
            PathBuf::from("/opt/darwinkit/bin/xtool")
        );
    }

    #[test]
    fn resolve_exe_and_sidecar_checks_direct_first_then_canonical_symlink() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pkg_bin = dir.join("pkg/bin");
        let links_dir = dir.join("links");
        fs::create_dir_all(&pkg_bin).unwrap();
        fs::create_dir_all(&links_dir).unwrap();

        let real_exe = pkg_bin.join("xtool.exe");
        let real_shim = pkg_bin.join("xtool.shim");
        fs::write(&real_exe, b"stub").unwrap();
        fs::write(&real_shim, b"mode=noop\n").unwrap();

        // 1. WinGet-style symlink with NO sidecar next to the link falls back to canonical target.
        let winget_link = links_dir.join("xtool.exe");
        #[cfg(unix)]
        let sym_ok = std::os::unix::fs::symlink(&real_exe, &winget_link).is_ok();
        #[cfg(windows)]
        let sym_ok = std::os::windows::fs::symlink_file(&real_exe, &winget_link).is_ok();
        if sym_ok {
            let (resolved_exe, resolved_sidecar) = resolve_exe_and_sidecar(&winget_link);
            let expected_exe = strip_win_verbatim_path(&fs::canonicalize(&real_exe).unwrap());
            let expected_shim = sidecar_path(&expected_exe);
            assert_eq!(resolved_exe, expected_exe);
            assert_eq!(resolved_sidecar, expected_shim);

            // 2. Alias symlink (`foo.exe -> xtool.exe`) WITH sibling `foo.shim` keeps the alias!
            let alias_link = links_dir.join("foo.exe");
            let alias_shim = links_dir.join("foo.shim");
            #[cfg(unix)]
            let alias_ok = std::os::unix::fs::symlink(&real_exe, &alias_link).is_ok();
            #[cfg(windows)]
            let alias_ok = std::os::windows::fs::symlink_file(&real_exe, &alias_link).is_ok();
            if alias_ok {
                fs::write(&alias_shim, b"mode=noop\n").unwrap();
                let (alias_exe, alias_sidecar) = resolve_exe_and_sidecar(&alias_link);
                assert_eq!(alias_exe, alias_link);
                assert_eq!(alias_sidecar, alias_shim);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_ld64_lld_returns_error_code_and_drops_temp_rsp_guard() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-rsp-drop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let xcode_dev = dir.join("Xcode.app/Contents/Developer");
        let sim_sdk = xcode_dev.join("Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator26.5.sdk");
        let tc_bin = dir.join("apple-tc/bin");
        fs::create_dir_all(sim_sdk.join("System/Library/Frameworks")).unwrap();
        fs::create_dir_all(&tc_bin).unwrap();

        let rsp = dir.join("in.rsp");
        fs::write(
            &rsp,
            "-F /Applications/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk/System/Library/Frameworks\n",
        )
        .unwrap();

        // Point target at a guaranteed-missing executable so run_ld64_lld returns 127 cleanly
        // without terminating the process, allowing TempFileGuard to remove temp .rsp files.
        let cfg = ShimConfig {
            mode: Mode::Ld64Lld,
            target: Some(dir.join("missing-ld64-lld-binary").to_string_lossy().into_owned()),
            args: Vec::new(),
            envs: Vec::new(),
        };
        let user_args = vec![
            OsString::from("-platform_version"),
            OsString::from("ios-simulator"),
            OsString::from("17.0"),
            OsString::from("26.5"),
            OsString::from("-syslibroot"),
            sim_sdk.as_os_str().to_os_string(),
            OsString::from(format!("@{}", rsp.display())),
        ];
        // Use an isolated per-test temp directory so parallel unit tests in the same cargo-test
        // PID cannot race on env::temp_dir() while checking TempFileGuard cleanup.
        let rsp_tmp = dir.join("rsp-tmp");
        fs::create_dir_all(&rsp_tmp).unwrap();

        // Confirm these inputs actually rewrite the @rsp into a temp file inside rsp_tmp.
        let tokens = collect_effective_tokens(&user_args);
        let (_, _, check_guard) =
            transform_ld_args_in(&tc_bin, &cfg, &user_args, &tokens, false, &rsp_tmp);
        assert_eq!(check_guard.0.len(), 1);
        assert!(check_guard.0[0].starts_with(&rsp_tmp));
        assert!(check_guard.0[0].is_file());
        drop(check_guard);
        assert_eq!(fs::read_dir(&rsp_tmp).unwrap().count(), 0);

        // Now run run_ld64_lld_in with the missing target binary: it must return 127 without
        // exiting the process and TempFileGuard must delete the rewritten dk-ld-*.rsp file.
        let code = run_ld64_lld_in(&tc_bin, &cfg, &user_args, &rsp_tmp);
        assert_eq!(code, 127);
        let remaining: Vec<PathBuf> = fs::read_dir(&rsp_tmp)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        assert!(
            remaining.is_empty(),
            "run_ld64_lld must clean up temp dk-ld-*.rsp files on non-zero exit, found: {remaining:?}"
        );

        // Also verify empty quoted arguments survive tokenize_rsp.
        assert_eq!(tokenize_rsp(r#"-D "" -o out"#), vec!["-D", "", "-o", "out"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relocatable_filelist_skips_multi_arg_ld64_flags() {
        let raw_args = [
            "-r",
            "-filelist",
            "objs.LinkFileList",
            "-rpath",
            "@executable_path/Frameworks",
            "-sdk_version",
            "18.0",
            "-ios_simulator_version_min",
            "17.0",
            "-add_ast_path",
            "Foo.swiftmodule",
            "-mllvm",
            "-enable-foo",
            "-cache_path_lto",
            "/tmp/lto-cache",
            "-force_load",
            "libForce.a",
            "-u",
            "_kept_sym",
            "-reexport_framework",
            "CoreFoo",
            "-sectcreate",
            "__TEXT",
            "__info_plist",
            "Info.plist",
            "-segprot",
            "__TEXT",
            "rx",
            "rx",
            "-sectalign",
            "__DATA",
            "__custom",
            "0x10",
            "-segaddr",
            "__FOO",
            "0x100000000",
            "-alias",
            "_orig",
            "_aliased",
            "-rename_segment",
            "__OLD",
            "__NEW",
            "-rename_section",
            "__A",
            "__b",
            "__C",
            "__d",
            "-move_to_ro_segment",
            "__RO",
            "syms.txt",
            "extra.o",
            "-dependency_info",
            "deps.dat",
            "-o",
            "out.o",
        ];
        let os_args: Vec<OsString> = raw_args.iter().map(OsString::from).collect();
        let tokens: Vec<String> = raw_args.iter().map(|s| (*s).to_string()).collect();
        let plan = parse_relocatable_archive_plan(&os_args, &tokens);
        assert_eq!(plan.filelists, vec![OsString::from("objs.LinkFileList")]);
        assert_eq!(plan.output, Some(OsString::from("out.o")));
        assert_eq!(plan.dep_info, Some(OsString::from("deps.dat")));
        assert_eq!(
            plan.extra_inputs,
            vec![OsString::from("extra.o")],
            "multi-arg ld64 flag values must never be classified as positional object inputs"
        );
    }

    #[test]
    fn relocatable_filelist_replays_hellocore_objc_abi_version_and_preserves_zero_arg_flags() {
        let raw_args = [
            "-r",
            "-filelist",
            "HelloCore.LinkFileList",
            "-object_path_lto",
            "HelloCore_lto.o",
            "-no_deduplicate",
            "-objc_abi_version",
            "2",
            "-dependency_info",
            "HelloCore_dependency_info.dat",
            "-undefined",
            "dynamic_lookup",
            "-oso_prefix",
            "/src/",
            "-dyld_env",
            "DYLD_FOO=1",
            "-add_empty_section",
            "__TEXT",
            "__empty",
            "-o",
            "HelloCore.o",
            "extra.o",
        ];
        let os_args: Vec<OsString> = raw_args.iter().map(OsString::from).collect();
        let tokens: Vec<String> = raw_args.iter().map(|s| (*s).to_string()).collect();
        let plan = parse_relocatable_archive_plan(&os_args, &tokens);
        assert_eq!(plan.extra_inputs, vec![OsString::from("extra.o")]);
        assert_eq!(plan.filelists, vec![OsString::from("HelloCore.LinkFileList")]);
        assert_eq!(plan.output, Some(OsString::from("HelloCore.o")));
        assert_eq!(
            plan.dep_info,
            Some(OsString::from("HelloCore_dependency_info.dat"))
        );

        // Zero-arg boolean flags must never swallow a following positional object file.
        for zero_arg_flag in [
            "-application_extension",
            "-preload",
            "-twolevel_namespace",
            "-flat_namespace",
            "-no_deduplicate",
            "-O",
            "--time-trace",
            "-reproducible",
            "-trace_symbol_layout",
            "-trace_implicit_libraries",
        ] {
            assert_eq!(
                ld64_flag_value_arity(zero_arg_flag),
                0,
                "{zero_arg_flag} must be 0-arg so it cannot swallow a following .o input"
            );
            let probe = [
                "-r",
                "-filelist",
                "HelloCore.LinkFileList",
                zero_arg_flag,
                "kept.o",
                "-o",
                "HelloCore.o",
            ];
            let probe_os: Vec<OsString> = probe.iter().map(OsString::from).collect();
            let probe_tokens: Vec<String> = probe.iter().map(|s| (*s).to_string()).collect();
            let probe_plan = parse_relocatable_archive_plan(&probe_os, &probe_tokens);
            assert_eq!(
                probe_plan.extra_inputs,
                vec![OsString::from("kept.o")],
                "0-arg flag {zero_arg_flag} swallowed positional input kept.o"
            );
        }

        // Verify newly added 2-arg and 1-arg ld64/ld64.lld flags.
        for flag in [
            "-add_empty_section",
            "-seg_page_size",
            "-sectobjectsymbols",
            "-section_order",
        ] {
            assert_eq!(ld64_flag_value_arity(flag), 2, "expected arity 2 for {flag}");
        }
        for flag in [
            "-objc_abi_version",
            "-undefined",
            "-multiply_defined",
            "-multiply_defined_unused",
            "-oso_prefix",
            "-mcpu",
            "-source_version",
            "-dylib_file",
            "-image_base",
            "-seg_addr_table",
            "-seg_addr_table_filename",
            "-segs_read_only_addr",
            "-segs_read_write_addr",
            "-merge_framework",
            "-merge_library",
            "-merge-l",
            "-hidden-l",
            "-non_global_symbols_strip_list",
            "-non_global_symbols_no_strip_list",
            "-dirty_data_list",
            "-maccatalyst_version_min",
            "-visionos_version_min",
            "-visionos_simulator_version_min",
            "-bridgeos_version_min",
            "-driverkit_version_min",
            "-cache_path_lto_size",
            "-prune_interval_lto",
            "-prune_after_lto",
            "-max_relative_cache_size_lto",
            "-icf",
            "--icf",
            "-threads",
            "--threads",
            "-dyld_env",
            "-repro",
            "--reproduce",
            "-time-trace-granularity",
            "--time-trace-granularity",
            "-bitcode_process_mode",
            "-exported_symbols_list",
            "-weak_reference_mismatches",
            "-sub_library",
            "-sub_umbrella",
            "-load_hidden",
            "-Xlinker",
            "-iframework",
            "-resource-dir",
            "-target",
        ] {
            assert_eq!(ld64_flag_value_arity(flag), 1, "expected arity 1 for {flag}");
        }
    }

    #[test]
    fn ld64_lld_rewrites_xcode_paths_and_injects_swift_libs() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-ld74-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let xcode_dev = dir.join("Xcode.app/Contents/Developer");
        let apple_usr = xcode_dev.join("Toolchains/XcodeDefault.xctoolchain/usr");
        let sim_sdk = xcode_dev.join("Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator26.5.sdk");
        let tc_dest = dir.join("apple-tc");
        fs::create_dir_all(apple_usr.join("lib/swift/iphonesimulator")).unwrap();
        fs::create_dir_all(apple_usr.join("lib/swift/iphoneos")).unwrap();
        fs::create_dir_all(tc_dest.join("lib/swift/iphonesimulator")).unwrap();
        fs::create_dir_all(tc_dest.join("lib/swift/iphoneos")).unwrap();
        fs::create_dir_all(tc_dest.join("bin")).unwrap();
        fs::create_dir_all(sim_sdk.join("usr/lib/swift")).unwrap();
        fs::create_dir_all(sim_sdk.join("System/Library/Frameworks")).unwrap();

        let rsp = dir.join("args.rsp");
        fs::write(
            &rsp,
            "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n\
             -F /Applications/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk/System/Library/Frameworks\n",
        )
        .unwrap();

        let cfg = ShimConfig {
            mode: Mode::Ld64Lld,
            target: None,
            args: Vec::new(),
            envs: vec![
                (
                    "DARWINKIT_APPLE_TOOLCHAIN_USR".to_string(),
                    apple_usr.to_string_lossy().into_owned(),
                ),
                (
                    "DARWINKIT_APPLE_TOOLCHAIN_DEST".to_string(),
                    tc_dest.to_string_lossy().into_owned(),
                ),
            ],
        };
        let user_args = vec![
            OsString::from("-platform_version"),
            OsString::from("ios-simulator"),
            OsString::from("17.0"),
            OsString::from("26.5"),
            OsString::from("-syslibroot"),
            sim_sdk.as_os_str().to_os_string(),
            OsString::from("-L/Applications/Xcode_16.2.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/iphoneos"),
            OsString::from(format!("@{}", rsp.display())),
        ];
        let tokens = collect_effective_tokens(&user_args);
        let (out, expanded, guard) = transform_ld_args(&tc_dest.join("bin"), &cfg, &user_args, &tokens, false);
        let out_strs: Vec<String> = out.iter().map(|a| a.to_string_lossy().into_owned()).collect();

        // Hardcoded Xcode.app path in direct argv rewritten to staged toolchain
        assert!(expanded.iter().any(|t| {
            t == &format!("-L{}", format_path_for_ld(&apple_usr.join("lib/swift/iphoneos")))
        }));
        // Hardcoded swift-5.0 and SDK -F inside @rsp rewritten to staged dirs
        assert!(expanded.iter().any(|t| {
            t == &format!("-L{}", format_path_for_ld(&tc_dest.join("lib/swift/iphonesimulator")))
        }));
        assert!(expanded.iter().any(|t| {
            t == &format_path_for_ld(&sim_sdk.join("System/Library/Frameworks"))
        }));
        // SDK Swift lib path appended cleanly
        assert!(out_strs.iter().any(|t| {
            t == &format!("-L{}", format_path_for_ld(&sim_sdk.join("usr/lib/swift")))
        }));
        // Platform Swift lib path NOT duplicated (already satisfied by rewritten @rsp)
        let sim_lib_flag = format!("-L{}", format_path_for_ld(&tc_dest.join("lib/swift/iphonesimulator")));
        assert_eq!(expanded.iter().filter(|t| *t == &sim_lib_flag).count(), 1);
        // No raw /Applications/Xcode paths remain
        assert!(!expanded.iter().any(|t| t.contains("/Applications/Xcode")));

        let created_tmps = guard.0.clone();
        assert_eq!(created_tmps.len(), 1);
        drop(guard);
        assert!(!created_tmps[0].exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ld64_lld_handles_nested_rsp_gnu_backslash_quoting_and_cross_platform_sdk() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-ld74-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let xcode_dev = dir.join("Xcode.app/Contents/Developer");
        let apple_usr = xcode_dev.join("Toolchains/XcodeDefault.xctoolchain/usr");
        let sim_sdk = xcode_dev.join("Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator26.5.sdk");
        let ios_sdk = xcode_dev.join("Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS26.5.sdk");
        let tc_dest = dir.join("apple-tc");
        fs::create_dir_all(apple_usr.join("lib/swift/iphonesimulator")).unwrap();
        fs::create_dir_all(tc_dest.join("lib/swift/iphonesimulator")).unwrap();
        fs::create_dir_all(tc_dest.join("bin")).unwrap();
        fs::create_dir_all(sim_sdk.join("usr/lib/swift")).unwrap();
        fs::create_dir_all(sim_sdk.join("System/Library/Frameworks")).unwrap();
        fs::create_dir_all(ios_sdk.join("System/Library/Frameworks")).unwrap();

        // GNU response-file quoting round-trips Windows-style backslash paths cleanly.
        let win_obj = r"D:\dk-kmp\my work\a.o";
        let formatted = format_rsp_token(win_obj);
        assert_eq!(tokenize_rsp(&formatted), vec![win_obj.to_string()]);
        assert_eq!(tokenize_rsp(r"foo\ bar baz"), vec!["foo bar".to_string(), "baz".to_string()]);

        let inner_rsp = dir.join("inner.rsp");
        fs::write(
            &inner_rsp,
            format!(
                "{}\n-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n\
                 -F/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneOS.Platform/Developer/SDKs/iPhoneOS.sdk/System/Library/Frameworks\n",
                format_rsp_token(win_obj)
            ),
        )
        .unwrap();
        let outer_rsp = dir.join("outer.rsp");
        fs::write(&outer_rsp, format!("@{}\n", format_path_for_ld(&inner_rsp))).unwrap();

        let cfg = ShimConfig {
            mode: Mode::Ld64Lld,
            target: None,
            args: Vec::new(),
            envs: vec![
                (
                    "DARWINKIT_APPLE_TOOLCHAIN_USR".to_string(),
                    apple_usr.to_string_lossy().into_owned(),
                ),
                (
                    "DARWINKIT_APPLE_TOOLCHAIN_DEST".to_string(),
                    tc_dest.to_string_lossy().into_owned(),
                ),
            ],
        };
        let user_args = vec![
            OsString::from("-platform_version"),
            OsString::from("ios-simulator"),
            OsString::from("17.0"),
            OsString::from("26.5"),
            OsString::from("-syslibroot"),
            sim_sdk.as_os_str().to_os_string(),
            OsString::from(format!("@{}", outer_rsp.display())),
        ];
        let tokens = collect_effective_tokens(&user_args);
        let (_out, expanded, guard) = transform_ld_args(&tc_dest.join("bin"), &cfg, &user_args, &tokens, false);

        assert!(expanded.contains(&win_obj.to_string()));
        assert!(expanded.contains(&format!("-L{}", format_path_for_ld(&tc_dest.join("lib/swift/iphonesimulator")))));
        // iPhoneOS.sdk path must map to iPhoneOS26.5.sdk, never iPhoneSimulator26.5.sdk
        assert!(expanded.contains(&format!("-F{}", format_path_for_ld(&ios_sdk.join("System/Library/Frameworks")))));
        assert!(!expanded.contains(&format!("-F{}", format_path_for_ld(&sim_sdk.join("System/Library/Frameworks")))));
        assert!(!expanded.iter().any(|t| t.contains("/Applications/Xcode")));

        let created = guard.0.clone();
        assert_eq!(created.len(), 2);
        drop(guard);
        assert!(created.iter().all(|p| !p.exists()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ld64_lld_handles_relative_nested_rsp_gnu_escapes_bare_xcode_and_numeric_sdk_sort() {
        let dir = env::temp_dir().join(format!("darwinkit-shim-ld-parity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let xcode_dev = dir.join("Xcode.app/Contents/Developer");
        let apple_usr = xcode_dev.join("Toolchains/XcodeDefault.xctoolchain/usr");
        let ios9 = xcode_dev.join("Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS9.0.sdk");
        let ios26 = xcode_dev.join("Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS26.5.sdk");
        let sim_sdk = xcode_dev.join("Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator26.5.sdk");
        let tc_dest = dir.join("apple-tc");
        fs::create_dir_all(apple_usr.join("lib/clang/18/lib/darwin")).unwrap();
        fs::write(apple_usr.join("lib/clang/18/lib/darwin/libclang_rt.ios.a"), b"!<arch>\n").unwrap();
        fs::create_dir_all(ios9.join("usr/lib/swift")).unwrap();
        fs::create_dir_all(ios26.join("usr/lib/swift")).unwrap();
        fs::create_dir_all(sim_sdk.join("usr/lib/swift")).unwrap();
        fs::create_dir_all(tc_dest.join("lib/swift/iphonesimulator")).unwrap();
        fs::create_dir_all(tc_dest.join("bin")).unwrap();

        // Full GNU backslash unescaping outside quotes: \\ -> \ and \' -> '
        assert_eq!(
            tokenize_rsp(r"D:\\work\\a.o bob\'s\ dir/b.o"),
            vec![r"D:\work\a.o".to_string(), "bob's dir/b.o".to_string()]
        );

        // Numeric SDK version sort selects iPhoneOS26.5.sdk over iPhoneOS9.0.sdk
        assert_eq!(
            find_staged_sdk_in_dev(Some(&xcode_dev), "iPhoneOS").as_deref(),
            Some(ios26.as_path())
        );

        // Relative unmodified @inner.rsp inside a relocated @outer.rsp becomes absolute
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();
        let inner = sub.join("inner.rsp");
        fs::write(&inner, "plain.o\n").unwrap();
        let outer = sub.join("outer.rsp");
        fs::write(
            &outer,
            "@inner.rsp\n\
             /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang/18/lib/darwin/libclang_rt.ios.a\n\
             -syslibroot\n\
             /Applications/Xcode.app/Contents/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk\n",
        )
        .unwrap();

        let cfg = ShimConfig {
            mode: Mode::Ld64Lld,
            target: None,
            args: Vec::new(),
            envs: vec![
                ("DARWINKIT_APPLE_TOOLCHAIN_USR".to_string(), apple_usr.to_string_lossy().into_owned()),
                ("DARWINKIT_APPLE_TOOLCHAIN_DEST".to_string(), tc_dest.to_string_lossy().into_owned()),
            ],
        };
        let user_args = vec![
            OsString::from("-platform_version"),
            OsString::from("ios-simulator"),
            OsString::from("17.0"),
            OsString::from("26.5"),
            OsString::from(format!("@{}", outer.display())),
        ];
        let tokens = collect_effective_tokens(&user_args);
        assert!(tokens.iter().any(|t| t == "plain.o"));
        let (out, expanded, guard) = transform_ld_args(&tc_dest.join("bin"), &cfg, &user_args, &tokens, false);
        assert!(expanded.iter().any(|t| t == "plain.o"));
        assert!(expanded.iter().any(|t| {
            t == &format_path_for_ld(&apple_usr.join("lib/clang/18/lib/darwin/libclang_rt.ios.a"))
        }));
        assert!(expanded.iter().any(|t| t == &format_path_for_ld(&sim_sdk)));
        // Swift lib path injected after -syslibroot rewrite
        assert!(out.iter().any(|a| {
            a.to_string_lossy() == format!("-L{}", format_path_for_ld(&sim_sdk.join("usr/lib/swift")))
        }));
        // Only outer.rsp needed relocation; inner.rsp stayed intact and was absolutized inside outer
        assert_eq!(guard.0.len(), 1);
        let relocated = fs::read_to_string(&guard.0[0]).unwrap();
        let expected_inner = fs::canonicalize(&inner).unwrap_or_else(|_| inner.clone());
        assert!(relocated.contains(&format!("@{}", format_path_for_ld(&expected_inner))));

        // Relocatable link without -filelist skips Swift -L injection
        let reloc_args = vec![
            OsString::from("-r"),
            OsString::from("-syslibroot"),
            sim_sdk.as_os_str().to_os_string(),
            OsString::from("a.o"),
            OsString::from("-o"),
            OsString::from("out.o"),
        ];
        let reloc_tokens = collect_effective_tokens(&reloc_args);
        let (reloc_out, _, _) = transform_ld_args(&tc_dest.join("bin"), &cfg, &reloc_args, &reloc_tokens, true);
        assert!(!reloc_out.iter().any(|a| a.to_string_lossy().contains("usr/lib/swift")));

        drop(guard);
        let _ = fs::remove_dir_all(&dir);
    }
}
