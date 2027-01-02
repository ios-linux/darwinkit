//! Simulator runtimes straight from Apple, no Mac and no Apple ID (`x86sim runtime list|url|fetch`).
//!
//! Xcode's catalogue (devimages-cdn .../index2.dvtdownloadableindex) lists each runtime as a MobileAsset download.
//! mobileassetd asks gdmf.apple.com/v2/assets for the runtime's asset type with Xcode's simulator audience and the build
//! it wants; the answer (a JWT) has an updates.cdn-apple.com URL to an encrypted Apple Archive (AEA) and its decryption
//! key. gdmf's certificate chains to Apple's own root CA (fetched from apple.com/appleca). Unpacking: `ipsw fw aea`
//! decrypts, crate::aar unpacks, `7z x -snld` reads the APFS image. Runtimes are never committed (runtimes/ is gitignored).
use crate::aot::repo_root;
use anyhow::{bail, Context, Result};
use base64::Engine;
use plist::Value;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const INDEX: &str = "https://devimages-cdn.apple.com/downloads/xcode/simulators/index2.dvtdownloadableindex";
pub const GDMF: &str = "https://gdmf.apple.com/v2/assets";
const APPLE_ROOT: &str = "https://www.apple.com/appleca/AppleIncRootCertificate.cer";
pub const XCODE_SIM_AUDIENCE: &str = "02d8e57e-dd1c-4090-aa50-b4ed2aef0062";

/// runtimes/<key>-... prefix, the catalogue's platform, the MobileAsset type, the .simruntime's name prefix
pub const PLATFORMS: [(&str, &str, &str, &str); 4] = [
    ("ios", "com.apple.platform.iphoneos", "com.apple.MobileAsset.iOSSimulatorRuntime", "iOS"),
    ("tvos", "com.apple.platform.appletvos", "com.apple.MobileAsset.appleTVOSSimulatorRuntime", "tvOS"),
    ("watchos", "com.apple.platform.watchos", "com.apple.MobileAsset.watchOSSimulatorRuntime", "watchOS"),
    ("xros", "com.apple.platform.xros", "com.apple.MobileAsset.xrOSSimulatorRuntime", "xrOS"),
];

fn platform(key: &str) -> Option<&'static (&'static str, &'static str, &'static str, &'static str)> {
    PLATFORMS.iter().find(|p| p.0 == key)
}

const DEFAULT_FETCH_CONNECT_TIMEOUT_S: u64 = 30;
const DEFAULT_FETCH_SPEED_LIMIT_BPS: u64 = 10_240;
const DEFAULT_FETCH_SPEED_TIME_S: u64 = 60;
const DEFAULT_FETCH_KEEPALIVE_S: u64 = 30;
const DEFAULT_FETCH_ATTEMPTS: usize = 5;

fn parse_env_u64(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    parse_env_u64(std::env::var(name).ok().as_deref(), default)
}

fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--connect-timeout",
            "30",
            "--max-time",
            "90",
            "--speed-limit",
            "1024",
            "--speed-time",
            "30",
            "--retry",
            "3",
            "--retry-delay",
            "2",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("curl")?;
    if !out.status.success() {
        bail!("curl {}: {}", args.last().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// Builds `curl` arguments for the multi-GB simulator runtime AEA download.
/// Intentionally keeps curl's default stderr progress meter (no `-s`) so `host::fetches()` can parse transfer
/// progress/speed/ETA from the fetch log, writes the final HTTP status code (`%{http_code}`) to stdout so
/// `download_with_resume` only clears partial files on confirmed HTTP 416 (never on transient 5xx/403/404),
/// and aborts stalled TCP connections via `--speed-limit`/`--speed-time`/`--connect-timeout`/`--keepalive-time`
/// while resuming via `-C -` (darwinkit#108, darwinkit#114).
fn runtime_curl_args(aar: &Path, url: &str, connect_timeout_s: u64, speed_limit_bps: u64, speed_time_s: u64) -> Vec<std::ffi::OsString> {
    vec![
        "-fL".into(),
        "--connect-timeout".into(),
        connect_timeout_s.to_string().into(),
        "--speed-limit".into(),
        speed_limit_bps.to_string().into(),
        "--speed-time".into(),
        speed_time_s.to_string().into(),
        "--keepalive-time".into(),
        DEFAULT_FETCH_KEEPALIVE_S.to_string().into(),
        "-w".into(),
        "%{http_code}".into(),
        "-C".into(),
        "-".into(),
        "-o".into(),
        aar.as_os_str().to_os_string(),
        url.into(),
    ]
}

fn parse_curl_http_code(stdout: &str) -> Option<u16> {
    stdout.trim().parse::<u16>().ok().filter(|&c| c > 0)
}

/// Runs a resumable download loop that recovers from stalled TCP sockets (e.g. curl exit 28 speed-limit timeout),
/// oversized partial files, range rejection (curl exit 33), and confirmed HTTP 416 Range Not Satisfiable on stale
/// partials (curl exit 22 with HTTP 416), while preserving multi-GB partial downloads across transient 5xx/4xx errors
/// and stopping immediately on SIGINT/SIGTERM. Forward progress (`after > before && after <= size && after > high_water_mark`
/// on non-mismatch attempts) resets the consecutive no-progress counter up to `max_attempts * 4` total attempts so
/// multi-GB transfers survive intermittent CDN resets without looping on size mismatches (darwinkit#108, darwinkit#114).
fn download_with_resume<F, S>(aar: &Path, size: u64, max_attempts: usize, mut attempt_fn: F, mut sleep_fn: S) -> Result<()>
where
    F: FnMut(usize) -> Result<(Option<i32>, Option<i32>, Option<u16>)>,
    S: FnMut(std::time::Duration),
{
    anyhow::ensure!(size > 0, "runtime-fetch: invalid expected download size (0 bytes)");
    let have = || std::fs::metadata(aar).map(|m| m.len()).unwrap_or(0);
    let max_attempts = max_attempts.max(1);
    let hard_cap = max_attempts.saturating_mul(4).max(max_attempts);
    let mut attempt = 0usize;
    let mut no_progress = 0usize;
    let mut high_water_mark = {
        let cur = have();
        if cur <= size { cur } else { 0 }
    };
    let mut last_err: String;
    loop {
        attempt += 1;
        let cur = have();
        if cur == size {
            return Ok(());
        }
        if cur > size {
            eprintln!("runtime-fetch: partial download {} is oversized ({cur} > {size} bytes); removing before retry", aar.display());
            let _ = std::fs::remove_file(aar);
        }
        let before = have();
        let mut exit_zero_mismatch = false;
        let mut unlink_before_retry: Option<&'static str> = None;
        match attempt_fn(attempt) {
            Ok((Some(0), _, _)) => {
                let got = have();
                if got == size {
                    return Ok(());
                }
                exit_zero_mismatch = true;
                if got > size {
                    unlink_before_retry = Some("oversized body after curl exited 0");
                } else if got > high_water_mark {
                    high_water_mark = got;
                }
                last_err = format!("size mismatch after curl exited 0 ({got}/{size} bytes)");
            }
            Ok((_, Some(sig), _)) if sig == libc::SIGINT || sig == libc::SIGTERM => {
                bail!("runtime-fetch: download interrupted by signal {sig} ({}/{size} bytes)", have());
            }
            Ok((code, sig, http_code)) => {
                let got = have();
                if code == Some(33) {
                    // Server rejected or ignored HTTP Range for `-C -`: discard partial file only if retrying.
                    unlink_before_retry = Some("range rejected (curl exit 33)");
                } else if code == Some(22) && http_code == Some(416) && before > 0 && got == before {
                    // Confirmed HTTP 416 Range Not Satisfiable on existing partial: discard only if retrying.
                    // Never discard multi-GB partials on transient 5xx/429/403/404 HTTP errors.
                    unlink_before_retry = Some("HTTP 416 Range Not Satisfiable");
                }
                let http_suffix = http_code.map_or_else(String::new, |c| format!(", HTTP {c}"));
                let detail = match (code, sig) {
                    (Some(c), _) => format!("exit code {c}{http_suffix}"),
                    (None, Some(s)) => format!("signal {s}"),
                    (None, None) => "unknown exit status".to_string(),
                };
                last_err = format!("curl failed with {detail} ({got}/{size} bytes)");
            }
            Err(e) => {
                last_err = format!("{e:#}");
            }
        }
        let after = have();
        if !exit_zero_mismatch && after > before && after <= size && after > high_water_mark {
            high_water_mark = after;
            no_progress = 0;
        } else {
            no_progress += 1;
        }
        if no_progress >= max_attempts || attempt >= hard_cap {
            break;
        }
        if let Some(reason) = unlink_before_retry {
            eprintln!(
                "runtime-fetch: {reason} for partial {} ({after} bytes); removing partial before retry",
                aar.display()
            );
            let _ = std::fs::remove_file(aar);
        }
        let delay_s = if no_progress == 0 { 1 } else { 1u64 << no_progress.min(3) };
        eprintln!(
            "runtime-fetch: download attempt {attempt} failed ({last_err}); retrying with resume in {delay_s}s..."
        );
        sleep_fn(std::time::Duration::from_secs(delay_s));
    }
    bail!(
        "runtime-fetch: download failed after {attempt} attempt(s) ({}/{size} bytes): {last_err}",
        have()
    )
}

/// Xcode's download catalogue
pub fn index() -> Result<plist::Dictionary> {
    Value::from_reader(std::io::Cursor::new(curl(&[INDEX])?))?.into_dictionary().context("the catalogue is not a dictionary")
}

/// `x86sim runtime list --json`: the runtimes in Apple's catalogue
#[derive(Serialize, Default, schemars::JsonSchema)]
pub struct Catalogue {
    pub schema: crate::json::Schema<1>,
    pub runtimes: Vec<Row>,
}

/// A runtime in Apple's catalogue
#[derive(Serialize, Clone, schemars::JsonSchema)]
pub struct Row {
    pub version: String,
    pub build: String,
    pub name: String,
    pub gb: f64,
    pub platform: String,
    /// a beta or release candidate
    pub beta: bool,
    /// a build for particular devices: the general build it stands beside (iOS 27.2 24B91016s, the iPhone Duo's, beside
    /// 24B8117), from Apple's sdkToSimulatorMappings: the group's "preferred" build is the general one
    pub alt_of: String,
    pub downloaded: bool,
}

/// The arm64 27.x runtimes of these platforms in the catalogue
pub fn catalogue(idx: &plist::Dictionary, platforms: &[&str]) -> Vec<Row> {
    let s = |d: &plist::Dictionary, k: &str| d.get(k).and_then(Value::as_string).unwrap_or("").to_string();
    let maps: Vec<&plist::Dictionary> = idx.get("sdkToSimulatorMappings").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary).collect();
    let group = |m: &plist::Dictionary| m.get("groupTag").and_then(Value::as_string).unwrap_or("none").to_string();
    let preferred: HashMap<String, String> = maps.iter().filter(|m| s(m, "affinity") == "preferred" && group(m) != "none").map(|m| (group(m), s(m, "simulatorBuildUpdate"))).collect();
    let alt: HashMap<String, String> = maps
        .iter()
        .filter(|m| s(m, "affinity") != "preferred")
        .filter_map(|m| preferred.get(&group(m)).filter(|p| **p != s(m, "simulatorBuildUpdate")).map(|p| (s(m, "simulatorBuildUpdate"), p.clone())))
        .collect();
    idx.get("downloadables")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
        .filter_map(|x| {
            let v = x.get("simulatorVersion").and_then(Value::as_dictionary)?;
            let key = PLATFORMS.iter().find(|p| platforms.contains(&p.0) && s(x, "platform") == p.1)?.0;
            let (version, build) = (s(v, "version"), s(v, "buildUpdate"));
            if !version.starts_with("27") {
                return None;
            }
            let size = x.get("fileSize").and_then(|n| n.as_real().or_else(|| n.as_unsigned_integer().map(|u| u as f64))).unwrap_or(0.0);
            let name = s(x, "name");
            Some(Row {
                downloaded: repo_root().join(format!("runtimes/{key}-{version}-{build}-arm64/RuntimeRoot")).is_dir(),
                gb: (size / 1e8).round() / 10.0,
                platform: key.into(),
                beta: name.contains("beta") || name.contains("Release Candidate"),
                alt_of: alt.get(&build).cloned().unwrap_or_default(),
                version,
                build,
                name,
            })
        })
        .collect()
}

/// Apple's root CA as PEM in `dir` (gdmf's certificate chains to it)
fn apple_ca(dir: &Path) -> Result<PathBuf> {
    let pem = dir.join("apple-root.pem");
    std::fs::write(&pem, crate::account::pem(&curl(&[APPLE_ROOT])?))?;
    Ok(pem)
}

/// A new folder only this user can open in the temp dir (never one that is already there: another user's could be)
fn private_temp_dir(prefix: &str) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let base = std::env::temp_dir();
    for i in 0..16u32 {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let p = base.join(format!("{prefix}-{}-{nanos:x}{i}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| p.display().to_string()),
        }
    }
    bail!("no private folder in {}", base.display())
}

/// gdmf's answer to an asset query (its JWT's payload)
pub fn gdmf(body: &serde_json::Value) -> Result<serde_json::Value> {
    let tmp = private_temp_dir("x86sim-gdmf")?;
    let r = apple_ca(&tmp).and_then(|ca| curl(&["--cacert", &ca.to_string_lossy(), "-H", "Content-Type: application/json", "-X", "POST", "--data", &body.to_string(), GDMF]));
    let _ = std::fs::remove_dir_all(&tmp);
    let jwt = String::from_utf8(r?)?;
    let payload = jwt.trim().split('.').nth(1).context("gdmf's answer is not a JWT")?;
    Ok(serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('='))?)?)
}

/// A runtime's asset (its URL, size, key): (version, asset, platform key)
pub fn asset(build: &str) -> Result<(String, serde_json::Value, &'static str)> {
    let idx = index()?;
    let keys: Vec<&str> = PLATFORMS.iter().map(|p| p.0).collect();
    let Some(c) = catalogue(&idx, &keys).into_iter().find(|c| c.build == build) else {
        bail!("build {build} is not in Apple's catalogue (see `x86sim runtime list all`)");
    };
    let p = platform(&c.platform).context("platform")?;
    let body = serde_json::json!({"AssetAudience": XCODE_SIM_AUDIENCE, "AssetType": p.2, "ClientVersion": 2, "CertIssuanceDay": "2023-12-10",
        "RequestedBuild": build, "Build": build, "SimulatorVersion": c.version, "ProductVersion": c.version, "BuildVersion": build});
    let d = gdmf(&body)?;
    match d["Assets"].as_array().into_iter().flatten().find(|a| a["Build"] == build) {
        Some(a) => Ok((c.version, a.clone(), p.0)),
        None => bail!("gdmf has no asset for {build}: {}", d.get("Message").unwrap_or(&d)),
    }
}

pub fn url(a: &serde_json::Value) -> String {
    format!("{}{}", a["__BaseURL"].as_str().unwrap_or(""), a["__RelativePath"].as_str().unwrap_or(""))
}

fn run(c: &mut Command) -> Result<()> {
    let st = c.status().with_context(|| format!("{c:?}"))?;
    if !st.success() {
        bail!("{c:?} failed ({st})");
    }
    Ok(())
}

/// The image's symbolic links (path, target), from 7-Zip's listing
fn image_links(dmg: &Path) -> Result<Vec<(String, String)>> {
    let out = Command::new("7z").args(["l", "-slt"]).arg(dmg).output()?.stdout;
    let (mut v, mut path) = (vec![], None);
    for l in String::from_utf8_lossy(&out).lines() {
        if let Some(p) = l.strip_prefix("Path = ") {
            path = Some(p.to_string());
        } else if let (Some(t), Some(p)) = (l.strip_prefix("Symbolic Link = ").filter(|t| !t.is_empty()), &path) {
            v.push((p.clone(), t.to_string()));
        }
    }
    Ok(v)
}

/// A link's target as it must be: an absolute one points into the runtime, relative to the link inside RuntimeRoot.
/// Rejects leading double-slash escapes (`//etc/passwd`, UNC `//server/share`), `..` escaping `RuntimeRoot`/root,
/// `..` after a normal segment (chained-symlink escape), NUL bytes, `.` / `//` depth inflation in `path`, and
/// absolute targets outside `RuntimeRoot`. Internal redundant slashes in valid relative targets (e.g. Apple's signed
/// iOS 27.2 `../PrivateFrameworks/SFSymbols.framework//CoreGlyphsPrivate.bundle`) are normalized cleanly.
fn link_target(path: &str, target: &str) -> Result<PathBuf> {
    use std::path::Component;
    anyhow::ensure!(!path.is_empty() && !path.contains('\0'), "unsafe symlink path {path:?}");
    anyhow::ensure!(!path.contains("//"), "refusing double-slash in symlink path {path:?}");
    anyhow::ensure!(!target.is_empty() && !target.contains('\0'), "unsafe symlink target {target:?} for {path:?}");
    anyhow::ensure!(!target.starts_with("//"), "refusing leading double-slash symlink target {target:?} for {path:?}");

    if target.starts_with('/') {
        let Some(i) = path.find("/RuntimeRoot/") else {
            bail!("refusing absolute symlink target {target:?} outside RuntimeRoot ({path:?})");
        };
        let rel = &path[i + "/RuntimeRoot/".len()..];
        anyhow::ensure!(
            !rel.is_empty() && !rel.starts_with('/') && !rel.ends_with('/'),
            "unsafe RuntimeRoot symlink path {path:?}"
        );
        // Reject `.` or `..` segments in `rel` so depth can never be inflated past actual directory nesting.
        let mut normal_segments = 0usize;
        for seg in rel.split('/') {
            anyhow::ensure!(
                !seg.is_empty() && seg != "." && seg != "..",
                "unsafe segment {seg:?} in RuntimeRoot symlink path {path:?}"
            );
            normal_segments += 1;
        }
        let depth = normal_segments.saturating_sub(1);
        let stripped = target.trim_start_matches('/');
        let mut norm: Vec<&std::ffi::OsStr> = Vec::new();
        for c in Path::new(stripped).components() {
            match c {
                Component::Normal(n) => norm.push(n),
                Component::CurDir => {}
                Component::ParentDir => bail!("refusing '..' in absolute runtime symlink target {target:?} for {path:?}"),
                _ => bail!("refusing rooted component in runtime symlink target {target:?} for {path:?}"),
            }
        }
        let mut out = PathBuf::from("../".repeat(depth));
        for c in norm {
            out.push(c);
        }
        if out.as_os_str().is_empty() {
            out.push(".");
        }
        anyhow::ensure!(!out.is_absolute(), "resolved runtime symlink target remained absolute: {}", out.display());
        return Ok(out);
    }

    // Relative target: verify `..` segments cannot appear after a normal component or escape RuntimeRoot/root.
    let scope_rel = match path.find("/RuntimeRoot/") {
        Some(i) => &path[i + "/RuntimeRoot/".len()..],
        None => path.strip_prefix("./").unwrap_or(path),
    };
    for seg in scope_rel.split('/') {
        anyhow::ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "unsafe segment {seg:?} in symlink path {path:?}"
        );
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = Path::new(scope_rel).parent() {
        for c in parent.components() {
            match c {
                Component::Normal(n) => stack.push(n.to_string_lossy().into_owned()),
                _ => bail!("unsafe symlink path {path:?}"),
            }
        }
    }
    let mut seen_normal = false;
    let mut out = PathBuf::new();
    for c in Path::new(target).components() {
        match c {
            Component::CurDir => {}
            Component::Normal(n) => {
                seen_normal = true;
                stack.push(n.to_string_lossy().into_owned());
                out.push(n);
            }
            Component::ParentDir => {
                if seen_normal {
                    bail!("refusing '..' after normal component in relative symlink {path:?} -> {target:?}");
                }
                if stack.pop().is_none() {
                    bail!("refusing escaping relative symlink {path:?} -> {target:?}");
                }
                out.push("..");
            }
            _ => bail!("unsafe relative symlink target {target:?} for {path:?}"),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    Ok(out)
}

fn link_ok(out: &Path, path: &str, target: &str) -> bool {
    link_target(path, target)
        .ok()
        .zip(crate::safepath::join(out, path).ok())
        .is_some_and(|(want, p)| std::fs::read_link(p).is_ok_and(|t| t == want))
}

/// 7-Zip skips links to links and writes others empty or absolute: each of the image's links is made again
fn fix_links(links: &[(String, String)], out: &Path) -> Result<()> {
    for (path, target) in links.iter().filter(|(p, t)| !link_ok(out, p, t)) {
        // the listing's path is the image's: relative, below `out`, through no link
        let full = crate::safepath::join(out, path)?;
        let want = link_target(path, target)?;
        match full.symlink_metadata() {
            Ok(m) if m.is_dir() => continue,
            Ok(_) => std::fs::remove_file(&full)?,
            Err(_) => std::fs::create_dir_all(full.parent().unwrap_or(out))?,
        }
        std::os::unix::fs::symlink(&want, &full)?;
    }
    Ok(())
}

fn files_named(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            files_named(&p, ext, out);
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
}

/// Downloads, decrypts and unpacks a runtime into runtimes/<platform>-<version>-<build>-arm64/ (RuntimeRoot)
pub fn fetch(build: &str) -> Result<PathBuf> {
    let (version, a, key) = asset(build)?;
    let name = platform(key).map_or("iOS", |p| p.3);
    let dst = repo_root().join(format!("runtimes/{key}-{version}-{build}-arm64"));
    let dl = dst.join("download");
    std::fs::create_dir_all(&dl)?;
    let aar = dl.join("runtime.aar");
    let url = url(&a);
    let size = a["_DownloadSize"].as_u64().context("no _DownloadSize")?;
    anyhow::ensure!(size > 0, "invalid _DownloadSize (0) for {build}");
    println!("{name} {version} ({build}): {:.1} GB from {url}", size as f64 / 1e9);
    let connect_timeout_s = env_u64("X86SIM_FETCH_CONNECT_TIMEOUT", DEFAULT_FETCH_CONNECT_TIMEOUT_S);
    let speed_limit_bps = env_u64("X86SIM_FETCH_SPEED_LIMIT", DEFAULT_FETCH_SPEED_LIMIT_BPS);
    let speed_time_s = env_u64("X86SIM_FETCH_SPEED_TIME", DEFAULT_FETCH_SPEED_TIME_S);
    let max_attempts = env_u64("X86SIM_FETCH_ATTEMPTS", DEFAULT_FETCH_ATTEMPTS as u64) as usize;
    let curl_args = runtime_curl_args(&aar, &url, connect_timeout_s, speed_limit_bps, speed_time_s);
    download_with_resume(
        &aar,
        size,
        max_attempts,
        |_| {
            use std::io::Read;
            use std::os::unix::process::ExitStatusExt;
            let mut child = Command::new("curl")
                .args(&curl_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .context("curl")?;
            let mut http_out = String::new();
            if let Some(mut stdout) = child.stdout.take() {
                let _ = stdout.read_to_string(&mut http_out);
            }
            let st = child.wait().context("curl")?;
            Ok((st.code(), st.signal(), parse_curl_http_code(&http_out)))
        },
        std::thread::sleep,
    )?;
    // Apple's measurement of the download (SHA-1): not yet checked which bytes Apple measures, so only a warning
    if a["_MeasurementAlgorithm"] == "SHA-1" {
        if let Some(want) = a["_Measurement"].as_str().and_then(|m| base64::engine::general_purpose::STANDARD.decode(m).ok()) {
            let mut h = sha1_smol::Sha1::new();
            let mut f = std::fs::File::open(&aar)?;
            let mut buf = vec![0u8; 1 << 24];
            loop {
                let n = std::io::Read::read(&mut f, &mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            if h.digest().bytes()[..] != want[..] {
                eprintln!("runtime-fetch: WARNING: SHA-1 of the download differs from Apple's _Measurement");
            }
        }
    }
    let out = dst.join("decrypted");
    std::fs::create_dir_all(&out)?;
    run(Command::new("ipsw").args(["fw", "aea"]).arg(&aar).args(["-b", a["ArchiveDecryptionKey"].as_str().unwrap_or("")]).arg("-o").arg(&out))?;
    // the decrypted AEA is an Apple Archive holding AssetData/Restore/<n>.dmg
    for e in std::fs::read_dir(&out)?.flatten() {
        let p = e.path();
        let mut magic = [0u8; 4];
        let aa = std::fs::File::open(&p).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic)).is_ok() && &magic == b"AA01";
        if p.extension().is_none_or(|x| x != "dmg") && aa {
            crate::aar::extract(&p, &dst.join("bundle"))?;
            std::fs::remove_file(&p)?;
        }
    }
    let mut dmgs = vec![];
    files_named(&out, "dmg", &mut dmgs);
    files_named(&dst.join("bundle"), "dmg", &mut dmgs);
    let dmg = dmgs.into_iter().max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).with_context(|| format!("no disk image in {}", out.display()))?;
    let extracted = dst.join("extracted");
    // 7-Zip exits 1 (warnings) or 2 on an Apple image whose links and HFS+ metadata it can't take; what counts is
    // the RuntimeRoot it unpacked (checked below, the links after it). Its status is reported, never dropped.
    let st = Command::new("7z").args(["x", "-snld", "-y"]).arg(format!("-o{}", extracted.display())).arg(&dmg).stdout(Stdio::null()).status().context("7z (p7zip-full)")?;
    if !st.success() {
        eprintln!("runtime-fetch: 7z x exited {st}; checking what it unpacked");
    }
    let rr = Path::new("extracted/Library/Developer/CoreSimulator/Profiles/Runtimes").join(format!("{name} {version}.simruntime")).join("Contents/Resources/RuntimeRoot");
    if !dst.join(&rr).is_dir() {
        bail!("no {} after unpacking (7z x exited {st})", rr.display());
    }
    // 7z writes some links as empty files and others as absolute host paths missing RuntimeRoot (lsd then registered no
    // apps): every link is made again from the image's listing, then checked
    let links = image_links(&dmg)?;
    fix_links(&links, &extracted)?;
    let wrong: Vec<&String> = links.iter().filter(|(p, t)| !link_ok(&extracted, p, t)).map(|l| &l.0).take(20).collect();
    if !wrong.is_empty() {
        bail!("symlinks still wrong after repair: {wrong:?}");
    }
    // the image is kept (bundle/AssetData/Restore/*.dmg), the 8 GB download and decrypt are not
    std::fs::remove_file(&aar)?;
    let _ = std::fs::remove_dir(&out);
    let _ = std::fs::remove_dir(&dl);
    let link = dst.join("RuntimeRoot");
    if link.symlink_metadata().is_err() {
        std::os::unix::fs::symlink(&rr, &link)?;
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_links_stay_in_the_runtime() {
        let p = "L/RuntimeRoot/usr/lib/libinfo.dylib";
        assert_eq!(super::link_target(p, "/System/Library/F").unwrap(), std::path::Path::new("../../System/Library/F"));
        assert_eq!(super::link_target("L/RuntimeRoot/x", "/y").unwrap(), std::path::Path::new("y"));
        assert_eq!(super::link_target(p, "libSystem.dylib").unwrap(), std::path::Path::new("libSystem.dylib"));
        assert_eq!(super::link_target(p, "../share/zoneinfo").unwrap(), std::path::Path::new("../share/zoneinfo"));

        // SEC-10 exploit regressions: double-slash, `..` traversal, chained-symlink `..`-after-normal,
        // `//`/`.` depth inflation, and outside-RuntimeRoot absolute links must fail.
        assert!(super::link_target(p, "//etc/passwd").is_err(), "double-slash escape must fail");
        assert!(super::link_target(p, "///etc/passwd").is_err(), "triple-slash escape must fail");
        assert!(super::link_target(p, "/usr/../../etc/passwd").is_err(), "absolute target with .. must fail");
        assert!(super::link_target(p, "../../../etc/passwd").is_err(), "relative target escaping RuntimeRoot must fail");
        assert!(
            super::link_target("L/RuntimeRoot/escape", "a/b/c/s1/../../../../etc/passwd").is_err(),
            "chained-symlink '..' after normal component must fail"
        );
        assert!(
            super::link_target("L/RuntimeRoot/usr//lib/x", "/etc/passwd").is_err(),
            "double-slash depth inflation in path must fail"
        );
        assert!(
            super::link_target("L/RuntimeRoot/usr/./lib/x", "/etc/passwd").is_err(),
            "dot segment depth inflation in path must fail"
        );
        assert!(super::link_target("L/Other/x", "/etc/passwd").is_err(), "absolute link outside RuntimeRoot must fail");
    }

    #[test]
    fn runtime_curl_args_enforce_stall_timeouts_and_preserve_progress_meter() {
        let args: Vec<String> = runtime_curl_args(Path::new("/tmp/runtime.aar"), "https://updates.cdn-apple.com/x.aea", 30, 10240, 60)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-fL".to_string()), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--connect-timeout", "30"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--speed-limit", "10240"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--speed-time", "60"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--keepalive-time", "30"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-w", "%{http_code}"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-C", "-"]), "{args:?}");
        // Must NOT pass -s / --silent so host::fetches() keeps parsing curl's stderr progress meter.
        assert!(!args.iter().any(|a| a == "-s" || a == "--silent" || a == "-fsSL"), "{args:?}");
    }

    #[test]
    fn download_with_resume_recovers_from_stall_oversize_and_range_errors() {
        let dir = std::env::temp_dir().join(format!("x86sim-rtfetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let aar = dir.join("runtime.aar");

        // 1. Stall timeout (curl exit 28) after partial write -> resumes cleanly and completes on attempt 2.
        let mut sleeps = Vec::new();
        download_with_resume(
            &aar,
            10,
            3,
            |attempt| {
                if attempt == 1 {
                    std::fs::write(&aar, b"1234").unwrap();
                    Ok((Some(28), None, Some(200)))
                } else {
                    let mut cur = std::fs::read(&aar).unwrap();
                    assert_eq!(cur, b"1234", "partial bytes must be preserved for -C - resume");
                    cur.extend_from_slice(b"567890");
                    std::fs::write(&aar, cur).unwrap();
                    Ok((Some(0), None, Some(206)))
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(sleeps.len(), 1);
        assert_eq!(std::fs::metadata(&aar).unwrap().len(), 10);

        // 2. Oversized partial file is removed before attempting download.
        std::fs::write(&aar, b"0123456789EXTRA").unwrap();
        download_with_resume(
            &aar,
            10,
            2,
            |_| {
                assert!(!aar.exists(), "oversized partial file must be unlinked before retry");
                std::fs::write(&aar, b"0123456789").unwrap();
                Ok((Some(0), None, Some(200)))
            },
            |_| {},
        )
        .unwrap();

        // 3. Range error (curl exit 33) discards partial file before next attempt.
        std::fs::write(&aar, b"partial").unwrap();
        download_with_resume(
            &aar,
            10,
            2,
            |attempt| {
                if attempt == 1 {
                    Ok((Some(33), None, Some(200)))
                } else {
                    assert!(!aar.exists(), "exit 33 must clear stale partial before retrying");
                    std::fs::write(&aar, b"0123456789").unwrap();
                    Ok((Some(0), None, Some(200)))
                }
            },
            |_| {},
        )
        .unwrap();

        // 4. SIGTERM interrupts immediately without retrying.
        let _ = std::fs::remove_file(&aar);
        let mut sig_attempts = 0usize;
        let err = download_with_resume(
            &aar,
            10,
            4,
            |_| {
                sig_attempts += 1;
                Ok((None, Some(libc::SIGTERM), None))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(sig_attempts, 1);
        assert!(format!("{err:#}").contains("interrupted by signal"), "{err:#}");

        // 5. Exhausted retries fail with clear byte-count diagnostic.
        let err2 = download_with_resume(&aar, 10, 2, |_| Ok((Some(28), None, None)), |_| {}).unwrap_err();
        assert!(format!("{err2:#}").contains("after 2 attempt(s) (0/10 bytes)"), "{err2:#}");

        // 6. Zero expected size is rejected instead of silently succeeding.
        let err_zero = download_with_resume(&aar, 0, 2, |_| Ok((Some(0), None, Some(200))), |_| {}).unwrap_err();
        assert!(format!("{err_zero:#}").contains("0 bytes"), "{err_zero:#}");

        // 7. Forward progress resets the no-progress retry budget (5 attempts with max_attempts=2).
        let _ = std::fs::remove_file(&aar);
        let mut progress_attempts = 0usize;
        download_with_resume(
            &aar,
            10,
            2,
            |_| {
                progress_attempts += 1;
                let mut cur = std::fs::read(&aar).unwrap_or_default();
                cur.extend_from_slice(b"ab");
                std::fs::write(&aar, &cur).unwrap();
                if cur.len() == 10 {
                    Ok((Some(0), None, Some(206)))
                } else {
                    Ok((Some(28), None, Some(206)))
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(progress_attempts, 5);
        assert_eq!(std::fs::metadata(&aar).unwrap().len(), 10);

        // 8. Repeated transient HTTP 503/404 (curl exit 22) MUST preserve partial bytes across all attempts (darwinkit#114).
        std::fs::write(&aar, b"1234567").unwrap();
        let err_503 = download_with_resume(
            &aar,
            10,
            3,
            |_| {
                assert_eq!(std::fs::read(&aar).unwrap(), b"1234567", "HTTP 503 must never delete partial");
                Ok((Some(22), None, Some(503)))
            },
            |_| {},
        )
        .unwrap_err();
        assert!(format!("{err_503:#}").contains("HTTP 503"), "{err_503:#}");
        assert_eq!(std::fs::read(&aar).unwrap(), b"1234567", "partial must still exist after failed 503 retries");

        // 9. Confirmed HTTP 416 (exit 22 + HTTP 416) clears stale partial before retrying,
        //    and does NOT delete the partial on the final attempt when no retry remains.
        std::fs::write(&aar, b"stale").unwrap();
        let _ = download_with_resume(&aar, 10, 1, |_| Ok((Some(22), None, Some(416))), |_| {}).unwrap_err();
        assert!(aar.exists(), "must not delete partial when no retry remains");
        download_with_resume(
            &aar,
            10,
            2,
            |attempt| match attempt {
                1 => Ok((Some(22), None, Some(416))),
                _ => {
                    assert!(!aar.exists(), "confirmed HTTP 416 must discard stale partial before retry");
                    std::fs::write(&aar, b"0123456789").unwrap();
                    Ok((Some(0), None, Some(200)))
                }
            },
            |_| {},
        )
        .unwrap();

        // 10. Oversized or undersized exit-0 mismatch must NOT reset no_progress or loop to hard_cap (darwinkit#114).
        let _ = std::fs::remove_file(&aar);
        let mut oversize_attempts = 0usize;
        let _ = download_with_resume(
            &aar,
            10,
            2,
            |_| {
                oversize_attempts += 1;
                std::fs::write(&aar, b"0123456789EXTRA").unwrap();
                Ok((Some(0), None, Some(200)))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(oversize_attempts, 2, "oversized exit-0 mismatch must stop at max_attempts, not hard_cap");

        let _ = std::fs::remove_file(&aar);
        let mut undersize_attempts = 0usize;
        let _ = download_with_resume(
            &aar,
            10,
            3,
            |attempt| {
                undersize_attempts += 1;
                if attempt % 2 == 1 {
                    std::fs::write(&aar, b"12345").unwrap();
                    Ok((Some(0), None, Some(200)))
                } else {
                    Ok((Some(22), None, Some(416)))
                }
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(undersize_attempts, 3, "undersized exit-0 + 416 cycle must stop at max_attempts, not hard_cap");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_env_u64_validates_positive_integers_with_fallback() {
        assert_eq!(parse_env_u64(None, 30), 30);
        assert_eq!(parse_env_u64(Some(""), 30), 30);
        assert_eq!(parse_env_u64(Some("0"), 30), 30);
        assert_eq!(parse_env_u64(Some(" 45 "), 30), 45);
        assert_eq!(parse_env_u64(Some("abc"), 30), 30);
    }

    #[test]
    fn link_target_normalizes_internal_double_slash_and_rejects_leading_double_slash() {
        // Real signed Apple iOS 27.2 (24B8117) DMG symlink containing a benign internal "//".
        let apple_path = "Library/Developer/CoreSimulator/Profiles/Runtimes/iOS 27.2.simruntime/Contents/Resources/RuntimeRoot/System/Library/CoreServices/CoreGlyphsPrivate.bundle";
        let apple_target = "../PrivateFrameworks/SFSymbols.framework//CoreGlyphsPrivate.bundle";
        assert_eq!(
            link_target(apple_path, apple_target).unwrap(),
            PathBuf::from("../PrivateFrameworks/SFSymbols.framework/CoreGlyphsPrivate.bundle")
        );

        // Leading double-slash (//etc/passwd and UNC //server/share) MUST stay rejected.
        assert!(link_target(apple_path, "//etc/passwd").is_err());
        assert!(link_target(apple_path, "//server/share").is_err());
        // Chained '..' after normal component and escaping '..' MUST stay rejected.
        assert!(link_target(apple_path, "PrivateFrameworks//../../etc/passwd").is_err());
        assert!(link_target(apple_path, "../../../../etc/passwd").is_err());
    }
}
