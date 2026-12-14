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

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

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

fn status_to_exit_code(code: Option<i32>) -> ExitCode {
    let raw = code.unwrap_or(1);
    if raw == 0 {
        return ExitCode::from(0);
    }
    // Preserve non-zero / negative Windows NTSTATUS crash codes instead of clamping <0 to 0.
    #[cfg(windows)]
    std::process::exit(raw);
    #[cfg(not(windows))]
    {
        let byte = (raw as u32 & 0xFF) as u8;
        ExitCode::from(if byte == 0 { 1 } else { byte })
    }
}

fn run_child(target: &Path, prefix_args: &[String], user_args: &[OsString], envs: &[(String, String)]) -> ExitCode {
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
        Ok(status) => status_to_exit_code(status.code()),
        Err(e) if cfg!(windows) && e.raw_os_error() == Some(6) => {
            // llbuild / ninja on Windows can pass an invalid/closed STD_INPUT_HANDLE (ERROR_INVALID_HANDLE = 6).
            match build_cmd().stdin(Stdio::null()).output() {
                Ok(out) => {
                    let _ = std::io::stdout().write_all(&out.stdout);
                    let _ = std::io::stderr().write_all(&out.stderr);
                    status_to_exit_code(out.status.code())
                }
                Err(e2) => {
                    eprintln!("darwinkit-shim: failed to exec {}: {e2}", target.display());
                    ExitCode::from(127)
                }
            }
        }
        Err(e) => {
            eprintln!("darwinkit-shim: failed to exec {}: {e}", target.display());
            ExitCode::from(127)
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

fn read_rsp_text(path: &str) -> Option<String> {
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

fn collect_effective_tokens(user_args: &[OsString]) -> Vec<String> {
    let mut out = Vec::with_capacity(user_args.len());
    for a in user_args {
        let s = a.to_string_lossy().into_owned();
        if let Some(rsp) = s.strip_prefix('@') {
            if let Some(content) = read_rsp_text(rsp) {
                let mut cur = String::new();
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
                    } else if c.is_whitespace() {
                        if !cur.is_empty() {
                            out.push(std::mem::take(&mut cur));
                        }
                    } else {
                        cur.push(c);
                    }
                }
                if !cur.is_empty() {
                    out.push(cur);
                }
                continue;
            }
        }
        out.push(s);
    }
    out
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

fn run_ld64_lld(base_dir: &Path, cfg: &ShimConfig, user_args: &[OsString]) -> ExitCode {
    let tokens = collect_effective_tokens(user_args);
    let relocatable = tokens.iter().any(|a| a == "-r");
    if relocatable {
        let find_tok = |flag: &str| -> Option<OsString> {
            tokens
                .windows(2)
                .find(|w| w[0] == flag)
                .map(|w| OsString::from(&w[1]))
        };
        let filelist = find_arg_value(user_args, "-filelist").or_else(|| find_tok("-filelist"));
        let output = find_arg_value(user_args, "-o").or_else(|| find_tok("-o"));
        let dep_info = find_arg_value(user_args, "-dependency_info").or_else(|| find_tok("-dependency_info"));
        let (Some(filelist), Some(output)) = (filelist, output) else {
            eprintln!("darwinkit-shim (ld64.lld -r): missing -filelist or -o");
            return ExitCode::from(2);
        };
        let lib_candidates = [
            base_dir.join("llvm-lib.exe"),
            base_dir.join("llvm-lib"),
            base_dir.join("libtool.exe"),
            base_dir.join("libtool"),
        ];
        let Some(librarian) = lib_candidates.into_iter().find(|p| p.is_file()) else {
            eprintln!(
                "darwinkit-shim (ld64.lld -r): could not find llvm-lib/libtool in {}",
                base_dir.display()
            );
            return ExitCode::from(127);
        };
        let mut lib_args: Vec<OsString> = vec![
            OsString::from("-static"),
            OsString::from("-filelist"),
            filelist,
        ];
        if let Some(d) = dep_info {
            lib_args.push(OsString::from("-dependency_info"));
            lib_args.push(d);
        }
        lib_args.push(OsString::from("-o"));
        lib_args.push(output);
        return run_child(&librarian, &[], &lib_args, &cfg.envs);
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
    // LLVM lld/MachO requires -platform_version and ignores legacy *_version_min flags.
    let has_platform = tokens.iter().any(|s| s == "-platform_version");
    if !has_platform {
        if let Some((plat, min_ver, sdk_ver)) = infer_platform_version(base_dir, &tokens) {
            let mut augmented: Vec<OsString> = Vec::with_capacity(user_args.len() + 4);
            augmented.push(OsString::from("-platform_version"));
            augmented.push(OsString::from(plat));
            augmented.push(OsString::from(min_ver));
            augmented.push(OsString::from(sdk_ver));
            augmented.extend(user_args.iter().cloned());
            return run_child(&target, &cfg.args, &augmented, &cfg.envs);
        }
    }
    let code = run_child(&target, &cfg.args, user_args, &cfg.envs);
    if code != ExitCode::SUCCESS {
        eprintln!(
            "darwinkit-shim (ld64_lld): target={} exited non-zero (has_platform={}, raw_args={}, tokens={})",
            target.display(),
            has_platform,
            user_args.len(),
            tokens.len()
        );
    }
    code
}

fn run_clang_darwin(base_dir: &Path, cfg: &ShimConfig, user_args: &[OsString]) -> ExitCode {
    let Some(ref raw_target) = cfg.target else {
        eprintln!("darwinkit-shim (clang_darwin): missing target=");
        return ExitCode::from(2);
    };
    let target = resolve_target(base_dir, raw_target);
    let ld_exe = {
        let exe = base_dir.join("ld64.lld.exe");
        if exe.is_file() {
            exe
        } else {
            base_dir.join("ld64.lld")
        }
    };
    let ld_path_arg = format!("--ld-path={}", ld_exe.display());
    let mut rewritten: Vec<OsString> = Vec::with_capacity(user_args.len() + 1);
    for a in user_args {
        if a == "-fuse-ld=lld" {
            rewritten.push(OsString::from(&ld_path_arg));
        } else {
            rewritten.push(a.clone());
        }
    }
    run_child(&target, &cfg.args, &rewritten, &cfg.envs)
}

fn run_bitcode_strip(user_args: &[OsString]) -> ExitCode {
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
        return ExitCode::from(2);
    };
    let out_path = PathBuf::from(&out);
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("bitcode_strip: mkdir {}: {e}", parent.display());
            return ExitCode::from(1);
        }
    }
    if let (Ok(a), Ok(b)) = (fs::canonicalize(&inp), fs::canonicalize(&out_path)) {
        if a == b {
            return ExitCode::from(0);
        }
    }
    if let Err(e) = fs::copy(&inp, &out_path) {
        eprintln!(
            "bitcode_strip: copy {} -> {}: {e}",
            Path::new(&inp).display(),
            out_path.display()
        );
        return ExitCode::from(1);
    }
    ExitCode::from(0)
}

fn write_shim_command(self_exe: &Path, args: &[OsString]) -> ExitCode {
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
                dest = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--mode" => {
                if let Some(v) = args.get(i + 1) {
                    mode = v.to_string_lossy().into_owned();
                }
                i += 2;
            }
            "--target" => {
                target = args.get(i + 1).map(|v| v.to_string_lossy().into_owned());
                i += 2;
            }
            "--arg" => {
                if let Some(v) = args.get(i + 1) {
                    extra_args.push(v.to_string_lossy().into_owned());
                }
                i += 2;
            }
            "--env" => {
                if let Some(v) = args.get(i + 1) {
                    extra_envs.push(v.to_string_lossy().into_owned());
                }
                i += 2;
            }
            other => {
                eprintln!("darwinkit-shim: unexpected argument {other}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(dest) = dest else {
        eprintln!("usage: darwinkit-shim --write <dest> [--mode passthrough|ld64_lld|bitcode_strip] [--target <path>] [--arg <v>]... [--env <K=V>]...");
        return ExitCode::from(2);
    };
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("darwinkit-shim: mkdir {}: {e}", parent.display());
            return ExitCode::from(1);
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
        return ExitCode::from(1);
    }
    if dest != self_exe {
        if let Err(e) = fs::copy(self_exe, &dest) {
            eprintln!("darwinkit-shim: copy {} -> {}: {e}", self_exe.display(), dest.display());
            return ExitCode::from(1);
        }
    }
    ExitCode::from(0)
}

fn main() -> ExitCode {
    let exe_path = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("darwinkit-shim: current_exe failed: {e}");
            return ExitCode::from(1);
        }
    };
    let user_args: Vec<OsString> = env::args_os().skip(1).collect();
    let sidecar = sidecar_path(&exe_path);

    if sidecar.is_file() {
        let text = match fs::read_to_string(&sidecar) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("darwinkit-shim: reading {}: {e}", sidecar.display());
                return ExitCode::from(1);
            }
        };
        let cfg = match parse_shim_config(&text) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("darwinkit-shim: {}: {e}", sidecar.display());
                return ExitCode::from(1);
            }
        };
        let base_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
        return match cfg.mode {
            Mode::Noop => ExitCode::from(0),
            Mode::BitcodeStrip => run_bitcode_strip(&user_args),
            Mode::Ld64Lld => run_ld64_lld(base_dir, &cfg, &user_args),
            Mode::ClangDarwin => run_clang_darwin(base_dir, &cfg, &user_args),
            Mode::Passthrough => {
                let Some(ref raw_target) = cfg.target else {
                    eprintln!("darwinkit-shim: {} missing target=", sidecar.display());
                    return ExitCode::from(2);
                };
                let target = resolve_target(base_dir, raw_target);
                run_child(&target, &cfg.args, &user_args, &cfg.envs)
            }
        };
    }

    if user_args.first().is_some_and(|a| a == "--write") {
        return write_shim_command(&exe_path, &user_args);
    }
    if user_args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("darwinkit-shim {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::from(0);
    }
    eprintln!(
        "darwinkit-shim: no sidecar config at {} (or pass --write <dest> ...)",
        sidecar.display()
    );
    ExitCode::from(2)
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
        assert_eq!(run_bitcode_strip(&args), ExitCode::from(0));
        assert_eq!(fs::read(&dst).unwrap(), b"\xcf\xfa\xed\xfehello");
        let _ = fs::remove_dir_all(&dir);
    }
}
