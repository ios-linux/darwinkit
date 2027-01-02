//! Offline Apple Metal shader compiler (`metal` and `metallib`) on Linux (#15).
//!
//! Fetches Apple's public MobileAsset `com.apple.MobileAsset.MetalToolchain` (no Apple ID) into
//! `$XDG_DATA_HOME/omarchy-apple-dev/metal/metal-<build>/`, thins `metal`/`air-lld` to `x86_64`,
//! compiles `libmetalshim.dylib`, and runs `metal` / `metallib` inside a warm Darling prefix
//! with `/Volumes/SystemRoot` path mapping and `-MF` depfile cleanup.
use super::setup::Say;
use super::tools::strings;
use super::{command, data_dir, sdk_bundle, var};
use crate::aot::{repo_root, scratch};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const PINNED_BUILD: &str = "27B47";
/// Exit code emitted by `darwinkit-metalc` when a shader requires Tier-2 Apple `metal` fallback.
pub const METALC_TIER2_FALLBACK_EXIT: i32 = 42;
const ASSET_TYPE: &str = "com.apple.MobileAsset.MetalToolchain";
const XCODE_SIM_AUDIENCE: &str = "02d8e57e-dd1c-4090-aa50-b4ed2aef0062";
const KEEP: &[&str] = &["bin/metal", "bin/air-lld", "bin/metallib", "lib/clang", "lib/metalfe", "ToolchainInfo.plist"];
const SYSTEM_ROOT: &str = "/Volumes/SystemRoot";

const METAL_SHIM_C: &str = r#"
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
void _os_log_error_impl(void *dso, void *log, int type, const char *fmt, void *buf, unsigned size) {
    (void)dso; (void)log; (void)type; (void)buf; (void)size;
    fprintf(stderr, "[os_log] %s\n", fmt);
}
__attribute__((noreturn)) void _ZNSt3__122__libcpp_verbose_abortEPKcz(const char *fmt, ...) {
    va_list ap; va_start(ap, fmt); vfprintf(stderr, fmt, ap); va_end(ap); abort();
}
"#;

/// Returns the installed Metal toolchain directory (`bin/metal` + `libmetalshim.dylib`), if any.
pub fn toolchain_dir() -> Option<PathBuf> {
    if let Some(p) = var("X86SIM_METAL_TOOLCHAIN").map(PathBuf::from) {
        if p.join("bin/metal").is_file() {
            return Some(p);
        }
    }
    for base in [data_dir("metal"), repo_root().join("sdks")] {
        let pinned = base.join(format!("metal-{PINNED_BUILD}"));
        if pinned.join("bin/metal").is_file() {
            return Some(pinned);
        }
        let mut found: Vec<PathBuf> = std::fs::read_dir(&base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("metal-")) && p.join("bin/metal").is_file())
            .collect();
        found.sort();
        if let Some(last) = found.pop() {
            return Some(last);
        }
    }
    None
}

/// Resolves the `darling` executable for running macOS x86_64 host tools.
///
/// Works even when invoked under a stripped environment (e.g. Swift Build's `env -i`
/// where `X86SIM_ROOT`, `X86SIM_DARLING`, and `PATH` are cleared) by also checking
/// `current_exe()`'s AppImage payload/data ancestors and `$XDG_DATA_HOME/x86sim`.
pub(crate) fn darling_bin() -> Result<PathBuf> {
    if let Some(p) = var("X86SIM_DARLING").map(PathBuf::from).filter(|p| p.is_file()) {
        return Ok(p);
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(p) = var("X86SIM_PREFIX").map(PathBuf::from) {
        cands.push(p.join("bin/darling"));
    }
    let rr = repo_root();
    cands.push(rr.join("darling-prefix/bin/darling"));
    cands.push(rr.join("darling-userns/bin/darling"));
    cands.push(rr.join("darling-nonroot/bin/darling"));
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1).take(8) {
            cands.push(anc.join("darling-prefix/bin/darling"));
            cands.push(anc.join("darling-userns/bin/darling"));
            cands.push(anc.join("darling-nonroot/bin/darling"));
        }
    }
    if let Some(d) = var("X86SIM_DATA").map(PathBuf::from) {
        cands.push(d.join("darling-prefix/bin/darling"));
    }
    if let Some(xdg) = var("XDG_DATA_HOME").map(PathBuf::from) {
        cands.push(xdg.join("x86sim/darling-prefix/bin/darling"));
    }
    if let Some(home) = var("HOME").map(PathBuf::from) {
        cands.push(home.join(".local/share/x86sim/darling-prefix/bin/darling"));
    }
    cands.push(PathBuf::from(crate::setup::OPT_DARLING).join("bin/darling"));
    cands.push(PathBuf::from("/usr/local/bin/darling"));
    cands.push(PathBuf::from("/usr/bin/darling"));
    for cand in cands {
        if cand.is_file() {
            return Ok(cand);
        }
    }
    if let Some(p) = super::xcrun::command_v("darling") {
        return Ok(p);
    }
    bail!("darling not found (set X86SIM_DARLING or run x86sim aot setup install-darling)")
}

fn find_macos_sdk() -> Result<PathBuf> {
    let platforms = sdk_bundle().join("Developer/Platforms/MacOSX.platform/Developer/SDKs");
    for cand in [platforms.join("MacOSX.sdk"), repo_root().join("sdks/MacOSX.sdk")] {
        if cand.is_dir() {
            return Ok(cand);
        }
    }
    if let Ok(rd) = std::fs::read_dir(&platforms) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && p.extension().is_some_and(|x| x == "sdk") {
                return Ok(p);
            }
        }
    }
    bail!("MacOSX.sdk not found in {} (needed to compile libmetalshim.dylib)", platforms.display())
}

fn build_shim(dst: &Path, say: Say) -> Result<()> {
    let sdk = find_macos_sdk()?;
    let src = dst.join("metal-shim.c");
    std::fs::write(&src, METAL_SHIM_C)?;
    let out = dst.join("libmetalshim.dylib");
    say("== metal: build libmetalshim.dylib");
    let mut cmd = command("clang");
    cmd.args(["-fuse-ld=lld", "-isysroot"]).arg(&sdk);
    let lld = sdk_bundle().join("toolset/bin/ld64.lld");
    if lld.is_file() {
        cmd.arg(format!("--ld-path={}", lld.display()));
    }
    cmd.args(["-target", "x86_64-apple-macos10.15", "-dynamiclib", "-O1", "-Wno-unused-command-line-argument", "-o"]).arg(&out).arg(&src);
    let st = cmd.status().context("clang failed to build libmetalshim.dylib")?;
    let _ = std::fs::remove_file(&src);
    anyhow::ensure!(st.success() && out.is_file(), "clang failed to build libmetalshim.dylib");
    Ok(())
}

/// `x86sim dev setup metal`: downloads and unpacks Apple's pinned Metal toolchain (zero Apple ID).
pub fn install(say: Say) -> Result<i32> {
    let build = var("X86SIM_METAL_BUILD").unwrap_or_else(|| PINNED_BUILD.to_string());
    let base = data_dir("metal");
    std::fs::create_dir_all(&base)?;
    let dst = base.join(format!("metal-{build}"));
    if dst.join("bin/metal").is_file() && dst.join("libmetalshim.dylib").is_file() {
        say(&format!("== metal: already installed at {}", dst.display()));
        return Ok(0);
    }

    say(&format!("== metal: query gdmf for {build}"));
    let body = serde_json::json!({
        "AssetAudience": XCODE_SIM_AUDIENCE,
        "AssetType": ASSET_TYPE,
        "ClientVersion": 2,
        "CertIssuanceDay": "2023-12-10",
        "RequestedBuild": build,
        "Build": build,
        "BuildVersion": build,
    });
    let resp = crate::runtimefetch::gdmf(&body)?;
    let asset = resp["Assets"]
        .as_array()
        .and_then(|arr| arr.iter().find(|a| a["Build"].as_str() == Some(build.as_str())))
        .with_context(|| format!("gdmf returned no MetalToolchain asset for build {build}"))?;
    let base_url = asset["__BaseURL"].as_str().context("missing __BaseURL")?;
    let rel_path = asset["__RelativePath"].as_str().context("missing __RelativePath")?;
    let key = asset["ArchiveDecryptionKey"].as_str().context("missing ArchiveDecryptionKey")?;
    let url = format!("{base_url}{rel_path}");

    let work = base.join(format!("metal-{build}.download"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let aar = work.join("toolchain.aar");
    say(&format!("== metal: download {url}"));
    let st = Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "10240", "--speed-time", "60", "--keepalive-time", "30", "--retry", "3", "--retry-delay", "2", "-C", "-", "-o"])
        .arg(&aar)
        .arg(&url)
        .stdin(Stdio::null())
        .status()
        .context("curl failed")?;
    anyhow::ensure!(st.success(), "curl download of MetalToolchain failed");

    say("== metal: decrypt AEA");
    let dec = work.join("decrypted");
    std::fs::create_dir_all(&dec)?;
    let st = command("ipsw").args(["fw", "aea"]).arg(&aar).args(["-b", key, "-o"]).arg(&dec).status().context("ipsw fw aea failed (install ipsw first)")?;
    anyhow::ensure!(st.success(), "ipsw fw aea failed");
    let _ = std::fs::remove_file(&aar);

    say("== metal: extract Apple Archive");
    let bundle = work.join("bundle");
    for entry in std::fs::read_dir(&dec)? {
        let p = entry?.path();
        if p.is_file() {
            crate::aar::extract(&p, &bundle)?;
        }
    }
    let _ = std::fs::remove_dir_all(&dec);

    let dmg = find_largest_dmg(&bundle).context("no .dmg found inside MetalToolchain archive")?;
    let list_out = Command::new("7z").args(["l", "-slt"]).arg(&dmg).output().context("7z failed")?;
    anyhow::ensure!(list_out.status.success(), "7z list failed on MetalToolchain dmg");
    let listing = String::from_utf8_lossy(&list_out.stdout);
    let tc_prefix = listing
        .lines()
        .filter_map(|ln| ln.strip_prefix("Path = "))
        .filter(|p| p.ends_with("/bin/metal") && p.contains("/usr/metal/"))
        .map(|p| p.trim_end_matches("/bin/metal").to_string())
        .next()
        .context("no usr/metal/<n>/bin/metal found in MetalToolchain dmg")?;

    say("== metal: extract compiler binaries");
    let ex = work.join("x");
    let mut z = Command::new("7z");
    z.args(["x", "-snld", "-y"]).arg(format!("-o{}", ex.display())).arg(&dmg);
    for k in KEEP {
        z.arg(format!("{tc_prefix}/{k}"));
    }
    z.arg("-r").stdout(Stdio::null());
    anyhow::ensure!(z.status().context("7z extract failed")?.success(), "7z extract failed");

    let _ = std::fs::remove_dir_all(&dst);
    std::fs::rename(ex.join(&tc_prefix), &dst)?;
    for bin in ["metal", "air-lld"] {
        let p = dst.join("bin").join(bin);
        if p.is_file() {
            let thin = dst.join("bin").join(format!("{bin}.x86_64"));
            let st = command("llvm-lipo").args(["-thin", "x86_64"]).arg(&p).arg("-output").arg(&thin).status().context("llvm-lipo failed")?;
            anyhow::ensure!(st.success(), "llvm-lipo -thin x86_64 failed for {bin}");
            std::fs::rename(&thin, &p)?;
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    build_shim(&dst, say)?;
    say(&format!("== metal: installed {}", dst.display()));
    Ok(0)
}

fn find_largest_dmg(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "dmg") {
                let sz = e.metadata().map(|m| m.len()).unwrap_or(0);
                if best.as_ref().is_none_or(|(b, _)| sz > *b) {
                    best = Some((sz, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Maps `-sdk <name>` to a Darwin SDK directory inside the installed SDK bundle or repo `sdks/`.
pub fn resolve_sdk_path(sdk_name: &str, bundle: &Path) -> Option<PathBuf> {
    let lowered = sdk_name.to_lowercase();
    let plat = if lowered.starts_with("iphonesimulator") {
        "iPhoneSimulator"
    } else if lowered.starts_with("iphoneos") {
        "iPhoneOS"
    } else if lowered.starts_with("macosx") {
        "MacOSX"
    } else if lowered.starts_with("watchsimulator") {
        "WatchSimulator"
    } else if lowered.starts_with("watchos") {
        "WatchOS"
    } else if lowered.starts_with("appletvsimulator") {
        "AppleTVSimulator"
    } else if lowered.starts_with("appletvos") {
        "AppleTVOS"
    } else if lowered.starts_with("xrsimulator") {
        "XRSimulator"
    } else if lowered.starts_with("xros") {
        "XROS"
    } else {
        return None;
    };
    let sdks_dir = bundle.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs"));
    let alias = sdks_dir.join(format!("{plat}.sdk"));
    if alias.is_dir() {
        return Some(alias);
    }
    if let Ok(rd) = std::fs::read_dir(&sdks_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && p.extension().is_some_and(|x| x == "sdk") {
                return Some(p);
            }
        }
    }
    let repo_sdk = repo_root().join(format!("sdks/{plat}.sdk"));
    if repo_sdk.is_dir() {
        return Some(repo_sdk);
    }
    None
}

/// Translates Linux path arguments to Darling `/Volumes/SystemRoot/...` paths and extracts any `-sdk` and `-MF` values.
pub fn translate_args(args: &[String], bundle: &Path) -> Result<(Vec<String>, Option<PathBuf>, Option<PathBuf>)> {
    let mut out = Vec::with_capacity(args.len());
    let mut sdkroot: Option<PathBuf> = None;
    let mut depfile: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-sdk" || a == "--sdk" {
            let name = args.get(i + 1).context("-sdk requires an argument")?;
            sdkroot = Some(resolve_sdk_path(name, bundle).with_context(|| format!("unknown or uninstalled Metal SDK '{name}'"))?);
            i += 2;
            continue;
        }
        if a == "-MF" {
            out.push(a.clone());
            if let Some(df) = args.get(i + 1) {
                let abs = abs_path(df);
                depfile = Some(abs.clone());
                out.push(darling_path(&abs));
                i += 2;
                continue;
            }
        }
        out.push(translate_single_arg(a));
        i += 1;
    }
    Ok((out, sdkroot, depfile))
}

fn abs_path(raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
    }
}

pub(crate) fn darling_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.starts_with(SYSTEM_ROOT) {
        s.into_owned()
    } else {
        format!("{SYSTEM_ROOT}{s}")
    }
}

pub(crate) fn translate_single_arg(a: &str) -> String {
    if a.starts_with(SYSTEM_ROOT) {
        return a.to_string();
    }
    if a.starts_with('/') {
        return format!("{SYSTEM_ROOT}{a}");
    }
    for prefix in ["-I/", "-o/", "-F/", "-L/", "-isysroot/", "-MF/", "@/" ] {
        if let Some(rest) = a.strip_prefix(prefix) {
            let flag = &prefix[..prefix.len() - 1];
            return format!("{flag}{SYSTEM_ROOT}/{rest}");
        }
    }
    a.to_string()
}

pub(crate) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Strips Darling's `/Volumes/SystemRoot` prefix from a compiler depfile (`-MF`).
pub fn sanitize_depfile(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)?;
    if text.contains(SYSTEM_ROOT) {
        std::fs::write(path, text.replace(SYSTEM_ROOT, ""))?;
    }
    Ok(())
}

/// Exclusive sibling file lock serializing `darling shell` invocations on a shared Darling prefix
/// (kept *outside* `dprefix` so virgin-prefix initialization never sees extra files inside `dprefix`).
pub(crate) struct PrefixLock {
    _file: std::fs::File,
}

impl PrefixLock {
    pub(crate) fn acquire(dprefix: &Path) -> Result<Self> {
        let parent = dprefix.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let name = dprefix.file_name().map(|n| n.to_string_lossy()).unwrap_or_else(|| std::borrow::Cow::Borrowed("prefix"));
        let lock_path = parent.join(format!(".{name}.lock"));
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path)
            .with_context(|| format!("failed to open prefix lock {}", lock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err).with_context(|| format!("flock failed on {}", lock_path.display()));
                }
            }
        }
        Ok(Self { _file: file })
    }
}

/// Execution mode for `darwinkit-metalc` Tier-1 shader compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetalcMode {
    /// Try `darwinkit-metalc` Tier-1 first; fall back automatically to Darling Apple `metal` on exit 42.
    Auto,
    /// Require `darwinkit-metalc` Tier-1 (never spawn Darling).
    Tier1Only,
    /// Bypass `darwinkit-metalc` and invoke Darling Apple `metal` directly.
    DarlingOnly,
}

/// Resolves the `darwinkit-metalc` mode from `DARWINKIT_METALC` / `DARWINKIT_METALC_MODE`.
pub fn metalc_mode_from(raw_toggle: Option<&str>, raw_mode: Option<&str>) -> MetalcMode {
    if let Some(m) = raw_mode.map(|s| s.trim().to_ascii_lowercase()) {
        match m.as_str() {
            "darling" | "off" | "disabled" | "0" => return MetalcMode::DarlingOnly,
            "tier1" | "strict" | "only" => return MetalcMode::Tier1Only,
            "auto" | "1" | "on" => return MetalcMode::Auto,
            _ => {}
        }
    }
    if let Some(t) = raw_toggle.map(|s| s.trim().to_ascii_lowercase()) {
        if matches!(t.as_str(), "0" | "false" | "no" | "off") {
            return MetalcMode::DarlingOnly;
        }
    }
    MetalcMode::Auto
}

pub fn metalc_mode() -> MetalcMode {
    metalc_mode_from(
        var("DARWINKIT_METALC").as_deref(),
        var("DARWINKIT_METALC_MODE").as_deref(),
    )
}

/// Locates the native `darwinkit-metalc` binary (zero-Darling Tier-1 compiler).
pub fn metalc_bin() -> Option<PathBuf> {
    if let Some(p) = var("DARWINKIT_METALC") {
        let lower = p.to_ascii_lowercase();
        if !matches!(lower.as_str(), "0" | "1" | "true" | "false" | "yes" | "no" | "off" | "on") {
            let pb = PathBuf::from(&p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    let mut cands = Vec::new();
    if let Ok(exe) = crate::canonical_current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("darwinkit-metalc"));
        }
    }
    cands.push(super::dev_home().join("bin/darwinkit-metalc"));
    cands.push(repo_root().join("tools/metalc/target/release/darwinkit-metalc"));
    cands.push(repo_root().join("tools/metalc/target/debug/darwinkit-metalc"));
    for c in cands {
        if c.is_file() {
            return Some(c);
        }
    }
    super::which("darwinkit-metalc")
}

/// Outcome of attempting native Tier-1 `darwinkit-metalc` execution before Tier-2 Darling fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetalcDispatch {
    Completed(i32),
    FallbackToTier2(String),
}

/// Attempts Tier-1 native compilation via `darwinkit-metalc`, returning `FallbackToTier2` on
/// missing binary, `DarlingOnly` mode, or exit code 42 (`METALC_TIER2_FALLBACK_EXIT`).
pub fn try_metalc_with(
    metalc: Option<&Path>,
    mode: MetalcMode,
    tool: &str,
    args: &[String],
) -> Result<MetalcDispatch> {
    if mode == MetalcMode::DarlingOnly {
        return Ok(MetalcDispatch::FallbackToTier2("DARWINKIT_METALC disabled".into()));
    }
    let Some(bin) = metalc else {
        if mode == MetalcMode::Tier1Only {
            bail!("DARWINKIT_METALC_MODE=tier1 requested, but darwinkit-metalc binary was not found");
        }
        return Ok(MetalcDispatch::FallbackToTier2("darwinkit-metalc binary not found".into()));
    };
    let status = Command::new(bin)
        .arg(tool)
        .args(args)
        .status()
        .with_context(|| format!("running darwinkit-metalc ({})", bin.display()))?;
    let code = status.code().unwrap_or(1);
    if code == METALC_TIER2_FALLBACK_EXIT {
        if mode == MetalcMode::Tier1Only {
            bail!("shader requires Tier-2 Metal features under DARWINKIT_METALC_MODE=tier1");
        }
        eprintln!("metal: Tier-1 darwinkit-metalc requested Tier-2 fallback; delegating to Darling Apple {tool}");
        return Ok(MetalcDispatch::FallbackToTier2("Tier-2 shader feature".into()));
    }
    Ok(MetalcDispatch::Completed(code))
}

/// Optional warm pooled `metal-worker` daemon (`X86SIM_METAL_WORKER_SOCK`) dispatch for Tier-2 fallback.
fn try_pooled_metal_worker(tool: &str, args: &[String], cwd: &Path) -> Option<i32> {
    let sock_path = var("X86SIM_METAL_WORKER_SOCK")?;
    let mut stream = std::os::unix::net::UnixStream::connect(&sock_path).ok()?;
    let req = serde_json::json!({
        "tool": tool,
        "cwd": cwd.to_string_lossy(),
        "args": args,
    });
    use std::io::{BufRead, BufReader, Write};
    writeln!(stream, "{req}").ok()?;
    stream.flush().ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let resp: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if let Some(err) = resp["stderr"].as_str().filter(|s| !s.is_empty()) {
        eprint!("{err}");
    }
    resp["exit_code"].as_i64().map(|c| c as i32)
}

fn run_tool(tool: &str, argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    let mode = metalc_mode();
    let metalc = metalc_bin();
    match try_metalc_with(metalc.as_deref(), mode, tool, &args)? {
        MetalcDispatch::Completed(code) => return Ok(code),
        MetalcDispatch::FallbackToTier2(_) => {}
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    if let Some(rc) = try_pooled_metal_worker(tool, &args, &cwd) {
        return Ok(rc);
    }

    let tc = toolchain_dir().context("no Metal toolchain installed: run `x86sim dev setup metal` (zero Apple ID) or install `darwinkit-metalc`")?;
    let darling = darling_bin()?;
    let bundle = sdk_bundle();
    let (translated, sdk_from_arg, depfile) = translate_args(&args, &bundle)?;
    let sdkroot = sdk_from_arg.or_else(|| var("SDKROOT").map(PathBuf::from).filter(|p| p.is_dir()));

    let mut env_prefix = format!(
        "DYLD_FORCE_FLAT_NAMESPACE=1 DYLD_INSERT_LIBRARIES={}",
        sh_quote(&darling_path(&tc.join("libmetalshim.dylib")))
    );
    if let Some(sdk) = sdkroot {
        let real = std::fs::canonicalize(&sdk).unwrap_or(sdk);
        env_prefix.push_str(&format!(" SDKROOT={}", sh_quote(&darling_path(&real))));
    }
    let tool_path = darling_path(&tc.join("bin").join(tool));
    let quoted_args: Vec<String> = translated.iter().map(|s| sh_quote(s)).collect();
    let script = format!("cd {} && {} exec {} {}", sh_quote(&darling_path(&cwd)), env_prefix, sh_quote(&tool_path), quoted_args.join(" "));

    let dprefix = var("X86SIM_METAL_DPREFIX").map(PathBuf::from).unwrap_or_else(|| scratch().join("metal-prefix"));
    let _lock = PrefixLock::acquire(&dprefix)?;
    std::fs::create_dir_all(&dprefix)?;
    let status = Command::new(&darling).args(["shell", "/bin/sh", "-c", &script]).env("DPREFIX", &dprefix).status().with_context(|| format!("darling shell failed running {tool}"))?;
    if let Some(df) = depfile {
        let _ = sanitize_depfile(&df);
    }
    Ok(status.code().unwrap_or(1))
}

pub fn run_metal(argv: Vec<OsString>) -> Result<i32> {
    run_tool("metal", argv)
}

pub fn run_metallib(argv: Vec<OsString>) -> Result<i32> {
    run_tool("metallib", argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_linux_paths_and_sdk_flags() {
        let tmp = std::env::temp_dir().join(format!("x86sim-metal-test-{}", std::process::id()));
        let ios_sdk = tmp.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.2.sdk");
        std::fs::create_dir_all(&ios_sdk).unwrap();
        let args: Vec<String> = vec![
            "-sdk".into(),
            "iphoneos".into(),
            "-I/tmp/include".into(),
            "-c".into(),
            "/tmp/shader.metal".into(),
            "-MF".into(),
            "/tmp/shader.d".into(),
            "-o/tmp/shader.air".into(),
        ];
        let (out, sdk, dep) = translate_args(&args, &tmp).unwrap();
        assert_eq!(sdk.unwrap(), ios_sdk);
        assert_eq!(dep.unwrap(), PathBuf::from("/tmp/shader.d"));
        assert_eq!(
            out,
            vec![
                "-I/Volumes/SystemRoot/tmp/include",
                "-c",
                "/Volumes/SystemRoot/tmp/shader.metal",
                "-MF",
                "/Volumes/SystemRoot/tmp/shader.d",
                "-o/Volumes/SystemRoot/tmp/shader.air",
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitizes_depfile_system_root_prefix() {
        let p = std::env::temp_dir().join(format!("x86sim-metal-dep-{}.d", std::process::id()));
        std::fs::write(&p, "/Volumes/SystemRoot/work/out.air: /Volumes/SystemRoot/work/a.metal\n").unwrap();
        sanitize_depfile(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "/work/out.air: /work/a.metal\n");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn prefix_lock_stays_outside_prefix_and_serializes() {
        let root = std::env::temp_dir().join(format!("x86sim-metal-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dprefix = root.join("metal-prefix");
        {
            let _g1 = PrefixLock::acquire(&dprefix).unwrap();
            assert!(!dprefix.exists(), "PrefixLock must stay outside virgin dprefix");
            assert!(root.join(".metal-prefix.lock").is_file());
        }
        let _g2 = PrefixLock::acquire(&dprefix).unwrap();
        drop(_g2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn metalc_mode_and_tier2_fallback_dispatch() {
        assert_eq!(metalc_mode_from(None, None), MetalcMode::Auto);
        assert_eq!(metalc_mode_from(Some("0"), None), MetalcMode::DarlingOnly);
        assert_eq!(metalc_mode_from(None, Some("darling")), MetalcMode::DarlingOnly);
        assert_eq!(metalc_mode_from(None, Some("tier1")), MetalcMode::Tier1Only);

        // Missing binary in Auto mode cleanly requests Tier-2 fallback; Tier1Only returns Err.
        assert!(matches!(
            try_metalc_with(None, MetalcMode::Auto, "metal", &[]).unwrap(),
            MetalcDispatch::FallbackToTier2(_)
        ));
        assert!(try_metalc_with(None, MetalcMode::Tier1Only, "metal", &[]).is_err());

        // Fake script exiting 0 completes in Tier-1; exiting 42 triggers Tier-2 fallback.
        let root = std::env::temp_dir().join(format!("x86sim-metalc-dispatch-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let ok_bin = root.join("ok-metalc");
        std::fs::write(&ok_bin, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&ok_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            try_metalc_with(Some(&ok_bin), MetalcMode::Auto, "metal", &["a.metal".into()]).unwrap(),
            MetalcDispatch::Completed(0)
        );

        let t2_bin = root.join("t2-metalc");
        std::fs::write(&t2_bin, "#!/bin/sh\nexit 42\n").unwrap();
        std::fs::set_permissions(&t2_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            try_metalc_with(Some(&t2_bin), MetalcMode::Auto, "metal", &["fconst.metal".into()]).unwrap(),
            MetalcDispatch::FallbackToTier2(_)
        ));
        assert!(try_metalc_with(Some(&t2_bin), MetalcMode::Tier1Only, "metal", &[]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
