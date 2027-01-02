//! Wave P Boot Acceleration (E8 / FEAT-P-BOOT):
//! - EROFS `RuntimeRoot` detection, superblock verification, and read-only mount/unmount with graceful fallback.
//! - Canonical `/var/x86sim/device/data` bind-mount layout eliminating `repath.rs` and `lsd` rebuilds on clones.
//! - Single-userns unprivileged OverlayFS golden clones (`<50ms` clone over pre-booted golden `lowerdir`,
//!   mounted in the SAME user+mount namespace as `mldr` to avoid Ubuntu 24.04 AppArmor nested-userns and
//!   CVE-2023-0386 failures).
//! - Seam C public helpers for per-class XCTest OverlayFS upperdir resets (`reset_upperdir` /
//!   `reset_app_container_upperdir`) with explicit live-daemon flush metadata.
//! - `cgroup.freeze` Zygote Pool (`<300ms` thaw to ready-to-test, 0% idle CPU, optional `memory.reclaim`,
//!   gated cleanly on cgroups v2 + writable `cgroup.freeze`).
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Canonical internal data path bind-mounted inside Darling's single user+mount namespace so every
/// cloned simulator sees identical `HOME` / `CFFIXED_USER_HOME` / `SIMULATOR_HOST_HOME` paths,
/// preserving `var/db/lsd/*.csstore`, CoreSpotlight, Biome, and SQLite DBs with zero `repath.rs`.
pub const CANONICAL_DATA_MOUNT: &str = "/var/x86sim/device/data";
/// Unprivileged userns fallback mountpoint inside `darling-userns.sh`'s writable `/opt` tree
/// when host `/var` is root-owned and `/var/x86sim/device/data` has not been pre-created.
pub const CANONICAL_DATA_MOUNT_USERNS_FALLBACK: &str = "/opt/x86sim/device/data";

/// Resolves the canonical bind-mount path that will succeed inside `darling-userns.sh`:
/// uses `/var/x86sim/device/data` when it exists or is creatable, falling back cleanly to
/// `/opt/x86sim/device/data` (always writable inside Darling's userns `/opt` bind) on unprivileged
/// hosts without a pre-created `/var/x86sim/device/data` directory.
pub fn resolve_canonical_mount_dir() -> PathBuf {
    let primary = Path::new(CANONICAL_DATA_MOUNT);
    if primary.is_dir() || std::fs::create_dir_all(primary).is_ok() {
        primary.to_path_buf()
    } else {
        PathBuf::from(CANONICAL_DATA_MOUNT_USERNS_FALLBACK)
    }
}

/// Subdirectory under `<device>` holding OverlayFS upper/work layers and mount metadata.
pub const OVERLAY_DIR: &str = "overlay";
pub const OVERLAY_META_FILE: &str = "meta.json";
pub const OVERLAY_MOUNT_ENV: &str = "mount.env";

/// Linux EROFS superblock offset (bytes) and little-endian magic (`EROFS_SUPER_MAGIC_V1`).
pub const EROFS_SUPER_OFFSET: u64 = 1024;
pub const EROFS_SUPER_MAGIC_V1: u32 = 0xE0F5_E1E2;

/// Live iOS daemons that cache preferences/keychain/bundle metadata in RAM and must be flushed
/// or restarted if an OverlayFS upperdir is reset beneath a running SpringBoard (P2-14 B11).
pub const LIVE_DAEMONS_NEEDING_FLUSH: &[&str] = &["cfprefsd", "securityd", "lsd", "containermanagerd"];

fn now_epoch_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Validates a path intended for OverlayFS mount options (`lowerdir=...`, `upperdir=...`, `workdir=...`).
/// Rejects commas, colons, control chars, or empty paths that could inject or corrupt mount options.
pub fn validate_mount_path(path: &Path) -> Result<()> {
    let raw = path.as_os_str().as_bytes();
    anyhow::ensure!(!raw.is_empty(), "mount path must not be empty");
    anyhow::ensure!(path.is_absolute(), "mount path must be absolute: {}", path.display());
    for &b in raw {
        if matches!(b, b',' | b':' | b'\0' | b'\n' | b'\r') {
            bail!("mount path contains unsafe delimiter byte 0x{b:02x}: {}", path.display());
        }
    }
    Ok(())
}

/// Reads `/proc/filesystems` and reports whether `fstype` is supported by the running kernel.
pub fn kernel_supports_fs(fstype: &str) -> bool {
    std::fs::read_to_string("/proc/filesystems")
        .ok()
        .is_some_and(|text| text.lines().any(|line| line.split_whitespace().last() == Some(fstype)))
}

/// Parses a Linux kernel release string (e.g. `"6.8.0-1017-azure"`) into `(major, minor)`.
pub fn parse_kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.trim().split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor_raw = parts.next()?;
    let minor_digits: String = minor_raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    let minor: u32 = minor_digits.parse().ok()?;
    Some((major, minor))
}

fn current_kernel_version() -> Option<(u32, u32)> {
    let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    parse_kernel_version(&osrelease)
}

/// Checks whether `target` is currently an active mountpoint of `expected_fstype` (if given)
/// by parsing `/proc/self/mountinfo` (accounting for octal `\040` space escapes).
pub fn is_mounted_at(target: &Path, expected_fstype: Option<&str>) -> bool {
    let Ok(info) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    is_mounted_in_mountinfo(&info, target, expected_fstype)
}

pub fn is_mounted_in_mountinfo(mountinfo: &str, target: &Path, expected_fstype: Option<&str>) -> bool {
    let want = target
        .to_string_lossy()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011");
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        let mp = left.split(' ').nth(4);
        let fstype = right.split(' ').next();
        if mp == Some(want.as_str()) && expected_fstype.is_none_or(|ft| fstype == Some(ft)) {
            return true;
        }
    }
    false
}

/// Returns true if `merged` is currently mounted as an `overlay` filesystem.
pub fn is_overlay_mounted(merged: &Path) -> bool {
    is_mounted_at(merged, Some("overlay"))
}

// ============================================================================
// 1. EROFS RuntimeRoot Detection, Verification & Mount Support
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErofsRuntime {
    pub image_path: PathBuf,
    pub mountpoint: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErofsMountBackend {
    AlreadyMounted,
    ErofsFuse,
    KernelLoop,
}

pub fn kernel_supports_erofs() -> bool {
    kernel_supports_fs("erofs")
}

pub fn erofsfuse_available() -> bool {
    find_in_path("erofsfuse").is_some()
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if std::fs::metadata(&cand).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0) {
            return Some(cand);
        }
    }
    None
}

/// Verifies the Linux EROFS superblock magic (`0xE0F5E1E2` LE at byte offset 1024).
pub fn verify_erofs_magic(image_path: &Path) -> Result<bool> {
    let mut f = std::fs::File::open(image_path).with_context(|| format!("opening EROFS image {}", image_path.display()))?;
    let len = f.metadata()?.len();
    if len < EROFS_SUPER_OFFSET + 4 {
        return Ok(false);
    }
    f.seek(SeekFrom::Start(EROFS_SUPER_OFFSET))?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;
    Ok(u32::from_le_bytes(magic) == EROFS_SUPER_MAGIC_V1)
}

/// Detects an EROFS image backing `runtime_root` (either `runtime_root` itself is a `.erofs` file,
/// a sibling `<parent>/RuntimeRoot.erofs`, or `<runtime_root>.erofs`).
pub fn detect_erofs_runtime(runtime_root: &Path) -> Option<ErofsRuntime> {
    let candidates: Vec<(PathBuf, PathBuf)> = if runtime_root.extension().is_some_and(|e| e == "erofs") {
        let mp = runtime_root.with_extension("");
        vec![(runtime_root.to_path_buf(), mp)]
    } else {
        let mut c = Vec::new();
        if let Some(parent) = runtime_root.parent() {
            c.push((parent.join("RuntimeRoot.erofs"), runtime_root.to_path_buf()));
        }
        c.push((PathBuf::from(format!("{}.erofs", runtime_root.display())), runtime_root.to_path_buf()));
        c
    };
    for (img, mp) in candidates {
        if let Ok(meta) = std::fs::metadata(&img) {
            if meta.is_file() && meta.len() >= EROFS_SUPER_OFFSET + 4 {
                return Some(ErofsRuntime { image_path: img, mountpoint: mp, size_bytes: meta.len() });
            }
        }
    }
    None
}

/// Mounts a verified EROFS `RuntimeRoot` image read-only at `rt.mountpoint` via unprivileged
/// `erofsfuse` (preferred) or kernel `mount -t erofs -o ro,loop` when running with mount caps.
pub fn mount_erofs(rt: &ErofsRuntime) -> Result<ErofsMountBackend> {
    if !verify_erofs_magic(&rt.image_path)? {
        bail!("{} does not have a valid EROFS superblock magic (0x{EROFS_SUPER_MAGIC_V1:08x})", rt.image_path.display());
    }
    if is_mounted_at(&rt.mountpoint, Some("erofs")) || is_mounted_at(&rt.mountpoint, Some("fuse.erofsfuse")) {
        return Ok(ErofsMountBackend::AlreadyMounted);
    }
    std::fs::create_dir_all(&rt.mountpoint).with_context(|| format!("creating EROFS mountpoint {}", rt.mountpoint.display()))?;
    if let Some(fuse) = find_in_path("erofsfuse") {
        let out = Command::new(fuse)
            .arg(&rt.image_path)
            .arg(&rt.mountpoint)
            .stdin(Stdio::null())
            .output()
            .context("running erofsfuse")?;
        if out.status.success() {
            return Ok(ErofsMountBackend::ErofsFuse);
        }
        tracing::warn!(
            "erofsfuse mount failed for {} ({}): {}",
            rt.image_path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if kernel_supports_erofs() {
        let out = Command::new("mount")
            .args(["-t", "erofs", "-o", "ro,loop"])
            .arg(&rt.image_path)
            .arg(&rt.mountpoint)
            .stdin(Stdio::null())
            .output()
            .context("running mount -t erofs")?;
        if out.status.success() {
            return Ok(ErofsMountBackend::KernelLoop);
        }
        bail!(
            "kernel EROFS mount failed for {} ({}): {}",
            rt.image_path.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    bail!(
        "EROFS mount unavailable for {} (neither erofsfuse nor kernel erofs mount succeeded)",
        rt.image_path.display()
    );
}

/// Unmounts an EROFS `RuntimeRoot` mountpoint (supports both `fusermount3 -u` and `umount2`).
pub fn unmount_erofs(mountpoint: &Path) -> Result<bool> {
    if is_mounted_at(mountpoint, Some("fuse.erofsfuse")) {
        for tool in ["fusermount3", "fusermount"] {
            if let Some(bin) = find_in_path(tool) {
                let st = Command::new(bin).args(["-u", "-z"]).arg(mountpoint).stdin(Stdio::null()).status()?;
                if st.success() {
                    return Ok(true);
                }
            }
        }
    }
    if is_mounted_at(mountpoint, Some("erofs")) {
        return unmount_path(mountpoint);
    }
    Ok(false)
}

// ============================================================================
// 2. Single-UserNS Unprivileged OverlayFS Golden Clones & Seam C Reset Helpers
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlaySupport {
    pub overlay_fs: bool,
    pub kernel_major: u32,
    pub kernel_minor: u32,
    pub userxattr_supported: bool,
    pub apparmor_restricts_userns: bool,
    pub usable: bool,
    pub reason: String,
}

/// Probes whether the current Linux host can mount unprivileged single-userns OverlayFS.
pub fn probe_overlayfs_support() -> OverlaySupport {
    let overlay_fs = kernel_supports_fs("overlay");
    let (major, minor) = current_kernel_version().unwrap_or((0, 0));
    let userxattr_supported = (major, minor) >= (5, 11);
    let apparmor_restricts_userns = std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .ok()
        .is_some_and(|v| v.trim() == "1");
    let userns_ok = Command::new("unshare")
        .args(["-r", "-m", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let (usable, reason) = if !overlay_fs {
        (false, "kernel lacks overlay filesystem support".into())
    } else if !userxattr_supported {
        (false, format!("kernel {major}.{minor} < 5.11 (unprivileged overlayfs requires >= 5.11)"))
    } else if !userns_ok {
        (
            false,
            if apparmor_restricts_userns {
                "unprivileged userns blocked by kernel.apparmor_restrict_unprivileged_userns=1".into()
            } else {
                "unshare -r -m unavailable on this host".into()
            },
        )
    } else {
        (true, format!("single-userns overlayfs ready (kernel {major}.{minor}, userxattr=true)"))
    };
    OverlaySupport {
        overlay_fs,
        kernel_major: major,
        kernel_minor: minor,
        userxattr_supported,
        apparmor_restricts_userns,
        usable,
        reason,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayLayout {
    pub lowerdir: PathBuf,
    pub upperdir: PathBuf,
    pub workdir: PathBuf,
    pub merged: PathBuf,
    #[serde(default)]
    pub host_data: Option<PathBuf>,
    pub canonical_mount: Option<PathBuf>,
    pub userxattr: bool,
    pub created_at_epoch: u64,
}

impl OverlayLayout {
    /// Builds the exact validated kernel `overlay` mount options string.
    pub fn mount_options(&self) -> Result<String> {
        validate_mount_path(&self.lowerdir)?;
        validate_mount_path(&self.upperdir)?;
        validate_mount_path(&self.workdir)?;
        validate_mount_path(&self.merged)?;
        let mut opts = format!(
            "lowerdir={},upperdir={},workdir={},index=off,metacopy=off",
            self.lowerdir.display(),
            self.upperdir.display(),
            self.workdir.display()
        );
        if self.userxattr {
            opts.push_str(",userxattr");
        }
        Ok(opts)
    }

    /// Formats `<dev>/overlay/mount.env` consumed by `darling-userns.sh` inside its single userns.
    pub fn to_mount_env(&self) -> Result<String> {
        validate_mount_path(&self.lowerdir)?;
        validate_mount_path(&self.upperdir)?;
        validate_mount_path(&self.workdir)?;
        validate_mount_path(&self.merged)?;
        let mut out = String::new();
        out.push_str(&format!("X86SIM_OVERLAY_LOWER={}\n", self.lowerdir.display()));
        out.push_str(&format!("X86SIM_OVERLAY_UPPER={}\n", self.upperdir.display()));
        out.push_str(&format!("X86SIM_OVERLAY_WORK={}\n", self.workdir.display()));
        out.push_str(&format!("X86SIM_OVERLAY_MERGED={}\n", self.merged.display()));
        if let Some(hd) = &self.host_data {
            validate_mount_path(hd)?;
            out.push_str(&format!("X86SIM_OVERLAY_HOST_DATA={}\n", hd.display()));
        }
        out.push_str(&format!("X86SIM_OVERLAY_USERXATTR={}\n", if self.userxattr { "1" } else { "0" }));
        if let Some(canon) = &self.canonical_mount {
            validate_mount_path(canon)?;
            out.push_str("X86SIM_CANONICAL_DATA_MOUNT=1\n");
            out.push_str(&format!("X86SIM_CANONICAL_DATA_DIR={}\n", canon.display()));
        } else {
            out.push_str("X86SIM_CANONICAL_DATA_MOUNT=0\n");
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
pub struct OverlayOptions {
    pub canonical_mount: bool,
    pub userxattr: bool,
    /// When true, falls back cleanly to `CloneMode::ReflinkFallback` if single-userns OverlayFS
    /// cannot be used on this host; when false, returns an error instead.
    pub allow_fallback: bool,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self { canonical_mount: true, userxattr: true, allow_fallback: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneMode {
    OverlayFs(OverlayLayout),
    ReflinkFallback { reason: String },
}

/// Computes the canonical OverlayFS directory layout for device `dev` over golden `lowerdir`.
/// `merged` lives at `<dev>/overlay/merged` (never shadowing `<dev>/data`), while live host<->guest
/// IPC subdirs (`tmp`, `var/log`, `var/run`, `Media`, `x86sim-net`) are bind-mounted from `host_data`
/// (`<dev>/data`) into `merged` inside `darling-userns.sh` before `mount --rbind` to `canonical_mount`.
pub fn layout_for(dev: &Path, lowerdir: &Path, canonical_mount: bool, userxattr: bool) -> OverlayLayout {
    let base = dev.join(OVERLAY_DIR);
    OverlayLayout {
        lowerdir: crate::devlife::realpath(lowerdir),
        upperdir: crate::devlife::realpath(&base.join("upper")),
        workdir: crate::devlife::realpath(&base.join("work")),
        merged: crate::devlife::realpath(&base.join("merged")),
        host_data: Some(crate::devlife::realpath(&dev.join("data"))),
        canonical_mount: canonical_mount.then(resolve_canonical_mount_dir),
        userxattr,
        created_at_epoch: now_epoch_s(),
    }
}

pub fn overlay_meta_path(dev: &Path) -> PathBuf {
    dev.join(OVERLAY_DIR).join(OVERLAY_META_FILE)
}

pub fn overlay_mount_env_path(dev: &Path) -> PathBuf {
    dev.join(OVERLAY_DIR).join(OVERLAY_MOUNT_ENV)
}

pub fn save_overlay_meta(dev: &Path, layout: &OverlayLayout) -> Result<()> {
    let meta_path = overlay_meta_path(dev);
    let json = serde_json::to_vec_pretty(layout)?;
    crate::devlife::atomic_write(&meta_path, &json)?;
    let env_text = layout.to_mount_env()?;
    crate::devlife::atomic_write(&overlay_mount_env_path(dev), env_text.as_bytes())?;
    Ok(())
}

pub fn load_overlay_meta(dev: &Path) -> Result<Option<OverlayLayout>> {
    let p = overlay_meta_path(dev);
    if !p.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    let layout: OverlayLayout = serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", p.display()))?;
    Ok(Some(layout))
}

/// Prepares a `<50ms` single-userns OverlayFS golden clone for `dev` over pre-booted `golden_data`
/// (zero byte duplication, zero `repath.rs`, zero `lsd` rebuild when paired with canonical mount).
///
/// Never pretends OverlayFS succeeded when unsupported: if `probe_overlayfs_support()` reports
/// `!usable`, returns `Ok(CloneMode::ReflinkFallback { reason })` when `opts.allow_fallback` is
/// true, or `Err(...)` when false.
pub fn prepare_golden_clone(dev: &Path, golden_data: &Path, opts: &OverlayOptions) -> Result<CloneMode> {
    anyhow::ensure!(golden_data.is_dir(), "golden lowerdir does not exist: {}", golden_data.display());
    let support = probe_overlayfs_support();
    if !support.usable {
        if opts.allow_fallback {
            return Ok(CloneMode::ReflinkFallback { reason: support.reason });
        }
        bail!("single-userns overlayfs unavailable: {}", support.reason);
    }
    let layout = layout_for(dev, golden_data, opts.canonical_mount, opts.userxattr && support.userxattr_supported);
    prepare_overlay_dirs(&layout)?;
    save_overlay_meta(dev, &layout)?;
    Ok(CloneMode::OverlayFs(layout))
}

#[cfg(target_os = "linux")]
fn set_overlay_opaque_xattr(dir: &Path, userxattr: bool) {
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else { return };
    let attrs: &[&[u8]] = if userxattr {
        &[b"user.overlay.opaque\0", b"trusted.overlay.opaque\0"]
    } else {
        &[b"trusted.overlay.opaque\0", b"user.overlay.opaque\0"]
    };
    let val = b"y";
    for attr in attrs {
        // SAFETY: NUL-terminated path and xattr name; valid 1-byte value pointer.
        let rc = unsafe { libc::lsetxattr(c_path.as_ptr(), attr.as_ptr().cast(), val.as_ptr().cast(), val.len(), 0) };
        if rc == 0 {
            return;
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EPERM)) {
            tracing::debug!("lsetxattr opaque on {} failed: {err}", dir.display());
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn set_overlay_opaque_xattr(_dir: &Path, _userxattr: bool) {}

/// Creates fresh `upperdir`, `workdir`, `merged`, and opaque ephemeral runtime subdirs (`var/log`,
/// `var/run`, `tmp`) inside `upperdir` so a cloned boot never inherits stale logs/sockets from
/// the golden lowerdir.
pub fn prepare_overlay_dirs(layout: &OverlayLayout) -> Result<()> {
    validate_mount_path(&layout.lowerdir)?;
    validate_mount_path(&layout.upperdir)?;
    validate_mount_path(&layout.workdir)?;
    validate_mount_path(&layout.merged)?;
    for d in [&layout.upperdir, &layout.workdir, &layout.merged] {
        std::fs::create_dir_all(d).with_context(|| format!("creating overlay dir {}", d.display()))?;
    }
    if let Some(hd) = &layout.host_data {
        validate_mount_path(hd)?;
        for sub in ["tmp", "var/log", "var/run", "Media", "x86sim-net"] {
            std::fs::create_dir_all(hd.join(sub))?;
        }
    }
    for sub in ["var/log", "var/run", "tmp"] {
        let p = layout.upperdir.join(sub);
        std::fs::create_dir_all(&p)?;
        set_overlay_opaque_xattr(&p, layout.userxattr);
    }
    Ok(())
}

/// Pre-boot host-authored subtrees written by `mksimdevice::make` and `boot::mod` (`IconState.plist`,
/// `com.apple.Accessibility.plist`, `SpeakSelection.plist`, `.GlobalPreferences.plist`,
/// `eligibility.plist`, automationmode) that must be staged into `upperdir` BEFORE OverlayFS mounts
/// so guest processes inside the overlay see them immediately.
const PREBOOT_UPPER_SUBPATHS: &[&str] = &[
    "Library/Preferences",
    "Library/SpringBoard",
    "Library/.x86sim-samplecontent",
    "var/db/eligibilityd",
    "var/db/com.apple.dt.automationmode",
];

fn copy_tree_no_symlinks(src: &Path, dst: &Path) -> Result<usize> {
    let Ok(meta) = std::fs::symlink_metadata(src) else {
        return Ok(0);
    };
    if meta.file_type().is_symlink() {
        return Ok(0);
    }
    if meta.file_type().is_file() {
        // Preserve newer guest-modified plists already present in upperdir across warm boots (LOW-1).
        if let Ok(dst_meta) = std::fs::symlink_metadata(dst) {
            if dst_meta.file_type().is_file() {
                if let (Ok(src_mt), Ok(dst_mt)) = (meta.modified(), dst_meta.modified()) {
                    if dst_mt >= src_mt {
                        return Ok(0);
                    }
                }
            }
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).with_context(|| format!("staging {} -> {}", src.display(), dst.display()))?;
        return Ok(1);
    }
    if meta.file_type().is_dir() {
        std::fs::create_dir_all(dst)?;
        let mut copied = 0usize;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copied += copy_tree_no_symlinks(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(copied);
    }
    Ok(0)
}

/// Copies pre-boot host writes (`mksimdevice::make` + pre-boot plist edits) from `<dev>/data` into
/// `layout.upperdir` before `darling-userns.sh` mounts OverlayFS (BLOCKER-1).
pub fn sync_preboot_writes_to_upper(dev: &Path, layout: &OverlayLayout) -> Result<usize> {
    let host_data = layout.host_data.clone().unwrap_or_else(|| dev.join("data"));
    let mut total = 0usize;
    for rel in PREBOOT_UPPER_SUBPATHS {
        let src = host_data.join(rel);
        if src.exists() {
            total += copy_tree_no_symlinks(&src, &layout.upperdir.join(rel))?;
        }
    }
    Ok(total)
}

/// Mounts `layout` in the current user+mount namespace via `mount(2)`.
/// Must be invoked inside Darling's single user+mount namespace (not a nested userns).
pub fn mount_overlay_in_userns(layout: &OverlayLayout) -> Result<()> {
    if is_overlay_mounted(&layout.merged) {
        return Ok(());
    }
    prepare_overlay_dirs(layout)?;
    let opts = layout.mount_options()?;
    let src = CString::new("overlay")?;
    let tgt = CString::new(layout.merged.as_os_str().as_bytes())?;
    let fstype = CString::new("overlay")?;
    let data = CString::new(opts.as_bytes())?;
    // SAFETY: all pointers are valid NUL-terminated C strings for the duration of the syscall.
    let rc = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fstype.as_ptr(), 0, data.as_ptr().cast()) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    bail!(
        "mount(overlay) on {} failed ({err}); ensure single-userns mount runs inside darling-userns holder",
        layout.merged.display()
    );
}

fn unmount_path(target: &Path) -> Result<bool> {
    let tgt = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: valid NUL-terminated path passed to umount2(2).
    if unsafe { libc::umount2(tgt.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EBUSY) {
        // SAFETY: lazy detach fallback on busy mountpoint.
        if unsafe { libc::umount2(tgt.as_ptr(), libc::MNT_DETACH) } == 0 {
            return Ok(true);
        }
    }
    if err.raw_os_error() == Some(libc::EINVAL) {
        return Ok(false);
    }
    Err(err).with_context(|| format!("umount2({})", target.display()))
}

/// Unmounts `dev`'s OverlayFS merged mountpoint if currently mounted in this namespace.
pub fn unmount_overlay(dev: &Path) -> Result<bool> {
    let Some(layout) = load_overlay_meta(dev)? else {
        return Ok(false);
    };
    if !is_overlay_mounted(&layout.merged) {
        return Ok(false);
    }
    unmount_path(&layout.merged)
}

/// Seam C reset summary returned to callers (including M2's XCTest per-class OverlayFS reset).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayResetReport {
    pub cleared_paths: Vec<PathBuf>,
    pub daemon_flush_required: Vec<String>,
    pub elapsed_ms: u64,
}

fn validate_safe_rel_path(rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    anyhow::ensure!(!rel.is_empty() && !p.is_absolute(), "reset path must be non-empty relative path: {rel:?}");
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("unsafe component in overlay reset relative path: {rel:?}"),
        }
    }
    Ok(p.to_path_buf())
}

fn check_live_state(mounted: bool, running: bool, booting: bool, ds_active: bool, dev: &Path, merged: &Path, prefix: &Path) -> Result<()> {
    anyhow::ensure!(
        !mounted,
        "refusing to mutate upperdir while {} is still mounted; unmount or stop container first",
        merged.display()
    );
    anyhow::ensure!(
        !running,
        "refusing to mutate upperdir while simulator {} is running; stop the device first",
        dev.display()
    );
    anyhow::ensure!(
        !booting,
        "refusing to mutate upperdir while simulator {} is booting; stop the boot first",
        dev.display()
    );
    anyhow::ensure!(
        !ds_active,
        "refusing to mutate upperdir while darlingserver is active for prefix {}; stop container first",
        prefix.display()
    );
    Ok(())
}

/// Verifies that `dev` is NOT currently running, booting, hosting a live Darling container,
/// or actively mounted as an overlayfs before mutating `upperdir` (BLOCKER-1 + HIGH-5).
pub fn ensure_device_not_live(dev: &Path, layout: &OverlayLayout) -> Result<()> {
    let inst = crate::instance::load(dev);
    check_live_state(
        is_overlay_mounted(&layout.merged),
        crate::devlife::running(dev),
        super::booting(dev),
        super::container::darlingserver(&inst.prefix).is_some(),
        dev,
        &layout.merged,
        &inst.prefix,
    )
}

/// Resolves `safe_rel` under canonical `canon_root`, checking EVERY intermediate component via
/// `symlink_metadata` so an attacker/guest-planted symlink inside `upperdir` can never redirect
/// host deletion outside `upperdir` (BLOCKER-5).
fn resolve_no_symlink_under(canon_root: &Path, safe_rel: &Path) -> Result<Option<PathBuf>> {
    let comps: Vec<&std::ffi::OsStr> = safe_rel
        .components()
        .map(|c| match c {
            Component::Normal(seg) => Ok(seg),
            _ => bail!("unsafe path component in {}", safe_rel.display()),
        })
        .collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(!comps.is_empty(), "empty relative path");
    let mut cur = canon_root.to_path_buf();
    for (idx, seg) in comps.iter().enumerate() {
        cur.push(seg);
        let is_last = idx + 1 == comps.len();
        let meta = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("stat {}", cur.display())),
        };
        if !is_last {
            anyhow::ensure!(
                !meta.file_type().is_symlink(),
                "refusing symlink traversal through intermediate component {}",
                cur.display()
            );
            anyhow::ensure!(
                meta.file_type().is_dir(),
                "intermediate path component is not a directory: {}",
                cur.display()
            );
        }
    }
    let parent = cur.parent().context("resolved target has no parent")?;
    let canon_parent = std::fs::canonicalize(parent).with_context(|| format!("canonicalizing parent {}", parent.display()))?;
    anyhow::ensure!(
        canon_parent.starts_with(canon_root),
        "resolved parent {} escaped overlay upperdir {}",
        canon_parent.display(),
        canon_root.display()
    );
    Ok(Some(cur))
}

/// Seam C Helper: resets the entire `upperdir` + `workdir` of an OverlayFS-backed device in
/// `<50ms` while leaving the golden `lowerdir` untouched. Refuses to mutate a live mounted
/// upperdir or running simulator (so kernel overlayfs dcache is never corrupted).
pub fn reset_upperdir(dev: &Path) -> Result<OverlayResetReport> {
    let t0 = Instant::now();
    let layout = load_overlay_meta(dev)?.with_context(|| format!("no overlay metadata for {}", dev.display()))?;
    ensure_device_not_live(dev, &layout)?;
    let mut cleared = Vec::new();
    for dir in [&layout.upperdir, &layout.workdir] {
        if dir.exists() {
            std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
            cleared.push(dir.clone());
        }
    }
    prepare_overlay_dirs(&layout)?;
    Ok(OverlayResetReport {
        cleared_paths: cleared,
        daemon_flush_required: LIVE_DAEMONS_NEEDING_FLUSH.iter().map(|s| (*s).to_string()).collect(),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

/// Seam C Helper for M2 XCTest per-class state isolation (`<200ms`):
/// Clears only targeted per-app/per-class relative subpaths (e.g. `Library/Preferences`,
/// `Library/Caches`, `Documents`, `Library/Keychains`, `Library/TCC/TCC.db`) inside `upperdir`
/// while preserving the golden `lowerdir` and installed app bundles.
/// Refuses to mutate a running/mounted overlay AND rejects any intermediate symlink traversal
/// (BLOCKER-1 + BLOCKER-5 + HIGH-5).
pub fn reset_app_container_upperdir(dev: &Path, container_rel_paths: &[&str]) -> Result<OverlayResetReport> {
    let t0 = Instant::now();
    let layout = load_overlay_meta(dev)?.with_context(|| format!("no overlay metadata for {}", dev.display()))?;
    ensure_device_not_live(dev, &layout)?;
    let canon_upper = std::fs::canonicalize(&layout.upperdir)
        .with_context(|| format!("canonicalizing upperdir {}", layout.upperdir.display()))?;
    let mut cleared = Vec::new();
    for rel in container_rel_paths {
        let safe_rel = validate_safe_rel_path(rel)?;
        let Some(target) = resolve_no_symlink_under(&canon_upper, &safe_rel)? else {
            continue;
        };
        let meta = std::fs::symlink_metadata(&target)?;
        if meta.file_type().is_symlink() {
            // Unlink only the symlink itself; never follow or delete its target.
            std::fs::remove_file(&target).with_context(|| format!("unlinking symlink {}", target.display()))?;
        } else if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&target).with_context(|| format!("clearing {}", target.display()))?;
            std::fs::create_dir_all(&target)?;
        } else {
            std::fs::remove_file(&target).with_context(|| format!("removing {}", target.display()))?;
        }
        cleared.push(target);
    }
    Ok(OverlayResetReport {
        cleared_paths: cleared,
        daemon_flush_required: LIVE_DAEMONS_NEEDING_FLUSH.iter().map(|s| (*s).to_string()).collect(),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

// ============================================================================
// 3. `cgroup.freeze` Zygote Pool (<300ms Ready-to-Test, 0% Idle CPU)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CgroupEvents {
    pub populated: bool,
    pub frozen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreezeSupport {
    pub cgroup_v2: bool,
    pub freeze_writable: bool,
    pub events_readable: bool,
    pub memory_reclaim_available: bool,
    pub usable: bool,
    pub reason: String,
}

/// Parses Linux cgroups v2 `cgroup.events` content (`populated 0|1`, `frozen 0|1`).
pub fn parse_cgroup_events(content: &str) -> CgroupEvents {
    let mut ev = CgroupEvents::default();
    for line in content.lines() {
        let mut it = line.split_whitespace();
        match (it.next(), it.next()) {
            (Some("populated"), Some(v)) => ev.populated = v == "1",
            (Some("frozen"), Some(v)) => ev.frozen = v == "1",
            _ => {}
        }
    }
    ev
}

/// Probes whether `cgroup_dir` supports unprivileged `cgroup.freeze` (and optional `memory.reclaim`).
pub fn probe_cgroup_freeze(cgroup_dir: &Path) -> FreezeSupport {
    let freeze_file = cgroup_dir.join("cgroup.freeze");
    let events_file = cgroup_dir.join("cgroup.events");
    let reclaim_file = cgroup_dir.join("memory.reclaim");

    let cgroup_v2 = cgroup_dir.join("cgroup.procs").is_file() || Path::new("/sys/fs/cgroup/cgroup.controllers").is_file();
    let events_readable = events_file.is_file() && std::fs::read_to_string(&events_file).is_ok();
    let freeze_writable = CString::new(freeze_file.as_os_str().as_bytes())
        .ok()
        // SAFETY: valid NUL-terminated path passed to access(2).
        .is_some_and(|c| freeze_file.is_file() && unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0);
    let memory_reclaim_available = reclaim_file.is_file();

    let (usable, reason) = if !cgroup_v2 {
        (false, "cgroups v2 unified hierarchy not detected".into())
    } else if !freeze_writable {
        (false, format!("{} missing or not writable", freeze_file.display()))
    } else if !events_readable {
        (false, format!("{} missing or not readable", events_file.display()))
    } else {
        (true, format!("cgroup.freeze ready (memory.reclaim={memory_reclaim_available})"))
    };
    FreezeSupport { cgroup_v2, freeze_writable, events_readable, memory_reclaim_available, usable, reason }
}

/// Reads current `cgroup.events` state from `cgroup_dir`.
pub fn read_cgroup_events(cgroup_dir: &Path) -> Result<CgroupEvents> {
    let p = cgroup_dir.join("cgroup.events");
    let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    Ok(parse_cgroup_events(&text))
}

/// Freezes all processes inside `cgroup_dir` (`echo 1 > cgroup.freeze`) and waits up to `timeout`
/// for the kernel to report `frozen 1` in `cgroup.events`.
pub fn freeze_cgroup(cgroup_dir: &Path, timeout: Duration) -> Result<CgroupEvents> {
    let freeze_file = cgroup_dir.join("cgroup.freeze");
    std::fs::write(&freeze_file, b"1\n").with_context(|| format!("freezing {}", freeze_file.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        let ev = read_cgroup_events(cgroup_dir)?;
        if ev.frozen {
            return Ok(ev);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for {} to reach frozen=1", cgroup_dir.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Thaws a frozen cgroup (`echo 0 > cgroup.freeze`) and waits up to `timeout` for `frozen 0`.
pub fn thaw_cgroup(cgroup_dir: &Path, timeout: Duration) -> Result<CgroupEvents> {
    let freeze_file = cgroup_dir.join("cgroup.freeze");
    std::fs::write(&freeze_file, b"0\n").with_context(|| format!("thawing {}", freeze_file.display()))?;
    let deadline = Instant::now() + timeout;
    loop {
        let ev = read_cgroup_events(cgroup_dir)?;
        if !ev.frozen {
            return Ok(ev);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for {} to reach frozen=0", cgroup_dir.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Best-effort proactive memory reclaim (`memory.reclaim`) on a frozen zygote cgroup (Linux 5.19+).
/// Returns `Ok(true)` if reclaim succeeded, `Ok(false)` if unsupported or kernel returned `EAGAIN`.
pub fn reclaim_frozen_memory(cgroup_dir: &Path, target_bytes: u64) -> Result<bool> {
    let p = cgroup_dir.join("memory.reclaim");
    if !p.is_file() {
        return Ok(false);
    }
    match std::fs::write(&p, format!("{target_bytes}\n")) {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock) => Ok(false),
        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) || e.raw_os_error() == Some(libc::EOPNOTSUPP) => Ok(false),
        Err(e) => Err(e).with_context(|| format!("writing {}", p.display())),
    }
}

/// Resolves the cgroup v2 directory path of `prefix`'s running `darlingserver` (if any).
pub fn device_cgroup_dir(prefix: &Path) -> Option<PathBuf> {
    let ds = super::container::darlingserver(prefix)?;
    let rel = super::proc::Proc(ds).cgroup()?;
    let trimmed = rel.trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let full = Path::new("/sys/fs/cgroup").join(trimmed);
    full.is_dir().then_some(full)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZygoteState {
    Frozen,
    Acquired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZygoteEntry {
    pub device_id: String,
    pub dev_dir: PathBuf,
    pub cgroup_dir: PathBuf,
    pub golden_lowerdir: Option<PathBuf>,
    pub state: ZygoteState,
    pub updated_at_epoch: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ZygoteManifest {
    entries: BTreeMap<String, ZygoteEntry>,
}

/// Persistent `cgroup.freeze` Zygote Pool coordinator backed by `flock_exclusive` + `atomic_write`.
pub struct ZygotePool {
    state_file: PathBuf,
    lock_file: PathBuf,
}

impl ZygotePool {
    pub fn open(state_root: &Path) -> Self {
        Self {
            state_file: state_root.join("zygote-pool.json"),
            lock_file: state_root.join("zygote-pool.lock"),
        }
    }

    fn read_manifest(&self) -> ZygoteManifest {
        std::fs::read(&self.state_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn write_manifest(&self, m: &ZygoteManifest) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(m)?;
        crate::devlife::atomic_write(&self.state_file, &bytes)?;
        Ok(())
    }

    /// Freezes a pre-booted simulator sitting at SpringBoard Home and parks it in the zygote pool
    /// (0% idle CPU, optional `reclaim_bytes` memory reclaim).
    pub fn park_as_zygote(
        &self,
        device_id: &str,
        dev_dir: &Path,
        cgroup_dir: &Path,
        golden_lowerdir: Option<&Path>,
        reclaim_bytes: Option<u64>,
        timeout: Duration,
    ) -> Result<ZygoteEntry> {
        let support = probe_cgroup_freeze(cgroup_dir);
        anyhow::ensure!(support.usable, "cannot park zygote {device_id}: {}", support.reason);
        let _lock = crate::devlife::flock_exclusive(&self.lock_file)?;
        freeze_cgroup(cgroup_dir, timeout)?;
        if let Some(bytes) = reclaim_bytes {
            let _ = reclaim_frozen_memory(cgroup_dir, bytes);
        }
        let mut m = self.read_manifest();
        let entry = ZygoteEntry {
            device_id: device_id.to_string(),
            dev_dir: dev_dir.to_path_buf(),
            cgroup_dir: cgroup_dir.to_path_buf(),
            golden_lowerdir: golden_lowerdir.map(Path::to_path_buf),
            state: ZygoteState::Frozen,
            updated_at_epoch: now_epoch_s(),
        };
        m.entries.insert(device_id.to_string(), entry.clone());
        self.write_manifest(&m)?;
        Ok(entry)
    }

    /// Acquires and thaws a frozen zygote matching `golden_lowerdir` (if specified) in `<300ms`.
    /// Returns `Ok(None)` when no frozen zygote is available so the caller falls back cleanly to
    /// normal warm/cold boot.
    pub fn acquire_zygote(&self, golden_lowerdir: Option<&Path>, timeout: Duration) -> Result<Option<ZygoteEntry>> {
        let _lock = crate::devlife::flock_exclusive(&self.lock_file)?;
        let mut m = self.read_manifest();
        let picked_id = m
            .entries
            .values()
            .filter(|e| e.state == ZygoteState::Frozen)
            .filter(|e| golden_lowerdir.is_none_or(|g| e.golden_lowerdir.as_deref() == Some(g)))
            .filter(|e| e.cgroup_dir.join("cgroup.freeze").is_file())
            .min_by_key(|e| e.updated_at_epoch)
            .map(|e| e.device_id.clone());
        let Some(id) = picked_id else {
            return Ok(None);
        };
        let entry = m.entries.get_mut(&id).expect("picked_id exists");
        thaw_cgroup(&entry.cgroup_dir, timeout)?;
        entry.state = ZygoteState::Acquired;
        entry.updated_at_epoch = now_epoch_s();
        let out = entry.clone();
        self.write_manifest(&m)?;
        Ok(Some(out))
    }

    /// Removes a device from the zygote pool (thawing it first if still frozen so `SIGTERM` works).
    pub fn remove_zygote(&self, device_id: &str) -> Result<bool> {
        let _lock = crate::devlife::flock_exclusive(&self.lock_file)?;
        let mut m = self.read_manifest();
        let Some(entry) = m.entries.remove(device_id) else {
            return Ok(false);
        };
        if entry.state == ZygoteState::Frozen && entry.cgroup_dir.join("cgroup.freeze").is_file() {
            let _ = thaw_cgroup(&entry.cgroup_dir, Duration::from_secs(2));
        }
        self.write_manifest(&m)?;
        Ok(true)
    }

    pub fn list_zygotes(&self) -> Result<Vec<ZygoteEntry>> {
        let _lock = crate::devlife::flock_exclusive(&self.lock_file)?;
        Ok(self.read_manifest().entries.into_values().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("x86sim-overlay-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn mount_path_validation_blocks_delimiters_and_relative_paths() {
        assert!(validate_mount_path(Path::new("/var/x86sim/device/data")).is_ok());
        for bad in ["relative/path", "/tmp/a,b", "/tmp/a:b", "/tmp/a\nb", ""] {
            assert!(validate_mount_path(Path::new(bad)).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn kernel_version_and_mountinfo_parsing() {
        assert_eq!(parse_kernel_version("6.8.0-1017-azure"), Some((6, 8)));
        assert_eq!(parse_kernel_version("6.12.5-WSL2-custom"), Some((6, 12)));
        assert_eq!(parse_kernel_version("5.11.0"), Some((5, 11)));
        assert_eq!(parse_kernel_version("invalid"), None);

        let mi = "123 45 0:55 / /var/x86sim/dev\\040a/data rw,relatime - overlay overlay rw,lowerdir=/golden,userxattr\n\
                  124 45 7:1 / /mnt/rt/RuntimeRoot ro,relatime - erofs /dev/loop0 ro\n";
        assert!(is_mounted_in_mountinfo(mi, Path::new("/var/x86sim/dev a/data"), Some("overlay")));
        assert!(!is_mounted_in_mountinfo(mi, Path::new("/var/x86sim/dev a/data"), Some("erofs")));
        assert!(is_mounted_in_mountinfo(mi, Path::new("/mnt/rt/RuntimeRoot"), Some("erofs")));
        assert!(!is_mounted_in_mountinfo(mi, Path::new("/mnt/other"), None));
    }

    #[test]
    fn erofs_magic_detection_and_verification() {
        let root = temp_dir("erofs");
        let rt_dir = root.join("ios-27.2-arm64");
        std::fs::create_dir_all(rt_dir.join("RuntimeRoot")).unwrap();
        let img = rt_dir.join("RuntimeRoot.erofs");
        let mut buf = vec![0u8; 4096];
        buf[EROFS_SUPER_OFFSET as usize..EROFS_SUPER_OFFSET as usize + 4]
            .copy_from_slice(&EROFS_SUPER_MAGIC_V1.to_le_bytes());
        std::fs::write(&img, &buf).unwrap();

        let detected = detect_erofs_runtime(&rt_dir.join("RuntimeRoot")).expect("detects sibling RuntimeRoot.erofs");
        assert_eq!(detected.image_path, img);
        assert_eq!(detected.mountpoint, rt_dir.join("RuntimeRoot"));
        assert!(verify_erofs_magic(&img).unwrap());

        // Corrupt magic must fail verification cleanly (zero-stub fail-closed).
        buf[EROFS_SUPER_OFFSET as usize] ^= 0xff;
        std::fs::write(&img, &buf).unwrap();
        assert!(!verify_erofs_magic(&img).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overlay_layout_meta_and_seam_c_reset_helpers() {
        let root = temp_dir("seamc");
        let golden = root.join("golden/data");
        let dev = root.join("device-a64-test");
        std::fs::create_dir_all(golden.join("var/db/lsd")).unwrap();
        std::fs::write(golden.join("var/db/lsd/com.apple.lsdidentifiers.csstore"), b"golden-csstore").unwrap();
        std::fs::create_dir_all(&dev).unwrap();

        let layout = layout_for(&dev, &golden, true, true);
        prepare_overlay_dirs(&layout).unwrap();
        save_overlay_meta(&dev, &layout).unwrap();

        let opts = layout.mount_options().unwrap();
        assert!(opts.contains("userxattr"));
        assert!(opts.contains("index=off,metacopy=off"));
        assert!(opts.contains(&format!("lowerdir={}", layout.lowerdir.display())));

        let env_txt = std::fs::read_to_string(overlay_mount_env_path(&dev)).unwrap();
        assert!(env_txt.contains("X86SIM_CANONICAL_DATA_MOUNT=1"));
        assert!(env_txt.contains("X86SIM_CANONICAL_DATA_DIR="));
        assert!(env_txt.contains("X86SIM_OVERLAY_HOST_DATA="));
        assert!(layout.merged.ends_with("overlay/merged"));

        let loaded = load_overlay_meta(&dev).unwrap().unwrap();
        assert_eq!(loaded.lowerdir, layout.lowerdir);
        assert_eq!(loaded.canonical_mount, Some(resolve_canonical_mount_dir()));

        // Verify pre-boot host writes (`mksimdevice` + pre-boot plist edits) sync into upperdir.
        std::fs::create_dir_all(dev.join("data/Library/SpringBoard")).unwrap();
        std::fs::create_dir_all(dev.join("data/Library/Preferences")).unwrap();
        std::fs::create_dir_all(dev.join("data/var/db/eligibilityd")).unwrap();
        std::fs::write(dev.join("data/Library/SpringBoard/IconState.plist"), b"icons").unwrap();
        std::fs::write(dev.join("data/Library/Preferences/com.apple.Accessibility.plist"), b"ax").unwrap();
        std::fs::write(dev.join("data/var/db/eligibilityd/eligibility.plist"), b"elig").unwrap();
        let synced = sync_preboot_writes_to_upper(&dev, &layout).unwrap();
        assert_eq!(synced, 3);
        assert_eq!(std::fs::read(layout.upperdir.join("Library/SpringBoard/IconState.plist")).unwrap(), b"icons");
        assert_eq!(std::fs::read(layout.upperdir.join("Library/Preferences/com.apple.Accessibility.plist")).unwrap(), b"ax");
        assert_eq!(std::fs::read(layout.upperdir.join("var/db/eligibilityd/eligibility.plist")).unwrap(), b"elig");

        // Simulate per-class XCTest state written into upperdir, then run Seam C targeted reset.
        let prefs = layout.upperdir.join("Library/Preferences");
        let tcc = layout.upperdir.join("Library/TCC");
        std::fs::create_dir_all(&prefs).unwrap();
        std::fs::create_dir_all(&tcc).unwrap();
        std::fs::write(prefs.join("com.example.app.plist"), b"dirty").unwrap();
        std::fs::write(tcc.join("TCC.db"), b"dirty-tcc").unwrap();

        // Path traversal must be rejected.
        assert!(reset_app_container_upperdir(&dev, &["../escape"]).is_err());
        assert!(reset_app_container_upperdir(&dev, &["/etc/passwd"]).is_err());

        // BLOCKER-5 regression: intermediate symlink inside upperdir pointing outside MUST fail
        // closed and MUST NOT touch the external victim directory or file!
        let external_victim = root.join("external-victim");
        std::fs::create_dir_all(&external_victim).unwrap();
        std::fs::write(external_victim.join("precious.db"), b"keep-me").unwrap();
        std::fs::create_dir_all(layout.upperdir.join("Containers")).unwrap();
        std::os::unix::fs::symlink(&external_victim, layout.upperdir.join("Containers/Escape")).unwrap();
        let esc_err = reset_app_container_upperdir(&dev, &["Containers/Escape/precious.db"]).unwrap_err();
        assert!(esc_err.to_string().contains("symlink"), "expected symlink rejection: {esc_err:#}");
        assert!(external_victim.join("precious.db").is_file(), "external target must never be deleted!");
        let _ = std::fs::remove_file(layout.upperdir.join("Containers/Escape"));

        let rep = reset_app_container_upperdir(&dev, &["Library/Preferences", "Library/TCC/TCC.db"]).unwrap();
        assert_eq!(rep.cleared_paths.len(), 2);
        assert!(!prefs.join("com.example.app.plist").exists());
        assert!(!tcc.join("TCC.db").exists());
        assert!(rep.daemon_flush_required.iter().any(|d| d == "cfprefsd"));
        assert!(rep.daemon_flush_required.iter().any(|d| d == "securityd"));

        // BLOCKER-1 / HIGH-5 live-state refusal checks (mounted, running, booting, darlingserver active).
        let p = Path::new("/tmp/dev");
        let m = Path::new("/tmp/dev/overlay/merged");
        let pre = Path::new("/tmp/a64prefix");
        assert!(check_live_state(false, false, false, false, p, m, pre).is_ok());
        assert!(check_live_state(true, false, false, false, p, m, pre).is_err());
        assert!(check_live_state(false, true, false, false, p, m, pre).is_err());
        assert!(check_live_state(false, false, true, false, p, m, pre).is_err());
        assert!(check_live_state(false, false, false, true, p, m, pre).is_err());

        // Full upperdir reset preserves golden lowerdir completely.
        let full = reset_upperdir(&dev).unwrap();
        assert!(!full.cleared_paths.is_empty());
        assert!(layout.upperdir.join("var/run").is_dir());
        assert!(golden.join("var/db/lsd/com.apple.lsdidentifiers.csstore").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cgroup_events_and_zygote_pool_lifecycle() {
        assert_eq!(
            parse_cgroup_events("populated 1\nfrozen 0\n"),
            CgroupEvents { populated: true, frozen: false }
        );
        assert_eq!(
            parse_cgroup_events("populated 1\nfrozen 1\n"),
            CgroupEvents { populated: true, frozen: true }
        );

        // Simulate a cgroups v2 scope directory with a fake responder thread updating cgroup.events
        // whenever cgroup.freeze transitions between 0 and 1.
        let root = temp_dir("zygote");
        let cg = root.join("sim-scope");
        let state_root = root.join("state");
        std::fs::create_dir_all(&cg).unwrap();
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::write(cg.join("cgroup.procs"), "1234\n").unwrap();
        std::fs::write(cg.join("cgroup.freeze"), "0\n").unwrap();
        std::fs::write(cg.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        std::fs::write(cg.join("memory.reclaim"), "0\n").unwrap();

        let sup = probe_cgroup_freeze(&cg);
        assert!(sup.usable, "expected usable mock cgroup: {sup:?}");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let cg_bg = cg.clone();
        let syncer = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(v) = std::fs::read_to_string(cg_bg.join("cgroup.freeze")) {
                    let f = if v.trim() == "1" { "1" } else { "0" };
                    let _ = std::fs::write(cg_bg.join("cgroup.events"), format!("populated 1\nfrozen {f}\n"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let pool = ZygotePool::open(&state_root);
        let golden = root.join("golden");
        let parked = pool
            .park_as_zygote("phone-1", &root.join("dev-1"), &cg, Some(&golden), Some(64 << 20), Duration::from_secs(2))
            .unwrap();
        assert_eq!(parked.state, ZygoteState::Frozen);
        assert_eq!(pool.list_zygotes().unwrap().len(), 1);

        // Mismatched golden lowerdir returns None cleanly.
        assert!(pool.acquire_zygote(Some(&root.join("other-golden")), Duration::from_secs(2)).unwrap().is_none());

        // Matching acquire thaws and returns the zygote.
        let acquired = pool.acquire_zygote(Some(&golden), Duration::from_secs(2)).unwrap().unwrap();
        assert_eq!(acquired.device_id, "phone-1");
        assert_eq!(acquired.state, ZygoteState::Acquired);
        assert!(!read_cgroup_events(&cg).unwrap().frozen);

        // No more frozen zygotes available -> None.
        assert!(pool.acquire_zygote(Some(&golden), Duration::from_secs(2)).unwrap().is_none());
        assert!(pool.remove_zygote("phone-1").unwrap());
        assert!(pool.list_zygotes().unwrap().is_empty());

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        syncer.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
