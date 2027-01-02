//! Swift 6 Explicit Modules and gated private relocatable LLVM CAS support for `xcbuild`.
//!
//! Probes `swiftc -help-hidden` once per toolchain fingerprint (cached in memory and on disk),
//! fails open cleanly to standard builds when unsupported, canonicalizes SDK, toolchain, bridging
//! headers, and `OpenAppleMacrosServer` paths via `-scanner-prefix-map-paths`, and gates
//! `-cas-path` strictly to private local directories (never uploading/redistributing Apple SDK
//! modules).
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

/// Detected Swift 6 explicit-module and CAS capabilities for one `swiftc` toolchain binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToolchainCapabilities {
    pub explicit_module_build: bool,
    pub cas_path: bool,
    pub cache_compile_job: bool,
    pub scanner_prefix_map_paths: bool,
    pub fingerprint: String,
}

impl ToolchainCapabilities {
    pub fn unsupported(fingerprint: String) -> Self {
        Self {
            explicit_module_build: false,
            cas_path: false,
            cache_compile_job: false,
            scanner_prefix_map_paths: false,
            fingerprint,
        }
    }

    pub fn supports_private_relocatable_cas(&self) -> bool {
        self.explicit_module_build && self.cas_path && self.cache_compile_job
    }
}

/// Real host paths mapped to deterministic virtual prefixes for `-scanner-prefix-map-paths`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrefixMapPaths {
    pub sdk_root: Option<String>,
    pub toolchain_root: Option<String>,
    pub bridging_header_dir: Option<String>,
    pub macro_plugin_dir: Option<String>,
    pub src_root: Option<String>,
}

impl PrefixMapPaths {
    pub fn mappings(&self) -> Vec<(String, &'static str)> {
        let candidates = [
            (self.sdk_root.as_deref(), "/^sdk"),
            (self.toolchain_root.as_deref(), "/^tc"),
            (self.bridging_header_dir.as_deref(), "/^bridge"),
            (self.macro_plugin_dir.as_deref(), "/^macros"),
            (self.src_root.as_deref(), "/^src"),
        ];
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (raw, virt) in candidates {
            let Some(raw) = raw else { continue };
            let norm = normalize_map_path(raw);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                out.push((norm, virt));
            }
        }
        out
    }
}

/// Effective explicit-module and private CAS configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CasConfig {
    pub explicit_modules: bool,
    pub cas_dir: Option<String>,
}

impl CasConfig {
    pub fn from_env_and_settings(
        explicit_setting: bool,
        cas_dir_setting: Option<&str>,
    ) -> Self {
        let env_explicit = parse_truthy(std::env::var("DARWINKIT_SWIFT_EXPLICIT_MODULES").ok().as_deref());
        let env_cas = std::env::var("DARWINKIT_SWIFT_CAS_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let setting_cas = cas_dir_setting
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        Self {
            explicit_modules: explicit_setting || env_explicit,
            cas_dir: setting_cas.or(env_cas),
        }
    }
}

fn parse_truthy(raw: Option<&str>) -> bool {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

static PROBE_MEM_CACHE: LazyLock<Mutex<HashMap<String, ToolchainCapabilities>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Normalizes a filesystem path to forward slashes without trailing slash (preserving root `/`)
/// and strips Windows verbatim `\\?\` prefixes.
pub fn normalize_map_path(raw: &str) -> String {
    let stripped = crate::strip_win_verbatim_str(raw.trim());
    let mut s = stripped.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn contains_flag(flag: &str, text: &str) -> bool {
    let bytes = text.as_bytes();
    let fbytes = flag.as_bytes();
    if fbytes.is_empty() || bytes.len() < fbytes.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = text[start..].find(flag) {
        let idx = start + rel;
        let end = idx + fbytes.len();
        let leading_ok = idx == 0
            || matches!(
                bytes[idx - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'(' | b'['
            );
        let trailing_ok = end == bytes.len()
            || matches!(
                bytes[end],
                b' ' | b'\t' | b'\n' | b'\r' | b'=' | b'<' | b',' | b')' | b']'
            );
        if leading_ok && trailing_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Parses `swiftc -help-hidden` output on strict option-name boundaries.
pub fn parse_help_hidden(output: &str, fingerprint: String) -> ToolchainCapabilities {
    ToolchainCapabilities {
        explicit_module_build: contains_flag("-explicit-module-build", output),
        cas_path: contains_flag("-cas-path", output),
        cache_compile_job: contains_flag("-cache-compile-job", output),
        scanner_prefix_map_paths: contains_flag("-scanner-prefix-map-paths", output),
        fingerprint,
    }
}

/// Computes a deterministic SHA-256 fingerprint for a `swiftc` executable (canonical path + size + mtime).
pub fn compute_fingerprint(swiftc: &Path, version_hint: Option<&str>) -> String {
    let canonical = std::fs::canonicalize(swiftc).unwrap_or_else(|_| swiftc.to_path_buf());
    let norm = normalize_map_path(&canonical.to_string_lossy());
    let (size, mtime) = std::fs::metadata(&canonical)
        .map(|m| {
            let secs = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u64, |d| d.as_secs());
            (m.len(), secs)
        })
        .unwrap_or((0, 0));
    let mut h = Sha256::new();
    h.update(norm.as_bytes());
    h.update(b"|");
    h.update(size.to_string().as_bytes());
    h.update(b"|");
    h.update(mtime.to_string().as_bytes());
    h.update(b"|");
    h.update(version_hint.unwrap_or("").as_bytes());
    crate::hex(&h.finalize())
}

fn default_probe_cache_path() -> PathBuf {
    crate::dev::xdg("XDG_CACHE_HOME", ".cache").join("darwinkit/swiftc-cas-probe-v1.json")
}

/// Probes `swiftc -help-hidden` once per toolchain fingerprint (with memory + disk caching).
/// Fails open cleanly to `ToolchainCapabilities::unsupported(...)` when probing fails.
pub fn probe_toolchain(swiftc: &Path) -> ToolchainCapabilities {
    probe_toolchain_with_cache(swiftc, &default_probe_cache_path(), None)
}

pub fn probe_toolchain_with_cache(
    swiftc: &Path,
    cache_path: &Path,
    version_hint: Option<&str>,
) -> ToolchainCapabilities {
    let fp = compute_fingerprint(swiftc, version_hint);
    if let Ok(guard) = PROBE_MEM_CACHE.lock() {
        if let Some(hit) = guard.get(&fp) {
            return hit.clone();
        }
    }
    if let Ok(bytes) = std::fs::read(cache_path) {
        if let Ok(disk_map) = serde_json::from_slice::<HashMap<String, ToolchainCapabilities>>(&bytes)
        {
            if let Some(hit) = disk_map.get(&fp) {
                if let Ok(mut guard) = PROBE_MEM_CACHE.lock() {
                    guard.insert(fp, hit.clone());
                }
                return hit.clone();
            }
        }
    }

    let caps = match Command::new(swiftc)
        .arg("-help-hidden")
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            parse_help_hidden(&combined, fp.clone())
        }
        _ => ToolchainCapabilities::unsupported(fp.clone()),
    };

    if let Ok(mut guard) = PROBE_MEM_CACHE.lock() {
        guard.insert(fp.clone(), caps.clone());
    }
    persist_probe_cache(cache_path, &fp, &caps);
    caps
}

fn persist_probe_cache(cache_path: &Path, fp: &str, caps: &ToolchainCapabilities) {
    let mut disk_map: HashMap<String, ToolchainCapabilities> = std::fs::read(cache_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    disk_map.insert(fp.to_string(), caps.clone());
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(&disk_map) {
        let tmp = cache_path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, cache_path).is_err() {
            #[cfg(windows)]
            {
                let _ = std::fs::remove_file(cache_path);
                if std::fs::rename(&tmp, cache_path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
            #[cfg(not(windows))]
            {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

fn lexical_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolves symlinks on the deepest existing ancestor of `path` and re-appends any non-existent
/// lexical tail components, ensuring consistent path comparisons across symlinked directories.
fn canonicalize_with_ancestor(path: &Path) -> PathBuf {
    let cleaned = lexical_clean(path);
    let mut cur = cleaned.as_path();
    let mut tail = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            let mut out = real;
            for comp in tail.into_iter().rev() {
                out.push(comp);
            }
            return lexical_clean(&out);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) if parent != cur => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return cleaned,
        }
    }
}

/// Validates and initializes a strictly local, private CAS directory outside `src_root`.
/// Rejects remote URLs, public-upload mode, and paths inside the repository source tree so
/// proprietary Apple SDK modules are never uploaded, committed, or redistributed.
pub fn validate_private_cas_dir(
    raw: &str,
    src_root: Option<&Path>,
    public_upload: bool,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || public_upload {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("s3://")
        || lower.starts_with("gs://")
        || lower.starts_with("file://")
    {
        return None;
    }
    let cas_path = PathBuf::from(trimmed);
    let raw_abs = if cas_path.is_absolute() {
        cas_path
    } else {
        std::env::current_dir().ok()?.join(cas_path)
    };
    let abs_cas = canonicalize_with_ancestor(&raw_abs);
    let norm_cas = normalize_map_path(&abs_cas.to_string_lossy());
    let abs_src = src_root.map(|src| {
        let src_abs = if src.is_absolute() {
            src.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(src))
                .unwrap_or_else(|_| src.to_path_buf())
        };
        canonicalize_with_ancestor(&src_abs)
    });
    if let Some(ref resolved_src) = abs_src {
        let norm_src = normalize_map_path(&resolved_src.to_string_lossy());
        #[cfg(windows)]
        let (cas_cmp, src_cmp) = (norm_cas.to_ascii_lowercase(), norm_src.to_ascii_lowercase());
        #[cfg(not(windows))]
        let (cas_cmp, src_cmp) = (norm_cas.clone(), norm_src);
        if !src_cmp.is_empty() && (cas_cmp == src_cmp || cas_cmp.starts_with(&format!("{src_cmp}/")))
        {
            return None;
        }
    }
    std::fs::create_dir_all(&abs_cas).ok()?;
    let final_cas = std::fs::canonicalize(&abs_cas).unwrap_or(abs_cas);
    let final_norm_cas = normalize_map_path(&final_cas.to_string_lossy());
    if let Some(ref resolved_src) = abs_src {
        let norm_src = normalize_map_path(&resolved_src.to_string_lossy());
        #[cfg(windows)]
        let (cas_cmp, src_cmp) = (
            final_norm_cas.to_ascii_lowercase(),
            norm_src.to_ascii_lowercase(),
        );
        #[cfg(not(windows))]
        let (cas_cmp, src_cmp) = (final_norm_cas.clone(), norm_src);
        if !src_cmp.is_empty() && (cas_cmp == src_cmp || cas_cmp.starts_with(&format!("{src_cmp}/")))
        {
            return None;
        }
    }
    let gitignore = final_cas.join(".gitignore");
    if !gitignore.exists() {
        let _ = std::fs::write(&gitignore, "*\n");
    }
    let marker = final_cas.join(".darwinkit-private-cas");
    if !marker.exists() {
        let _ = std::fs::write(&marker, "private-local-only=1\n");
    }
    Some(final_norm_cas)
}

/// Builds explicit-module, scanner-prefix-map, and private CAS flags for `swiftc`.
/// Fails open cleanly to an empty `Vec` whenever disabled or unsupported by the toolchain.
pub fn swift_flags(
    cfg: &CasConfig,
    caps: &ToolchainCapabilities,
    paths: &PrefixMapPaths,
    src_root: Option<&Path>,
) -> Vec<String> {
    if !cfg.explicit_modules || !caps.explicit_module_build {
        return Vec::new();
    }
    let mut flags = vec!["-explicit-module-build".to_string()];
    if caps.scanner_prefix_map_paths {
        for (real, virt) in paths.mappings() {
            flags.push("-scanner-prefix-map-paths".to_string());
            flags.push(real);
            flags.push(virt.to_string());
        }
    }
    let public_upload = parse_truthy(std::env::var("DARWINKIT_PUBLIC_UPLOAD").ok().as_deref());
    if let Some(raw_cas) = cfg.cas_dir.as_deref() {
        if caps.supports_private_relocatable_cas() {
            if let Some(validated) = validate_private_cas_dir(raw_cas, src_root, public_upload) {
                flags.push("-cache-compile-job".to_string());
                flags.push("-cas-path".to_string());
                flags.push(validated);
            }
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_tmp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "darwinkit-cas-test-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_help_hidden_detects_exact_flags_only() {
        let full = "  -explicit-module-build  Enable explicit modules\n\
                    -cas-path <dir>         CAS directory\n\
                    -cache-compile-job      Cache compile jobs\n\
                    -scanner-prefix-map-paths <old> <new>\n";
        let caps = parse_help_hidden(full, "fp1".into());
        assert!(caps.explicit_module_build);
        assert!(caps.cas_path);
        assert!(caps.cache_compile_job);
        assert!(caps.scanner_prefix_map_paths);
        assert!(caps.supports_private_relocatable_cas());

        let partial = "  -explicit-module-build\n  -cas-path-old\n  -my-cache-compile-job\n";
        let caps2 = parse_help_hidden(partial, "fp2".into());
        assert!(caps2.explicit_module_build);
        assert!(!caps2.cas_path);
        assert!(!caps2.cache_compile_job);
        assert!(!caps2.scanner_prefix_map_paths);
        assert!(!caps2.supports_private_relocatable_cas());
    }

    #[test]
    fn swift_flags_fail_open_and_emit_prefix_maps_plus_private_cas() {
        let root = unique_tmp("flags");
        let src_root = root.join("app-src");
        let cas_dir = root.join("private-cas");
        std::fs::create_dir_all(&src_root).unwrap();

        let paths = PrefixMapPaths {
            sdk_root: Some(r"C:\sdks\iPhoneSimulator.sdk\".into()),
            toolchain_root: Some("/usr/share/swift/usr/".into()),
            bridging_header_dir: Some("/work/App/Bridging".into()),
            macro_plugin_dir: Some("/opt/darwin/OpenAppleMacros".into()),
            src_root: Some(src_root.to_string_lossy().into_owned()),
        };
        let cfg = CasConfig {
            explicit_modules: true,
            cas_dir: Some(cas_dir.to_string_lossy().into_owned()),
        };

        // Unsupported toolchain fails open to empty flags.
        let unsupported = ToolchainCapabilities::unsupported("old".into());
        assert!(swift_flags(&cfg, &unsupported, &paths, Some(&src_root)).is_empty());

        // Full toolchain emits explicit-module-build, canonicalized prefix maps, and private CAS.
        let full = ToolchainCapabilities {
            explicit_module_build: true,
            cas_path: true,
            cache_compile_job: true,
            scanner_prefix_map_paths: true,
            fingerprint: "swift-6.4.2".into(),
        };
        let flags = swift_flags(&cfg, &full, &paths, Some(&src_root));
        assert!(flags.contains(&"-explicit-module-build".to_string()));
        assert!(flags
            .windows(3)
            .any(|w| w == ["-scanner-prefix-map-paths", "C:/sdks/iPhoneSimulator.sdk", "/^sdk"]));
        assert!(flags
            .windows(3)
            .any(|w| w == ["-scanner-prefix-map-paths", "/usr/share/swift/usr", "/^tc"]));
        assert!(flags
            .windows(3)
            .any(|w| w == ["-scanner-prefix-map-paths", "/work/App/Bridging", "/^bridge"]));
        assert!(flags
            .windows(3)
            .any(|w| w == ["-scanner-prefix-map-paths", "/opt/darwin/OpenAppleMacros", "/^macros"]));
        assert!(!flags.contains(&"C:/sdks/iPhoneSimulator.sdk=/^sdk".to_string()));
        assert!(flags.contains(&"-cache-compile-job".to_string()));
        assert!(flags.contains(&"-cas-path".to_string()));
        assert!(cas_dir.join(".gitignore").is_file());
        assert!(cas_dir.join(".darwinkit-private-cas").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn private_cas_rejects_remote_urls_public_upload_and_src_tree() {
        let root = unique_tmp("guard");
        let src_root = root.join("repo");
        let inside = src_root.join("cas");
        let outside = root.join("cas-ok");
        std::fs::create_dir_all(&src_root).unwrap();

        assert!(validate_private_cas_dir("https://remote/cas", Some(&src_root), false).is_none());
        assert!(validate_private_cas_dir("s3://bucket/cas", Some(&src_root), false).is_none());
        assert!(validate_private_cas_dir(&inside.to_string_lossy(), Some(&src_root), false).is_none());
        assert!(validate_private_cas_dir(&outside.to_string_lossy(), Some(&src_root), true).is_none());
        assert!(validate_private_cas_dir(&outside.to_string_lossy(), Some(&src_root), false).is_some());

        #[cfg(unix)]
        {
            let link_to_repo = root.join("symlink-to-repo");
            std::os::unix::fs::symlink(&src_root, &link_to_repo).unwrap();
            assert!(
                validate_private_cas_dir(&link_to_repo.to_string_lossy(), Some(&src_root), false)
                    .is_none()
            );
            assert!(validate_private_cas_dir(
                &link_to_repo.join("nested-cas").to_string_lossy(),
                Some(&src_root),
                false
            )
            .is_none());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_toolchain_caches_on_disk_and_fails_open() {
        let root = unique_tmp("probe");
        let cache_file = root.join("probe.json");
        let missing = root.join("no-such-swiftc");
        let caps = probe_toolchain_with_cache(&missing, &cache_file, Some("missing-v1"));
        assert!(!caps.explicit_module_build);
        assert!(cache_file.is_file());

        // Pre-populate disk cache for a fake binary and confirm cached capabilities are returned.
        let fake = root.join("fake-swiftc");
        std::fs::write(&fake, b"fake").unwrap();
        let fp = compute_fingerprint(&fake, Some("seeded-6.4.2"));
        let seeded = ToolchainCapabilities {
            explicit_module_build: true,
            cas_path: true,
            cache_compile_job: true,
            scanner_prefix_map_paths: true,
            fingerprint: fp.clone(),
        };
        let mut map = HashMap::new();
        map.insert(fp, seeded.clone());
        std::fs::write(&cache_file, serde_json::to_vec(&map).unwrap()).unwrap();
        let loaded = probe_toolchain_with_cache(&fake, &cache_file, Some("seeded-6.4.2"));
        assert_eq!(loaded, seeded);

        let _ = std::fs::remove_dir_all(&root);
    }
}
