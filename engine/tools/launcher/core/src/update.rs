//! Self-update for the AppImage: the newest GitHub release of ios-linux/darwinkit (pre-releases included while there
//! are only pre-releases), downloaded next to the running AppImage, checked against the release's SHA256SUMS and
//! swapped in with a rename (the running copy keeps working: its file stays open). The next start runs the new version;
//! AppRun copies its payload into the data dir once per version, so phones and data carry over.
//! Uses curl (a required program, see setup::checks) so the launcher needs no HTTP or TLS crates.
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const REPO: &str = "ios-linux/darwinkit";

/// Validates that a GitHub release download URL belongs strictly to
/// `https://github.com/ios-linux/darwinkit/releases/download/` with no traversal,
/// query/fragment, userinfo (`@`), backslash, or percent-encoded dot bypasses (MEDIUM-1).
pub fn validate_release_url(url: &str) -> Result<&str> {
    let prefix = format!("https://github.com/{REPO}/releases/download/");
    let lower = url.to_ascii_lowercase();
    anyhow::ensure!(
        url.starts_with(&prefix)
            && url.len() > prefix.len()
            && !url.chars().any(|c| c.is_control() || c.is_whitespace())
            && !url.contains("..")
            && !lower.contains("%2e")
            && !url.contains('\\')
            && !url.contains('@')
            && !url.contains('?')
            && !url.contains('#'),
        "refusing release URL outside {prefix}: {url:?}"
    );
    Ok(url)
}

/// Validates a `URL:` field inside a `.zsync` control file: permits only a single safe relative
/// filename (resolved against the HTTPS `zsync_url` directory) or a full `https://github.com/ios-linux/darwinkit/releases/download/` URL.
pub fn validate_zsync_target_url(target_url: &str) -> Result<()> {
    let trimmed = target_url.trim();
    anyhow::ensure!(!trimmed.is_empty(), "empty zsync target URL");
    if trimmed.contains("://") {
        validate_release_url(trimmed)?;
        return Ok(());
    }
    let lower = trimmed.to_ascii_lowercase();
    anyhow::ensure!(
        !trimmed.starts_with('/')
            && !trimmed.starts_with('.')
            && !trimmed.contains('/')
            && !trimmed.contains('\\')
            && !trimmed.contains("..")
            && !lower.contains("%2e")
            && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            && !trimmed.contains('?')
            && !trimmed.contains('#'),
        "unsafe relative URL in .zsync control file: {trimmed:?}"
    );
    Ok(())
}

/// Validates a 64-character lowercase hex SHA-256 digest.
fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates that a GitHub release asset name is a single safe AppImage filename (no path separators,
/// no `..`, no hidden leading dot, ASCII safe characters only).
pub fn validate_asset_name(name: &str) -> Result<&str> {
    anyhow::ensure!(
        !name.is_empty()
            && !name.starts_with('.')
            && name.ends_with("-x86_64.AppImage")
            && !name.contains("..")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "unsafe release asset name: {name:?}"
    );
    let mut comps = Path::new(name).components();
    anyhow::ensure!(
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none(),
        "release asset name is not a single filename: {name:?}"
    );
    Ok(name)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Release {
    /// "v1.2.7"
    pub tag: String,
    pub url: String,
    pub prerelease: bool,
    /// the x86_64 AppImage asset
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    pub sums_url: Option<String>,
    /// atomic `release-manifest.json` asset URL (Wave P / E18)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
    /// `.zsync` delta control file URL for compact incremental AppImage updates
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zsync_url: Option<String>,
    /// Expected SHA-256 digest if already resolved from `release-manifest.json`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
}

/// Atomic `release-manifest.json` (schema v1) emitted by `engine/build/release/release-manifest.py`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub repo: String,
    pub tag: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub artifacts: BTreeMap<String, ManifestArtifact>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ManifestArtifact {
    pub filename: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub kind: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub url: String,
    #[serde(default)]
    pub zsync_url: Option<String>,
}

/// Parsed `.zsync` delta header metadata (`Filename`, `Length`, `Blocksize`, `SHA-1`, `URL`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ZsyncMeta {
    pub filename: String,
    pub length: u64,
    pub blocksize: u64,
    pub sha1: Option<String>,
    pub url: Option<String>,
}

/// Parses the ASCII header lines at the top of a `.zsync` control file (before the blank line
/// separating headers from binary rolling-checksum blocks).
pub fn parse_zsync_meta(header: &str) -> Option<ZsyncMeta> {
    let mut filename = None;
    let mut length = None;
    let mut blocksize = None;
    let mut sha1 = None;
    let mut url = None;
    for line in header.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        let Some((k, v)) = trimmed.split_once(':') else { continue };
        let val = v.trim();
        match k.trim() {
            "Filename" => filename = Some(val.to_string()),
            "Length" => length = val.parse::<u64>().ok(),
            "Blocksize" => blocksize = val.parse::<u64>().ok(),
            "SHA-1" => sha1 = Some(val.to_string()),
            "URL" => url = Some(val.to_string()),
            _ => {}
        }
    }
    Some(ZsyncMeta {
        filename: filename?,
        length: length?,
        blocksize: blocksize?,
        sha1,
        url,
    })
}

/// Extracts and validates the expected SHA-256 for `asset_name` from a `release-manifest.json` payload,
/// strictly verifying `manifest.repo == REPO` (`ios-linux/darwinkit`) and schema version.
pub fn verify_manifest_sha256(manifest_json: &str, asset_name: &str) -> Result<(String, Option<u64>, Option<String>)> {
    let m: ReleaseManifest = serde_json::from_str(manifest_json).context("parsing release-manifest.json")?;
    anyhow::ensure!(m.schema_version == 1, "unsupported release-manifest schema_version {}", m.schema_version);
    anyhow::ensure!(m.repo == REPO, "release-manifest repo {:?} does not match {REPO:?}", m.repo);
    let art = m
        .artifacts
        .values()
        .find(|a| a.filename == asset_name)
        .with_context(|| format!("release-manifest.json does not list {asset_name:?}"))?;
    let sha = art.sha256.trim().to_ascii_lowercase();
    anyhow::ensure!(is_valid_sha256(&sha), "invalid sha256 in release-manifest.json: {sha:?}");
    validate_release_url(&art.url)?;
    if let Some(z) = &art.zsync_url {
        validate_release_url(z)?;
    }
    Ok((sha, Some(art.size_bytes), art.zsync_url.clone()))
}

/// Extracts the expected SHA-256 for `asset_name` from a `SHA256SUMS` file.
pub fn parse_sha256sums(sums_text: &str, asset_name: &str) -> Result<String> {
    let want = sums_text
        .lines()
        .find_map(|l| {
            let (h, n) = l.split_once("  ").or_else(|| l.split_once(" *"))?;
            (n.trim() == asset_name).then(|| h.trim().to_ascii_lowercase())
        })
        .with_context(|| format!("SHA256SUMS doesn't list {asset_name:?}"))?;
    anyhow::ensure!(is_valid_sha256(&want), "malformed SHA-256 in SHA256SUMS for {asset_name:?}");
    Ok(want)
}

/// The running AppImage file ($APPIMAGE, set by the AppImage runtime); None in a checkout.
pub fn running_appimage() -> Option<PathBuf> {
    crate::setup::appimage()?;
    std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file())
}

/// "0.1.0-pre4" / "v0.1.0" -> sortable: (major, minor, patch, pre) with a final release after all its pre-releases.
/// git-describe suffixes ("-3-gabc1234") count as that version.
pub fn version_key(v: &str) -> Option<(u32, u32, u32, u32)> {
    let v = v.trim().trim_start_matches('v');
    let (core, rest) = v.split_once('-').map(|(a, b)| (a, Some(b))).unwrap_or((v, None));
    let n: Vec<u32> = core.split('.').map(|x| x.parse::<u32>().ok()).collect::<Option<_>>()?;
    let (a, b, c) = match n[..] {
        [a, b] => (a, b, 0),
        [a, b, c] => (a, b, c),
        _ => return None,
    };
    let pre = match rest {
        Some(r) if r.starts_with("pre") => r[3..].split(|ch: char| !ch.is_ascii_digit()).next()?.parse().ok()?,
        _ => u32::MAX,
    };
    Some((a, b, c, pre))
}

fn curl_json(url: &str) -> Result<serde_json::Value> {
    let out = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "15", "--max-time", "20", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: x86sim-launcher", url])
        .stdin(Stdio::null())
        .output()
        .context("running curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// Release channels: "stable" (full releases only) or "pre" (pre-releases too). "" or "auto": the channel of the running
/// version (a pre-release build follows pre-releases).
pub fn effective_channel(ch: &str) -> &'static str {
    match ch {
        "stable" => "stable",
        "pre" => "pre",
        _ if version_key(&crate::setup::version()).is_some_and(|k| k.3 != u32::MAX) => "pre",
        _ => "stable",
    }
}

/// The newest published release with an AppImage on a channel (drafts skipped; "stable" skips pre-releases).
pub fn latest(channel: &str) -> Result<Option<Release>> {
    let stable_only = effective_channel(channel) == "stable";
    let v = curl_json(&format!("https://api.github.com/repos/{REPO}/releases?per_page=20"))?;
    let mut best: Option<(Release, (u32, u32, u32, u32))> = None;
    for r in v.as_array().into_iter().flatten() {
        if r["draft"].as_bool().unwrap_or(false) || (stable_only && r["prerelease"].as_bool().unwrap_or(false)) {
            continue;
        }
        let tag = r["tag_name"].as_str().unwrap_or("").to_string();
        let Some(k) = version_key(&tag) else { continue };
        let assets = r["assets"].as_array().map(Vec::as_slice).unwrap_or_default();
        let Some(a) = assets.iter().find(|a| a["name"].as_str().is_some_and(|n| validate_asset_name(n).is_ok())) else { continue };
        let asset_name = a["name"].as_str().unwrap_or("").to_string();
        let sums = assets.iter().find(|a| a["name"] == "SHA256SUMS").and_then(|a| a["browser_download_url"].as_str()).map(String::from);
        let manifest_url = assets.iter().find(|a| a["name"] == "release-manifest.json").and_then(|a| a["browser_download_url"].as_str()).map(String::from);
        let zsync_name = format!("{asset_name}.zsync");
        let zsync_url = assets.iter().find(|a| a["name"].as_str() == Some(zsync_name.as_str())).and_then(|a| a["browser_download_url"].as_str()).map(String::from);
        let rel = Release {
            tag,
            url: r["html_url"].as_str().unwrap_or("").into(),
            prerelease: r["prerelease"].as_bool().unwrap_or(false),
            asset_name,
            asset_url: a["browser_download_url"].as_str().unwrap_or("").into(),
            asset_size: a["size"].as_u64().unwrap_or(0),
            sums_url: sums,
            manifest_url,
            zsync_url,
            asset_sha256: None,
        };
        if best.as_ref().is_none_or(|b| k > b.1) {
            best = Some((rel, k));
        }
    }
    Ok(best.map(|b| b.0))
}

/// A release on the channel newer than the running version, if any. (Moving from a pre-release to the stable channel
/// waits for a full release newer than it: no downgrades.)
pub fn check(channel: &str) -> Result<Option<Release>> {
    let cur = crate::setup::version();
    let Some(ck) = version_key(&cur) else { return Ok(None) };
    Ok(latest(channel)?.filter(|r| version_key(&r.tag).is_some_and(|k| k > ck)))
}

fn curl_text(url: &str) -> Result<String> {
    validate_release_url(url)?;
    let out = Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "15", "--max-time", "30", "-H", "User-Agent: x86sim-launcher", url])
        .stdin(Stdio::null())
        .output()
        .context("running curl")?;
    anyhow::ensure!(out.status.success(), "couldn't fetch {url}");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Pre-fetches the first 4 KiB of a `.zsync` control file over HTTPS-only and validates that its
/// embedded `URL:` header cannot downgrade to `http://` or redirect outside `ios-linux/darwinkit`.
fn verify_zsync_control_https(zsync_url: &str) -> Result<ZsyncMeta> {
    validate_release_url(zsync_url)?;
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--proto", "=https",
            "--proto-redir", "=https",
            "--connect-timeout", "15",
            "--max-time", "20",
            "--range", "0-4095",
            "-H", "User-Agent: x86sim-launcher",
            "--",
            zsync_url,
        ])
        .stdin(Stdio::null())
        .output()
        .context("fetching .zsync header")?;
    anyhow::ensure!(out.status.success(), "couldn't fetch .zsync header from {zsync_url}");
    let text = String::from_utf8_lossy(&out.stdout);
    let meta = parse_zsync_meta(&text).context("invalid .zsync header")?;
    if let Some(target_url) = &meta.url {
        validate_zsync_target_url(target_url)?;
    }
    Ok(meta)
}

/// Attempts an incremental `.zsync` delta download seeded from `target` into `part` when `zsync`
/// is installed on PATH. Pre-verifies HTTPS-only `.zsync` headers, passes `--` before the URL,
/// enforces a bounded 180s timeout, reports progress into `done`, and cleans up `<part>` and
/// `<part>.part` on failure (MEDIUM-3).
fn try_zsync_download(zsync_url: &str, seed_target: &Path, part: &Path, done: &Arc<AtomicU64>) -> bool {
    if !seed_target.is_file() || verify_zsync_control_https(zsync_url).is_err() {
        return false;
    }
    let zsync_part = PathBuf::from(format!("{}.part", part.display()));
    let _ = std::fs::remove_file(&zsync_part);
    let mut child = match Command::new("zsync")
        .arg("-i")
        .arg(seed_target)
        .arg("-o")
        .arg(part)
        .arg("--")
        .arg(zsync_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let ok = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.success() && std::fs::metadata(part).is_ok_and(|m| m.len() > 0),
            Ok(None) => {
                let sz = std::fs::metadata(part)
                    .or_else(|_| std::fs::metadata(&zsync_part))
                    .map(|m| m.len())
                    .unwrap_or(0);
                done.store(sz, Ordering::Relaxed);
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    if !ok {
        let _ = std::fs::remove_file(part);
        let _ = std::fs::remove_file(&zsync_part);
    }
    ok
}

/// Downloads the release's AppImage next to `target` (using `.zsync` delta when available, with
/// automatic `curl` fallback), verifies its SHA-256 against `SHA256SUMS` and `release-manifest.json`,
/// and atomically renames it over `target`. `done` gets the bytes written so far (for progress).
pub fn install(rel: &Release, target: &Path, done: Arc<AtomicU64>) -> Result<PathBuf> {
    let asset_name = validate_asset_name(&rel.asset_name)?;
    validate_release_url(&rel.asset_url)?;
    anyhow::ensure!(
        rel.sums_url.is_some() || rel.manifest_url.is_some(),
        "the release has neither SHA256SUMS nor release-manifest.json"
    );
    if let Some(sums_url) = rel.sums_url.as_deref() {
        validate_release_url(sums_url)?;
    }
    if let Some(manifest_url) = rel.manifest_url.as_deref() {
        validate_release_url(manifest_url)?;
    }
    let dir = target.parent().context("AppImage path has no folder")?;
    let part = dir.join(format!(".{asset_name}.part"));
    let _ = std::fs::remove_file(&part);

    let used_zsync = rel
        .zsync_url
        .as_deref()
        .is_some_and(|z| try_zsync_download(z, target, &part, &done));
    if !used_zsync {
        let mut child = Command::new("curl")
            .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-H", "User-Agent: x86sim-launcher", "-o"])
            .arg(&part)
            .arg(&rel.asset_url)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("running curl")?;
        let stderr_handle = child.stderr.take().map(|mut s| {
            std::thread::spawn(move || {
                let mut e = String::new();
                let _ = std::io::Read::read_to_string(&mut s, &mut e);
                e
            })
        });
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            done.store(std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(250));
        };
        let stderr_text = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
        if !status.success() {
            let _ = std::fs::remove_file(&part);
            bail!("download failed: {}", stderr_text.trim());
        }
    }
    done.store(std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0), Ordering::Relaxed);
    // Cryptographic verification: verify SHA-256 against SHA256SUMS and/or release-manifest.json
    // (cross-checking both when both are published; refuse any mismatch).
    let check = (|| -> Result<()> {
        let got = crate::ocr::sha256_file(&part)?;
        let mut verified_any = false;
        if let Some(sums_url) = rel.sums_url.as_deref() {
            let sums = curl_text(sums_url)?;
            let want = parse_sha256sums(&sums, asset_name)?;
            anyhow::ensure!(got == want, "SHA256SUMS mismatch (got {got}, expected {want})");
            verified_any = true;
        }
        if let Some(manifest_url) = rel.manifest_url.as_deref() {
            let mtxt = curl_text(manifest_url)?;
            let (want, want_size, _) = verify_manifest_sha256(&mtxt, asset_name)?;
            anyhow::ensure!(got == want, "release-manifest.json checksum mismatch (got {got}, expected {want})");
            if let Some(sz) = want_size {
                let got_sz = std::fs::metadata(&part)?.len();
                anyhow::ensure!(got_sz == sz, "release-manifest.json size mismatch (got {got_sz}, expected {sz})");
            }
            verified_any = true;
        }
        anyhow::ensure!(verified_any, "no checksum source verified");
        Ok(())
    })();
    if let Err(e) = check {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))?;
    // the file keeps its name when it is version-less ("darwinkit.AppImage" / "x86sim.AppImage"); a versioned name follows the release
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let stem = name
        .trim_start_matches("darwinkit-")
        .trim_start_matches("x86sim-")
        .trim_end_matches("-x86_64.AppImage");
    let dest = if version_key(stem).is_some() { dir.join(asset_name) } else { target.to_path_buf() };
    std::fs::rename(&part, &dest).with_context(|| format!("replacing {}", dest.display()))?;
    if dest != target {
        let _ = std::fs::remove_file(target);
    }
    // the app menu's entry runs a link to the AppImage: it follows the new name (desktop.rs)
    crate::desktop::follow(&dest);
    Ok(dest)
}

/// Starts the given AppImage detached (the caller then quits).
pub fn relaunch(app: &Path) -> Result<()> {
    Command::new(app).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().with_context(|| format!("starting {}", app.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order() {
        assert!(version_key("v0.1.0-pre4") > version_key("0.1.0-pre2"));
        assert!(version_key("v0.1.0") > version_key("0.1.0-pre9"));
        assert!(version_key("v0.2.0-pre1") > version_key("0.1.0"));
        assert_eq!(version_key("0.1.0-pre2-3-gabc1234"), version_key("v0.1.0-pre2"));
        assert_eq!(version_key("0.1.0 (checkout)"), None);
    }

    #[test]
    fn repo_isolated_and_asset_name_traversal_blocked() {
        assert_eq!(REPO, "ios-linux/darwinkit");
        assert_eq!(validate_asset_name("darwinkit-1.2.7-x86_64.AppImage").unwrap(), "darwinkit-1.2.7-x86_64.AppImage");
        for bad in [
            "../evil-x86_64.AppImage",
            "sub/evil-x86_64.AppImage",
            "sub\\evil-x86_64.AppImage",
            ".hidden-x86_64.AppImage",
            "foo..bar-x86_64.AppImage",
            "darwinkit-1.2.7.tar.gz",
            "",
        ] {
            assert!(validate_asset_name(bad).is_err(), "must reject {bad:?}");
        }
        // install() rejects traversal asset_name immediately before invoking curl.
        let bad_rel = Release {
            tag: "v1.2.7".into(),
            url: "https://github.com/ios-linux/darwinkit/releases/tag/v1.2.7".into(),
            prerelease: false,
            asset_name: "../../pwn-x86_64.AppImage".into(),
            asset_url: "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/pwn".into(),
            asset_size: 10,
            sums_url: Some("https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/SHA256SUMS".into()),
            manifest_url: None,
            zsync_url: None,
            asset_sha256: None,
        };
        let err = install(&bad_rel, Path::new("/tmp/darwinkit.AppImage"), Arc::new(AtomicU64::new(0))).unwrap_err();
        assert!(err.to_string().contains("unsafe release asset name"), "{err:#}");
    }

    #[test]
    fn release_url_manifest_and_zsync_parsing() {
        assert!(validate_release_url("https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/darwinkit-1.2.7-x86_64.AppImage").is_ok());
        for bad_url in [
            "https://github.com/x86sim/x86sim/releases/download/v1.2.7/x86sim.AppImage",
            "https://github.com/ios-linux/darwinkit/raw/main/foo",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/../../evil",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/%2e%2e/evil",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a\\b",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a@evil.com",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a?x=1",
            "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a#frag",
            "http://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a",
        ] {
            assert!(validate_release_url(bad_url).is_err(), "must reject {bad_url:?}");
        }
        assert!(validate_zsync_target_url("darwinkit-1.2.7-x86_64.AppImage").is_ok());
        assert!(validate_zsync_target_url("https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/darwinkit-1.2.7-x86_64.AppImage").is_ok());
        for bad_zsync_url in [
            "http://github.com/ios-linux/darwinkit/releases/download/v1.2.7/a.AppImage",
            "https://evil.example.com/a.AppImage",
            "../escape.AppImage",
            "/etc/passwd",
            "sub/path.AppImage",
        ] {
            assert!(validate_zsync_target_url(bad_zsync_url).is_err(), "must reject zsync target {bad_zsync_url:?}");
        }

        let sha = "a".repeat(64);
        let manifest = serde_json::json!({
            "schema_version": 1,
            "repo": "ios-linux/darwinkit",
            "tag": "v1.2.7",
            "version": "1.2.7",
            "artifacts": {
                "linux-x86_64-appimage": {
                    "filename": "darwinkit-1.2.7-x86_64.AppImage",
                    "platform": "linux-x86_64",
                    "kind": "appimage",
                    "size_bytes": 12345678,
                    "sha256": sha,
                    "url": "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/darwinkit-1.2.7-x86_64.AppImage",
                    "zsync_url": "https://github.com/ios-linux/darwinkit/releases/download/v1.2.7/darwinkit-1.2.7-x86_64.AppImage.zsync"
                }
            }
        })
        .to_string();
        let (got_sha, got_sz, got_zsync) = verify_manifest_sha256(&manifest, "darwinkit-1.2.7-x86_64.AppImage").unwrap();
        assert_eq!(got_sha, sha);
        assert_eq!(got_sz, Some(12345678));
        assert!(got_zsync.unwrap().ends_with(".zsync"));

        // Foreign repo manifest must be rejected cleanly.
        let evil_manifest = manifest.replace("ios-linux/darwinkit", "evil/darwinkit");
        assert!(verify_manifest_sha256(&evil_manifest, "darwinkit-1.2.7-x86_64.AppImage").is_err());

        // SHA256SUMS parsing handles both text (`  `) and binary (` *`) modes.
        let sums = format!("{sha}  darwinkit-1.2.7-x86_64.AppImage\n");
        assert_eq!(parse_sha256sums(&sums, "darwinkit-1.2.7-x86_64.AppImage").unwrap(), sha);
        assert!(parse_sha256sums(&sums, "missing.AppImage").is_err());

        // .zsync header parser extracts delta metadata cleanly.
        let zhdr = "zsync: 0.6.2\nFilename: darwinkit-1.2.7-x86_64.AppImage\nBlocksize: 131072\nLength: 131072000\nHash-Lengths: 2,2,5\nURL: darwinkit-1.2.7-x86_64.AppImage\nSHA-1: 0123456789abcdef0123456789abcdef01234567\n\nBINARY";
        let meta = parse_zsync_meta(zhdr).unwrap();
        assert_eq!(meta.filename, "darwinkit-1.2.7-x86_64.AppImage");
        assert_eq!(meta.blocksize, 131072);
        assert_eq!(meta.length, 131072000);
        assert_eq!(meta.sha1.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
    }
}
