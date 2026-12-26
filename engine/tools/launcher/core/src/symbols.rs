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

    // Check FAT header (FAT_MAGIC / FAT_CIGAM / FAT_MAGIC_64 / FAT_CIGAM_64) using macho::Fat::parse.
    if let Some(magic_be) = head.get(0..4).map(|b| u32::from_be_bytes(b.try_into().unwrap())) {
        if magic_be == 0xcafe_babe || magic_be == 0xcafe_babf {
            let nfat = head.get(4..8).map(|b| u32::from_be_bytes(b.try_into().unwrap())).unwrap_or(0) as usize;
            let entry_sz = if magic_be == 0xcafe_babf { 32usize } else { 20usize };
            let fat_hdr_len = 8usize.saturating_add(nfat.saturating_mul(entry_sz)).min(file_len as usize).min(1024 * 1024);
            let mut fat_buf = vec![0u8; fat_hdr_len];
            f.seek(SeekFrom::Start(0))?;
            f.read_exact(&mut fat_buf)?;
            if let Some(fat) = macho::Fat::parse(&fat_buf) {
                for a in fat.archs() {
                    read_thin_headers_at(&mut f, a.offset, a.size)?;
                }
                return Ok((uuids, dylibs.into_iter().collect()));
            }
        }
    }

    read_thin_headers_at(&mut f, 0, file_len)?;
    Ok((uuids, dylibs.into_iter().collect()))
}

fn arch_name(cputype: u32) -> &'static str {
    match cputype {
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

    if let Some(fat) = macho::Fat::parse(data) {
        for a in fat.archs() {
            let off = a.offset as usize;
            let end = off.saturating_add(a.size as usize);
            if let Some(slice) = data.get(off..end) {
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
                        arch: arch_name(cputype).to_string(),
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

    // Collect Mach-O dylibs & symbols across main binary and any embedded Frameworks/*.framework
    let mut scan_binaries = vec![binary_path.clone()];
    if let Some(app_dir) = &app {
        for fw_root in [app_dir.join("Frameworks"), app_dir.join("Contents/Frameworks")] {
            if let Ok(rd) = fs::read_dir(&fw_root) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("framework") {
                        if let Some(stem) = p.file_stem() {
                            let cand = p.join(stem);
                            if cand.is_file() {
                                scan_binaries.push(cand);
                            }
                        }
                    } else if p.extension().and_then(|e| e.to_str()) == Some("dylib") && p.is_file() {
                        scan_binaries.push(p);
                    }
                }
            }
        }
    }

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

/// Parses `DW_TAG_subprogram` function ranges from `llvm-dwarfdump --debug-info`.
fn parse_dwarf_subprograms(output: &str) -> (Vec<String>, Vec<DwarfFunc>) {
    let mut files: Vec<String> = Vec::new();
    let mut file_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut funcs: Vec<DwarfFunc> = Vec::new();

    let mut cur_tag = "";
    let mut cur_name: Option<String> = None;
    let mut cur_linkage: Option<String> = None;
    let mut cur_low: Option<u64> = None;
    let mut cur_high: Option<u64> = None;

    let flush_func = |funcs: &mut Vec<DwarfFunc>,
                      cur_name: &mut Option<String>,
                      cur_linkage: &mut Option<String>,
                      cur_low: &mut Option<u64>,
                      cur_high: &mut Option<u64>| {
        if let (Some(low), Some(raw_high)) = (*cur_low, *cur_high) {
            let high = if raw_high < low {
                low.saturating_add(raw_high)
            } else {
                raw_high
            };
            if high > low {
                let name = cur_linkage
                    .take()
                    .or_else(|| cur_name.take())
                    .unwrap_or_else(|| format!("sub_{low:x}"));
                funcs.push(DwarfFunc {
                    name,
                    low_pc: low,
                    size: high - low,
                });
            }
        }
        *cur_name = None;
        *cur_linkage = None;
        *cur_low = None;
        *cur_high = None;
    };

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.contains("DW_TAG_") {
            if cur_tag == "subprogram" {
                flush_func(&mut funcs, &mut cur_name, &mut cur_linkage, &mut cur_low, &mut cur_high);
            }
            if trimmed.contains("DW_TAG_subprogram") {
                cur_tag = "subprogram";
            } else if trimmed.contains("DW_TAG_compile_unit") {
                cur_tag = "cu";
            } else {
                cur_tag = "";
            }
            continue;
        }
        if cur_tag == "cu" && trimmed.starts_with("DW_AT_name") {
            if let Some(name) = extract_quoted_value(trimmed) {
                if !file_map.contains_key(&name) {
                    let idx = files.len();
                    file_map.insert(name.clone(), idx);
                    files.push(name);
                }
            }
        } else if cur_tag == "subprogram" {
            if trimmed.starts_with("DW_AT_linkage_name") || trimmed.starts_with("DW_AT_MIPS_linkage_name") {
                cur_linkage = extract_quoted_value(trimmed);
            } else if trimmed.starts_with("DW_AT_name") {
                cur_name = extract_quoted_value(trimmed);
            } else if trimmed.starts_with("DW_AT_low_pc") {
                cur_low = parse_hex_in_parens(trimmed);
            } else if trimmed.starts_with("DW_AT_high_pc") {
                if let Some(val) = parse_hex_in_parens(trimmed) {
                    cur_high = Some(val);
                }
            }
        }
    }
    if cur_tag == "subprogram" {
        flush_func(&mut funcs, &mut cur_name, &mut cur_linkage, &mut cur_low, &mut cur_high);
    }

    funcs.sort_by_key(|f| (f.low_pc, f.size));
    funcs.dedup_by(|a, b| a.low_pc == b.low_pc && a.size == b.size);
    (files, funcs)
}

fn parse_hex_in_parens(line: &str) -> Option<u64> {
    let start = line.find("0x")?;
    let hex_part: String = line[start + 2..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if hex_part.is_empty() {
        return None;
    }
    u64::from_str_radix(&hex_part, 16).ok()
}

/// Parses `.debug_line` file names and address-to-line entries from `llvm-dwarfdump --debug-line`.
fn parse_debug_line(output: &str, files: &mut Vec<String>) -> Vec<DwarfLine> {
    let mut file_indices: BTreeMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.clone(), i))
        .collect();
    let mut local_files: BTreeMap<usize, usize> = BTreeMap::new();
    let mut lines = Vec::new();
    let mut cur_file_slot: Option<usize> = None;

    for raw in output.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("debug_line[") {
            local_files.clear();
            cur_file_slot = None;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("file_names[") {
            if let Some(bracket) = rest.find(']') {
                cur_file_slot = rest[..bracket].trim().parse::<usize>().ok();
            }
            continue;
        }
        if let Some(slot) = cur_file_slot {
            if trimmed.starts_with("name:") {
                if let Some(fname) = extract_quoted_value(trimmed) {
                    let global_idx = *file_indices.entry(fname.clone()).or_insert_with(|| {
                        let idx = files.len();
                        files.push(fname);
                        idx
                    });
                    local_files.insert(slot, global_idx);
                }
                cur_file_slot = None;
                continue;
            }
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
                    if line_no > 0 {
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
    lines.sort_by_key(|l| (l.address, l.line));
    lines.dedup_by(|a, b| a.address == b.address && a.line == b.line && a.file_idx == b.file_idx);
    lines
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
    let clean_uuid = uuid.replace('-', "").to_ascii_uppercase();
    let breakpad_id = format!("{clean_uuid}0");
    let code_id = clean_uuid.to_ascii_lowercase();

    // Base VM address of __TEXT for this slice (0x100000000 for 64-bit executables, 0x0 for dylibs).
    let base_addr = detect_text_vmaddr(dwarf_file, arch).unwrap_or(0);

    // Run `--debug-info`, `--debug-line`, and `llvm-nm` concurrently to cut dSYM conversion wall time.
    let (di_res, dl_res, publics) = std::thread::scope(|scope| {
        let di_handle = scope.spawn(|| {
            let out = Command::new(dwarfdump)
                .args(["--arch", arch, "--debug-info"])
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
                                if !sym.is_empty() && addr >= base_addr {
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
    let (mut files, funcs) = parse_dwarf_subprograms(&String::from_utf8_lossy(&di_stdout));
    drop(di_stdout);
    let line_entries = parse_debug_line(&String::from_utf8_lossy(&dl_stdout), &mut files);
    drop(dl_stdout);

    let mut publics = publics;
    publics.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    publics.dedup();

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
        let rva = func.low_pc.saturating_sub(base_addr);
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
            let lrva = entry.address.saturating_sub(base_addr);
            let _ = writeln!(out, "{lrva:x} {span:x} {} {}", entry.line, entry.file_idx);
            emitted_lines += 1;
            idx += 1;
        }
    }
    for (rva, sym) in &publics {
        let _ = writeln!(out, "PUBLIC {rva:x} 0 {sym}");
    }

    Ok((out, files.len(), funcs.len(), emitted_lines, publics.len()))
}

fn detect_text_vmaddr(path: &Path, arch: &str) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let head_len = file_len.min(4096) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head).ok()?;
    let slice_off: u64 = if let Some(fat) = macho::Fat::parse(&head) {
        let mut chosen = None;
        for a in fat.archs() {
            if arch_name(a.cputype) == arch {
                chosen = Some(a.offset as u64);
                break;
            }
            if chosen.is_none() {
                chosen = Some(a.offset as u64);
            }
        }
        chosen?
    } else {
        0
    };
    if slice_off > file_len {
        return None;
    }
    file.seek(SeekFrom::Start(slice_off)).ok()?;
    let mut mh = [0u8; 32];
    file.read_exact(&mut mh).ok()?;
    let magic = macho::le32(&mh, 0)?;
    let (is64, hdr_len) = match magic {
        macho::MH_MAGIC_64 => (true, 32usize),
        macho::MH_MAGIC => (false, 28usize),
        _ => return None,
    };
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
}
