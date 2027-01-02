//! Native Linux/Windows `.dSYM` audit (`darwinkit symbols verify`) and Crashlytics symbol
//! conversion & upload (`darwinkit symbols upload-crashlytics`) — zero macOS runners and zero
//! Darling TLS overhead (darwinkit#44).

use crate::macho;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use flate2::GzBuilder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Parser, Debug)]
#[command(name = "darwinkit symbols", about = "Audit Mach-O .dSYM bundles and upload Crashlytics symbols natively on Linux/Windows")]
struct SymbolsCli {
    #[command(subcommand)]
    cmd: SymbolsCmd,
}

#[derive(Subcommand, Debug)]
enum SymbolsCmd {
    /// Verify Mach-O <-> .dSYM UUID match, DWARF compile-unit coverage, and banned frameworks/symbols.
    Verify {
        /// Path to the built .app bundle (auto-discovers executable and sibling .app.dSYM).
        #[arg(long)]
        app: Option<PathBuf>,
        /// Explicit path to the Mach-O binary (alternative to --app).
        #[arg(long)]
        binary: Option<PathBuf>,
        /// Explicit path to the .dSYM bundle (defaults to <app>.dSYM beside --app).
        #[arg(long)]
        dsym: Option<PathBuf>,
        /// Require at least one DW_TAG_compile_unit name containing this substring (repeatable).
        #[arg(long = "expect-cu")]
        expect_cu: Vec<String>,
        /// Minimum number of DW_TAG_compile_unit entries required in the .dSYM.
        #[arg(long, default_value_t = 1)]
        min_cu: usize,
        /// Fail if the binary or embedded frameworks load a framework/dylib matching this name (repeatable).
        #[arg(long = "ban-framework")]
        ban_framework: Vec<String>,
        /// Fail if any symbol matches this substring (repeatable, e.g. ASIdentifierManager).
        #[arg(long = "ban-symbol")]
        ban_symbol: Vec<String>,
        /// Emit structured JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Convert Mach-O .dSYM bundles natively into Crashlytics Breakpad .sym / .cSYM payloads and upload.
    #[command(name = "upload-crashlytics")]
    UploadCrashlytics {
        /// Path to a .dSYM bundle or a directory containing .dSYM bundles.
        #[arg(long)]
        dsym: PathBuf,
        /// Firebase Google App ID (e.g. 1:1234567890:ios:abcdef123456). Optional when --google-service-info is passed.
        #[arg(long)]
        google_app_id: Option<String>,
        /// Path to GoogleService-Info.plist to read GOOGLE_APP_ID from.
        #[arg(long)]
        google_service_info: Option<PathBuf>,
        /// Crashlytics / Google API key (prefer --api-key-env or --access-token-env in CI).
        #[arg(long)]
        api_key: Option<String>,
        /// Environment variable containing the Crashlytics / Google API key.
        #[arg(long)]
        api_key_env: Option<String>,
        /// Environment variable containing an OAuth2 Bearer access token.
        #[arg(long)]
        access_token_env: Option<String>,
        /// Crashlytics upload API base URL (override for local/CI mock-server verification).
        #[arg(long, default_value = "https://firebasecrashlyticssymbols.googleapis.com")]
        endpoint: String,
        /// Directory to save deterministic Breakpad .sym, gzipped .cSYM, and manifest.json artifacts.
        #[arg(long)]
        output_dir: Option<PathBuf>,
        /// Perform full native conversion & validation without sending network requests.
        #[arg(long)]
        dry_run: bool,
        /// Emit structured JSON output (credentials are always masked).
        #[arg(long)]
        json: bool,
    },
}

pub fn main(args: Vec<String>) -> ExitCode {
    match run(&args) {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("darwinkit symbols: {e:#}");
            ExitCode::from(1)
        }
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("darwinkit symbols".to_string());
    argv.extend(args.iter().cloned());
    let cli = match SymbolsCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            if !e.use_stderr() {
                print!("{e}");
                return Ok(0);
            }
            return Err(anyhow::anyhow!("{e}"));
        }
    };
    match cli.cmd {
        SymbolsCmd::Verify {
            app,
            binary,
            dsym,
            expect_cu,
            min_cu,
            ban_framework,
            ban_symbol,
            json,
        } => cmd_verify(app, binary, dsym, expect_cu, min_cu, ban_framework, ban_symbol, json),
        SymbolsCmd::UploadCrashlytics {
            dsym,
            google_app_id,
            google_service_info,
            api_key,
            api_key_env,
            access_token_env,
            endpoint,
            output_dir,
            dry_run,
            json,
        } => cmd_upload_crashlytics(
            dsym,
            google_app_id,
            google_service_info,
            api_key,
            api_key_env,
            access_token_env,
            endpoint,
            output_dir,
            dry_run,
            json,
        ),
    }
}

// ---------------------------------------------------------------------------
// Shared Mach-O / LLVM Tool Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UuidSlice {
    pub arch: String,
    pub uuid: String,
}

#[derive(Debug, Serialize)]
struct VerifyReport {
    ok: bool,
    binary: String,
    dsym: String,
    binary_uuids: Vec<UuidSlice>,
    dsym_uuids: Vec<UuidSlice>,
    compile_unit_count: usize,
    compile_units_sample: Vec<String>,
    missing_expected_cus: Vec<String>,
    loaded_dylibs: Vec<String>,
    banned_framework_hits: Vec<String>,
    banned_symbol_hits: Vec<String>,
    dwarf_statistics_present: bool,
}

fn find_llvm_tool(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    #[cfg(windows)]
    let ext = ".exe";
    #[cfg(not(windows))]
    let ext = "";

    for name in names {
        let fname = format!("{name}{ext}");
        for dir in &dirs {
            let cand = dir.join(&fname);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn dwarfdump_candidates() -> Vec<String> {
    let mut candidates: Vec<String> = vec!["llvm-dwarfdump".into()];
    for v in (14..=30).rev() {
        candidates.push(format!("llvm-dwarfdump-{v}"));
    }
    candidates.push("dwarfdump".into());
    candidates
}

fn find_dwarfdump() -> Option<PathBuf> {
    let candidates = dwarfdump_candidates();
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    find_llvm_tool(&refs)
}

fn llvm_nm_candidates() -> Vec<String> {
    let mut candidates: Vec<String> = vec!["llvm-nm".into()];
    for v in (14..=30).rev() {
        candidates.push(format!("llvm-nm-{v}"));
    }
    #[cfg(target_os = "macos")]
    candidates.push("nm".into());
    candidates
}

fn find_llvm_nm() -> Option<PathBuf> {
    let candidates = llvm_nm_candidates();
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    find_llvm_tool(&refs)
}

fn resolve_app_executable(app: &Path) -> Result<PathBuf> {
    let info_candidates = [app.join("Contents/Info.plist"), app.join("Info.plist")];
    for info in &info_candidates {
        if info.is_file() {
            if let Ok(val) = plist::Value::from_file(info) {
                if let Some(exec_name) = val
                    .as_dictionary()
                    .and_then(|d| d.get("CFBundleExecutable"))
                    .and_then(|v| v.as_string())
                {
                    if is_safe_single_component(exec_name) {
                        let mac_exec = app.join("Contents/MacOS").join(exec_name);
                        if mac_exec.is_file() {
                            return Ok(mac_exec);
                        }
                        let ios_exec = app.join(exec_name);
                        if ios_exec.is_file() {
                            return Ok(ios_exec);
                        }
                    }
                }
            }
        }
    }
    let stem = app
        .file_stem()
        .and_then(|s| s.to_str())
        .context("cannot infer executable name from .app path")?;
    let ios_exec = app.join(stem);
    if ios_exec.is_file() {
        return Ok(ios_exec);
    }
    let mac_exec = app.join("Contents/MacOS").join(stem);
    if mac_exec.is_file() {
        return Ok(mac_exec);
    }
    bail!("could not locate Mach-O executable inside {}", app.display())
}

fn is_safe_single_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.contains('\0')
}

fn resolve_dsym_dwarf_file(dsym: &Path, binary_name: Option<&str>) -> Result<PathBuf> {
    if dsym.is_file() {
        return Ok(dsym.to_path_buf());
    }
    let dwarf_dir = dsym.join("Contents/Resources/DWARF");
    if !dwarf_dir.is_dir() {
        bail!("dSYM bundle missing Contents/Resources/DWARF at {}", dsym.display());
    }
    if let Some(name) = binary_name {
        let exact = dwarf_dir.join(name);
        if exact.is_file() {
            return Ok(exact);
        }
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dwarf_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    files
        .into_iter()
        .next()
        .with_context(|| format!("no DWARF Mach-O file inside {}", dwarf_dir.display()))
}

/// Parses `UUID: XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX (arm64) /path/to/bin` lines from `llvm-dwarfdump --uuid`.
pub fn parse_dwarfdump_uuids(output: &str) -> Vec<UuidSlice> {
    let mut slices = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("UUID:") else {
            continue;
        };
        let rest = rest.trim();
        let mut parts = rest.split_whitespace();
        let Some(uuid) = parts.next() else {
            continue;
        };
        let arch = parts
            .next()
            .unwrap_or("unknown")
            .trim_start_matches('(')
            .trim_end_matches(')')
            .to_string();
        slices.push(UuidSlice {
            arch,
            uuid: uuid.to_ascii_uppercase(),
        });
    }
    slices
}

/// Native Mach-O UUID + `LC_LOAD_*DYLIB` + `LC_SYMTAB` symbol extractor (works without external tools).
pub fn inspect_macho_native(path: &Path) -> Result<(Vec<UuidSlice>, Vec<String>, Vec<String>)> {
    let data = fs::read(path).with_context(|| format!("reading Mach-O {}", path.display()))?;
    inspect_macho_bytes(&data)
}

const FAT_CIGAM: u32 = 0xbeba_feca;
const FAT_CIGAM_64: u32 = 0xbfba_feca;

fn parse_fat_slices(data: &[u8]) -> Option<Vec<macho::FatArch>> {
    let magic_be = macho::be32(data, 0)?;
    let (wide, little_endian) = match magic_be {
        macho::FAT_MAGIC => (false, false),
        macho::FAT_MAGIC_64 => (true, false),
        FAT_CIGAM => (false, true),
        FAT_CIGAM_64 => (true, true),
        _ => return None,
    };
    let nfat = if little_endian { macho::le32(data, 4)? } else { macho::be32(data, 4)? } as usize;
    let entry_sz = if wide { 32usize } else { 20usize };
    let mut out = Vec::with_capacity(nfat.min(64));
    for i in 0..nfat {
        let start = 8usize.checked_add(i.checked_mul(entry_sz)?)?;
        let end = start.checked_add(entry_sz)?;
        let e = data.get(start..end)?;
        let r32 = |o: usize| if little_endian { macho::le32(e, o) } else { macho::be32(e, o) };
        let r64 = |o: usize| if little_endian { macho::le64(e, o) } else { macho::be64(e, o) };
        let cputype = r32(0)?;
        let cpusubtype = r32(4)?;
        let (offset, size, align) = if wide {
            (r64(8)?, r64(16)?, r32(24)?)
        } else {
            (r32(8)? as u64, r32(12)? as u64, r32(16)?)
        };
        out.push(macho::FatArch { cputype, cpusubtype, offset, size, align });
    }
    Some(out)
}

/// Reads only Mach-O headers & load commands (LC_UUID and LC_LOAD_*DYLIB) via targeted seeks/reads,
/// avoiding slurping 100+ MB DWARF or __TEXT segments into RAM when symbol tables are not needed.
pub fn inspect_macho_headers_native(path: &Path) -> Result<(Vec<UuidSlice>, Vec<String>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).with_context(|| format!("opening Mach-O {}", path.display()))?;
    let file_len = f.metadata()?.len();
    let mut prefix = [0u8; 4096];
    let n = f.read(&mut prefix)?;
    let head = &prefix[..n];

    let mut uuids = Vec::new();
    let mut dylibs = BTreeSet::new();
    let mut empty_syms = BTreeSet::new();

    let mut read_thin_headers_at = |f: &mut fs::File, offset: u64, slice_size: u64| -> Result<()> {
        let avail = file_len.saturating_sub(offset).min(slice_size);
        if avail < 28 {
            return Ok(());
        }
        f.seek(SeekFrom::Start(offset))?;
        let mut hdr = [0u8; 32];
        let to_read = (avail as usize).min(32);
        f.read_exact(&mut hdr[..to_read])?;
        let Some(magic) = macho::le32(&hdr[..to_read], 0) else { return Ok(()) };
        let hdr_size = match magic {
            macho::MH_MAGIC_64 => 32usize,
            macho::MH_MAGIC => 28usize,
            _ => return Ok(()),
        };
        if to_read < hdr_size {
            return Ok(());
        }
        let sizeofcmds = macho::le32(&hdr, 20).unwrap_or(0) as usize;
        // Cap header buffer at remaining file/slice bytes and 16 MiB sanity bound against corrupt headers.
        let total = hdr_size.saturating_add(sizeofcmds).min(avail as usize).min(16 * 1024 * 1024);
        let mut buf = vec![0u8; total];
        buf[..hdr_size].copy_from_slice(&hdr[..hdr_size]);
        if total > hdr_size {
            f.seek(SeekFrom::Start(offset + hdr_size as u64))?;
            f.read_exact(&mut buf[hdr_size..total])?;
        }
        inspect_thin_macho_opts(&buf, &mut uuids, &mut dylibs, &mut empty_syms, false);
        Ok(())
    };

    // Check FAT header (FAT_MAGIC / FAT_CIGAM / FAT_MAGIC_64 / FAT_CIGAM_64).
    if let Some(magic_be) = macho::be32(head, 0) {
        if matches!(magic_be, macho::FAT_MAGIC | macho::FAT_MAGIC_64 | FAT_CIGAM | FAT_CIGAM_64) {
            let little = matches!(magic_be, FAT_CIGAM | FAT_CIGAM_64);
            let wide = matches!(magic_be, macho::FAT_MAGIC_64 | FAT_CIGAM_64);
            let nfat = (if little { macho::le32(head, 4) } else { macho::be32(head, 4) }).unwrap_or(0) as usize;
            let entry_sz = if wide { 32usize } else { 20usize };
            let fat_hdr_len = 8usize.saturating_add(nfat.saturating_mul(entry_sz)).min(file_len as usize).min(1024 * 1024);
            let mut fat_buf = vec![0u8; fat_hdr_len];
            f.seek(SeekFrom::Start(0))?;
            f.read_exact(&mut fat_buf)?;
            if let Some(archs) = parse_fat_slices(&fat_buf) {
                for a in archs {
                    read_thin_headers_at(&mut f, a.offset, a.size)?;
                }
                return Ok((uuids, dylibs.into_iter().collect()));
            }
        }
    }

    read_thin_headers_at(&mut f, 0, file_len)?;
    Ok((uuids, dylibs.into_iter().collect()))
}

fn arch_name(cputype: u32, cpusubtype: u32) -> &'static str {
    let sub = cpusubtype & 0x00ff_ffff;
    match cputype {
        0x0100_000c if sub == 2 => "arm64e",
        0x0100_000c => "arm64",
        0x0200_000c => "arm64_32",
        0x0100_0007 => "x86_64",
        0x0000_0007 => "i386",
        0x0000_000c => "armv7",
        _ => "unknown",
    }
}

pub fn inspect_macho_bytes(data: &[u8]) -> Result<(Vec<UuidSlice>, Vec<String>, Vec<String>)> {
    let mut uuids = Vec::new();
    let mut dylibs = BTreeSet::new();
    let mut syms = BTreeSet::new();

    if let Some(archs) = parse_fat_slices(data) {
        for a in archs {
            let Ok(off) = usize::try_from(a.offset) else { continue };
            let Ok(sz) = usize::try_from(a.size) else { continue };
            if let Some(slice) = off.checked_add(sz).and_then(|end| data.get(off..end)) {
                inspect_thin_macho(slice, &mut uuids, &mut dylibs, &mut syms);
            }
        }
    } else {
        inspect_thin_macho(data, &mut uuids, &mut dylibs, &mut syms);
    }

    Ok((uuids, dylibs.into_iter().collect(), syms.into_iter().collect()))
}

fn inspect_thin_macho(
    b: &[u8],
    uuids: &mut Vec<UuidSlice>,
    dylibs: &mut BTreeSet<String>,
    syms: &mut BTreeSet<String>,
) {
    inspect_thin_macho_opts(b, uuids, dylibs, syms, true);
}

fn inspect_thin_macho_opts(
    b: &[u8],
    uuids: &mut Vec<UuidSlice>,
    dylibs: &mut BTreeSet<String>,
    syms: &mut BTreeSet<String>,
    parse_symtab: bool,
) {
    let Some(magic) = macho::le32(b, 0) else {
        return;
    };
    let (is64, hdr_size) = match magic {
        macho::MH_MAGIC_64 => (true, 32usize),
        macho::MH_MAGIC => (false, 28usize),
        _ => return,
    };
    let Some(cputype) = macho::le32(b, 4) else {
        return;
    };
    let cpusubtype = macho::le32(b, 8).unwrap_or(0);
    let Some(ncmds) = macho::le32(b, 16) else {
        return;
    };
    let mut off = hdr_size;
    for _ in 0..ncmds {
        let Some(cmd) = macho::le32(b, off) else { break };
        let Some(cmdsize) = macho::le32(b, off + 4).map(|v| v as usize) else {
            break;
        };
        if cmdsize < 8 || off + cmdsize > b.len() {
            break;
        }
        match cmd {
            0x1b if cmdsize >= 24 => {
                // LC_UUID
                if let Some(u) = b.get(off + 8..off + 24) {
                    let formatted = format!(
                        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
                        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
                        u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
                    );
                    uuids.push(UuidSlice {
                        arch: arch_name(cputype, cpusubtype).to_string(),
                        uuid: formatted,
                    });
                }
            }
            // LC_LOAD_DYLIB (0x0c), LC_LOAD_WEAK_DYLIB (0x80000018), LC_REEXPORT_DYLIB (0x8000001f), LC_LAZY_LOAD_DYLIB (0x20), LC_LOAD_UPWARD_DYLIB (0x80000023)
            0x0c | 0x20 | 0x8000_0018 | 0x8000_001f | 0x8000_0023 if cmdsize >= 16 => {
                if let Some(name_off) = macho::le32(b, off + 8).map(|v| v as usize) {
                    if name_off < cmdsize {
                        let start = off + name_off;
                        let end = off + cmdsize;
                        if let Some(raw) = b.get(start..end) {
                            let nul = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                            let name = String::from_utf8_lossy(&raw[..nul]).into_owned();
                            if !name.is_empty() {
                                dylibs.insert(name);
                            }
                        }
                    }
                }
            }
            0x02 if parse_symtab && cmdsize >= 24 => {
                // LC_SYMTAB
                let symoff = macho::le32(b, off + 8).unwrap_or(0) as usize;
                let nsyms = macho::le32(b, off + 12).unwrap_or(0) as usize;
                let stroff = macho::le32(b, off + 16).unwrap_or(0) as usize;
                let strsize = macho::le32(b, off + 20).unwrap_or(0) as usize;
                let entry_size = if is64 { 16usize } else { 12usize };
                if let Some(strtab) = b.get(stroff..stroff.saturating_add(strsize)) {
                    for i in 0..nsyms {
                        let eoff = symoff.saturating_add(i * entry_size);
                        let Some(strx) = macho::le32(b, eoff).map(|v| v as usize) else {
                            break;
                        };
                        if strx > 0 && strx < strtab.len() {
                            let tail = &strtab[strx..];
                            let nul = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
                            if nul > 0 {
                                syms.insert(String::from_utf8_lossy(&tail[..nul]).into_owned());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        off += cmdsize;
    }
}

fn read_uuids(path: &Path, dwarfdump: Option<&Path>) -> Result<Vec<UuidSlice>> {
    if let Ok((native, _)) = inspect_macho_headers_native(path) {
        if !native.is_empty() {
            return Ok(native);
        }
    }
    if let Some(dd) = dwarfdump {
        let out = Command::new(dd)
            .arg("--uuid")
            .arg(path)
            .output()
            .with_context(|| format!("running {} --uuid {}", dd.display(), path.display()))?;
        if out.status.success() {
            let parsed = parse_dwarfdump_uuids(&String::from_utf8_lossy(&out.stdout));
            if !parsed.is_empty() {
                return Ok(parsed);
            }
        }
    }
    let (native, _, _) = inspect_macho_native(path)?;
    Ok(native)
}

/// Extracts `DW_AT_name` values from `DW_TAG_compile_unit` DIEs in `llvm-dwarfdump --debug-info --recurse-depth=1`.
pub fn parse_compile_unit_names(dwarfdump_output: &str) -> Vec<String> {
    let mut cus = Vec::new();
    let mut in_cu = false;
    for line in dwarfdump_output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("DW_TAG_compile_unit") {
            in_cu = true;
            continue;
        }
        if trimmed.contains("DW_TAG_") && !trimmed.contains("DW_TAG_compile_unit") {
            in_cu = false;
            continue;
        }
        if in_cu && trimmed.starts_with("DW_AT_name") {
            if let Some(name) = extract_quoted_value(trimmed) {
                cus.push(name);
            }
            in_cu = false;
        }
    }
    cus
}

fn extract_quoted_value(line: &str) -> Option<String> {
    let start = line.find('"')? + 1;
    let rest = &line[start..];
    let end = rest.rfind('"')?;
    Some(rest[..end].to_string())
}

// ---------------------------------------------------------------------------
// `darwinkit symbols verify`
// ---------------------------------------------------------------------------

fn push_unique_file(p: PathBuf, out: &mut Vec<PathBuf>, seen: &mut BTreeSet<PathBuf>) {
    if p.is_file() && seen.insert(p.clone()) {
        out.push(p);
    }
}

fn collect_bundle_binaries(bundle_dir: &Path, depth: usize, out: &mut Vec<PathBuf>, seen: &mut BTreeSet<PathBuf>) {
    if depth >= 4 {
        return;
    }
    for fw_root in [bundle_dir.join("Frameworks"), bundle_dir.join("Contents").join("Frameworks")] {
        if let Ok(rd) = fs::read_dir(&fw_root) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                match p.extension().and_then(|e| e.to_str()) {
                    Some("framework") => {
                        if let Some(stem) = p.file_stem() {
                            let cands = [
                                p.join(stem),
                                p.join("Versions").join("Current").join(stem),
                                p.join("Versions").join("A").join(stem),
                            ];
                            if let Some(found) = cands.into_iter().find(|c| c.is_file()) {
                                push_unique_file(found, out, seen);
                            }
                        }
                    }
                    Some("dylib") => push_unique_file(p, out, seen),
                    _ => {}
                }
            }
        }
    }
    for nested_root in [
        bundle_dir.join("PlugIns"),
        bundle_dir.join("Contents").join("PlugIns"),
        bundle_dir.join("XPCServices"),
        bundle_dir.join("Contents").join("XPCServices"),
    ] {
        if let Ok(rd) = fs::read_dir(&nested_root) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if matches!(p.extension().and_then(|e| e.to_str()), Some("appex" | "xpc" | "bundle")) && p.is_dir() {
                    if let Ok(exe) = resolve_app_executable(&p) {
                        push_unique_file(exe, out, seen);
                    }
                    collect_bundle_binaries(&p, depth + 1, out, seen);
                }
            }
        }
    }
}

fn collect_app_scan_binaries(app_dir: &Path, main_binary: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if main_binary.is_file() && seen.insert(main_binary.to_path_buf()) {
        out.push(main_binary.to_path_buf());
    }
    collect_bundle_binaries(app_dir, 0, &mut out, &mut seen);
    out
}

#[allow(clippy::too_many_arguments)]
fn cmd_verify(
    app: Option<PathBuf>,
    binary: Option<PathBuf>,
    dsym: Option<PathBuf>,
    expect_cu: Vec<String>,
    min_cu: usize,
    ban_framework: Vec<String>,
    ban_symbol: Vec<String>,
    json: bool,
) -> Result<i32> {
    let binary_path = match (&app, &binary) {
        (_, Some(b)) => b.clone(),
        (Some(a), None) => resolve_app_executable(a)?,
        (None, None) => bail!("pass either --app <App.app> or --binary <MachO>"),
    };
    if !binary_path.is_file() {
        bail!("Mach-O binary not found at {}", binary_path.display());
    }

    let dsym_bundle = match (&dsym, &app) {
        (Some(d), _) => d.clone(),
        (None, Some(a)) => {
            let mut s = a.as_os_str().to_os_string();
            s.push(".dSYM");
            PathBuf::from(s)
        }
        (None, None) => bail!("pass --dsym <App.app.dSYM> when using --binary"),
    };
    let bin_name = binary_path.file_name().and_then(|s| s.to_str());
    let dsym_dwarf = resolve_dsym_dwarf_file(&dsym_bundle, bin_name)?;

    let dwarfdump = find_dwarfdump();
    let binary_uuids = read_uuids(&binary_path, dwarfdump.as_deref())?;
    let dsym_uuids = read_uuids(&dsym_dwarf, dwarfdump.as_deref())?;

    let mut errors: Vec<String> = Vec::new();
    if binary_uuids.is_empty() {
        errors.push(format!("no Mach-O LC_UUID found in {}", binary_path.display()));
    }
    if dsym_uuids.is_empty() {
        errors.push(format!("no Mach-O LC_UUID found in {}", dsym_dwarf.display()));
    }
    let bin_set: BTreeSet<(String, String)> = binary_uuids
        .iter()
        .map(|s| (s.arch.clone(), s.uuid.clone()))
        .collect();
    let dsym_set: BTreeSet<(String, String)> = dsym_uuids
        .iter()
        .map(|s| (s.arch.clone(), s.uuid.clone()))
        .collect();
    if !bin_set.is_empty() && bin_set != dsym_set {
        errors.push(format!(
            "Mach-O <-> dSYM UUID mismatch: binary={:?} vs dsym={:?}",
            binary_uuids, dsym_uuids
        ));
    }

    // DWARF compile unit & statistics verification via llvm-dwarfdump (run concurrently)
    let mut compile_units: Vec<String> = Vec::new();
    let mut stats_ok = false;
    if let Some(dd) = &dwarfdump {
        let (cu_res, stats_res) = std::thread::scope(|s| {
            let h_cu = s.spawn(|| {
                Command::new(dd)
                    .args(["--debug-info", "--recurse-depth=1"])
                    .arg(&dsym_dwarf)
                    .output()
                    .with_context(|| format!("running {} --debug-info", dd.display()))
            });
            let h_stats = s.spawn(|| {
                Command::new(dd)
                    .arg("--statistics")
                    .arg(&dsym_dwarf)
                    .output()
                    .with_context(|| format!("running {} --statistics", dd.display()))
            });
            (h_cu.join().expect("dwarfdump --debug-info thread panicked"), h_stats.join().expect("dwarfdump --statistics thread panicked"))
        });
        let cu_out = cu_res?;
        if !cu_out.status.success() {
            errors.push(format!(
                "llvm-dwarfdump --debug-info failed: {}",
                String::from_utf8_lossy(&cu_out.stderr).trim()
            ));
        } else {
            compile_units = parse_compile_unit_names(&String::from_utf8_lossy(&cu_out.stdout));
        }

        let stats_out = stats_res?;
        if stats_out.status.success() {
            let txt = String::from_utf8_lossy(&stats_out.stdout);
            stats_ok = txt.contains("version") || txt.contains("source functions") || txt.contains("inlined functions");
        }
    } else {
        errors.push("llvm-dwarfdump / dwarfdump not found on PATH".into());
    }

    if compile_units.len() < min_cu {
        errors.push(format!(
            "expected at least {} DW_TAG_compile_unit entries in {}, found {}",
            min_cu,
            dsym_dwarf.display(),
            compile_units.len()
        ));
    }

    let mut missing_expected_cus = Vec::new();
    for needle in &expect_cu {
        let lower = needle.to_ascii_lowercase();
        let matched = compile_units
            .iter()
            .any(|cu| cu.to_ascii_lowercase().contains(&lower));
        if !matched {
            missing_expected_cus.push(needle.clone());
            errors.push(format!("expected DW_TAG_compile_unit matching '{needle}' not found"));
        }
    }

    // Collect Mach-O dylibs & symbols across main binary, embedded Frameworks, PlugIns/*.appex, and XPCServices/*.xpc
    let scan_binaries = match &app {
        Some(app_dir) => collect_app_scan_binaries(app_dir, &binary_path),
        None => vec![binary_path.clone()],
    };

    let mut all_dylibs = BTreeSet::new();
    let mut all_symbols = BTreeSet::new();
    let nm_tool = find_llvm_nm();

    for bin in &scan_binaries {
        if ban_symbol.is_empty() {
            if let Ok((_, dylibs)) = inspect_macho_headers_native(bin) {
                all_dylibs.extend(dylibs);
            }
        } else {
            if let Ok((_, dylibs, syms)) = inspect_macho_native(bin) {
                all_dylibs.extend(dylibs);
                all_symbols.extend(syms);
            }
            if let Some(nm) = &nm_tool {
                if let Ok(out) = Command::new(nm).arg(bin).output() {
                    if out.status.success() {
                        for line in String::from_utf8_lossy(&out.stdout).lines() {
                            if let Some(sym) = line.split_whitespace().last() {
                                all_symbols.insert(sym.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut banned_fw_hits = Vec::new();
    for banned in &ban_framework {
        let lower = banned.to_ascii_lowercase();
        for dylib in &all_dylibs {
            let dl = dylib.to_ascii_lowercase();
            if dl.contains(&format!("/{lower}.framework/"))
                || dl.ends_with(&format!("/{lower}"))
                || dl.contains(&format!("/lib{lower}."))
            {
                banned_fw_hits.push(format!("{banned} ({dylib})"));
                errors.push(format!("banned framework/dylib '{banned}' referenced: {dylib}"));
            }
        }
    }

    let mut banned_sym_hits = Vec::new();
    for banned in &ban_symbol {
        let lower = banned.to_ascii_lowercase();
        for sym in &all_symbols {
            if sym.to_ascii_lowercase().contains(&lower) {
                banned_sym_hits.push(format!("{banned} ({sym})"));
                errors.push(format!("banned symbol '{banned}' found: {sym}"));
                break;
            }
        }
    }

    let ok = errors.is_empty();
    let report = VerifyReport {
        ok,
        binary: binary_path.display().to_string(),
        dsym: dsym_bundle.display().to_string(),
        binary_uuids,
        dsym_uuids,
        compile_unit_count: compile_units.len(),
        compile_units_sample: compile_units.iter().take(25).cloned().collect(),
        missing_expected_cus,
        loaded_dylibs: all_dylibs.into_iter().collect(),
        banned_framework_hits: banned_fw_hits,
        banned_symbol_hits: banned_sym_hits,
        dwarf_statistics_present: stats_ok,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "symbols verify: {} (UUIDs: {}, compile units: {}, dylibs: {})",
            if ok { "PASS" } else { "FAIL" },
            report.dsym_uuids.len(),
            report.compile_unit_count,
            report.loaded_dylibs.len()
        );
        for s in &report.dsym_uuids {
            println!("  UUID {} ({})", s.uuid, s.arch);
        }
        for e in &errors {
            eprintln!("  ERROR: {e}");
        }
    }

    Ok(if ok { 0 } else { 1 })
}

// ---------------------------------------------------------------------------
// `darwinkit symbols upload-crashlytics`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ConvertedSymbol {
    pub module: String,
    pub arch: String,
    pub uuid: String,
    pub breakpad_id: String,
    pub file_count: usize,
    pub func_count: usize,
    pub line_count: usize,
    pub public_count: usize,
    pub sym_path: String,
    pub csym_path: String,
    pub csym_sha256: String,
    pub csym_bytes: usize,
    pub uploaded: bool,
    pub http_status: Option<u16>,
}

#[derive(Debug, Serialize)]
struct CrashlyticsUploadManifest {
    google_app_id: String,
    endpoint: String,
    dry_run: bool,
    credential_mode: String,
    symbols: Vec<ConvertedSymbol>,
}

/// Redacts any non-empty secret string from text so credentials can never leak into CI logs.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    out
}

pub fn read_google_app_id_from_plist(path: &Path) -> Result<String> {
    let val = plist::Value::from_file(path)
        .with_context(|| format!("reading GoogleService-Info.plist at {}", path.display()))?;
    let id = val
        .as_dictionary()
        .and_then(|d| d.get("GOOGLE_APP_ID"))
        .and_then(|v| v.as_string())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("GOOGLE_APP_ID missing in {}", path.display()))?;
    Ok(id.to_string())
}

#[derive(Debug, Clone)]
struct DwarfFunc {
    name: String,
    low_pc: u64,
    size: u64,
}

#[derive(Debug, Clone)]
struct DwarfLine {
    address: u64,
    line: u32,
    file_idx: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HighPcForm {
    Unknown,
    Address,
    Offset,
}

#[derive(Debug, Clone, Copy)]
enum RangeRef {
    SecOffset(u64),
    RnglistIndex(usize),
}

#[derive(Debug, Clone, Copy)]
enum RngEntry {
    BaseAddress(u64),
    StartEnd(u64, u64),
    StartLength(u64, u64),
    OffsetPair(u64, u64),
}

#[derive(Debug, Default)]
struct PendingSubprogram {
    name: Option<String>,
    linkage: Option<String>,
    ref_die: Option<u64>,
    ref_name: Option<String>,
    low_pc: Option<u64>,
    high_pc: Option<(u64, HighPcForm)>,
    ranges: Vec<(u64, u64)>,
    range_ref: Option<RangeRef>,
    cu_low_pc: u64,
    cu_rnglists_base: Option<u64>,
}

fn is_absolute_dwarf_path(p: &str) -> bool {
    p.starts_with('/')
        || p.starts_with("\\\\")
        || (p.len() >= 3
            && p.as_bytes()[0].is_ascii_alphabetic()
            && p.as_bytes()[1] == b':'
            && matches!(p.as_bytes()[2], b'/' | b'\\'))
}

fn join_dwarf_path(dir: Option<&str>, name: &str) -> String {
    if is_absolute_dwarf_path(name) {
        return name.to_string();
    }
    match dir.filter(|d| !d.is_empty() && *d != ".") {
        Some(d) if d.ends_with('/') || d.ends_with('\\') => format!("{d}{name}"),
        Some(d) => format!("{d}/{name}"),
        None => name.to_string(),
    }
}

fn is_tombstone_addr(addr: u64, base_addr: u64) -> bool {
    addr == 0 || addr == u64::MAX || addr == u64::MAX - 1 || addr < base_addr
}

fn parse_die_offset(trimmed: &str) -> Option<u64> {
    let rest = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X"))?;
    let colon = rest.find(':')?;
    let hex = rest[..colon].trim();
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn parse_dwarf_form(line: &str) -> Option<&str> {
    let start = line.find("[DW_FORM_")? + 1;
    let end = line[start..].find(']')?;
    Some(&line[start..start + end])
}

fn high_pc_form(line: &str) -> HighPcForm {
    match parse_dwarf_form(line) {
        Some(
            "DW_FORM_data1"
            | "DW_FORM_data2"
            | "DW_FORM_data4"
            | "DW_FORM_data8"
            | "DW_FORM_udata"
            | "DW_FORM_sdata"
            | "DW_FORM_implicit_const",
        ) => HighPcForm::Offset,
        Some(f) if f.starts_with("DW_FORM_addr") || f == "DW_FORM_GNU_addr_index" => HighPcForm::Address,
        _ => HighPcForm::Unknown,
    }
}

fn compute_high_pc(low: u64, raw_high: u64, form: HighPcForm) -> Option<u64> {
    match form {
        HighPcForm::Offset => low.checked_add(raw_high),
        HighPcForm::Address => (raw_high > low).then_some(raw_high),
        HighPcForm::Unknown => {
            if raw_high < low {
                low.checked_add(raw_high)
            } else if raw_high > low {
                Some(raw_high)
            } else {
                None
            }
        }
    }
}

fn parse_u64_token(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if hex.is_empty() {
            return None;
        }
        u64::from_str_radix(&hex, 16).ok()
    } else {
        let dec: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if dec.is_empty() {
            return None;
        }
        dec.parse::<u64>().ok()
    }
}

fn parse_attr_u64(line: &str) -> Option<u64> {
    let after_form = if let Some(fb) = line.find("[DW_FORM_") {
        line[fb..].find(']').map_or(line, |rb| &line[fb + rb + 1..])
    } else {
        line
    };
    let start = after_form.find('(')?;
    let inner = &after_form[start + 1..];
    let inner = inner.strip_suffix(')').unwrap_or(inner).trim();
    if let Some(eq_pos) = inner.rfind('=') {
        if let Some(v) = parse_u64_token(&inner[eq_pos + 1..]) {
            return Some(v);
        }
    }
    parse_u64_token(inner)
}

fn parse_paren_pair(s: &str) -> Option<(u64, u64)> {
    let start = s.find('(')?;
    let rest = &s[start + 1..];
    let end = rest.find(')')?;
    let (a, b) = rest[..end].split_once(',')?;
    Some((parse_u64_token(a)?, parse_u64_token(b)?))
}

fn parse_range_pairs(line: &str, out: &mut Vec<(u64, u64)>) {
    let mut rest = line;
    while let Some(lb) = rest.find("[0x") {
        let after_lb = &rest[lb + 1..];
        let Some(rp) = after_lb.find(')') else { break };
        let inside = &after_lb[..rp];
        if !inside.contains('[') && !inside.contains(']') {
            if let Some((a, b)) = inside.split_once(',') {
                if let (Some(lo), Some(hi)) = (parse_u64_token(a), parse_u64_token(b)) {
                    if hi > lo {
                        out.push((lo, hi));
                    }
                }
                rest = &after_lb[rp + 1..];
                continue;
            }
        }
        rest = after_lb;
    }
}

fn parse_die_ref(line: &str) -> (Option<u64>, Option<String>) {
    let ref_name = extract_quoted_value(line);
    let die_off = if let Some(lb) = line.find("{0x") {
        parse_u64_token(&line[lb + 1..])
    } else {
        let after_form = if let Some(fb) = line.find("[DW_FORM_") {
            line[fb..].find(']').map_or(line, |rb| &line[fb + rb + 1..])
        } else {
            line
        };
        after_form.find('(').and_then(|lp| {
            let rest = &after_form[lp + 1..];
            let before_quote = rest.split('"').next().unwrap_or(rest);
            before_quote.rfind("0x").and_then(|hx| parse_u64_token(&before_quote[hx..]))
        })
    };
    (die_off, ref_name)
}

fn parse_range_ref(line: &str) -> Option<RangeRef> {
    let is_rnglistx = parse_dwarf_form(line) == Some("DW_FORM_rnglistx") || line.contains("indexed (");
    if is_rnglistx {
        if let Some(pos) = line.find("indexed (") {
            if let Some(idx) = parse_u64_token(&line[pos + "indexed (".len()..]) {
                return Some(RangeRef::RnglistIndex(idx as usize));
            }
        }
        if let Some(idx) = parse_attr_u64(line) {
            return Some(RangeRef::RnglistIndex(idx as usize));
        }
        return None;
    }
    parse_attr_u64(line).map(RangeRef::SecOffset)
}

fn resolve_die_name(
    start_die: Option<u64>,
    die_names: &BTreeMap<u64, String>,
    die_refs: &BTreeMap<u64, u64>,
) -> Option<String> {
    let mut cur = start_die?;
    for _ in 0..8 {
        if let Some(name) = die_names.get(&cur) {
            return Some(name.clone());
        }
        let Some(&next) = die_refs.get(&cur) else { break };
        if next == cur {
            break;
        }
        cur = next;
    }
    None
}

/// Parses `DW_TAG_subprogram` function ranges from `llvm-dwarfdump --debug-info [--show-form]`
/// (including `DW_AT_high_pc` constant vs address forms, `DW_AT_ranges` / `DW_AT_rnglists_base`,
/// and `DW_AT_specification` / `DW_AT_abstract_origin` names).
fn parse_dwarf_subprograms(output: &str) -> (Vec<String>, Vec<DwarfFunc>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        DebugInfo,
        Rnglists,
        Other,
    }

    let mut files: Vec<String> = Vec::new();
    let mut file_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut die_names: BTreeMap<u64, String> = BTreeMap::new();
    let mut die_refs: BTreeMap<u64, u64> = BTreeMap::new();
    let mut pending: Vec<PendingSubprogram> = Vec::new();

    // Optional raw `.debug_rnglists` tables when ranges are not expanded inline under DW_AT_ranges.
    let mut rnglist_tables: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut rnglist_entries: BTreeMap<u64, Vec<RngEntry>> = BTreeMap::new();
    let mut cur_rng_base: Option<u64> = None;
    let mut cur_rng_list_off: Option<u64> = None;

    let mut section = Section::DebugInfo;
    let mut cur_tag = "";
    let mut cur_die_off: Option<u64> = None;
    let mut cur_cu_name: Option<String> = None;
    let mut cur_cu_comp_dir: Option<String> = None;
    let mut cur_cu_low_pc: u64 = 0;
    let mut cur_cu_rnglists_base: Option<u64> = None;
    let mut cur_sub = PendingSubprogram::default();
    let mut in_ranges = false;

    let flush_cu = |files: &mut Vec<String>,
                    file_map: &mut BTreeMap<String, usize>,
                    cur_cu_name: &mut Option<String>,
                    cur_cu_comp_dir: &mut Option<String>| {
        if let Some(name) = cur_cu_name.take() {
            let full = join_dwarf_path(cur_cu_comp_dir.as_deref(), &name);
            if !file_map.contains_key(&full) {
                let idx = files.len();
                file_map.insert(full.clone(), idx);
                files.push(full);
            }
        }
        *cur_cu_comp_dir = None;
    };

    let flush_sub = |pending: &mut Vec<PendingSubprogram>,
                     die_names: &mut BTreeMap<u64, String>,
                     die_refs: &mut BTreeMap<u64, u64>,
                     cur_die_off: Option<u64>,
                     cur_sub: &mut PendingSubprogram,
                     cur_cu_low_pc: u64,
                     cur_cu_rnglists_base: Option<u64>| {
        let mut sub = std::mem::take(cur_sub);
        sub.cu_low_pc = cur_cu_low_pc;
        sub.cu_rnglists_base = cur_cu_rnglists_base;
        if let Some(off) = cur_die_off {
            if let Some(n) = sub.linkage.as_ref().or(sub.name.as_ref()) {
                die_names.insert(off, n.clone());
            }
            if let Some(r) = sub.ref_die {
                die_refs.insert(off, r);
            }
        }
        if !sub.ranges.is_empty() || sub.range_ref.is_some() || (sub.low_pc.is_some() && sub.high_pc.is_some()) {
            pending.push(sub);
        }
    };

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == ".debug_info contents:" {
            if cur_tag == "cu" {
                flush_cu(&mut files, &mut file_map, &mut cur_cu_name, &mut cur_cu_comp_dir);
            } else if cur_tag == "subprogram" {
                flush_sub(&mut pending, &mut die_names, &mut die_refs, cur_die_off, &mut cur_sub, cur_cu_low_pc, cur_cu_rnglists_base);
            }
            cur_tag = "";
            in_ranges = false;
            section = Section::DebugInfo;
            continue;
        }
        if trimmed == ".debug_rnglists contents:" {
            if cur_tag == "cu" {
                flush_cu(&mut files, &mut file_map, &mut cur_cu_name, &mut cur_cu_comp_dir);
            } else if cur_tag == "subprogram" {
                flush_sub(&mut pending, &mut die_names, &mut die_refs, cur_die_off, &mut cur_sub, cur_cu_low_pc, cur_cu_rnglists_base);
            }
            cur_tag = "";
            in_ranges = false;
            section = Section::Rnglists;
            continue;
        }
        if trimmed.starts_with('.') && trimmed.ends_with("contents:") {
            if cur_tag == "cu" {
                flush_cu(&mut files, &mut file_map, &mut cur_cu_name, &mut cur_cu_comp_dir);
            } else if cur_tag == "subprogram" {
                flush_sub(&mut pending, &mut die_names, &mut die_refs, cur_die_off, &mut cur_sub, cur_cu_low_pc, cur_cu_rnglists_base);
            }
            cur_tag = "";
            in_ranges = false;
            section = Section::Other;
            continue;
        }

        if section == Section::Rnglists {
            if trimmed.contains("range list header:") {
                let hdr_off = parse_die_offset(trimmed).unwrap_or(0);
                let hdr_len = if trimmed.contains("DWARF64") { 20u64 } else { 12u64 };
                cur_rng_base = Some(hdr_off.saturating_add(hdr_len));
                cur_rng_list_off = None;
                continue;
            }
            if trimmed.starts_with('[') && !trimmed.contains("DW_RLE_") {
                if let (Some(base), Some(rb)) = (cur_rng_base, trimmed.find(']')) {
                    if let (Ok(idx), Some(off)) = (trimmed[1..rb].trim().parse::<usize>(), parse_u64_token(&trimmed[rb + 1..])) {
                        let tbl = rnglist_tables.entry(base).or_default();
                        if tbl.len() <= idx {
                            tbl.resize(idx + 1, 0);
                        }
                        tbl[idx] = off;
                    }
                }
                continue;
            }
            if trimmed.contains("[DW_RLE_") {
                let entry_off = parse_die_offset(trimmed);
                if trimmed.contains("DW_RLE_end_of_list") {
                    cur_rng_list_off = None;
                    continue;
                }
                let list_off = *cur_rng_list_off.get_or_insert_with(|| entry_off.unwrap_or(0));
                let list = rnglist_entries.entry(list_off).or_default();
                let mut pairs = Vec::new();
                parse_range_pairs(trimmed, &mut pairs);
                if trimmed.contains("DW_RLE_base_address") {
                    if let Some(addr) = parse_attr_u64(trimmed) {
                        list.push(RngEntry::BaseAddress(addr));
                    }
                } else if trimmed.contains("DW_RLE_start_end") {
                    if let Some((lo, hi)) = pairs.into_iter().next().or_else(|| parse_paren_pair(trimmed)) {
                        list.push(RngEntry::StartEnd(lo, hi));
                    }
                } else if trimmed.contains("DW_RLE_start_length") {
                    if let Some((lo, hi)) = pairs.into_iter().next() {
                        list.push(RngEntry::StartEnd(lo, hi));
                    } else if let Some((lo, len)) = parse_paren_pair(trimmed) {
                        list.push(RngEntry::StartLength(lo, len));
                    }
                } else if trimmed.contains("DW_RLE_offset_pair") {
                    if let Some((lo, hi)) = pairs.into_iter().next() {
                        list.push(RngEntry::StartEnd(lo, hi));
                    } else if let Some((a, b)) = parse_paren_pair(trimmed) {
                        list.push(RngEntry::OffsetPair(a, b));
                    }
                }
            }
            continue;
        }

        if section != Section::DebugInfo {
            continue;
        }

        let is_null_die = trimmed == "NULL" || (parse_die_offset(trimmed).is_some() && trimmed.ends_with("NULL"));
        if trimmed.contains("DW_TAG_") || is_null_die {
            in_ranges = false;
            if cur_tag == "cu" {
                flush_cu(&mut files, &mut file_map, &mut cur_cu_name, &mut cur_cu_comp_dir);
            } else if cur_tag == "subprogram" {
                flush_sub(&mut pending, &mut die_names, &mut die_refs, cur_die_off, &mut cur_sub, cur_cu_low_pc, cur_cu_rnglists_base);
            }
            cur_die_off = parse_die_offset(trimmed);
            if trimmed.contains("DW_TAG_subprogram") {
                cur_tag = "subprogram";
            } else if trimmed.contains("DW_TAG_compile_unit") {
                cur_tag = "cu";
                cur_cu_low_pc = 0;
                cur_cu_rnglists_base = None;
            } else {
                cur_tag = "";
            }
            continue;
        }

        if cur_tag == "cu" {
            if trimmed.starts_with("DW_AT_name") {
                cur_cu_name = extract_quoted_value(trimmed);
            } else if trimmed.starts_with("DW_AT_comp_dir") {
                cur_cu_comp_dir = extract_quoted_value(trimmed);
            } else if trimmed.starts_with("DW_AT_low_pc") {
                if let Some(v) = parse_attr_u64(trimmed) {
                    cur_cu_low_pc = v;
                }
            } else if trimmed.starts_with("DW_AT_rnglists_base") {
                cur_cu_rnglists_base = parse_attr_u64(trimmed);
            }
        } else if cur_tag == "subprogram" {
            if trimmed.starts_with("DW_AT_") {
                in_ranges = false;
                if trimmed.starts_with("DW_AT_linkage_name") || trimmed.starts_with("DW_AT_MIPS_linkage_name") {
                    cur_sub.linkage = extract_quoted_value(trimmed);
                } else if trimmed.starts_with("DW_AT_name") {
                    cur_sub.name = extract_quoted_value(trimmed);
                } else if trimmed.starts_with("DW_AT_specification") || trimmed.starts_with("DW_AT_abstract_origin") {
                    let (die_ref, rname) = parse_die_ref(trimmed);
                    if cur_sub.ref_die.is_none() {
                        cur_sub.ref_die = die_ref;
                    }
                    if cur_sub.ref_name.is_none() {
                        cur_sub.ref_name = rname;
                    }
                } else if trimmed.starts_with("DW_AT_low_pc") {
                    cur_sub.low_pc = parse_attr_u64(trimmed);
                } else if trimmed.starts_with("DW_AT_high_pc") {
                    if let Some(val) = parse_attr_u64(trimmed) {
                        cur_sub.high_pc = Some((val, high_pc_form(trimmed)));
                    }
                } else if trimmed.starts_with("DW_AT_ranges") {
                    in_ranges = !trimmed.ends_with("))");
                    parse_range_pairs(trimmed, &mut cur_sub.ranges);
                    cur_sub.range_ref = parse_range_ref(trimmed);
                }
            } else if in_ranges {
                parse_range_pairs(trimmed, &mut cur_sub.ranges);
                if trimmed.ends_with("))") {
                    in_ranges = false;
                }
            }
        }
    }

    if cur_tag == "cu" {
        flush_cu(&mut files, &mut file_map, &mut cur_cu_name, &mut cur_cu_comp_dir);
    } else if cur_tag == "subprogram" {
        flush_sub(&mut pending, &mut die_names, &mut die_refs, cur_die_off, &mut cur_sub, cur_cu_low_pc, cur_cu_rnglists_base);
    }

    let mut funcs: Vec<DwarfFunc> = Vec::new();
    for mut sub in pending {
        // Resolve DW_AT_ranges from parsed .debug_rnglists when not expanded inline.
        if sub.ranges.is_empty() {
            if let Some(rref) = sub.range_ref {
                let target_off = match rref {
                    RangeRef::SecOffset(off) => Some(off),
                    RangeRef::RnglistIndex(idx) => sub.cu_rnglists_base.and_then(|base| {
                        let raw_off = *rnglist_tables.get(&base)?.get(idx)?;
                        if rnglist_entries.contains_key(&raw_off) {
                            Some(raw_off)
                        } else {
                            base.checked_add(raw_off)
                        }
                    }),
                };
                if let Some(entries) = target_off.and_then(|off| rnglist_entries.get(&off)) {
                    let mut base = sub.cu_low_pc;
                    for &entry in entries {
                        match entry {
                            RngEntry::BaseAddress(a) => base = a,
                            RngEntry::StartEnd(lo, hi) if hi > lo => sub.ranges.push((lo, hi)),
                            RngEntry::StartLength(lo, len) if len > 0 => {
                                if let Some(hi) = lo.checked_add(len) {
                                    sub.ranges.push((lo, hi));
                                }
                            }
                            RngEntry::OffsetPair(a, b) if b > a => {
                                if let (Some(lo), Some(hi)) = (base.checked_add(a), base.checked_add(b)) {
                                    sub.ranges.push((lo, hi));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        let resolved_name = sub
            .linkage
            .take()
            .or_else(|| sub.name.take())
            .or_else(|| resolve_die_name(sub.ref_die, &die_names, &die_refs))
            .or_else(|| sub.ref_name.take());

        if !sub.ranges.is_empty() {
            for (lo, hi) in sub.ranges {
                if hi > lo && !is_tombstone_addr(lo, 0) && hi != u64::MAX {
                    let name = resolved_name.clone().unwrap_or_else(|| format!("sub_{lo:x}"));
                    funcs.push(DwarfFunc { name, low_pc: lo, size: hi - lo });
                }
            }
        } else if let (Some(low), Some((raw_high, form))) = (sub.low_pc, sub.high_pc) {
            if !is_tombstone_addr(low, 0) {
                if let Some(high) = compute_high_pc(low, raw_high, form) {
                    if high > low && high != u64::MAX {
                        let name = resolved_name.unwrap_or_else(|| format!("sub_{low:x}"));
                        funcs.push(DwarfFunc { name, low_pc: low, size: high - low });
                    }
                }
            }
        }
    }

    funcs.sort_by_key(|f| (f.low_pc, f.size));
    funcs.dedup_by(|a, b| a.low_pc == b.low_pc && a.size == b.size);
    (files, funcs)
}

/// Parses `.debug_line` `include_directories`, `file_names` (with `dir_index` for DWARF v4 and v5),
/// and address-to-line entries from `llvm-dwarfdump --debug-line`.
fn parse_debug_line(output: &str, files: &mut Vec<String>) -> Vec<DwarfLine> {
    let mut file_indices: BTreeMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.clone(), i))
        .collect();
    let mut include_dirs: BTreeMap<usize, String> = BTreeMap::new();
    let mut local_files: BTreeMap<usize, usize> = BTreeMap::new();
    let mut lines = Vec::new();
    let mut cur_file_slot: Option<usize> = None;
    let mut cur_file_name: Option<String> = None;
    let mut cur_dir_index: Option<usize> = None;

    let flush_file = |cur_file_slot: &mut Option<usize>,
                      cur_file_name: &mut Option<String>,
                      cur_dir_index: &mut Option<usize>,
                      include_dirs: &BTreeMap<usize, String>,
                      local_files: &mut BTreeMap<usize, usize>,
                      file_indices: &mut BTreeMap<String, usize>,
                      files: &mut Vec<String>| {
        if let (Some(slot), Some(fname)) = (cur_file_slot.take(), cur_file_name.take()) {
            let dir_idx = cur_dir_index.take();
            let resolved_dir = dir_idx.and_then(|idx| {
                let d = include_dirs.get(&idx)?;
                if idx > 0 && !is_absolute_dwarf_path(d) {
                    if let Some(comp_dir) = include_dirs.get(&0) {
                        return Some(join_dwarf_path(Some(comp_dir), d));
                    }
                }
                Some(d.clone())
            });
            let full = join_dwarf_path(resolved_dir.as_deref(), &fname);
            let global_idx = *file_indices.entry(full.clone()).or_insert_with(|| {
                let idx = files.len();
                files.push(full);
                idx
            });
            local_files.insert(slot, global_idx);
        } else {
            *cur_file_slot = None;
            *cur_file_name = None;
            *cur_dir_index = None;
        }
    };

    for raw in output.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("debug_line[") {
            flush_file(&mut cur_file_slot, &mut cur_file_name, &mut cur_dir_index, &include_dirs, &mut local_files, &mut file_indices, files);
            include_dirs.clear();
            local_files.clear();
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("include_directories[") {
            flush_file(&mut cur_file_slot, &mut cur_file_name, &mut cur_dir_index, &include_dirs, &mut local_files, &mut file_indices, files);
            if let Some(bracket) = rest.find(']') {
                if let Ok(idx) = rest[..bracket].trim().parse::<usize>() {
                    if let Some(dir) = extract_quoted_value(&rest[bracket + 1..]) {
                        include_dirs.insert(idx, dir);
                    }
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("file_names[") {
            flush_file(&mut cur_file_slot, &mut cur_file_name, &mut cur_dir_index, &include_dirs, &mut local_files, &mut file_indices, files);
            if let Some(bracket) = rest.find(']') {
                cur_file_slot = rest[..bracket].trim().parse::<usize>().ok();
            }
            continue;
        }
        if cur_file_slot.is_some() {
            if trimmed.starts_with("name:") {
                cur_file_name = extract_quoted_value(trimmed);
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("dir_index:") {
                cur_dir_index = rest.trim().split_whitespace().next().and_then(|s| s.parse::<usize>().ok());
                continue;
            }
            if trimmed.starts_with("mod_time:")
                || trimmed.starts_with("length:")
                || trimmed.starts_with("md5_checksum:")
                || trimmed.starts_with("source:")
            {
                continue;
            }
            flush_file(&mut cur_file_slot, &mut cur_file_name, &mut cur_dir_index, &include_dirs, &mut local_files, &mut file_indices, files);
        }
        if trimmed.starts_with("0x") {
            if trimmed.contains("end_sequence") {
                continue;
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() >= 4 {
                if let (Some(addr), Ok(line_no), Ok(file_no)) = (
                    u64::from_str_radix(cols[0].trim_start_matches("0x"), 16).ok(),
                    cols[1].parse::<u32>(),
                    cols[3].parse::<usize>(),
                ) {
                    if line_no > 0 && !is_tombstone_addr(addr, 0) {
                        if let Some(&global_idx) = local_files.get(&file_no) {
                            lines.push(DwarfLine {
                                address: addr,
                                line: line_no,
                                file_idx: global_idx,
                            });
                        }
                    }
                }
            }
        }
    }
    flush_file(&mut cur_file_slot, &mut cur_file_name, &mut cur_dir_index, &include_dirs, &mut local_files, &mut file_indices, files);
    lines.sort_by_key(|l| (l.address, l.line));
    lines.dedup_by(|a, b| a.address == b.address && a.line == b.line && a.file_idx == b.file_idx);
    lines
}

/// Formats Breakpad `.sym` text from parsed DWARF text and `__TEXT` VM base address,
/// filtering linker tombstones (`0`, `u64::MAX`, `u64::MAX - 1`, or `< base_addr`).
fn format_breakpad_sym(
    module_name: &str,
    arch: &str,
    uuid: &str,
    base_addr: u64,
    di_text: &str,
    dl_text: &str,
    publics: &[(u64, String)],
) -> (String, usize, usize, usize, usize) {
    let clean_uuid = uuid.replace('-', "").to_ascii_uppercase();
    let breakpad_id = format!("{clean_uuid}0");
    let code_id = clean_uuid.to_ascii_lowercase();

    let (mut files, raw_funcs) = parse_dwarf_subprograms(di_text);
    let funcs: Vec<DwarfFunc> = raw_funcs
        .into_iter()
        .filter(|f| {
            f.size > 0
                && !is_tombstone_addr(f.low_pc, base_addr)
                && f.low_pc.checked_add(f.size).is_some_and(|end| end > f.low_pc && end != u64::MAX)
        })
        .collect();
    let line_entries: Vec<DwarfLine> = parse_debug_line(dl_text, &mut files)
        .into_iter()
        .filter(|l| !is_tombstone_addr(l.address, base_addr))
        .collect();

    let mut out = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(out, "MODULE mac {arch} {breakpad_id} {module_name}");
    let _ = writeln!(out, "INFO CODE_ID {code_id} {module_name}");
    for (idx, file) in files.iter().enumerate() {
        let _ = writeln!(out, "FILE {idx} {file}");
    }

    let mut emitted_lines = 0usize;
    let mut line_cursor = 0usize;
    for func in &funcs {
        let rva = func.low_pc - base_addr;
        let _ = writeln!(out, "FUNC {rva:x} {:x} 0 {}", func.size, func.name);
        let func_end = func.low_pc.saturating_add(func.size);
        while line_cursor < line_entries.len() && line_entries[line_cursor].address < func.low_pc {
            line_cursor += 1;
        }
        let mut idx = line_cursor;
        while idx < line_entries.len() && line_entries[idx].address < func_end {
            let entry = &line_entries[idx];
            let next_addr = if idx + 1 < line_entries.len() && line_entries[idx + 1].address < func_end {
                line_entries[idx + 1].address
            } else {
                func_end
            };
            let span = next_addr.saturating_sub(entry.address).max(1);
            let lrva = entry.address - base_addr;
            let _ = writeln!(out, "{lrva:x} {span:x} {} {}", entry.line, entry.file_idx);
            emitted_lines += 1;
            idx += 1;
        }
    }
    for (rva, sym) in publics {
        let _ = writeln!(out, "PUBLIC {rva:x} 0 {sym}");
    }

    (out, files.len(), funcs.len(), emitted_lines, publics.len())
}

/// Converts a single Mach-O DWARF slice into canonical Breakpad `.sym` text accepted by Crashlytics.
pub fn generate_breakpad_sym(
    module_name: &str,
    arch: &str,
    uuid: &str,
    dwarf_file: &Path,
    dwarfdump: &Path,
    nm_tool: Option<&Path>,
) -> Result<(String, usize, usize, usize, usize)> {
    // Base VM address of __TEXT for this slice (0x100000000 for 64-bit executables, 0x0 for dylibs).
    let base_addr = detect_text_vmaddr(dwarf_file, arch).unwrap_or(0);

    // Run `--debug-info --show-form`, `--debug-line`, and `llvm-nm` concurrently to cut dSYM conversion wall time.
    let (di_res, dl_res, publics) = std::thread::scope(|scope| {
        let di_handle = scope.spawn(|| {
            let out = Command::new(dwarfdump)
                .args(["--arch", arch, "--debug-info", "--show-form"])
                .arg(dwarf_file)
                .output()
                .with_context(|| format!("running {} --debug-info", dwarfdump.display()))?;
            if !out.status.success() {
                bail!(
                    "{} --arch {} --debug-info failed ({}): {}",
                    dwarfdump.display(),
                    arch,
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(out.stdout)
        });
        let dl_handle = scope.spawn(|| {
            let out = Command::new(dwarfdump)
                .args(["--arch", arch, "--debug-line"])
                .arg(dwarf_file)
                .output()
                .with_context(|| format!("running {} --debug-line", dwarfdump.display()))?;
            if !out.status.success() {
                bail!(
                    "{} --arch {} --debug-line failed ({}): {}",
                    dwarfdump.display(),
                    arch,
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(out.stdout)
        });
        let nm_handle = scope.spawn(|| -> Vec<(u64, String)> {
            let mut publics = Vec::new();
            let Some(nm) = nm_tool else { return publics };
            if let Ok(nm_out) = Command::new(nm)
                .args(["--arch", arch, "--defined-only", "--no-sort"])
                .arg(dwarf_file)
                .output()
            {
                if nm_out.status.success() {
                    for line in String::from_utf8_lossy(&nm_out.stdout).lines() {
                        let cols: Vec<&str> = line.split_whitespace().collect();
                        if cols.len() >= 3 {
                            if let Ok(addr) = u64::from_str_radix(cols[0], 16) {
                                let sym = cols[2..].join(" ");
                                if !sym.is_empty() && !is_tombstone_addr(addr, base_addr) {
                                    publics.push((addr - base_addr, sym));
                                }
                            }
                        }
                    }
                }
            }
            publics
        });
        let di_res = di_handle.join().unwrap_or_else(|_| Err(anyhow::anyhow!("debug-info thread panicked")));
        let dl_res = dl_handle.join().unwrap_or_else(|_| Err(anyhow::anyhow!("debug-line thread panicked")));
        let publics = nm_handle.join().unwrap_or_default();
        (di_res, dl_res, publics)
    });
    let di_stdout = di_res?;
    let dl_stdout = dl_res?;
    let mut publics = publics;
    publics.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    publics.dedup();
    let res = format_breakpad_sym(
        module_name,
        arch,
        uuid,
        base_addr,
        &String::from_utf8_lossy(&di_stdout),
        &String::from_utf8_lossy(&dl_stdout),
        &publics,
    );
    Ok(res)
}

fn detect_text_vmaddr(path: &Path, arch: &str) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let head_len = file_len.min(4096) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head).ok()?;
    let slice_off: u64 = if let Some(magic_be) = macho::be32(&head, 0).filter(|m| {
        matches!(*m, macho::FAT_MAGIC | macho::FAT_MAGIC_64 | FAT_CIGAM | FAT_CIGAM_64)
    }) {
        let little = matches!(magic_be, FAT_CIGAM | FAT_CIGAM_64);
        let wide = matches!(magic_be, macho::FAT_MAGIC_64 | FAT_CIGAM_64);
        let nfat = (if little { macho::le32(&head, 4) } else { macho::be32(&head, 4) }).unwrap_or(0) as usize;
        let entry_sz = if wide { 32usize } else { 20usize };
        let fat_hdr_len = 8usize.saturating_add(nfat.saturating_mul(entry_sz)).min(file_len as usize).min(1024 * 1024);
        let fat_buf = if fat_hdr_len > head.len() {
            let mut buf = vec![0u8; fat_hdr_len];
            file.seek(SeekFrom::Start(0)).ok()?;
            file.read_exact(&mut buf).ok()?;
            buf
        } else {
            head
        };
        let archs = parse_fat_slices(&fat_buf)?;
        archs
            .into_iter()
            .find(|a| arch_name(a.cputype, a.cpusubtype) == arch)
            .map(|a| a.offset)?
    } else {
        0
    };
    if slice_off >= file_len {
        return None;
    }
    file.seek(SeekFrom::Start(slice_off)).ok()?;
    let to_read = (file_len - slice_off).min(32) as usize;
    let mut mh = [0u8; 32];
    file.read_exact(&mut mh[..to_read]).ok()?;
    let magic = macho::le32(&mh[..to_read], 0)?;
    let (is64, hdr_len) = match magic {
        macho::MH_MAGIC_64 => (true, 32usize),
        macho::MH_MAGIC => (false, 28usize),
        _ => return None,
    };
    if to_read < hdr_len {
        return None;
    }
    let ncmds = macho::le32(&mh, 16)?;
    let sizeofcmds = (macho::le32(&mh, 20)? as usize).min(4 * 1024 * 1024);
    let cmds_off = slice_off.checked_add(hdr_len as u64)?;
    if cmds_off.checked_add(sizeofcmds as u64).is_none_or(|end| end > file_len) {
        return None;
    }
    file.seek(SeekFrom::Start(cmds_off)).ok()?;
    let mut cmds = vec![0u8; sizeofcmds];
    file.read_exact(&mut cmds).ok()?;
    let mut off = 0usize;
    for _ in 0..ncmds {
        let cmd = macho::le32(&cmds, off)?;
        let cmdsize = macho::le32(&cmds, off + 4)? as usize;
        if cmdsize < 8 || off.checked_add(cmdsize).is_none_or(|end| end > cmds.len()) {
            break;
        }
        if is64 && cmd == 0x19 && cmdsize >= 32 {
            // LC_SEGMENT_64
            let seg = cmds.get(off + 8..off + 24)?;
            let nul = seg.iter().position(|&c| c == 0).unwrap_or(seg.len());
            if &seg[..nul] == b"__TEXT" {
                return macho::le64(&cmds, off + 24);
            }
        } else if !is64 && cmd == 0x01 && cmdsize >= 28 {
            // LC_SEGMENT (32-bit)
            let seg = cmds.get(off + 8..off + 24)?;
            let nul = seg.iter().position(|&c| c == 0).unwrap_or(seg.len());
            if &seg[..nul] == b"__TEXT" {
                return macho::le32(&cmds, off + 24).map(u64::from);
            }
        }
        off += cmdsize;
    }
    None
}

struct TempDirGuard {
    path: Option<PathBuf>,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.path {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn unique_nonce() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    (nanos << 16) ^ seq
}

fn validate_curl_header_value(label: &str, value: &str) -> Result<()> {
    if value
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0' | '"' | '\\'))
    {
        bail!("{label} contains disallowed control or quoting characters");
    }
    Ok(())
}

fn validate_upload_inputs(endpoint: &str, google_app_id: &str, clean_uuid: &str) -> Result<()> {
    let trimmed = endpoint.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("Crashlytics --endpoint must start with https:// or http://");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("Crashlytics --endpoint contains whitespace or control characters");
    }
    if google_app_id.is_empty()
        || google_app_id.contains("..")
        || google_app_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#'))
    {
        bail!("invalid Firebase GOOGLE_APP_ID '{google_app_id}'");
    }
    if clean_uuid.is_empty() || !clean_uuid.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid Mach-O UUID '{clean_uuid}'");
    }
    Ok(())
}

fn gzip_deterministic(raw: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::default());
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn collect_dsym_bundles(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.exists() {
        bail!("dSYM path not found: {}", path.display());
    }
    if path.extension().and_then(|e| e.to_str()) == Some("dSYM") || path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(path)? {
        let p = entry?.path();
        if p.extension().and_then(|e| e.to_str()) == Some("dSYM") {
            found.push(p);
        }
    }
    found.sort();
    if found.is_empty() {
        bail!("no .dSYM bundles found under {}", path.display());
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
fn cmd_upload_crashlytics(
    dsym: PathBuf,
    google_app_id: Option<String>,
    google_service_info: Option<PathBuf>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    access_token_env: Option<String>,
    endpoint: String,
    output_dir: Option<PathBuf>,
    dry_run: bool,
    json: bool,
) -> Result<i32> {
    let app_id = match (google_app_id, google_service_info) {
        (Some(id), _) if !id.trim().is_empty() => id.trim().to_string(),
        (_, Some(plist_path)) => read_google_app_id_from_plist(&plist_path)?,
        _ => bail!("pass --google-app-id or --google-service-info <GoogleService-Info.plist>"),
    };

    let resolved_api_key = api_key.or_else(|| {
        api_key_env
            .as_deref()
            .and_then(|k| std::env::var(k).ok())
            .filter(|v| !v.is_empty())
    });
    let resolved_token = access_token_env
        .as_deref()
        .and_then(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty());

    let credential_mode = if resolved_token.is_some() {
        "bearer-token"
    } else if resolved_api_key.is_some() {
        "api-key"
    } else {
        "none"
    };

    if !dry_run && resolved_token.is_none() && resolved_api_key.is_none() {
        bail!(
            "Crashlytics upload requires credentials via --access-token-env, --api-key-env, or --api-key (or pass --dry-run)"
        );
    }

    let dwarfdump = find_dwarfdump()
        .context("llvm-dwarfdump / dwarfdump not found on PATH; run actions/setup-toolchain")?;
    let nm_tool = find_llvm_nm();

    let (stage_dir, _temp_guard) = match output_dir {
        Some(dir) => {
            fs::create_dir_all(&dir)?;
            (dir, TempDirGuard { path: None })
        }
        None => {
            let tmp = std::env::temp_dir().join(format!(
                "darwinkit-csym-{}-{}",
                std::process::id(),
                unique_nonce()
            ));
            fs::create_dir_all(&tmp)?;
            (tmp.clone(), TempDirGuard { path: Some(tmp) })
        }
    };

    let mut secrets: Vec<&str> = Vec::new();
    if let Some(ref k) = resolved_api_key {
        secrets.push(k.as_str());
    }
    if let Some(ref t) = resolved_token {
        secrets.push(t.as_str());
    }

    let bundles = collect_dsym_bundles(&dsym)?;
    let mut converted = Vec::new();

    for bundle in &bundles {
        let dwarf_file = resolve_dsym_dwarf_file(bundle, None)?;
        let module_name = dwarf_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("module")
            .to_string();
        let uuids = read_uuids(&dwarf_file, Some(&dwarfdump))?;
        if uuids.is_empty() {
            bail!("no Mach-O UUIDs found inside {}", dwarf_file.display());
        }

        for slice in uuids {
            let clean_uuid = slice.uuid.replace('-', "").to_ascii_uppercase();
            if clean_uuid.is_empty() || !clean_uuid.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("unexpected non-hex Mach-O UUID '{}'", slice.uuid);
            }
            if slice.arch.is_empty()
                || !slice
                    .arch
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                bail!("unexpected Mach-O architecture '{}'", slice.arch);
            }
            let breakpad_id = format!("{clean_uuid}0");
            let (sym_text, file_count, func_count, line_count, public_count) =
                generate_breakpad_sym(
                    &module_name,
                    &slice.arch,
                    &slice.uuid,
                    &dwarf_file,
                    &dwarfdump,
                    nm_tool.as_deref(),
                )?;
            let csym_bytes = gzip_deterministic(sym_text.as_bytes())?;
            let csym_sha = crate::hex(&Sha256::digest(&csym_bytes));

            let sym_path = stage_dir.join(format!("{clean_uuid}-{}.sym", slice.arch));
            let csym_path = stage_dir.join(format!("{clean_uuid}-{}.cSYM", slice.arch));
            fs::write(&sym_path, sym_text.as_bytes())?;
            fs::write(&csym_path, &csym_bytes)?;

            let mut uploaded = false;
            let mut http_status = None;
            if !dry_run {
                let status = upload_csym_file(
                    &endpoint,
                    &app_id,
                    &clean_uuid,
                    &csym_path,
                    resolved_token.as_deref(),
                    resolved_api_key.as_deref(),
                    &secrets,
                )?;
                uploaded = true;
                http_status = Some(status);
            }

            converted.push(ConvertedSymbol {
                module: module_name.clone(),
                arch: slice.arch,
                uuid: slice.uuid,
                breakpad_id,
                file_count,
                func_count,
                line_count,
                public_count,
                sym_path: sym_path.display().to_string(),
                csym_path: csym_path.display().to_string(),
                csym_sha256: csym_sha,
                csym_bytes: csym_bytes.len(),
                uploaded,
                http_status,
            });
        }
    }

    let manifest = CrashlyticsUploadManifest {
        google_app_id: app_id,
        endpoint: redact_secrets(&endpoint, &secrets),
        dry_run,
        credential_mode: credential_mode.to_string(),
        symbols: converted,
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)?;
    fs::write(stage_dir.join("manifest.json"), &manifest_json)?;

    if json {
        println!("{manifest_json}");
    } else {
        println!(
            "symbols upload-crashlytics: {} ({} symbol slice(s), mode={}, dry_run={})",
            if dry_run { "CONVERTED" } else { "UPLOADED" },
            manifest.symbols.len(),
            manifest.credential_mode,
            dry_run
        );
        for s in &manifest.symbols {
            println!(
                "  {} ({}) UUID={} files={} funcs={} lines={} pubs={} cSYM={}B sha256={} status={}",
                s.module,
                s.arch,
                s.uuid,
                s.file_count,
                s.func_count,
                s.line_count,
                s.public_count,
                s.csym_bytes,
                &s.csym_sha256[..12],
                s.http_status.map(|c| c.to_string()).unwrap_or_else(|| "dry-run".into())
            );
        }
    }
    Ok(0)
}

fn sanitize_client_version(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        .collect();
    if cleaned.is_empty() {
        env!("CARGO_PKG_VERSION").to_string()
    } else {
        cleaned
    }
}

fn upload_csym_file(
    endpoint: &str,
    google_app_id: &str,
    clean_uuid: &str,
    csym_path: &Path,
    bearer_token: Option<&str>,
    api_key: Option<&str>,
    secrets: &[&str],
) -> Result<u16> {
    validate_upload_inputs(endpoint, google_app_id, clean_uuid)?;
    if let Some(tok) = bearer_token {
        validate_curl_header_value("Crashlytics bearer token", tok)?;
    }
    if let Some(key) = api_key {
        validate_curl_header_value("Crashlytics API key", key)?;
    }

    let base = endpoint.trim().trim_end_matches('/');
    let url = format!(
        "{base}/v1/project/-/app/{google_app_id}/upload/breakpad/{}",
        clean_uuid.to_ascii_lowercase()
    );

    // Pass authentication headers via curl stdin (`--config -`) so secrets never appear on argv or on disk.
    let client_version = sanitize_client_version(&crate::darwinkit_version());
    let mut cfg = String::new();
    cfg.push_str("header = \"Content-Type: application/gzip\"\n");
    cfg.push_str("header = \"X-CRASHLYTICS-API-CLIENT-TYPE: darwinkit\"\n");
    cfg.push_str(&format!(
        "header = \"X-CRASHLYTICS-API-CLIENT-VERSION: {client_version}\"\n"
    ));
    if let Some(tok) = bearer_token {
        cfg.push_str(&format!("header = \"Authorization: Bearer {tok}\"\n"));
    }
    if let Some(key) = api_key {
        cfg.push_str(&format!("header = \"X-Goog-Api-Key: {key}\"\n"));
        cfg.push_str(&format!("header = \"X-CRASHLYTICS-DEVELOPER-TOKEN: {key}\"\n"));
    }

    let resp_dir = std::env::temp_dir().join(format!(
        "darwinkit-curl-resp-{}-{}",
        std::process::id(),
        unique_nonce()
    ));
    fs::create_dir_all(&resp_dir)?;
    let _resp_guard = TempDirGuard {
        path: Some(resp_dir.clone()),
    };
    let resp_path = resp_dir.join("response.txt");

    #[cfg(windows)]
    let curl_bin = "curl.exe";
    #[cfg(not(windows))]
    let curl_bin = "curl";

    let mut child = Command::new(curl_bin)
        .arg("-sS")
        .arg("--fail-with-body")
        .arg("--connect-timeout")
        .arg("30")
        .arg("--speed-limit")
        .arg("1024")
        .arg("--speed-time")
        .arg("60")
        .arg("--max-time")
        .arg("600")
        .arg("--proto")
        .arg("=https,http")
        .arg("--proto-redir")
        .arg("=https,http")
        .arg("-X")
        .arg("PUT")
        .arg("--config")
        .arg("-")
        .arg("--data-binary")
        .arg(format!("@{}", csym_path.display()))
        .arg("-o")
        .arg(&resp_path)
        .arg("-w")
        .arg("%{http_code}")
        .arg("--")
        .arg(&url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("invoking {curl_bin} for Crashlytics upload"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(cfg.as_bytes())
            .with_context(|| format!("writing config to {curl_bin} stdin"))?;
    }

    let out = child
        .wait_with_output()
        .with_context(|| format!("waiting on {curl_bin} for Crashlytics upload"))?;
    let body = fs::read_to_string(&resp_path).unwrap_or_default();

    let status_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let status: u16 = status_str.parse().unwrap_or(0);
    let safe_body = redact_secrets(body.trim(), secrets);
    let safe_err = redact_secrets(String::from_utf8_lossy(&out.stderr).trim(), secrets);

    if !out.status.success() || !(200..=299).contains(&status) {
        bail!(
            "Crashlytics symbol upload failed (HTTP {status}) for UUID {clean_uuid}: {safe_body} {safe_err}"
        );
    }
    if safe_body.contains("\"error\"") {
        bail!("Crashlytics symbol upload returned server error for UUID {clean_uuid}: {safe_body}");
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn make_test_macho64(uuid: [u8; 16], dylibs: &[&str]) -> Vec<u8> {
        let mut cmds = Vec::new();
        let mut ncmds = 0u32;

        // LC_UUID (0x1b, 24 bytes)
        cmds.extend_from_slice(&0x1bu32.to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes());
        cmds.extend_from_slice(&uuid);
        ncmds += 1;

        // LC_LOAD_DYLIB (0x0c)
        for d in dylibs {
            let name_bytes = d.as_bytes();
            let raw = 24 + name_bytes.len() + 1;
            let aligned = (raw + 7) & !7;
            cmds.extend_from_slice(&0x0cu32.to_le_bytes());
            cmds.extend_from_slice(&(aligned as u32).to_le_bytes());
            cmds.extend_from_slice(&24u32.to_le_bytes()); // name offset
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(name_bytes);
            cmds.resize(cmds.len() + (aligned - 24 - name_bytes.len()), 0);
            ncmds += 1;
        }

        let mut hdr = Vec::with_capacity(32 + cmds.len());
        hdr.extend_from_slice(&macho::MH_MAGIC_64.to_le_bytes());
        hdr.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&macho::MH_EXECUTE.to_le_bytes());
        hdr.extend_from_slice(&ncmds.to_le_bytes());
        hdr.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&cmds);
        hdr
    }

    #[test]
    fn native_macho_extracts_uuid_and_dylibs() {
        let raw = make_test_macho64(
            [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 1, 2, 3, 4, 5, 6, 7, 8],
            &[
                "/System/Library/Frameworks/Foundation.framework/Foundation",
                "/System/Library/Frameworks/AdSupport.framework/AdSupport",
            ],
        );
        let (uuids, dylibs, _) = inspect_macho_bytes(&raw).unwrap();
        assert_eq!(uuids.len(), 1);
        assert_eq!(uuids[0].arch, "arm64");
        assert_eq!(uuids[0].uuid, "12345678-9ABC-DEF0-0102-030405060708");
        assert!(dylibs.iter().any(|d| d.contains("AdSupport.framework")));
    }

    #[test]
    fn parses_dwarfdump_uuids_and_compile_units() {
        let uuid_txt = "UUID: 12345678-9abc-def0-0102-030405060708 (arm64) /tmp/App\n";
        let uuids = parse_dwarfdump_uuids(uuid_txt);
        assert_eq!(uuids.len(), 1);
        assert_eq!(uuids[0].uuid, "12345678-9ABC-DEF0-0102-030405060708");
        assert_eq!(uuids[0].arch, "arm64");

        let cu_txt = r#"
0x0000000b: DW_TAG_compile_unit
              DW_AT_producer ("Apple Swift")
              DW_AT_name ("/src/App.swift")
0x00000050: DW_TAG_compile_unit
              DW_AT_name ("ComposeApp.kt")
"#;
        let cus = parse_compile_unit_names(cu_txt);
        assert_eq!(cus, vec!["/src/App.swift", "ComposeApp.kt"]);
    }

    #[test]
    fn redacts_secrets_and_gzip_is_deterministic() {
        let msg = "failed auth Bearer top-secret-token-123 key=api-key-999";
        let safe = redact_secrets(msg, &["top-secret-token-123", "api-key-999"]);
        assert!(!safe.contains("top-secret-token-123"));
        assert!(!safe.contains("api-key-999"));
        assert_eq!(safe, "failed auth Bearer *** key=***");

        let a = gzip_deterministic(b"MODULE mac arm64 ABC0 App\n").unwrap();
        let b = gzip_deterministic(b"MODULE mac arm64 ABC0 App\n").unwrap();
        assert_eq!(a, b);
    }

    fn read_http_request(sock: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let n = sock.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdr_txt = String::from_utf8_lossy(&raw[..pos + 4]);
                    for line in hdr_txt.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(hend) = header_end {
                if raw.len() >= hend + content_length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn dwarf_parsers_handle_attribute_order_and_end_sequence() {
        let di = r#"
0x00000010: DW_TAG_compile_unit
              DW_AT_name ("/src/App.swift")
0x00000020: DW_TAG_subprogram
              DW_AT_high_pc (0x00000040)
              DW_AT_low_pc (0x0000000100004000)
              DW_AT_name ("reorderedFunc")
"#;
        let (mut files, funcs) = parse_dwarf_subprograms(di);
        assert_eq!(funcs.len(), 1);
        assert_eq!(funcs[0].name, "reorderedFunc");
        assert_eq!(funcs[0].low_pc, 0x1_0000_4000);
        assert_eq!(funcs[0].size, 0x40);

        let dl = r#"
debug_line[0x00000000]
file_names[  1]:
           name: "App.swift"
Address            Line   Column File   ISA Discriminator OpIndex Flags
------------------ ------ ------ ------ --- ------------- ------- -------------
0x0000000100004000     12      0      1   0             0       0  is_stmt
0x0000000100004010     13      0     99   0             0       0  is_stmt
0x0000000100004040     13      0      1   0             0       0  is_stmt end_sequence
"#;
        let lines = parse_debug_line(dl, &mut files);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].address, 0x1_0000_4000);
        assert_eq!(lines[0].line, 12);
    }

    #[test]
    fn help_exits_zero_and_upload_rejects_injection() {
        assert_eq!(run(&["--help".to_string()]).unwrap(), 0);
        let dummy = Path::new("/tmp/nonexistent.cSYM");
        assert!(upload_csym_file(
            "file:///etc/passwd",
            "1:123:ios:abc",
            "DEADBEEF",
            dummy,
            Some("tok"),
            None,
            &[],
        )
        .is_err());
        assert!(upload_csym_file(
            "https://example.invalid",
            "1:123:ios:abc",
            "DEADBEEF",
            dummy,
            Some("bad\nheader = \"X-Injected: 1\""),
            None,
            &[],
        )
        .is_err());
    }

    #[test]
    fn upload_csym_fails_closed_on_500_and_succeeds_on_200() {
        let tmp = std::env::temp_dir().join(format!(
            "dk-sym-test-{}-{}.cSYM",
            std::process::id(),
            unique_nonce()
        ));
        fs::write(&tmp, gzip_deterministic(b"MODULE mac arm64 DEADBEEF0 App\n").unwrap()).unwrap();

        // 200 OK mock server
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}");
            req
        });
        let status = upload_csym_file(
            &format!("http://127.0.0.1:{port}"),
            "1:123:ios:abc",
            "DEADBEEF",
            &tmp,
            Some("super-secret-bearer"),
            None,
            &["super-secret-bearer"],
        )
        .unwrap();
        assert_eq!(status, 200);
        let req = handle.join().unwrap();
        assert!(req.contains("PUT /v1/project/-/app/1:123:ios:abc/upload/breakpad/deadbeef"));
        assert!(req.contains("Authorization: Bearer super-secret-bearer"));
        let expected_hdr = format!(
            "X-CRASHLYTICS-API-CLIENT-VERSION: {}",
            sanitize_client_version(&crate::darwinkit_version())
        );
        assert!(
            req.to_ascii_lowercase()
                .contains(&expected_hdr.to_ascii_lowercase()),
            "missing expected client version header {expected_hdr:?} in request:\n{req}"
        );
        assert_eq!(sanitize_client_version("1.1.5\r\nEvil: 1\"\\"), "1.1.5Evil1");
        assert_eq!(sanitize_client_version("\r\n\"\\"), env!("CARGO_PKG_VERSION"));

        // 500 fail-closed + secret redaction
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let handle2 = std::thread::spawn(move || {
            let (mut sock, _) = listener2.accept().unwrap();
            let _ = read_http_request(&mut sock);
            let _ = sock.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 43\r\n\r\n{\"error\":\"rejected key super-secret-key42\"}",
            );
        });
        let err = upload_csym_file(
            &format!("http://127.0.0.1:{port2}"),
            "1:123:ios:abc",
            "DEADBEEF",
            &tmp,
            None,
            Some("super-secret-key42"),
            &["super-secret-key42"],
        )
        .unwrap_err();
        handle2.join().unwrap();
        let err_str = format!("{err:#}");
        assert!(err_str.contains("HTTP 500"));
        assert!(!err_str.contains("super-secret-key42"));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn llvm_tool_candidates_prefer_versioned_llvm_over_system_fallbacks() {
        let dd = dwarfdump_candidates();
        assert_eq!(dd.first().map(String::as_str), Some("llvm-dwarfdump"));
        let idx_v18 = dd.iter().position(|s| s == "llvm-dwarfdump-18").unwrap();
        let idx_plain = dd.iter().position(|s| s == "dwarfdump").unwrap();
        assert!(
            idx_v18 < idx_plain,
            "llvm-dwarfdump-18 must precede unversioned dwarfdump: {dd:?}"
        );

        let nm = llvm_nm_candidates();
        assert_eq!(nm.first().map(String::as_str), Some("llvm-nm"));
        let nm_v18 = nm.iter().position(|s| s == "llvm-nm-18").unwrap();
        if let Some(nm_plain) = nm.iter().position(|s| s == "nm") {
            assert!(
                nm_v18 < nm_plain,
                "llvm-nm-18 must precede unversioned nm: {nm:?}"
            );
        } else {
            assert!(!cfg!(target_os = "macos"));
        }
    }

    #[test]
    fn generate_breakpad_sym_fails_closed_on_dwarfdump_error() {
        #[cfg(windows)]
        let tmp_script = std::env::temp_dir().join(format!(
            "dk-fail-dd-{}-{}.cmd",
            std::process::id(),
            unique_nonce()
        ));
        #[cfg(windows)]
        {
            fs::write(&tmp_script, "@echo bad dwarfdump 1>&2\r\n@exit /b 1\r\n").unwrap();
        }
        #[cfg(windows)]
        let failing_tool = tmp_script.as_path();
        #[cfg(not(windows))]
        let failing_tool = if Path::new("/bin/false").is_file() {
            Path::new("/bin/false")
        } else {
            Path::new("/usr/bin/false")
        };

        let res = generate_breakpad_sym(
            "App",
            "arm64",
            "DEADBEEF-0000-0000-0000-000000000000",
            Path::new("nonexistent.dwarf"),
            failing_tool,
            None,
        );
        #[cfg(windows)]
        let _ = fs::remove_file(&tmp_script);
        let err = res.expect_err("expected error when dwarfdump exits non-zero");
        assert!(
            format!("{err:#}").contains("--debug-info failed"),
            "unexpected error: {err:#}"
        );
    }

    fn make_test_macho64_full(cpusubtype: u32, text_vmaddr: u64, uuid: [u8; 16], dylibs: &[&str]) -> Vec<u8> {
        let mut cmds = Vec::new();
        let mut ncmds = 0u32;

        // LC_SEGMENT_64 __TEXT (72 bytes)
        cmds.extend_from_slice(&0x19u32.to_le_bytes());
        cmds.extend_from_slice(&72u32.to_le_bytes());
        let mut segname = [0u8; 16];
        segname[..6].copy_from_slice(b"__TEXT");
        cmds.extend_from_slice(&segname);
        cmds.extend_from_slice(&text_vmaddr.to_le_bytes());
        cmds.extend_from_slice(&0x4000u64.to_le_bytes()); // vmsize
        cmds.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        cmds.extend_from_slice(&0x4000u64.to_le_bytes()); // filesize
        cmds.extend_from_slice(&0u32.to_le_bytes()); // maxprot
        cmds.extend_from_slice(&0u32.to_le_bytes()); // initprot
        cmds.extend_from_slice(&0u32.to_le_bytes()); // nsects
        cmds.extend_from_slice(&0u32.to_le_bytes()); // flags
        ncmds += 1;

        // LC_UUID (24 bytes)
        cmds.extend_from_slice(&0x1bu32.to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes());
        cmds.extend_from_slice(&uuid);
        ncmds += 1;

        for d in dylibs {
            let name_bytes = d.as_bytes();
            let raw = 24 + name_bytes.len() + 1;
            let aligned = (raw + 7) & !7;
            cmds.extend_from_slice(&0x0cu32.to_le_bytes());
            cmds.extend_from_slice(&(aligned as u32).to_le_bytes());
            cmds.extend_from_slice(&24u32.to_le_bytes());
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(&0u32.to_le_bytes());
            cmds.extend_from_slice(name_bytes);
            cmds.resize(cmds.len() + (aligned - 24 - name_bytes.len()), 0);
            ncmds += 1;
        }

        let mut hdr = Vec::with_capacity(32 + cmds.len());
        hdr.extend_from_slice(&macho::MH_MAGIC_64.to_le_bytes());
        hdr.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
        hdr.extend_from_slice(&cpusubtype.to_le_bytes());
        hdr.extend_from_slice(&macho::MH_EXECUTE.to_le_bytes());
        hdr.extend_from_slice(&ncmds.to_le_bytes());
        hdr.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&0u32.to_le_bytes());
        hdr.extend_from_slice(&cmds);
        hdr
    }

    #[test]
    fn dwarf_high_pc_forms_ranges_specification_and_tombstones() {
        let di = r#"
.debug_info contents:
0x0000000b: DW_TAG_compile_unit
              DW_AT_comp_dir [DW_FORM_strp] ("/repo/MyApp")
              DW_AT_name [DW_FORM_strp] ("Sources/Main.swift")
              DW_AT_low_pc [DW_FORM_addr] (0x0000000000000000)
              DW_AT_rnglists_base [DW_FORM_sec_offset] (0x0000000c)
0x00000030:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0x0000000000000100)
                DW_AT_high_pc [DW_FORM_data4] (0x00000200)
                DW_AT_name [DW_FORM_strp] ("dylibOffsetFunc")
0x00000050:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0x0000000000000400)
                DW_AT_high_pc [DW_FORM_addr] (0x0000000000000580)
                DW_AT_name [DW_FORM_strp] ("dylibAddrFunc")
0x00000070:   DW_TAG_subprogram
                DW_AT_ranges [DW_FORM_rnglistx] (indexed (0x0) rangelist = 0x00000014
                   [0x0000000000000600, 0x0000000000000650)
                   [0x0000000000000700, 0x0000000000000730))
                DW_AT_linkage_name [DW_FORM_strp] ("$s5MyApp9asyncWorkyyYaF")
0x00000090:   DW_TAG_subprogram
                DW_AT_ranges [DW_FORM_rnglistx] (indexed (0x1))
                DW_AT_name [DW_FORM_strp] ("tableRnglistFunc")
0x000000a0:   DW_TAG_subprogram
                DW_AT_linkage_name [DW_FORM_strp] ("_ZN3Foo3barEv")
                DW_AT_name [DW_FORM_strp] ("bar")
                DW_AT_declaration [DW_FORM_flag_present] (true)
0x000000c0:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0x0000000000000900)
                DW_AT_high_pc [DW_FORM_data4] (0x00000040)
                DW_AT_specification [DW_FORM_ref4] (cu + 0x00a0 => {0x000000a0})
0x000000e0:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0x0000000000000000)
                DW_AT_high_pc [DW_FORM_data4] (0x00000040)
                DW_AT_name [DW_FORM_strp] ("deadZeroTombstone")
0x00000100:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0xffffffffffffffff)
                DW_AT_high_pc [DW_FORM_data4] (0x00000040)
                DW_AT_name [DW_FORM_strp] ("deadMaxTombstone")
0x00000120:   DW_TAG_subprogram
                DW_AT_low_pc [DW_FORM_addr] (0xfffffffffffffffe)
                DW_AT_high_pc [DW_FORM_data4] (0x00000040)
                DW_AT_name [DW_FORM_strp] ("deadMaxMinus1Tombstone")
0x00000140:   NULL
.debug_rnglists contents:
0x00000000: range list header: length = 0x00000030, format = DWARF32, version = 5, addr_size = 0x08, seg_size = 0x00, offset_entry_count = 0x02
offsets:
[0] 0x00000008
[1] 0x00000014
ranges:
0x00000020: [DW_RLE_start_length]: (0x0000000000000800, 0x00000028)
0x0000002c: [DW_RLE_end_of_list]
"#;
        let (files, funcs) = parse_dwarf_subprograms(di);
        assert_eq!(files, vec!["/repo/MyApp/Sources/Main.swift"]);
        let by_name: Vec<(&str, u64, u64)> = funcs.iter().map(|f| (f.name.as_str(), f.low_pc, f.size)).collect();
        assert_eq!(
            by_name,
            vec![
                ("dylibOffsetFunc", 0x100, 0x200),
                ("dylibAddrFunc", 0x400, 0x180),
                ("$s5MyApp9asyncWorkyyYaF", 0x600, 0x50),
                ("$s5MyApp9asyncWorkyyYaF", 0x700, 0x30),
                ("tableRnglistFunc", 0x800, 0x28),
                ("_ZN3Foo3barEv", 0x900, 0x40),
            ]
        );
    }

    #[test]
    fn debug_line_resolves_include_directories_for_dwarf4_and_dwarf5() {
        // DWARF v4 (1-based) and DWARF v5 (0-based) with duplicate basenames in different directories.
        let dl = r#"
debug_line[0x00000000]
Line table prologue:
         version: 4
include_directories[  1] = "/src/Auth"
include_directories[  2] = "/src/Billing"
file_names[  1]:
           name: "ViewModel.swift"
      dir_index: 1
       mod_time: 0x00000000
         length: 0x00000000
file_names[  2]:
           name: "ViewModel.swift"
      dir_index: 2
       mod_time: 0x00000000
         length: 0x00000000
Address            Line   Column File   ISA Discriminator OpIndex Flags
------------------ ------ ------ ------ --- ------------- ------- -------------
0x0000000100004000     10      0      1   0             0       0  is_stmt
0x0000000100004020     20      0      2   0             0       0  is_stmt
debug_line[0x00000100]
Line table prologue:
         version: 5
include_directories[  0] = "/repo/App"
include_directories[  1] = "FeatureA"
include_directories[  2] = "/abs/FeatureB"
file_names[  0]:
           name: "Entry.swift"
      dir_index: 0
file_names[  1]:
           name: "ViewModel.swift"
      dir_index: 1
file_names[  2]:
           name: "ViewModel.swift"
      dir_index: 2
Address            Line   Column File   ISA Discriminator OpIndex Flags
------------------ ------ ------ ------ --- ------------- ------- -------------
0x0000000100005000      5      0      0   0             0       0  is_stmt
0x0000000100005010     15      0      1   0             0       0  is_stmt
0x0000000100005020     25      0      2   0             0       0  is_stmt
"#;
        let mut files = Vec::new();
        let lines = parse_debug_line(dl, &mut files);
        assert_eq!(
            files,
            vec![
                "/src/Auth/ViewModel.swift",
                "/src/Billing/ViewModel.swift",
                "/repo/App/Entry.swift",
                "/repo/App/FeatureA/ViewModel.swift",
                "/abs/FeatureB/ViewModel.swift",
            ]
        );
        let mapped: Vec<(u64, u32, &str)> = lines.iter().map(|l| (l.address, l.line, files[l.file_idx].as_str())).collect();
        assert_eq!(
            mapped,
            vec![
                (0x1_0000_4000, 10, "/src/Auth/ViewModel.swift"),
                (0x1_0000_4020, 20, "/src/Billing/ViewModel.swift"),
                (0x1_0000_5000, 5, "/repo/App/Entry.swift"),
                (0x1_0000_5010, 15, "/repo/App/FeatureA/ViewModel.swift"),
                (0x1_0000_5020, 25, "/abs/FeatureB/ViewModel.swift"),
            ]
        );
    }

    #[test]
    fn format_breakpad_sym_filters_below_text_vmaddr_and_preserves_arm64e() {
        let di = r#"
0x00000010: DW_TAG_subprogram
              DW_AT_low_pc [DW_FORM_addr] (0x0000000000004000)
              DW_AT_high_pc [DW_FORM_data4] (0x00000040)
              DW_AT_name [DW_FORM_strp] ("belowTextTombstone")
0x00000030: DW_TAG_subprogram
              DW_AT_low_pc [DW_FORM_addr] (0x0000000100004000)
              DW_AT_high_pc [DW_FORM_data4] (0x00000040)
              DW_AT_name [DW_FORM_strp] ("realMain")
"#;
        let dl = r#"
debug_line[0x00000000]
include_directories[  0] = "/repo"
file_names[  0]:
           name: "Main.swift"
      dir_index: 0
Address            Line   Column File   ISA Discriminator OpIndex Flags
------------------ ------ ------ ------ --- ------------- ------- -------------
0x0000000000004000      1      0      0   0             0       0  is_stmt
0x0000000100004000     42      0      0   0             0       0  is_stmt
"#;
        let (sym, nfiles, nfuncs, nlines, npubs) = format_breakpad_sym(
            "App",
            "arm64e",
            "12345678-9ABC-DEF0-0102-030405060708",
            0x1_0000_0000,
            di,
            dl,
            &[(0x4000, "_realMain".into())],
        );
        assert_eq!((nfiles, nfuncs, nlines, npubs), (1, 1, 1, 1));
        assert!(sym.starts_with("MODULE mac arm64e 123456789ABCDEF001020304050607080 App\n"));
        assert!(sym.contains("FILE 0 /repo/Main.swift\n"));
        assert!(sym.contains("FUNC 4000 40 0 realMain\n"));
        assert!(sym.contains("4000 40 42 0\n"));
        assert!(!sym.contains("belowTextTombstone"));
        assert!(!sym.contains("FUNC 0 "));
    }

    #[test]
    fn arm64e_fat_cigam_detect_text_vmaddr_and_app_scan_plugins() {
        let arm64_slice = make_test_macho64_full(0, 0x1_0000_0000, [0x11; 16], &[]);
        // arm64e subtype = 2 with PTRAUTH capability bit (0x8000_0002)
        let arm64e_slice = make_test_macho64_full(0x8000_0002, 0x2_0000_0000, [0x22; 16], &[]);

        // Build a FAT_CIGAM (little-endian fat header, bytes 0xbe 0xba 0xfe 0xca) with arm64 + arm64e slices.
        let mut fat = Vec::new();
        fat.extend_from_slice(&FAT_CIGAM.to_be_bytes());
        fat.extend_from_slice(&2u32.to_le_bytes());
        let off1 = 0x1000u32;
        let off2 = 0x2000u32;
        // Entry 0: arm64
        fat.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
        fat.extend_from_slice(&0u32.to_le_bytes());
        fat.extend_from_slice(&off1.to_le_bytes());
        fat.extend_from_slice(&(arm64_slice.len() as u32).to_le_bytes());
        fat.extend_from_slice(&12u32.to_le_bytes());
        // Entry 1: arm64e (with PTRAUTH capability bit)
        fat.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
        fat.extend_from_slice(&0x8000_0002u32.to_le_bytes());
        fat.extend_from_slice(&off2.to_le_bytes());
        fat.extend_from_slice(&(arm64e_slice.len() as u32).to_le_bytes());
        fat.extend_from_slice(&12u32.to_le_bytes());
        fat.resize(off1 as usize, 0);
        fat.extend_from_slice(&arm64_slice);
        fat.resize(off2 as usize, 0);
        fat.extend_from_slice(&arm64e_slice);

        let (uuids_mem, _, _) = inspect_macho_bytes(&fat).unwrap();
        assert_eq!(uuids_mem.len(), 2);
        assert_eq!(uuids_mem[0].arch, "arm64");
        assert_eq!(uuids_mem[1].arch, "arm64e");

        let dir = std::env::temp_dir().join(format!("dk-sym-fat-{}-{}", std::process::id(), unique_nonce()));
        let app = dir.join("Demo.app");
        let main_bin = app.join("Demo");
        let appex_bin = app.join("PlugIns").join("Widget.appex").join("Widget");
        let xpc_bin = app.join("XPCServices").join("Helper.xpc").join("Helper");
        fs::create_dir_all(appex_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(xpc_bin.parent().unwrap()).unwrap();
        fs::write(&main_bin, &fat).unwrap();
        fs::write(&appex_bin, &arm64_slice).unwrap();
        fs::write(&xpc_bin, &arm64e_slice).unwrap();

        let (uuids_hdr, _) = inspect_macho_headers_native(&main_bin).unwrap();
        assert_eq!(uuids_hdr, uuids_mem);
        assert_eq!(detect_text_vmaddr(&main_bin, "arm64"), Some(0x1_0000_0000));
        assert_eq!(detect_text_vmaddr(&main_bin, "arm64e"), Some(0x2_0000_0000));
        assert_eq!(detect_text_vmaddr(&main_bin, "x86_64"), None);

        let scanned = collect_app_scan_binaries(&app, &main_bin);
        assert!(scanned.contains(&main_bin));
        assert!(scanned.contains(&appex_bin));
        assert!(scanned.contains(&xpc_bin));
        let _ = fs::remove_dir_all(&dir);
    }
}
