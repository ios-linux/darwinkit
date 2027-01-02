//! Device builds on a simulator phone: an .ipa, an .xcarchive or a device .app becomes a simulator .app that
//! `apps::install` installs like any other (simctl install takes only simulator builds; Apple's simulator refuses a
//! device binary at exec: "built for iOS" vs "iOS Simulator").
//!
//! The arm64 code of a device build is the code a simulator build would have (both are arm64; x86Sim translates either
//! way), so the conversion is metadata:
//!   - every Mach-O in the bundle (the app, Frameworks/, PlugIns/ and Extensions/ appexes, a Watch/ app, nested
//!     bundles): LC_BUILD_VERSION's platform becomes the matching simulator one (iOS 2 -> 7, tvOS 3 -> 8, watchOS 4 -> 9,
//!     visionOS 11 -> 12). An old binary's LC_VERSION_MIN_* (which has no simulator variant on arm64) is rewritten as
//!     an LC_BUILD_VERSION in the header's padding. A fat file keeps only its arm64 slice (armv7 / arm64e / x86_64
//!     slices go; the translator runs plain arm64 only).
//!   - FairPlay: a binary whose LC_ENCRYPTION_INFO has cryptid != 0 (App Store downloads) is encrypted for one device
//!     and cannot run anywhere else: refused with a message naming it.
//!   - Info.plists of every bundle: CFBundleSupportedPlatforms / DTPlatformName / DTSDKName name the simulator.
//!   - signature: each binary's entitlements are read from its signature (the entitlements slot) before the change and
//!     put back in an ad-hoc signature (rcodesign, the tool build/linux-bin/codesign wraps). Darling's csops serves the
//!     signature's entitlements when a binary has no __TEXT,__entitlements section (a device build never has one).
//!     The provisioning profile is left in the bundle (inert in the simulator).
//!
//! The input is never changed: an .app is copied (reflink where the file system can) to a work dir, and that copy is
//! converted. A simulator .app passes through untouched.
use crate::macho::{Fat, CPU_TYPE_ARM64, MH_MAGIC, MH_MAGIC_64};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_ENCRYPTION_INFO: u32 = 0x21;
const LC_ENCRYPTION_INFO_64: u32 = 0x2c;
const LC_VERSION_MIN_IPHONEOS: u32 = 0x25;
const LC_VERSION_MIN_TVOS: u32 = 0x2f;
const LC_VERSION_MIN_WATCHOS: u32 = 0x30;
const LC_BUILD_VERSION: u32 = 0x32;

/// (device platform, its simulator platform, CFBundleSupportedPlatforms device / simulator name, DTPlatformName)
const PLATFORMS: [(u32, u32, &str, &str, &str); 4] = [
    (2, 7, "iPhoneOS", "iPhoneSimulator", "iphonesimulator"),
    (3, 8, "AppleTVOS", "AppleTVSimulator", "appletvsimulator"),
    (4, 9, "WatchOS", "WatchSimulator", "watchsimulator"),
    (11, 12, "XROS", "XRSimulator", "xrsimulator"),
];

pub fn platform_label(p: u32) -> &'static str {
    match p {
        1 => "macOS",
        2 => "iOS",
        3 => "tvOS",
        4 => "watchOS",
        6 => "Mac Catalyst",
        7 => "iOS Simulator",
        8 => "tvOS Simulator",
        9 => "watchOS Simulator",
        11 => "visionOS",
        12 => "visionOS Simulator",
        _ => "unknown platform",
    }
}

fn simulator_of(p: u32) -> Option<u32> {
    PLATFORMS.iter().find(|x| x.0 == p).map(|x| x.1)
}

fn is_simulator(p: u32) -> bool {
    PLATFORMS.iter().any(|x| x.1 == p)
}

// Every read of a file's bytes is bounds-checked: a malformed Mach-O is an error, never a panic (an .ipa is untrusted
// input, and a panic in the MCP server would end it with every pool lease it holds).
fn bytes_at<const N: usize>(b: &[u8], o: usize) -> Result<[u8; N]> {
    o.checked_add(N).and_then(|e| b.get(o..e)).map(|s| s.try_into().unwrap()).ok_or_else(|| anyhow::anyhow!("truncated Mach-O (read at {o:#x} past the end, {:#x})", b.len()))
}
fn rd32(b: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes_at(b, o)?))
}
fn rd64(b: &[u8], o: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes_at(b, o)?))
}
fn rd32be(b: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(bytes_at(b, o)?))
}
fn wr32(b: &mut [u8], o: usize, v: u32) -> Result<()> {
    let n = b.len();
    o.checked_add(4).and_then(|e| b.get_mut(o..e)).ok_or_else(|| anyhow::anyhow!("write at {o:#x} past the end ({n:#x})"))?.copy_from_slice(&v.to_le_bytes());
    Ok(())
}

/// What one Mach-O file is and what the conversion did to it.
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Binary {
    /// path inside the bundle
    pub path: String,
    /// platform before (LC_BUILD_VERSION / LC_VERSION_MIN_*), 0 = none recorded
    pub platform: u32,
    pub platform_name: String,
    /// FairPlay: cryptid != 0
    pub encrypted: bool,
    /// slices of a fat file other than arm64 that were dropped (armv7, arm64e, x86_64)
    pub dropped_slices: Vec<String>,
    /// has entitlements in its signature (kept)
    pub entitlements: bool,
    pub changed: bool,
}

fn cpu_name(cpu: u32, sub: u32) -> String {
    match (cpu, sub & 0xff) {
        (CPU_TYPE_ARM64, 2) => "arm64e".into(),
        (CPU_TYPE_ARM64, _) => "arm64".into(),
        (0x0200_000c, _) => "arm64_32".into(),
        (12, _) => "armv7".into(),
        (0x0100_0007, _) => "x86_64".into(),
        (7, _) => "i386".into(),
        _ => format!("cpu {cpu:#x}"),
    }
}

/// Load-command facts of a thin 64-bit image.
#[derive(Debug, Default)]
struct Scan {
    platform: u32,
    encrypted: bool,
    /// the signature's entitlements plist (XML)
    entitlements: Option<Vec<u8>>,
}

/// (ncmds, end of the load commands) of a thin 64-bit image, checked against its length
fn header(b: &[u8]) -> Result<(usize, usize)> {
    anyhow::ensure!(b.len() >= 32 && rd32(b, 0)? == MH_MAGIC_64, "not a 64-bit Mach-O");
    let (ncmds, sizeofcmds) = (rd32(b, 16)? as usize, rd32(b, 20)? as usize);
    let end = 32usize.checked_add(sizeofcmds).filter(|e| *e <= b.len()).ok_or_else(|| anyhow::anyhow!("truncated load commands"))?;
    Ok((ncmds, end))
}

/// The next load command at `off`: (cmd, cmdsize), the whole command inside the load commands
fn load_command(b: &[u8], off: usize, end: usize) -> Result<(u32, usize)> {
    anyhow::ensure!(off.checked_add(8).is_some_and(|e| e <= end), "load commands run past sizeofcmds at {off:#x}");
    let (cmd, cs) = (rd32(b, off)?, rd32(b, off + 4)? as usize);
    anyhow::ensure!(cs >= 8 && off.checked_add(cs).is_some_and(|e| e <= end), "bad load command at {off:#x}");
    let min = match cmd {
        LC_BUILD_VERSION => 24,
        LC_VERSION_MIN_IPHONEOS | LC_VERSION_MIN_TVOS | LC_VERSION_MIN_WATCHOS => 16,
        LC_ENCRYPTION_INFO => 20,
        LC_ENCRYPTION_INFO_64 => 24,
        LC_CODE_SIGNATURE => 16,
        LC_SEGMENT_64 => 72,
        _ => 8,
    };
    anyhow::ensure!(cs >= min, "load command {cmd:#x} at {off:#x} is {cs} bytes, shorter than its {min}");
    if cmd == LC_SEGMENT_64 {
        let nsects = rd32(b, off + 64)? as usize;
        anyhow::ensure!(nsects.checked_mul(80).and_then(|n| n.checked_add(72)).is_some_and(|n| n <= cs), "LC_SEGMENT_64 at {off:#x}: {nsects} sections don't fit its {cs} bytes");
    }
    Ok((cmd, cs))
}

fn scan_thin(b: &[u8]) -> Result<Scan> {
    let (ncmds, end) = header(b)?;
    let mut s = Scan::default();
    let mut off = 32;
    for _ in 0..ncmds {
        let (cmd, cs) = load_command(b, off, end)?;
        match cmd {
            LC_BUILD_VERSION => s.platform = rd32(b, off + 8)?,
            LC_VERSION_MIN_IPHONEOS if s.platform == 0 => s.platform = 2,
            LC_VERSION_MIN_TVOS if s.platform == 0 => s.platform = 3,
            LC_VERSION_MIN_WATCHOS if s.platform == 0 => s.platform = 4,
            LC_ENCRYPTION_INFO | LC_ENCRYPTION_INFO_64 => s.encrypted |= rd32(b, off + 16)? != 0,
            LC_CODE_SIGNATURE => s.entitlements = signature_entitlements(b, rd32(b, off + 8)? as usize, rd32(b, off + 12)? as usize),
            _ => {}
        }
        off += cs;
    }
    Ok(s)
}

/// The entitlements blob (slot 5, magic 0xfade7171) of an embedded signature superblob (0xfade0cc0), big-endian.
fn signature_entitlements(b: &[u8], off: usize, size: usize) -> Option<Vec<u8>> {
    let sig = b.get(off..off.checked_add(size)?)?;
    if rd32be(sig, 0).ok()? != 0xfade_0cc0 {
        return None;
    }
    let count = rd32be(sig, 8).ok()? as usize;
    for i in 0..count.min(sig.len() / 8) {
        let e = 12 + i * 8;
        if rd32be(sig, e).ok()? != 5 {
            continue;
        }
        let o = rd32be(sig, e + 4).ok()? as usize;
        if rd32be(sig, o).ok()? != 0xfade_7171 {
            return None;
        }
        let len = rd32be(sig, o + 4).ok()? as usize;
        let body = sig.get(o.checked_add(8)?..o.checked_add(len)?)?.to_vec();
        // an empty plist (<dict/>) is no entitlements
        let txt = String::from_utf8_lossy(&body);
        return (txt.contains("<key>")).then_some(body);
    }
    None
}

/// Retags a thin 64-bit image in place for the simulator. Returns whether anything changed.
fn retag_thin(b: &mut [u8]) -> Result<bool> {
    let (ncmds, end) = header(b)?;
    let sizeofcmds = end - 32;
    let mut off = 32;
    let mut changed = false;
    let mut vmin: Option<(usize, u32)> = None;
    let mut has_bv = false;
    // the lowest file offset any section's (or non-zero-offset segment's) data starts at: the header padding ends there
    let mut first_data = b.len();
    for _ in 0..ncmds {
        let (cmd, cs) = load_command(b, off, end)?;
        match cmd {
            LC_BUILD_VERSION => {
                has_bv = true;
                let p = rd32(b, off + 8)?;
                if let Some(sim) = simulator_of(p) {
                    wr32(b, off + 8, sim)?;
                    changed = true;
                }
            }
            LC_VERSION_MIN_IPHONEOS | LC_VERSION_MIN_TVOS | LC_VERSION_MIN_WATCHOS => {
                anyhow::ensure!(cs == 16, "LC_VERSION_MIN at {off:#x} is {cs} bytes, not 16");
                let p = match cmd {
                    LC_VERSION_MIN_IPHONEOS => 2,
                    LC_VERSION_MIN_TVOS => 3,
                    _ => 4,
                };
                vmin = Some((off, p));
            }
            LC_SEGMENT_64 => {
                // load_command checked that the nsects sections fit in the command
                let nsects = rd32(b, off + 64)? as usize;
                for i in 0..nsects {
                    let s = off + 72 + i * 80;
                    let (soff, flags) = (rd32(b, s + 48)? as usize, rd32(b, s + 64)?);
                    // zerofill sections (S_ZEROFILL 1, S_GB_ZEROFILL 0xc, S_THREAD_LOCAL_ZEROFILL 0x12) have no file data
                    if soff != 0 && !matches!(flags & 0xff, 0x1 | 0xc | 0x12) {
                        first_data = first_data.min(soff);
                    }
                }
                let fileoff = rd64(b, off + 40)?;
                let filesize = rd64(b, off + 48)?;
                if fileoff != 0 && filesize != 0 {
                    first_data = first_data.min(usize::try_from(fileoff).unwrap_or(usize::MAX));
                }
            }
            _ => {}
        }
        off += cs;
    }
    if let (Some((at, p)), false) = (vmin, has_bv) {
        // LC_VERSION_MIN_* {cmd, size 16, version, sdk} -> LC_BUILD_VERSION {cmd, size 24, platform, minos, sdk, ntools 0}:
        // 8 more bytes, taken from the padding after the load commands
        anyhow::ensure!(end + 8 <= first_data && end + 8 <= b.len(), "no room in the Mach-O header to add LC_BUILD_VERSION (old LC_VERSION_MIN binary linked without header padding)");
        let (ver, sdk) = (rd32(b, at + 8)?, rd32(b, at + 12)?);
        b.copy_within(at + 16..end, at + 24);
        let sim = simulator_of(p).unwrap();
        for (i, v) in [LC_BUILD_VERSION, 24, sim, ver, sdk, 0].into_iter().enumerate() {
            wr32(b, at + i * 4, v)?;
        }
        wr32(b, 20, (sizeofcmds + 8) as u32)?;
        changed = true;
    }
    Ok(changed)
}

fn is_macho(head: &[u8]) -> bool {
    Fat::parse(head).is_some() || matches!(crate::macho::le32(head, 0), Some(MH_MAGIC_64 | MH_MAGIC))
}

/// Reads a Mach-O file: the arm64 image (from a fat file: its arm64 slice), dropped slices, and an error for a file
/// without one.
fn arm64_image(bytes: &[u8]) -> Result<(Vec<u8>, Vec<String>, bool)> {
    rd32be(bytes, 0)?; // shorter than a magic: the read's error
    if let Some(fat) = Fat::parse(bytes) {
        let n = rd32be(bytes, 4)? as usize;
        let slices = (0..n).map(|i| fat.arch(i).context("truncated fat header")).collect::<Result<Vec<_>>>()?;
        let pick = slices.iter().find(|a| a.cputype == CPU_TYPE_ARM64 && a.cpusubtype & 0xff != 2);
        let names: Vec<String> = slices.iter().map(|a| cpu_name(a.cputype, a.cpusubtype)).collect();
        let Some(&crate::macho::FatArch { offset: o, size: s, .. }) = pick else { bail!("no arm64 slice (has {})", names.join(", ")) };
        let slice = usize::try_from(o).ok().zip(usize::try_from(s).ok()).and_then(|(o, s)| bytes.get(o..o.checked_add(s)?)).ok_or_else(|| anyhow::anyhow!("truncated fat slice"))?;
        let dropped = names.into_iter().filter(|n| n != "arm64").collect();
        return Ok((slice.to_vec(), dropped, true));
    }
    anyhow::ensure!(bytes.len() >= 12, "truncated Mach-O header");
    if rd32(bytes, 0)? == 0xfeed_face {
        bail!("32-bit Mach-O ({}): only arm64 runs", cpu_name(rd32(bytes, 4)?, rd32(bytes, 8)?));
    }
    let (cpu, sub) = (rd32(bytes, 4)?, rd32(bytes, 8)?);
    if cpu != CPU_TYPE_ARM64 || sub & 0xff == 2 {
        bail!("built for {}: only arm64 runs", cpu_name(cpu, sub));
    }
    Ok((bytes.to_vec(), vec![], false))
}

/// Regular files below `root` (symlinks are not followed), sorted
fn files_below(root: &Path) -> Result<Vec<PathBuf>> {
    let (mut dirs, mut files) = (vec![root.to_path_buf()], vec![]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| dir.display().to_string())? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn machos(app: &Path) -> Result<Vec<PathBuf>> {
    Ok(files_below(app)?
        .into_iter()
        .filter(|p| {
            let mut h = [0u8; 4];
            std::fs::File::open(p).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut h)).is_ok() && is_macho(&h)
        })
        .collect())
}

/// `x86sim devapp convert|inspect --json`: what the input is, and the simulator .app made of it
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Prepared {
    pub schema: crate::json::Schema<1>,
    /// the .app to install (the input itself for a simulator .app)
    pub app: PathBuf,
    /// what the input was: "simulator app", "device app", "ipa", "xcarchive"
    pub kind: String,
    /// a device build was turned into a simulator one
    pub converted: bool,
    pub binaries: Vec<Binary>,
    pub notes: Vec<String>,
}

/// Is `p` something `prepare` takes (an .app / .ipa / .xcarchive, or a zip / tarball holding one)?
pub fn accepts(p: &Path) -> bool {
    let e = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(e.as_str(), "app" | "ipa" | "xcarchive" | "zip" | "tar" | "tgz") || p.to_string_lossy().to_lowercase().ends_with(".tar.gz")
}

/// Work dir for conversions: $X86SIM_SCRATCH/devapp/<n> (never /tmp: it is RAM on this host).
pub fn work_dir() -> PathBuf {
    crate::aot::scratch().join("devapp")
}

/// The single .app in `dir` (Payload/ of an ipa, Products/Applications/ of an archive). A symlinked .app is refused:
/// converting "it" would rewrite and re-sign whatever it points at.
fn only_app(dir: &Path, what: &str) -> Result<PathBuf> {
    let apps: Vec<PathBuf> =
        std::fs::read_dir(dir).with_context(|| format!("{what}: no {}", dir.display()))?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "app")).collect();
    match apps.len() {
        1 => {
            let m = apps[0].symlink_metadata()?;
            anyhow::ensure!(!m.file_type().is_symlink(), "{what}: {} is a symbolic link, not an app bundle", apps[0].display());
            anyhow::ensure!(m.is_dir(), "{what}: {} is not a directory", apps[0].display());
            Ok(apps[0].clone())
        }
        0 => bail!("{what}: no .app in {}", dir.display()),
        _ => bail!("{what}: more than one .app in {}", dir.display()),
    }
}

/// Limits for an unpacked .ipa (a zip bomb would otherwise fill the scratch disk): the biggest App Store apps are a
/// few GB unpacked.
pub const MAX_UNPACKED_BYTES: u64 = 16 << 30;
pub const MAX_UNPACKED_FILES: u64 = 200_000;

/// Refuses an archive entry name that would land outside the extraction dir (unzip strips these, but we don't rely on
/// it): absolute, with a ".." component, backslash, NUL, or control characters.
fn safe_entry_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('/')
        && !n.starts_with('\\')
        && !n.contains('\\')
        && !n.contains('\0')
        && !n.bytes().any(|b| b < 0x20 || b == 0x7f)
        && !n.split('/').any(|c| c == "..")
}

/// Normalizes a tar entry name strictly via `Path::components()`, rejecting internal `.`, `..`, `//`,
/// control chars, and backslashes (C-escaped tar names). Returns `Ok(None)` only for top-level `.`/`./` dir.
fn normalize_tar_path(raw: &str, is_dir: bool) -> Result<Option<String>> {
    anyhow::ensure!(safe_entry_name(raw), "the archive has an entry outside its own folder: {raw:?}");
    let stripped = raw.strip_prefix("./").unwrap_or(raw);
    let trimmed = stripped.strip_suffix('/').unwrap_or(stripped);
    if trimmed.is_empty() || trimmed == "." {
        if is_dir && (raw == "." || raw == "./") {
            return Ok(None);
        }
        bail!("the archive has an entry outside its own folder: {raw:?}");
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        anyhow::ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "the archive has an unsafe path segment {seg:?} in {raw:?}"
        );
        parts.push(seg);
    }
    // Cross-check with Path::components() to guarantee exclusively Normal segments.
    let joined = parts.join("/");
    for c in Path::new(&joined).components() {
        anyhow::ensure!(
            matches!(c, std::path::Component::Normal(_)),
            "the archive has an entry outside its own folder: {raw:?}"
        );
    }
    Ok(Some(joined))
}

/// Parses the 5 fixed columns of `LC_ALL=C tar --numeric-owner -tvf` (`perms owner size date time <rest>`)
/// and returns `(kind, size, rest)` so symlink targets can be extracted by stripping exact `name + " -> "`
/// rather than splitting on the first `" -> "` (which fails when `name` itself contains `" -> "`).
fn split_tar_long_columns(long: &str) -> Option<(char, u64, &str)> {
    let bytes = long.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut cols: [&str; 5] = [""; 5];
    for col in &mut cols {
        while i < len && bytes[i] == b' ' {
            i += 1;
        }
        let start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if start == i {
            return None;
        }
        *col = &long[start..i];
    }
    if i >= len || bytes[i] != b' ' {
        return None;
    }
    i += 1;
    let kind = cols[0].chars().next()?;
    let size = cols[2].parse::<u64>().ok().unwrap_or(0);
    Some((kind, size, &long[i..]))
}

/// Every symlink under `root` must resolve inside `root` (a link to /home/... or ../../ would let the conversion write
/// through it). Dangling links are refused too: their target could be created later.
pub fn check_contained(root: &Path) -> Result<()> {
    let base = root.canonicalize().with_context(|| root.display().to_string())?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).with_context(|| d.display().to_string())? {
            let e = e?;
            let (p, t) = (e.path(), e.file_type()?);
            if t.is_symlink() {
                let to = std::fs::read_link(&p)?;
                let ok = !to.is_absolute() && p.canonicalize().is_ok_and(|r| r.starts_with(&base));
                anyhow::ensure!(ok, "{}: a symbolic link to {} outside the bundle", p.strip_prefix(root).unwrap_or(&p).display(), to.display());
            } else if t.is_dir() {
                stack.push(p);
            } else {
                anyhow::ensure!(t.is_file(), "{}: not a regular file, directory or symlink", p.strip_prefix(root).unwrap_or(&p).display());
            }
        }
    }
    Ok(())
}

/// Size and file count of a tree (symlinks not followed)
fn tree_size(root: &Path) -> (u64, u64) {
    let (mut bytes, mut files) = (0u64, 0u64);
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            files = files.saturating_add(1);
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                _ => {
                    let len = e.path().symlink_metadata().map(|m| m.len()).unwrap_or(0);
                    bytes = bytes.saturating_add(len);
                }
            }
        }
    }
    (bytes, files)
}

/// Unpacks an .ipa/.zip into `un` safely in-process using `zip::ZipArchive` + `crate::safepath`:
/// entry names, types, declared sizes, and streamed decompressed bytes are strictly capped, and all
/// symlinks are validated against `un` and materialized ONLY after regular files and directories so
/// a symlink-then-file zip-slip archive can never write outside `un`.
fn unpack(ipa: &Path, un: &Path, max_bytes: u64, max_files: u64) -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let file = std::fs::File::open(ipa).with_context(|| format!("opening {}", ipa.display()))?;
    let mut archive = zip::ZipArchive::new(file).with_context(|| format!("reading zip {}", ipa.display()))?;
    let count = archive.len() as u64;
    anyhow::ensure!(count <= max_files, "the archive has {count} entries (more than {max_files})");

    // Pass 1: validate every entry's name, type, and declared size before touching the filesystem.
    let mut declared_bytes = 0u64;
    let mut symlink_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut entry_paths: Vec<String> = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let raw = entry.name()?.into_owned();
        anyhow::ensure!(safe_entry_name(&raw), "the archive has an entry outside its own folder: {raw:?}");
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| anyhow::anyhow!("the archive has an entry outside its own folder: {raw:?}"))?;
        if let Some(mode) = entry.unix_mode() {
            let ftype = mode & 0o170000;
            anyhow::ensure!(
                matches!(ftype, 0 | 0o040000 | 0o100000 | 0o120000),
                "the archive has an entry that is not a file, folder or symbolic link: {raw:?}"
            );
        }
        declared_bytes = declared_bytes.saturating_add(entry.size());
        anyhow::ensure!(declared_bytes <= max_bytes, "the archive unpacks to {declared_bytes} bytes (more than {max_bytes})");
        let norm = enclosed.to_string_lossy().trim_end_matches('/').to_string();
        if entry.is_symlink() {
            symlink_dirs.insert(norm.clone());
        }
        entry_paths.push(norm);
    }
    // Reject any archive where an entry traverses beneath a symlink entry declared in the same archive.
    for p in &entry_paths {
        let mut cur = Path::new(p).parent();
        while let Some(anc) = cur {
            let anc_s = anc.to_string_lossy();
            if anc_s.is_empty() {
                break;
            }
            anyhow::ensure!(
                !symlink_dirs.contains(anc_s.as_ref()),
                "the archive writes {p:?} through symbolic link {anc_s:?}"
            );
            cur = anc.parent();
        }
    }

    // Pass 2: extract directories and regular files via safepath; defer symlinks until all files are written.
    let mut total_bytes = 0u64;
    let mut deferred_symlinks: Vec<(PathBuf, PathBuf, String)> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let raw = entry.name()?.into_owned();
        let rel = entry
            .enclosed_name()
            .ok_or_else(|| anyhow::anyhow!("the archive has an entry outside its own folder: {raw:?}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        if entry.is_symlink() {
            let mut raw_target = Vec::new();
            entry.by_ref().take(4097).read_to_end(&mut raw_target)?;
            anyhow::ensure!(raw_target.len() <= 4096, "symlink {raw:?} target exceeds 4096 bytes");
            let target = String::from_utf8(raw_target).map_err(|_| anyhow::anyhow!("symlink {raw:?} has non-UTF-8 target"))?;
            let _ = crate::safepath::validate_symlink_target(un, &rel, Path::new(&target))?;
            let dst = crate::safepath::join(un, &rel)?;
            deferred_symlinks.push((rel, dst, target));
        } else if entry.is_dir() {
            crate::safepath::create_dir_all(un, &rel)?;
        } else {
            let dst = crate::safepath::join(un, &rel)?;
            if let Some(parent_rel) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
                crate::safepath::create_dir_all(un, parent_rel)?;
            }
            let mut out = crate::safepath::create_file(&dst)?;
            loop {
                let n = entry.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total_bytes = total_bytes.saturating_add(n as u64);
                anyhow::ensure!(
                    total_bytes <= max_bytes,
                    "the archive unpacks to more than {max_bytes} bytes: stopped"
                );
                std::io::Write::write_all(&mut out, &buf[..n])?;
            }
            if let Some(mode) = entry.unix_mode() {
                let safe_mode = (mode & 0o777) | 0o600;
                let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(safe_mode));
            }
        }
    }

    for (rel, dst, target) in deferred_symlinks {
        if let Some(parent_rel) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::safepath::create_dir_all(un, parent_rel)?;
        }
        anyhow::ensure!(
            dst.symlink_metadata().is_err(),
            "archive symlink {} collides with existing entry",
            rel.display()
        );
        std::os::unix::fs::symlink(&target, &dst)?;
    }

    let (b, f) = tree_size(un);
    anyhow::ensure!(b <= max_bytes && f <= max_files, "the archive unpacks to more than {max_bytes} bytes or {max_files} files");
    check_contained(un)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Archive {
    Zip,
    /// plain or gzip-compressed (.tar, .tar.gz, .tgz)
    Tar,
}

/// What kind of archive a file is, by its first bytes (its name may say nothing: a download, `artifact`)
fn archive_format(p: &Path) -> Result<Archive> {
    let mut h = vec![0u8; 512];
    let mut f = std::fs::File::open(p).with_context(|| format!("reading {}", p.display()))?;
    let n = std::io::Read::read(&mut f, &mut h).context("reading the archive")?;
    h.truncate(n);
    if h.starts_with(b"PK\x03\x04") {
        Ok(Archive::Zip)
    } else if h.starts_with(&[0x1f, 0x8b]) || h.get(257..262) == Some(b"ustar") {
        Ok(Archive::Tar)
    } else {
        bail!("{} is not an .ipa, a .zip or a .tar / .tar.gz archive", p.display())
    }
}

/// unpack() for a tarball (plain or gzip): member names, types, symlink targets, and symlink-parent
/// escapes checked BEFORE extraction, tar watched against byte/file caps (with stderr drained to avoid
/// pipe deadlock), final tree_size checked post-extraction, and links checked to stay inside.
fn unpack_tar(tarball: &Path, un: &Path, max_bytes: u64, max_files: u64) -> Result<()> {
    let out = Command::new("tar").args(["--numeric-owner", "-tvf"]).arg(tarball).env("LC_ALL", "C").output().context("running tar")?;
    anyhow::ensure!(out.status.success(), "tar -t: {}", String::from_utf8_lossy(&out.stderr).trim());
    let names = Command::new("tar").args(["-tf"]).arg(tarball).env("LC_ALL", "C").output().context("running tar")?;
    anyhow::ensure!(names.status.success(), "tar -tf: {}", String::from_utf8_lossy(&names.stderr).trim());
    let long_text = String::from_utf8_lossy(&out.stdout);
    let name_text = String::from_utf8_lossy(&names.stdout);
    let longs: Vec<&str> = long_text.lines().collect();
    let shorts: Vec<&str> = name_text.lines().collect();
    anyhow::ensure!(longs.len() == shorts.len(), "tar listing mismatch ({} vs {})", longs.len(), shorts.len());

    let (mut n, mut declared) = (0u64, 0u64);
    let mut symlink_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut non_symlink_paths: Vec<String> = Vec::with_capacity(shorts.len());
    let mut all_paths: Vec<String> = Vec::with_capacity(shorts.len());
    for (&long, &name) in longs.iter().zip(shorts.iter()) {
        let (kind, size, rest) = split_tar_long_columns(long)
            .ok_or_else(|| anyhow::anyhow!("tar listing line could not be parsed: {long:?}"))?;
        anyhow::ensure!(
            matches!(kind, '-' | 'd' | 'l'),
            "the archive has an entry that is not a file, folder or symbolic link: {name:?}"
        );
        let Some(norm) = normalize_tar_path(name, kind == 'd')? else {
            n += 1;
            continue;
        };
        if kind == 'l' {
            let target = rest
                .strip_prefix(name)
                .and_then(|s| s.strip_prefix(" -> "))
                .ok_or_else(|| anyhow::anyhow!("tar symlink entry {name:?} has unreadable or mismatched target"))?;
            anyhow::ensure!(
                !target.contains('\\') && !target.bytes().any(|b| b < 0x20 || b == 0x7f),
                "tar symlink entry {name:?} has unsafe target {target:?}"
            );
            let _ = crate::safepath::validate_symlink_target(un, Path::new(&norm), Path::new(target))?;
            symlink_dirs.insert(norm.clone());
        } else {
            anyhow::ensure!(
                rest == name,
                "tar listing name mismatch (possible C-escaped path): {name:?}"
            );
            non_symlink_paths.push(norm.clone());
        }
        declared = declared.saturating_add(size);
        all_paths.push(norm);
        n += 1;
    }
    anyhow::ensure!(n <= max_files, "the archive has {n} entries (more than {max_files})");
    anyhow::ensure!(declared <= max_bytes, "the archive unpacks to {declared} bytes (more than {max_bytes})");
    for p in &non_symlink_paths {
        anyhow::ensure!(
            !symlink_dirs.contains(p.as_str()),
            "the archive overwrites symbolic link {p:?}"
        );
    }
    for p in &all_paths {
        let mut cur = Path::new(p).parent();
        while let Some(anc) = cur {
            let anc_s = anc.to_string_lossy();
            if anc_s.is_empty() {
                break;
            }
            anyhow::ensure!(
                !symlink_dirs.contains(anc_s.as_ref()),
                "the archive writes {p:?} through symbolic link {anc_s:?}"
            );
            cur = anc.parent();
        }
    }
    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .args(["-xf"])
        .arg(tarball)
        .args(["--no-same-owner", "--no-overwrite-dir", "-C"])
        .arg(un)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let child = crate::proc_guard::spawn_guarded(&mut tar_cmd).context("running tar")?;
    watch(child, "tar", un, (max_bytes, max_files), Duration::from_millis(250), Duration::ZERO)?;
    let (b, f) = tree_size(un);
    anyhow::ensure!(b <= max_bytes && f <= max_files, "the archive unpacks to more than {max_bytes} bytes or {max_files} files");
    check_contained(un)
}

/// Waits for an unpacker (`what`) writing into `un`, its tree measured every `every` (polled each `tick`) and the
/// unpacker stopped once it is past the caps (bytes, files); drains stderr on a background thread so >64 KiB of
/// warnings can never deadlock the child.
fn watch(mut child: std::process::Child, what: &str, un: &Path, (max_bytes, max_files): (u64, u64), tick: Duration, every: Duration) -> Result<()> {
    let stderr_handle = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut err = String::new();
            let _ = std::io::Read::read_to_string(&mut e, &mut err);
            err
        })
    });
    let mut last = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        std::thread::sleep(tick);
        if last.elapsed() >= every {
            last = Instant::now();
            let (b, f) = tree_size(un);
            if b > max_bytes || f > max_files {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                bail!("the archive unpacks to more than {max_bytes} bytes or {max_files} files: stopped");
            }
        }
    };
    let err = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    anyhow::ensure!(status.success(), "{what}: {}", err.trim());
    Ok(())
}

/// The one .app in an unpacked archive: at its top or a few folders down (`Build/Products/Debug-iphonesimulator/`),
/// or the app of the one .xcarchive in it. macOS's __MACOSX resource-fork folder is skipped.
fn app_in_archive(un: &Path, what: &str) -> Result<PathBuf> {
    let (mut apps, mut archives) = (vec![], vec![]);
    let mut stack = vec![(un.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let p = e.path();
            if !e.file_type().is_ok_and(|t| t.is_dir()) || e.file_name() == "__MACOSX" {
                continue;
            }
            match p.extension().and_then(|x| x.to_str()) {
                Some("app") => apps.push(p),
                Some("xcarchive") => archives.push(p),
                _ if depth < 5 => stack.push((p, depth + 1)),
                _ => {}
            }
        }
    }
    match (apps.len(), archives.len()) {
        (1, 0) => only_app(apps[0].parent().unwrap_or(un), what),
        (0, 1) => only_app(&archives[0].join("Products/Applications"), what),
        (0, 0) => bail!("{what}: no .app or .xcarchive in it"),
        _ => {
            let rel: Vec<String> = apps.iter().chain(&archives).map(|p| p.strip_prefix(un).unwrap_or(p).display().to_string()).collect();
            bail!("{what}: more than one app in it ({}): unpack it and give the one to install", rel.join(", "))
        }
    }
}

/// Where `fetch` keeps downloads: $XDG_CACHE_HOME/x86sim/downloads, else ~/.cache/x86sim/downloads (never /tmp: RAM)
pub fn downloads_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    base.join("x86sim/downloads")
}

pub fn is_url(s: &str) -> bool {
    let l = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://")
}

fn ensure_remote_fetch_allowed(input: &str, devices_only: bool) -> Result<()> {
    if devices_only {
        bail!("remote app URL downloads are disabled when X86SIM_MCP_DEVICES_ONLY is set: {input:?}");
    }
    Ok(())
}

/// An http(s) URL downloaded (curl) into downloads_dir()/<hash of the URL>/<its file name>; asked again, the copy is
/// kept when the server says it has not changed (If-Modified-Since). Anything else is returned as it is.
pub fn fetch(input: &str) -> Result<PathBuf> {
    if !is_url(input) {
        return Ok(PathBuf::from(input));
    }
    ensure_remote_fetch_allowed(input, std::env::var_os("X86SIM_MCP_DEVICES_ONLY").is_some())?;
    use sha2::Digest;
    let key = crate::hex(&sha2::Sha256::digest(input.as_bytes())[..8]);
    let name = input.split(['?', '#']).next().unwrap_or("").rsplit('/').next().filter(|n| !n.is_empty() && *n != "." && *n != "..").unwrap_or("download");
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-+".contains(c) { c } else { '_' }).collect();
    let dir = downloads_dir().join(key);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join(&name);
    let part = dir.join(format!(".{name}.part"));
    let _ = std::fs::remove_file(&part);
    let mut c = Command::new("curl");
    c.args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "2", "--retry-delay", "2", "--proto", "=https,http", "--proto-redir", "=https,http", "--max-filesize"])
        .arg(MAX_UNPACKED_BYTES.to_string());
    c.args(["-H", "User-Agent: x86sim", "-w", "%{http_code}", "-o"]).arg(&part);
    if file.is_file() {
        c.arg("-z").arg(&file);
    }
    let out = c.arg("--").arg(input).stdin(std::process::Stdio::null()).output().context("running curl")?;
    let code = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        let _ = std::fs::remove_file(&part);
        bail!("downloading {input}: {} (HTTP {code})", String::from_utf8_lossy(&out.stderr).trim());
    }
    if code == "304" && file.is_file() {
        let _ = std::fs::remove_file(&part);
        return Ok(file);
    }
    std::fs::rename(&part, &file)?;
    // a download of an .app is a zip or tarball whatever its name ends in: install reads its first bytes
    Ok(file)
}

/// Turns `input` (.app, .ipa, .xcarchive) into a simulator .app. `work`: a fresh dir for the unpacked / converted copy
/// (made; its old contents removed).
pub fn prepare(input: &Path, work: &Path) -> Result<Prepared> {
    prepare_opts(input, work, true)
}

/// What `prepare` would find, without converting anything (an .ipa is still unpacked into `work` to look inside)
pub fn inspect(input: &Path, work: &Path) -> Result<Prepared> {
    prepare_opts(input, work, false)
}

fn prepare_opts(input: &Path, work: &Path, convert: bool) -> Result<Prepared> {
    let input = input.canonicalize().with_context(|| input.display().to_string())?;
    let ext = input.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut notes = vec![];
    let fresh = |d: &Path| -> Result<()> {
        if d.exists() {
            std::fs::remove_dir_all(d)?;
        }
        std::fs::create_dir_all(d)?;
        Ok(())
    };
    let (src, mut kind, unpacked) = if input.is_dir() && ext == "app" {
        (input.clone(), "app", false)
    } else if input.is_dir() && ext == "xcarchive" {
        (only_app(&input.join("Products/Applications"), "xcarchive")?, "xcarchive", false)
    } else if input.is_file() {
        let format = archive_format(&input)?;
        fresh(work)?;
        let un = work.join("unpacked");
        std::fs::create_dir_all(&un)?;
        // X86SIM_DEVAPP_MAX_MB: a lower cap (tests/devapp/hostile.sh); never a higher one
        let max = std::env::var("X86SIM_DEVAPP_MAX_MB").ok().and_then(|v| v.parse::<u64>().ok()).map(|m| (m << 20).min(MAX_UNPACKED_BYTES)).unwrap_or(MAX_UNPACKED_BYTES);
        match format {
            Archive::Zip => unpack(&input, &un, max, MAX_UNPACKED_FILES)?,
            Archive::Tar => unpack_tar(&input, &un, max, MAX_UNPACKED_FILES)?,
        }
        if un.join("Payload").is_dir() {
            (only_app(&un.join("Payload"), "ipa")?, "ipa", true)
        } else {
            // a CI / cloud build's artifact: the .app (or an .xcarchive) somewhere in a zip or tarball
            let what = if format == Archive::Zip { "zip archive" } else { "tar archive" };
            (app_in_archive(&un, what)?, what, true)
        }
    } else {
        bail!("{}: give an .app, .ipa, .xcarchive, or a .zip / .tar.gz / .tar holding one", input.display());
    };
    if !src.join("Info.plist").is_file() && src.join("Contents/Info.plist").is_file() {
        bail!(
            "{} is a macOS .app bundle (Contents/Info.plist), not an iOS Simulator app. Rebuild for arm64-apple-ios-simulator / -sdk iphonesimulator before installing on x86sim.",
            src.display()
        );
    }
    anyhow::ensure!(src.join("Info.plist").is_file(), "{} is not an app bundle (no Info.plist)", src.display());

    // look first: what platform, encryption, slices
    let files = machos(&src)?;
    let exe = info_value(&src, "CFBundleExecutable").unwrap_or_default();
    anyhow::ensure!(!exe.is_empty() && files.contains(&src.join(&exe)), "{}: its executable {exe:?} (CFBundleExecutable) is missing or not a Mach-O", src.display());
    let mut bins = vec![];
    let mut problems = vec![];
    for f in &files {
        let rel = f.strip_prefix(&src).unwrap_or(f).to_string_lossy().into_owned();
        let bytes = std::fs::read(f)?;
        let (img, dropped, _) = match arm64_image(&bytes) {
            Ok(x) => x,
            Err(e) => {
                problems.push(format!("{rel}: {e}"));
                continue;
            }
        };
        let s = scan_thin(&img).with_context(|| rel.clone())?;
        bins.push(Binary {
            path: rel,
            platform: s.platform,
            platform_name: platform_label(s.platform).into(),
            encrypted: s.encrypted,
            dropped_slices: dropped,
            entitlements: s.entitlements.is_some(),
            changed: false,
        });
    }
    let enc: Vec<&str> = bins.iter().filter(|b| b.encrypted).map(|b| b.path.as_str()).collect();
    if !enc.is_empty() {
        bail!(
            "{} is encrypted with FairPlay (an App Store download: LC_ENCRYPTION_INFO cryptid=1 in {}). It only runs on the device it was bought for; install a development / ad-hoc / enterprise export (Xcode: Product > Archive > Distribute App > Debugging or Release Testing) or the simulator build",
            input.file_name().unwrap_or_default().to_string_lossy(),
            enc.join(", ")
        );
    }
    anyhow::ensure!(problems.is_empty(), "can't run in the simulator: {}", problems.join("; "));
    let other: Vec<String> = bins.iter().filter(|b| !matches!(b.platform, 0 | 2 | 3 | 4 | 11) && !is_simulator(b.platform)).map(|b| format!("{} ({})", b.path, b.platform_name)).collect();
    anyhow::ensure!(other.is_empty(), "built for another platform: {}", other.join(", "));
    let needs = bins.iter().any(|b| simulator_of(b.platform).is_some() || !b.dropped_slices.is_empty());
    if !needs {
        kind = if kind == "app" { "simulator app" } else { kind };
        return Ok(Prepared { app: src, kind: kind.into(), converted: false, binaries: bins, notes, ..Default::default() });
    }
    if kind == "app" {
        kind = "device app";
    }
    if !convert {
        notes.push("a device build: install converts it for the simulator".into());
        return Ok(Prepared { app: src, kind: kind.into(), converted: false, binaries: bins, notes, ..Default::default() });
    }

    // convert a copy
    let dst = if unpacked {
        src.clone()
    } else {
        fresh(work)?;
        let dst = work.join(src.file_name().unwrap());
        let out = Command::new("cp").args(["-a", "--reflink=auto"]).arg(&src).arg(&dst).output().context("copying the app")?;
        anyhow::ensure!(out.status.success(), "cp: {}", String::from_utf8_lossy(&out.stderr).trim());
        dst
    };
    // the copy (or the unpacked .ipa, checked already) is written to below: no link in it may lead out of it
    check_contained(&dst)?;
    let ents_dir = work.join("entitlements");
    std::fs::create_dir_all(&ents_dir)?;
    let mut scoped: Vec<(String, PathBuf)> = vec![];
    for b in bins.iter_mut() {
        let p = dst.join(&b.path);
        let bytes = std::fs::read(&p)?;
        let (mut img, _, thinned) = arm64_image(&bytes)?;
        let ents = scan_thin(&img)?.entitlements;
        let changed = retag_thin(&mut img).with_context(|| b.path.clone())?;
        if changed || thinned {
            std::fs::write(&p, &img)?;
            b.changed = true;
        }
        if let Some(e) = ents {
            let f = ents_dir.join(format!("{}.plist", scoped.len()));
            std::fs::write(&f, e)?;
            scoped.push((b.path.clone(), f));
        }
    }
    let dropped: Vec<String> = bins.iter().filter(|b| !b.dropped_slices.is_empty()).map(|b| format!("{} ({})", b.path, b.dropped_slices.join(", "))).collect();
    if !dropped.is_empty() {
        notes.push(format!("kept the arm64 slice only: {}", dropped.join("; ")));
    }
    let plists = retag_plists(&dst, bins.iter().find(|b| b.path == exe).map(|b| b.platform))?;
    notes.push(format!("Info.plist platform keys set to the simulator in {plists} bundle(s)"));
    sign(&dst, &scoped)?;
    notes.push(format!("ad-hoc signed; entitlements kept for {} binar{}", scoped.len(), if scoped.len() == 1 { "y" } else { "ies" }));
    if dst.join("embedded.mobileprovision").exists() {
        notes.push("embedded.mobileprovision left in place (the simulator does not read it)".into());
    }
    if let Some(n) = flutter_release_note(&dst) {
        notes.push(n);
    }
    Ok(Prepared { app: dst, kind: kind.into(), converted: true, binaries: bins, notes, ..Default::default() })
}

/// A Flutter release build (Dart compiled ahead of time: no kernel snapshot in App.framework) runs on x86Sim but its
/// engine draws nothing yet (Impeller asks for wide-gamut BGRA10_XR drawables the Metal-to-Vulkan service does not make
/// over an IOSurface); the simulator build is what Flutter itself runs on a simulator
fn flutter_release_note(app: &Path) -> Option<String> {
    let fws = app.join("Frameworks");
    (fws.join("Flutter.framework").is_dir() && fws.join("App.framework/flutter_assets").is_dir() && !fws.join("App.framework/flutter_assets/kernel_blob.bin").exists()).then(|| {
        "a Flutter release (device) build: its screen stays black on x86Sim; build the app for the simulator instead (x86sim dev build / dev_run in the app's folder: debug, Flutter's simulator engine, as on a Mac)".into()
    })
}

/// Rewrites the platform keys of every bundle's Info.plist (XML or binary, kept in its format). Returns how many.
fn retag_plists(app: &Path, main_platform: Option<u32>) -> Result<usize> {
    fn walk(d: &Path, top: bool, main_platform: Option<u32>, n: &mut usize) -> Result<()> {
        let p = d.join("Info.plist");
        if (top || d.extension().is_some()) && p.symlink_metadata().is_ok_and(|m| m.is_file()) {
            *n += usize::from(retag(&p, top, main_platform)?);
        }
        for e in std::fs::read_dir(d)?.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&e.path(), false, main_platform, n)?;
            }
        }
        Ok(())
    }
    fn retag(p: &Path, top: bool, main_platform: Option<u32>) -> Result<bool> {
        let raw = std::fs::read(p)?;
        let Some(mut pl) = plist::Value::from_reader(std::io::Cursor::new(&raw)).ok().and_then(plist::Value::into_dictionary) else { return Ok(false) };
        let str_of = |k: &str| pl.get(k).and_then(|v| v.as_string()).map(str::to_string);
        let listed = pl.get("CFBundleSupportedPlatforms").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_string()).find_map(|x| PLATFORMS.iter().find(|p| p.2 == x));
        let (dt, sdk_name) = (str_of("DTPlatformName"), str_of("DTSDKName"));
        let inferred = listed
            .or_else(|| PLATFORMS.iter().find(|p| dt.as_deref() == Some(&p.2.to_lowercase())))
            .or_else(|| {
                if top {
                    main_platform.and_then(|mp| PLATFORMS.iter().find(|p| p.0 == mp))
                } else {
                    None
                }
            });
        let Some(&(_, _, dev, sim, sdk)) = inferred else { return Ok(false) };
        pl.insert("CFBundleSupportedPlatforms".into(), plist::Value::Array(vec![sim.into()]));
        pl.insert("DTPlatformName".into(), sdk.into());
        if top && !pl.contains_key("CFBundlePackageType") {
            pl.insert("CFBundlePackageType".into(), "APPL".into());
        }
        if let Some(n) = sdk_name.filter(|n| n.to_lowercase().starts_with(&dev.to_lowercase())) {
            pl.insert("DTSDKName".into(), format!("{sdk}{}", &n[dev.len()..]).into());
        }
        if raw.starts_with(b"bplist") {
            plist::to_file_binary(p, &pl)?;
        } else {
            plist::to_file_xml(p, &pl)?;
        }
        Ok(true)
    }
    let mut n = 0;
    walk(app, true, main_platform, &mut n).context("Info.plist")?;
    Ok(n)
}

/// Fast-fail pre-flight check run right before handing an `.app` to `CoreSimulatorBridge` (#28).
/// Ensures `Info.plist` has `CFBundleIdentifier` + `CFBundleExecutable`, is not a macOS bundle,
/// and that the main executable is an arm64 Mach-O tagged for a simulator platform (`LC_BUILD_VERSION`).
pub fn validate_simulator_bundle(app: &Path) -> Result<()> {
    let info_path = app.join("Info.plist");
    if !info_path.is_file() {
        if app.join("Contents/Info.plist").is_file() {
            bail!(
                "{} is a macOS .app bundle (Contents/Info.plist), not an iOS Simulator app. Rebuild for arm64-apple-ios-simulator / -sdk iphonesimulator before installing on x86sim.",
                app.display()
            );
        }
        bail!("{} is not an app bundle (missing Info.plist)", app.display());
    }
    let pl = plist::Value::from_file(&info_path)
        .with_context(|| format!("parsing {}", info_path.display()))?
        .into_dictionary()
        .ok_or_else(|| anyhow::anyhow!("{}: Info.plist root is not a dictionary", app.display()))?;
    let bid = pl
        .get("CFBundleIdentifier")
        .and_then(|v| v.as_string())
        .map(str::trim)
        .unwrap_or("");
    anyhow::ensure!(
        !bid.is_empty(),
        "{}: Info.plist is missing CFBundleIdentifier (CoreSimulatorBridge requires a valid bundle identifier)",
        app.display()
    );
    let exe = pl
        .get("CFBundleExecutable")
        .and_then(|v| v.as_string())
        .map(str::trim)
        .unwrap_or("");
    anyhow::ensure!(
        !exe.is_empty(),
        "{}: Info.plist is missing CFBundleExecutable",
        app.display()
    );
    anyhow::ensure!(
        !Path::new(exe).is_absolute()
            && !exe.contains('/')
            && !exe.contains('\\')
            && exe != "."
            && exe != "..",
        "{}: invalid CFBundleExecutable {:?} (must be a bundle-local binary name)",
        app.display(),
        exe
    );
    if let Some(platforms) = pl.get("CFBundleSupportedPlatforms").and_then(|v| v.as_array()) {
        let strs: Vec<&str> = platforms.iter().filter_map(|v| v.as_string()).collect();
        if !strs.is_empty() && !strs.iter().any(|s| s.to_ascii_lowercase().contains("simulator")) {
            bail!(
                "{} lists CFBundleSupportedPlatforms={:?} (not a Simulator platform). Rebuild for arm64-apple-ios-simulator / -sdk iphonesimulator before installing on x86sim.",
                app.display(),
                strs
            );
        }
    }
    let exe_path = app.join(exe);
    anyhow::ensure!(
        exe_path.is_file(),
        "{}: CFBundleExecutable {:?} not found at {}",
        app.display(),
        exe,
        exe_path.display()
    );
    let canon_app = app.canonicalize().with_context(|| format!("canonicalizing {}", app.display()))?;
    let canon_exe = exe_path.canonicalize().with_context(|| format!("canonicalizing {}", exe_path.display()))?;
    anyhow::ensure!(
        canon_exe.starts_with(&canon_app),
        "{}: CFBundleExecutable {:?} escapes bundle root",
        app.display(),
        exe
    );
    let bytes = std::fs::read(&exe_path).with_context(|| format!("reading {}", exe_path.display()))?;
    let (img, _, _) = arm64_image(&bytes)
        .with_context(|| format!("{}: main executable {exe:?} cannot run on arm64 x86sim", app.display()))?;
    let scan = scan_thin(&img)
        .with_context(|| format!("{}: scanning Mach-O {exe:?}", app.display()))?;
    if !is_simulator(scan.platform) {
        bail!(
            "{} was built for {} (LC_BUILD_VERSION platform={}), not iOS Simulator (platform=7). Rebuild for arm64-apple-ios-simulator / -sdk iphonesimulator before installing on x86sim.",
            app.display(),
            platform_label(scan.platform),
            scan.platform
        );
    }
    Ok(())
}

/// rcodesign, as build/linux-bin/codesign finds it (PATH, then ~/.local/bin, where `x86sim dev setup` puts it, then
/// ~/.cargo/bin)
fn rcodesign() -> Result<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(&h).join(".local/bin"));
        dirs.push(PathBuf::from(h).join(".cargo/bin"));
    }
    dirs.into_iter().map(|d| d.join("rcodesign")).find(|p| p.is_file()).ok_or_else(|| anyhow::anyhow!("rcodesign not found (cargo install apple-codesign): needed to re-sign the converted app"))
}

/// Ad-hoc signs the bundle (nested bundles too, inside out, as rcodesign does) with each binary's own entitlements:
/// the main executable's unscoped, the others scoped by their bundle-relative path.
pub(crate) fn sign(app: &Path, ents: &[(String, PathBuf)]) -> Result<()> {
    let main_exe = info_value(app, "CFBundleExecutable").unwrap_or_default();
    let mut cmd = Command::new(rcodesign()?);
    cmd.arg("sign");
    for (rel, f) in ents {
        // rcodesign's scoped form is PATH:FILE: a ':' in the bundle path would be read as the separator
        anyhow::ensure!(*rel == main_exe || !rel.contains(':'), "{rel}: a ':' in a binary's path can't be passed to rcodesign");
        if *rel == main_exe {
            cmd.arg("--entitlements-xml-file").arg(f);
        } else {
            cmd.arg("--entitlements-xml-file").arg(format!("{rel}:{}", f.display()));
        }
    }
    let out = cmd.arg(app).output().context("running rcodesign")?;
    anyhow::ensure!(out.status.success(), "rcodesign sign: {}", String::from_utf8_lossy(&out.stderr).lines().filter(|l| l.contains("error") || l.contains("Error")).collect::<Vec<_>>().join("; "));
    Ok(())
}

fn info_value(app: &Path, key: &str) -> Option<String> {
    Some(plist::Value::from_file(app.join("Info.plist")).ok()?.into_dictionary()?.get(key).and_then(|v| v.as_string()).unwrap_or_default().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macho::{FAT_MAGIC, FAT_MAGIC_64};

    fn macho(cmds: &[Vec<u8>], pad: usize) -> Vec<u8> {
        let size: usize = cmds.iter().map(|c| c.len()).sum();
        let mut b = vec![];
        for v in [MH_MAGIC_64, CPU_TYPE_ARM64, 0, 2, cmds.len() as u32, size as u32, 0, 0] {
            b.extend(v.to_le_bytes());
        }
        for c in cmds {
            b.extend(c);
        }
        b.resize(b.len() + pad, 0);
        b
    }
    fn cmd(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn build_version_is_retagged() {
        let mut b = macho(&[cmd(&[LC_BUILD_VERSION, 24, 2, 0x1b0000, 0x1b0200, 0])], 64);
        assert!(retag_thin(&mut b).unwrap());
        assert_eq!(scan_thin(&b).unwrap().platform, 7);
        let mut tv = macho(&[cmd(&[LC_BUILD_VERSION, 24, 3, 0, 0, 0])], 0);
        retag_thin(&mut tv).unwrap();
        assert_eq!(scan_thin(&tv).unwrap().platform, 8);
    }

    #[test]
    fn flutter_release_builds_are_named() {
        let d = std::env::temp_dir().join(format!("x86sim-devapp-flutter-{}", std::process::id()));
        let assets = d.join("Frameworks/App.framework/flutter_assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::create_dir_all(d.join("Frameworks/Flutter.framework")).unwrap();
        assert!(flutter_release_note(&d).is_some_and(|n| n.contains("x86sim dev build")));
        // a debug build carries its kernel snapshot: it draws
        std::fs::write(assets.join("kernel_blob.bin"), "").unwrap();
        assert!(flutter_release_note(&d).is_none());
        std::fs::remove_dir_all(&d).unwrap();
        assert!(flutter_release_note(&d).is_none());
    }

    #[test]
    fn version_min_becomes_build_version() {
        let mut b = macho(&[cmd(&[LC_VERSION_MIN_IPHONEOS, 16, 0x0c0000, 0x0e0000]), cmd(&[0x1b, 24, 1, 2, 3, 4])], 16);
        assert!(retag_thin(&mut b).unwrap());
        assert_eq!(rd32(&b, 20).unwrap(), 48);
        assert_eq!(&b[32..56], &cmd(&[LC_BUILD_VERSION, 24, 7, 0x0c0000, 0x0e0000, 0])[..]);
        // the following command moved along intact
        assert_eq!(&b[56..80], &cmd(&[0x1b, 24, 1, 2, 3, 4])[..]);
        // without padding it is refused
        let mut tight = macho(&[cmd(&[LC_VERSION_MIN_IPHONEOS, 16, 0, 0])], 0);
        assert!(retag_thin(&mut tight).is_err());
    }

    #[test]
    fn encryption_is_seen() {
        let b = macho(&[cmd(&[LC_ENCRYPTION_INFO_64, 24, 0x4000, 0x1000, 1, 0])], 0);
        assert!(scan_thin(&b).unwrap().encrypted);
        let b = macho(&[cmd(&[LC_ENCRYPTION_INFO_64, 24, 0x4000, 0x1000, 0, 0])], 0);
        assert!(!scan_thin(&b).unwrap().encrypted);
    }

    #[test]
    fn fat_keeps_arm64() {
        let thin = macho(&[cmd(&[LC_BUILD_VERSION, 24, 2, 0, 0, 0])], 0);
        let mut fat = vec![];
        for v in [FAT_MAGIC, 2, 12, 9, 64, 0, 14, CPU_TYPE_ARM64, 0, 64 + thin.len() as u32, thin.len() as u32, 14] {
            fat.extend(v.to_be_bytes());
        }
        fat.resize(64, 0);
        fat.extend(&thin); // "armv7" slice (content irrelevant)
        fat.extend(&thin);
        let (img, dropped, thinned) = arm64_image(&fat).unwrap();
        assert!(thinned);
        assert_eq!(dropped, vec!["armv7".to_string()]);
        assert_eq!(img, thin);
        // arm64e alone is refused
        let mut e = thin.clone();
        wr32(&mut e, 8, 2).unwrap();
        assert!(arm64_image(&e).is_err());
    }

    #[test]
    fn entitlements_from_signature() {
        let xml = b"<?xml version=\"1.0\"?><plist><dict><key>application-identifier</key><string>T.x</string></dict></plist>";
        let mut blob = vec![];
        blob.extend(0xfade_7171u32.to_be_bytes());
        blob.extend(((8 + xml.len()) as u32).to_be_bytes());
        blob.extend(xml);
        let mut sig = vec![];
        sig.extend(0xfade_0cc0u32.to_be_bytes());
        sig.extend(((20 + blob.len()) as u32).to_be_bytes());
        sig.extend(1u32.to_be_bytes());
        sig.extend(5u32.to_be_bytes());
        sig.extend(20u32.to_be_bytes());
        sig.extend(&blob);
        let mut b = macho(&[cmd(&[LC_CODE_SIGNATURE, 16, 0, sig.len() as u32])], 0);
        let at = b.len() as u32;
        wr32(&mut b, 32 + 8, at).unwrap();
        b.extend(&sig);
        assert_eq!(scan_thin(&b).unwrap().entitlements.as_deref(), Some(&xml[..]));
    }

    #[test]
    fn malformed_machos_are_errors_not_panics() {
        // the review's case: ncmds 2, sizeofcmds 24 (one LC_BUILD_VERSION), the file ends there
        let mut b = macho(&[cmd(&[LC_BUILD_VERSION, 24, 2, 0, 0, 0])], 0);
        wr32(&mut b, 16, 2).unwrap();
        assert!(scan_thin(&b).is_err());
        assert!(retag_thin(&mut b.clone()).is_err());
        // short commands: LC_BUILD_VERSION of 8 bytes, LC_SEGMENT_64 of 8, sections past the command, VERSION_MIN of 24
        for c in [cmd(&[LC_BUILD_VERSION, 8]), cmd(&[LC_SEGMENT_64, 8]), cmd(&[LC_ENCRYPTION_INFO_64, 8]), cmd(&[LC_CODE_SIGNATURE, 8])] {
            let mut b = macho(&[c], 0);
            assert!(scan_thin(&b).is_err());
            assert!(retag_thin(&mut b).is_err());
        }
        let mut seg = vec![0u32; 18];
        seg[0] = LC_SEGMENT_64;
        seg[1] = 72;
        seg[16] = 0xffff_ffff; // nsects
        let mut b = macho(&[cmd(&seg)], 0);
        assert!(retag_thin(&mut b).is_err());
        let mut b = macho(&[cmd(&[LC_VERSION_MIN_IPHONEOS, 24, 0, 0, 0, 0])], 64);
        assert!(retag_thin(&mut b).is_err());
        // a cmdsize that wraps, sizeofcmds past the end
        let mut b = macho(&[cmd(&[LC_BUILD_VERSION, 24, 2, 0, 0, 0])], 0);
        wr32(&mut b, 36, u32::MAX).unwrap();
        assert!(scan_thin(&b).is_err());
        let mut b = macho(&[], 0);
        wr32(&mut b, 20, u32::MAX).unwrap();
        assert!(scan_thin(&b).is_err());
        // arm64_image: 4 bytes of a thin magic, a fat slice whose offset + size wraps, a huge fat count
        assert!(arm64_image(&MH_MAGIC_64.to_le_bytes()).is_err());
        assert!(arm64_image(&[]).is_err());
        let mut fat = vec![];
        for v in [FAT_MAGIC_64, 1, CPU_TYPE_ARM64, 0] {
            fat.extend(v.to_be_bytes());
        }
        fat.extend(u64::MAX.to_be_bytes());
        fat.extend(16u64.to_be_bytes());
        fat.extend(0u64.to_be_bytes());
        assert!(arm64_image(&fat).is_err());
        let mut fat = vec![];
        for v in [FAT_MAGIC, u32::MAX] {
            fat.extend(v.to_be_bytes());
        }
        assert!(arm64_image(&fat).is_err());
        // a signature with a huge count and a blob length below its header
        let mut sig = vec![];
        for v in [0xfade_0cc0u32, 0, u32::MAX, 5, 20, 0xfade_7171, 2] {
            sig.extend(v.to_be_bytes());
        }
        assert!(signature_entitlements(&sig, 0, sig.len()).is_none());
        assert!(signature_entitlements(&sig, usize::MAX, 2).is_none());
    }

    /// A fuzz-ish pass: every truncation and many single-byte corruptions of valid images never panic
    #[test]
    fn truncations_and_corruptions_never_panic() {
        let seg = {
            let mut w = vec![0u32; 18 + 20];
            w[0] = LC_SEGMENT_64;
            w[1] = 152;
            w[16] = 1;
            w[18 + 12] = 0x400;
            w
        };
        let base = macho(&[cmd(&[LC_VERSION_MIN_IPHONEOS, 16, 0x0c0000, 0x0e0000]), cmd(&seg), cmd(&[LC_ENCRYPTION_INFO_64, 24, 0, 0, 0, 0])], 64);
        for n in 0..base.len() {
            let _ = scan_thin(&base[..n]);
            let _ = retag_thin(&mut base[..n].to_vec());
            let _ = arm64_image(&base[..n]);
        }
        let mut x: u32 = 0x1234_5678;
        for _ in 0..20000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let mut b = base.clone();
            let i = x as usize % b.len();
            b[i] = (x >> 8) as u8;
            let _ = scan_thin(&b);
            let _ = retag_thin(&mut b);
        }
    }

    #[test]
    fn entry_names_and_links_stay_inside() {
        assert!(safe_entry_name("Payload/A.app/Info.plist"));
        assert!(!safe_entry_name("/etc/passwd"));
        assert!(!safe_entry_name("Payload/../../x"));
        assert!(!safe_entry_name("..\\x"));
        let d = crate::aot::scratch().join(format!("devapp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("root");
        std::fs::create_dir_all(root.join("A.app/Frameworks")).unwrap();
        std::fs::write(root.join("A.app/Info.plist"), b"x").unwrap();
        std::os::unix::fs::symlink("../Info.plist", root.join("A.app/Frameworks/ok")).unwrap();
        check_contained(&root).unwrap();
        std::os::unix::fs::symlink("../../../outside", root.join("A.app/bad")).unwrap();
        assert!(check_contained(&root).is_err());
        std::fs::remove_file(root.join("A.app/bad")).unwrap();
        std::os::unix::fs::symlink(&d, root.join("A.app/abs")).unwrap();
        assert!(check_contained(&root).is_err());
        std::fs::remove_file(root.join("A.app/abs")).unwrap();
        // a symlinked .app is refused by only_app
        std::fs::create_dir_all(d.join("Payload")).unwrap();
        std::os::unix::fs::symlink(root.join("A.app"), d.join("Payload/Evil.app")).unwrap();
        assert!(only_app(&d.join("Payload"), "ipa").unwrap_err().to_string().contains("symbolic link"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn apps_in_zips_and_tarballs() {
        let d = crate::aot::scratch().join(format!("devapp-arch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let src = d.join("src");
        std::fs::create_dir_all(src.join("Build/Products/Debug-iphonesimulator/My App.app")).unwrap();
        std::fs::write(src.join("Build/Products/Debug-iphonesimulator/My App.app/Info.plist"), b"x").unwrap();
        std::fs::create_dir_all(src.join("__MACOSX/Other.app")).unwrap();
        let run = |c: &mut Command| assert!(c.current_dir(&src).output().unwrap().status.success());
        run(Command::new("tar").args(["-czf", "../a.tar.gz", "Build", "__MACOSX"]));
        run(Command::new("tar").args(["-cf", "../a.tar", "Build"]));
        run(Command::new("zip").args(["-qr", "../a.zip", "Build"]));
        for (f, kind) in [("a.tar.gz", Archive::Tar), ("a.tar", Archive::Tar), ("a.zip", Archive::Zip)] {
            assert_eq!(archive_format(&d.join(f)).unwrap(), kind, "{f}");
            let un = d.join(format!("un-{f}"));
            std::fs::create_dir_all(&un).unwrap();
            match kind {
                Archive::Zip => unpack(&d.join(f), &un, 1 << 20, 100).unwrap(),
                Archive::Tar => unpack_tar(&d.join(f), &un, 1 << 20, 100).unwrap(),
            }
            assert!(app_in_archive(&un, "t").unwrap().ends_with("Debug-iphonesimulator/My App.app"), "{f}");
        }
        // two apps: refused, naming both
        std::fs::create_dir_all(src.join("Build/B.app")).unwrap();
        run(Command::new("tar").args(["-czf", "../two.tgz", "Build"]));
        let un = d.join("un-two");
        std::fs::create_dir_all(&un).unwrap();
        unpack_tar(&d.join("two.tgz"), &un, 1 << 20, 100).unwrap();
        assert!(app_in_archive(&un, "t").unwrap_err().to_string().contains("more than one app"));
        // a hard link or a member outside the folder: refused before anything is written
        std::fs::hard_link(src.join("Build/Products/Debug-iphonesimulator/My App.app/Info.plist"), src.join("Build/B.app/Info.plist")).unwrap();
        run(Command::new("tar").args(["-cf", "../hard.tar", "Build"]));
        let un = d.join("un-hard");
        std::fs::create_dir_all(&un).unwrap();
        assert!(unpack_tar(&d.join("hard.tar"), &un, 1 << 20, 100).unwrap_err().to_string().contains("not a file"));
        run(Command::new("tar").args(["-cf", "../dots.tar", "-P", "--transform", "s,^Build,../Build,", "Build"]));
        assert!(unpack_tar(&d.join("dots.tar"), &un, 1 << 20, 100).unwrap_err().to_string().contains("outside"));
        // too big for the cap
        assert!(unpack_tar(&d.join("a.tar"), &d.join("un-hard"), 0, 100).unwrap_err().to_string().contains("bytes"));
        assert!(archive_format(&src.join("Build/B.app/Info.plist")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn urls() {
        assert!(is_url("https://example.com/a.tar.gz") && is_url("HTTP://x/y") && !is_url("/srv/a.app") && !is_url("ftp://x"));
        assert_eq!(fetch("/srv/a.app").unwrap(), PathBuf::from("/srv/a.app"));
    }

    #[test]
    fn validate_simulator_bundle_fast_fails_non_simulator_and_accepts_simulator() {
        let d = std::env::temp_dir().join(format!("devapp-validate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);

        // 1) macOS .app (Contents/Info.plist) -> rejected immediately
        let mac = d.join("MacApp.app");
        std::fs::create_dir_all(mac.join("Contents")).unwrap();
        std::fs::write(mac.join("Contents/Info.plist"), b"<plist/>").unwrap();
        assert!(validate_simulator_bundle(&mac).unwrap_err().to_string().contains("macOS .app"));

        // Helper to build a minimal .app with a given LC_BUILD_VERSION platform (0 = omit LC_BUILD_VERSION)
        let make_app = |name: &str, platform: u32, bid: Option<&str>, supported: Option<&str>| -> PathBuf {
            let app = d.join(name);
            std::fs::create_dir_all(&app).unwrap();
            let mut pl = plist::Dictionary::new();
            pl.insert("CFBundleExecutable".into(), "Demo".into());
            if let Some(b) = bid {
                pl.insert("CFBundleIdentifier".into(), b.into());
            }
            if let Some(s) = supported {
                pl.insert("CFBundleSupportedPlatforms".into(), plist::Value::Array(vec![s.into()]));
            }
            plist::to_file_xml(app.join("Info.plist"), &pl).unwrap();
            let cmds = if platform == 0 {
                vec![]
            } else {
                vec![cmd(&[LC_BUILD_VERSION, 24, platform, 0x1b0000, 0x1b0200, 0])]
            };
            std::fs::write(app.join("Demo"), macho(&cmds, 0)).unwrap();
            app
        };

        // 2) Unconverted iOS device binary (platform=2) -> rejected fast
        let dev_app = make_app("Device.app", 2, Some("com.test.dev"), Some("iPhoneSimulator"));
        let err = validate_simulator_bundle(&dev_app).unwrap_err().to_string();
        assert!(err.contains("platform=2") && err.contains("iOS Simulator"), "got: {err}");

        // 3) Missing LC_BUILD_VERSION (platform=0) -> rejected fast
        let no_bv = make_app("NoBv.app", 0, Some("com.test.nobv"), None);
        assert!(validate_simulator_bundle(&no_bv).unwrap_err().to_string().contains("platform=0"));

        // 4) Missing CFBundleIdentifier -> rejected fast
        let no_bid = make_app("NoBid.app", 7, None, None);
        assert!(validate_simulator_bundle(&no_bid).unwrap_err().to_string().contains("CFBundleIdentifier"));

        // 5) Non-simulator CFBundleSupportedPlatforms -> rejected fast
        let ios_plist = make_app("IosPlist.app", 7, Some("com.test.pl"), Some("iPhoneOS"));
        assert!(validate_simulator_bundle(&ios_plist).unwrap_err().to_string().contains("CFBundleSupportedPlatforms"));

        // 6) Valid iOS Simulator arm64 bundle -> accepted!
        let sim_app = make_app("SimOk.app", 7, Some("com.test.ok"), Some("iPhoneSimulator"));
        validate_simulator_bundle(&sim_app).unwrap();

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unpack_blocks_zip_slip_and_symlink_then_file_escape() {
        use std::io::Write;
        let d = crate::aot::scratch().join(format!("devapp-sec10-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let outside = d.join("outside");
        let un = d.join("un");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&un).unwrap();

        // 1. Symlink-then-file zip-slip (Payload -> <outside>, then Payload/pwned.txt) must be rejected without writing outside.
        let evil_zip = d.join("symlink-slip.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&evil_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.add_symlink("Payload", outside.to_string_lossy(), opts).unwrap();
            z.start_file("Payload/pwned.txt", opts).unwrap();
            z.write_all(b"pwned").unwrap();
            z.finish().unwrap();
        }
        assert!(unpack(&evil_zip, &un, 1 << 20, 100).is_err());
        assert!(!outside.join("pwned.txt").exists(), "symlink-then-file zip must never write outside extraction root");

        // 2. Relative symlink-then-file zip-slip (Payload -> ../outside, then Payload/pwned.txt) must also be rejected.
        let rel_zip = d.join("rel-symlink-slip.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&rel_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.add_symlink("Payload", "../outside", opts).unwrap();
            z.start_file("Payload/pwned.txt", opts).unwrap();
            z.write_all(b"pwned").unwrap();
            z.finish().unwrap();
        }
        assert!(unpack(&rel_zip, &un, 1 << 20, 100).is_err());
        assert!(!outside.join("pwned.txt").exists());

        // 3. Direct ../ traversal in zip must be rejected.
        let dotdot_zip = d.join("dotdot.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&dotdot_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("../outside/pwned.txt", opts).unwrap();
            z.write_all(b"pwned").unwrap();
            z.finish().unwrap();
        }
        assert!(unpack(&dotdot_zip, &un, 1 << 20, 100).is_err());
        assert!(!outside.join("pwned.txt").exists());

        // 4. Streaming byte cap enforcement in zip (rejects archive unpacking past max_bytes).
        let big_zip = d.join("big.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&big_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("Payload/big.bin", opts).unwrap();
            z.write_all(&vec![b'A'; 4096]).unwrap();
            z.finish().unwrap();
        }
        assert!(unpack(&big_zip, &un, 1024, 100).is_err());

        // 5. Tar symlink-then-file escape rejected before tar -xf touches disk.
        let tar_src = d.join("tar-src");
        std::fs::create_dir_all(&tar_src).unwrap();
        std::os::unix::fs::symlink(&outside, tar_src.join("Payload")).unwrap();
        let tar_path = d.join("symlink-slip.tar");
        assert!(Command::new("tar").args(["-cf"]).arg(&tar_path).args(["-C"]).arg(&tar_src).arg("Payload").status().unwrap().success());
        let un_tar = d.join("un-tar");
        std::fs::create_dir_all(&un_tar).unwrap();
        assert!(unpack_tar(&tar_path, &un_tar, 1 << 20, 100).is_err());

        // 6. Tar internal `/./` normalization bypass (`a/./s1/pwned.txt`) rejected before extraction.
        let dot_src = d.join("dot-src");
        std::fs::create_dir_all(dot_src.join("a/real")).unwrap();
        std::fs::write(dot_src.join("a/real/pwned.txt"), b"pwn").unwrap();
        let dot_tar = d.join("dot-seg.tar");
        assert!(
            Command::new("tar")
                .args(["-cf"])
                .arg(&dot_tar)
                .args(["--transform", "s,^a/real,a/./s1,", "-C"])
                .arg(&dot_src)
                .arg("a/real/pwned.txt")
                .status()
                .unwrap()
                .success()
        );
        assert!(unpack_tar(&dot_tar, &un_tar, 1 << 20, 100).is_err(), "internal /./ tar entry must be rejected");

        // 7. Tar symlink whose own filename contains `" -> "` pointing outside must NOT fool target extraction
        //    (old split_once(" -> ") parsed `"safe -> ../outside"` as a harmless relative path!).
        let arrow_src = d.join("arrow-src");
        std::fs::create_dir_all(&arrow_src).unwrap();
        std::os::unix::fs::symlink("../outside", arrow_src.join("innocent -> safe")).unwrap();
        let arrow_tar = d.join("arrow-sym.tar");
        assert!(
            Command::new("tar")
                .args(["-cf"])
                .arg(&arrow_tar)
                .args(["-C"])
                .arg(&arrow_src)
                .arg("innocent -> safe")
                .status()
                .unwrap()
                .success()
        );
        assert!(unpack_tar(&arrow_tar, &un_tar, 1 << 20, 100).is_err(), "symlink name containing ' -> ' must not bypass target validation");

        // 8. Chained-symlink `..`-after-normal escape in zip rejected.
        let chain_zip = d.join("chain-sym.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&chain_zip).unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            z.add_symlink("a/b/c/s1", "../../..", opts).unwrap();
            z.add_symlink("escape", "a/b/c/s1/../../../../etc/passwd", opts).unwrap();
            z.finish().unwrap();
        }
        assert!(unpack(&chain_zip, &un, 1 << 20, 100).is_err(), "chained-symlink escape in zip must be rejected");

        // 9. Hermetic SSRF defense-in-depth: remote URLs rejected when X86SIM_MCP_DEVICES_ONLY is active.
        assert!(ensure_remote_fetch_allowed("https://example.com/a.ipa", true).is_err());
        assert!(ensure_remote_fetch_allowed("https://example.com/a.ipa", false).is_ok());

        let _ = std::fs::remove_dir_all(&d);
    }
}
