//! Pure-Rust Mach-O universal (`lipo`) implementation supporting `-create`, `-archs`, `-info`,
//! `-detailed_info`, `-thin`, `-extract`, `-remove`, `-verify_arch`, and `-arch`.
//!
//! Required on Windows because the official Windows LLVM installer omits `llvm-lipo.exe`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

const FAT_MAGIC: u32 = 0xCAFE_BABE;
const FAT_MAGIC_64: u32 = 0xCAFE_BABF;
const MH_MAGIC_64: u32 = 0xFEED_FACF;
const MH_MAGIC: u32 = 0xFEED_FACE;
const MH_OBJECT: u32 = 1;

const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_TYPE_ARM64_32: u32 = 0x0200_000C;
const CPU_TYPE_I386: u32 = 0x0000_0007;
const CPU_TYPE_ARM: u32 = 0x0000_000C;

const CPU_SUBTYPE_X86_64_H: u32 = 8;
const CPU_SUBTYPE_ARM64E: u32 = 2;

struct MachoSlice {
    cputype: u32,
    cpusubtype: u32,
    align_pow2: u32,
    orig_offset: u64,
    bytes: Vec<u8>,
}

fn arch_name(cputype: u32, cpusubtype: u32) -> String {
    let sub = cpusubtype & 0x00FF_FFFF;
    match cputype {
        CPU_TYPE_ARM64 => {
            if sub == CPU_SUBTYPE_ARM64E {
                "arm64e".to_string()
            } else {
                "arm64".to_string()
            }
        }
        CPU_TYPE_ARM64_32 => "arm64_32".to_string(),
        CPU_TYPE_X86_64 => {
            if sub == CPU_SUBTYPE_X86_64_H {
                "x86_64h".to_string()
            } else {
                "x86_64".to_string()
            }
        }
        CPU_TYPE_I386 => "i386".to_string(),
        CPU_TYPE_ARM => match sub {
            6 => "armv6".to_string(),
            9 => "armv7".to_string(),
            10 => "armv7f".to_string(),
            11 => "armv7s".to_string(),
            12 => "armv7k".to_string(),
            13 => "armv8".to_string(),
            _ => "arm".to_string(),
        },
        other => format!("cpu_0x{other:08x}"),
    }
}

fn parse_archive_cpu(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 68 || &data[0..8] != b"!<arch>\n" {
        return None;
    }
    let mut off = 8usize;
    while off + 60 <= data.len() {
        let hdr = &data[off..off + 60];
        if &hdr[58..60] != b"`\n" {
            break;
        }
        let name = std::str::from_utf8(&hdr[0..16]).ok()?.trim();
        let sz: usize = std::str::from_utf8(&hdr[48..58]).ok()?.trim().parse().ok()?;
        let body_start = off + 60;
        let body_end = body_start.checked_add(sz)?;
        if body_end > data.len() {
            break;
        }
        let mut payload = &data[body_start..body_end];
        let mut member_name = name;
        if let Some(ext_len_str) = name.strip_prefix("#1/") {
            let ext_len: usize = ext_len_str.trim().parse().ok()?;
            if ext_len <= payload.len() {
                member_name = std::str::from_utf8(&payload[..ext_len])
                    .ok()
                    .unwrap_or("")
                    .trim_end_matches('\0');
                payload = &payload[ext_len..];
            }
        }
        if !member_name.starts_with("__.SYMDEF") && payload.len() >= 12 {
            let le_magic = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
                let cputype = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                let cpusubtype = u32::from_le_bytes(payload[8..12].try_into().unwrap());
                return Some((cputype, cpusubtype));
            }
        }
        off = body_end + (sz & 1);
    }
    None
}

/// Public parser entrypoint for fuzzing `lipo`'s Fat32/Fat64, thin Mach-O, and BSD static archive readers.
pub fn parse_macho_or_archive_for_fuzz(data: &[u8]) {
    let _ = parse_archive_cpu(data);
    let _ = parse_slices_from_bytes(data.to_vec(), Path::new("fuzz_input"));
}

fn parse_slices_from_bytes(data: Vec<u8>, path: &Path) -> Result<(bool, Vec<MachoSlice>)> {
    if data.len() < 32 {
        bail!("{}: file too small for Mach-O header", path.display());
    }
    let be_magic = u32::from_be_bytes(data[0..4].try_into().unwrap());
    if be_magic == FAT_MAGIC || be_magic == FAT_MAGIC_64 {
        let is_64 = be_magic == FAT_MAGIC_64;
        let entry_sz = if is_64 { 32usize } else { 20usize };
        let nfat = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        let hdr_end = nfat
            .checked_mul(entry_sz)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| anyhow::anyhow!("{}: fat header size overflow", path.display()))?;
        if nfat == 0 || nfat > 32 || hdr_end > data.len() {
            bail!("{}: invalid fat header (nfat={nfat})", path.display());
        }
        let mut out = Vec::with_capacity(nfat);
        for i in 0..nfat {
            let off = 8 + i * entry_sz;
            let cputype = u32::from_be_bytes(data[off..off + 4].try_into().unwrap());
            let cpusubtype = u32::from_be_bytes(data[off + 4..off + 8].try_into().unwrap());
            let (slice_off, slice_sz, align) = if is_64 {
                let so = u64::from_be_bytes(data[off + 8..off + 16].try_into().unwrap());
                let ss = u64::from_be_bytes(data[off + 16..off + 24].try_into().unwrap());
                let al = u32::from_be_bytes(data[off + 24..off + 28].try_into().unwrap());
                (
                    usize::try_from(so).context("fat64 slice offset overflow")?,
                    usize::try_from(ss).context("fat64 slice size overflow")?,
                    al,
                )
            } else {
                let so = u32::from_be_bytes(data[off + 8..off + 12].try_into().unwrap()) as usize;
                let ss = u32::from_be_bytes(data[off + 12..off + 16].try_into().unwrap()) as usize;
                let al = u32::from_be_bytes(data[off + 16..off + 20].try_into().unwrap());
                (so, ss, al)
            };
            let slice_end = slice_off
                .checked_add(slice_sz)
                .ok_or_else(|| anyhow::anyhow!("{}: fat slice {i} range overflow", path.display()))?;
            if slice_end > data.len() {
                bail!("{}: fat slice {i} exceeds file length", path.display());
            }
            out.push(MachoSlice {
                cputype,
                cpusubtype,
                align_pow2: align.min(20),
                orig_offset: slice_off as u64,
                bytes: data[slice_off..slice_end].to_vec(),
            });
        }
        return Ok((true, out));
    }

    let le_magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
        let cputype = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let cpusubtype = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let align_pow2 = if cputype == CPU_TYPE_ARM64 || cputype == CPU_TYPE_ARM64_32 {
            14
        } else {
            12
        };
        return Ok((
            false,
            vec![MachoSlice {
                cputype,
                cpusubtype,
                align_pow2,
                orig_offset: 0,
                bytes: data,
            }],
        ));
    }

    if let Some((cputype, cpusubtype)) = parse_archive_cpu(&data) {
        let align_pow2 = if cputype == CPU_TYPE_ARM64 || cputype == CPU_TYPE_ARM64_32 {
            14
        } else {
            12
        };
        return Ok((
            false,
            vec![MachoSlice {
                cputype,
                cpusubtype,
                align_pow2,
                orig_offset: 0,
                bytes: data,
            }],
        ));
    }

    bail!("{}: unrecognized Mach-O magic 0x{le_magic:08x}", path.display());
}

fn parse_slices(path: &Path) -> Result<(bool, Vec<MachoSlice>)> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_slices_from_bytes(data, path)
}

/// If `path` is a universal/fat Mach-O file (e.g. a fat static archive passed to `libtool`),
/// extracts the requested `arch_only` slice (or the sole slice when `arch_only` is `None`).
/// Returns `Ok(None)` when `path` is not a universal/fat Mach-O file.
pub(crate) fn extract_fat_slice(path: &Path, arch_only: Option<&str>) -> Result<Option<Vec<u8>>> {
    let Ok(mut f) = fs::File::open(path) else {
        return Ok(None);
    };
    let mut magic = [0u8; 8];
    if std::io::Read::read_exact(&mut f, &mut magic).is_err() {
        return Ok(None);
    }
    let be_magic = u32::from_be_bytes(magic[0..4].try_into().unwrap());
    let nfat = u32::from_be_bytes(magic[4..8].try_into().unwrap());
    if !((be_magic == FAT_MAGIC || be_magic == FAT_MAGIC_64) && (1..=32).contains(&nfat)) {
        return Ok(None);
    }
    let (_, slices) = parse_slices(path)?;
    if let Some(want) = arch_only {
        let found = slices
            .into_iter()
            .find(|s| arch_name(s.cputype, s.cpusubtype) == want)
            .with_context(|| {
                format!(
                    "architecture {want} not found in universal file {}",
                    path.display()
                )
            })?;
        return Ok(Some(found.bytes));
    }
    if slices.len() == 1 {
        return Ok(Some(slices.into_iter().next().unwrap().bytes));
    }
    let names: Vec<String> = slices
        .iter()
        .map(|s| arch_name(s.cputype, s.cpusubtype))
        .collect();
    bail!(
        "universal/fat file {} contains multiple architectures ({}); specify -arch_only <arch>",
        path.display(),
        names.join(", ")
    )
}

fn is_non_executable_payload(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"!<arch>\n") || bytes.starts_with(b"!<thin>\n") {
        return true;
    }
    if bytes.len() >= 16 {
        let le_magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
            let filetype = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
            return filetype == MH_OBJECT;
        }
    }
    false
}

fn output_mode_for_payload(bytes: &[u8]) -> u32 {
    if is_non_executable_payload(bytes) {
        0o644
    } else {
        0o755
    }
}

#[cfg(unix)]
fn apply_output_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn apply_output_mode(_path: &Path, _mode: u32) {}

fn needs_fat64(slices: &[MachoSlice]) -> bool {
    let mut off = (8 + slices.len() * 20) as u64;
    for s in slices {
        let align = 1u64 << s.align_pow2.min(20);
        let rem = off % align;
        if rem != 0 {
            off = off.saturating_add(align - rem);
        }
        let sz = s.bytes.len() as u64;
        if off > u32::MAX as u64 || sz > u32::MAX as u64 {
            return true;
        }
        off = off.saturating_add(sz);
    }
    false
}

fn encode_fat(slices: &[MachoSlice], force_64: bool) -> Result<Vec<u8>> {
    let mut seen = HashSet::new();
    for s in slices {
        if !seen.insert((s.cputype, s.cpusubtype & 0x00FF_FFFF)) {
            bail!(
                "lipo: duplicate architecture {}",
                arch_name(s.cputype, s.cpusubtype)
            );
        }
    }

    let use_64 = force_64 || needs_fat64(slices);
    let entry_sz = if use_64 { 32usize } else { 20usize };
    let hdr_len = 8 + slices.len() * entry_sz;
    let mut out = vec![0u8; hdr_len];
    let magic = if use_64 { FAT_MAGIC_64 } else { FAT_MAGIC };
    out[0..4].copy_from_slice(&magic.to_be_bytes());
    out[4..8].copy_from_slice(&(slices.len() as u32).to_be_bytes());

    let mut offsets = Vec::with_capacity(slices.len());
    for s in slices {
        let align = 1usize << s.align_pow2.min(20);
        let rem = out.len() % align;
        if rem != 0 {
            out.resize(out.len() + (align - rem), 0);
        }
        let off = out.len();
        out.extend_from_slice(&s.bytes);
        offsets.push((off, s.bytes.len()));
    }

    for (i, (s, (off, sz))) in slices.iter().zip(offsets.iter()).enumerate() {
        let pos = 8 + i * entry_sz;
        out[pos..pos + 4].copy_from_slice(&s.cputype.to_be_bytes());
        out[pos + 4..pos + 8].copy_from_slice(&s.cpusubtype.to_be_bytes());
        if use_64 {
            out[pos + 8..pos + 16].copy_from_slice(&(*off as u64).to_be_bytes());
            out[pos + 16..pos + 24].copy_from_slice(&(*sz as u64).to_be_bytes());
            out[pos + 24..pos + 28].copy_from_slice(&s.align_pow2.to_be_bytes());
            out[pos + 28..pos + 32].copy_from_slice(&0u32.to_be_bytes());
        } else {
            let off_u32 = u32::try_from(*off)
                .with_context(|| format!("lipo: fat slice offset {off} exceeds 32-bit limit"))?;
            let sz_u32 = u32::try_from(*sz)
                .with_context(|| format!("lipo: fat slice size {sz} exceeds 32-bit limit"))?;
            out[pos + 8..pos + 12].copy_from_slice(&off_u32.to_be_bytes());
            out[pos + 12..pos + 16].copy_from_slice(&sz_u32.to_be_bytes());
            out[pos + 16..pos + 20].copy_from_slice(&s.align_pow2.to_be_bytes());
        }
    }
    Ok(out)
}

fn write_fat(slices: &[MachoSlice], out_path: &Path) -> Result<()> {
    let out = encode_fat(slices, false)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_path, out).with_context(|| format!("writing {}", out_path.display()))?;
    let mode = slices
        .first()
        .map(|s| output_mode_for_payload(&s.bytes))
        .unwrap_or(0o755);
    apply_output_mode(out_path, mode);
    Ok(())
}

pub fn run_lipo(args: &[String]) -> Result<()> {
    if args.is_empty()
        || matches!(args.first().map(String::as_str), Some("help"))
        || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!(
            "Usage: lipo <-create <in...> -output <out> | -archs <in> | -info <in> | \
             -detailed_info <in> | -thin <arch> <in> -output <out> | \
             -extract <arch> <in> -output <out> | -remove <arch> <in> -output <out> | \
             <in> -verify_arch <arch...>>"
        );
        return Ok(());
    }
    if args.iter().any(|a| matches!(a.as_str(), "-V" | "-version" | "--version")) {
        let ver = option_env!("DARWINKIT_VERSION")
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        println!("darwinkit-pkgtools lipo {ver}");
        return Ok(());
    }
    let mut mode = "";
    let mut thin_arch: Option<String> = None;
    let mut extract_archs: Vec<String> = Vec::new();
    let mut remove_archs: Vec<String> = Vec::new();
    let mut verify_archs: Vec<String> = Vec::new();
    let mut output: Option<PathBuf> = None;
    // (optional expected arch from `-arch <arch> <file>`, file path)
    let mut inputs: Vec<(Option<String>, PathBuf)> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-create" => mode = "create",
            "-archs" => mode = "archs",
            "-info" => mode = "info",
            "-detailed_info" => mode = "detailed_info",
            "-thin" => {
                mode = "thin";
                i += 1;
                thin_arch = Some(args.get(i).context("-thin requires an architecture")?.clone());
            }
            "-extract" => {
                mode = "extract";
                i += 1;
                extract_archs.push(args.get(i).context("-extract requires an architecture")?.clone());
            }
            "-remove" => {
                mode = "remove";
                i += 1;
                remove_archs.push(args.get(i).context("-remove requires an architecture")?.clone());
            }
            "-verify_arch" => {
                mode = "verify_arch";
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    verify_archs.push(args[i].clone());
                }
            }
            "-arch" => {
                i += 1;
                let arch = args.get(i).context("-arch requires an architecture")?.clone();
                i += 1;
                let path = PathBuf::from(args.get(i).context("-arch requires a file path")?);
                inputs.push((Some(arch), path));
            }
            "-output" | "-o" => {
                i += 1;
                output = Some(PathBuf::from(
                    args.get(i).context("-output requires a file path")?,
                ));
            }
            flag if flag.starts_with('-') => {
                bail!("lipo: unsupported option {flag}");
            }
            path => inputs.push((None, PathBuf::from(path))),
        }
        i += 1;
    }

    match mode {
        "create" => {
            let out = output.context("lipo -create requires -output <path>")?;
            if inputs.is_empty() {
                bail!("lipo -create requires at least one input file");
            }
            let mut slices = Vec::new();
            for (want_arch, inp) in &inputs {
                let (_, mut s) = parse_slices(inp)?;
                if let Some(want) = want_arch {
                    let matched: Vec<MachoSlice> = s
                        .into_iter()
                        .filter(|sl| arch_name(sl.cputype, sl.cpusubtype) == *want)
                        .collect();
                    if matched.is_empty() {
                        bail!(
                            "lipo: specified architecture {want} not found in {}",
                            inp.display()
                        );
                    }
                    slices.extend(matched);
                } else {
                    slices.append(&mut s);
                }
            }
            write_fat(&slices, &out)
        }
        "archs" => {
            let (_, inp) = inputs.first().context("lipo -archs requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let names: Vec<String> = slices
                .iter()
                .map(|s| arch_name(s.cputype, s.cpusubtype))
                .collect();
            println!("{}", names.join(" "));
            Ok(())
        }
        "info" => {
            let (_, inp) = inputs.first().context("lipo -info requires an input file")?;
            let (is_fat, slices) = parse_slices(inp)?;
            let names: Vec<String> = slices
                .iter()
                .map(|s| arch_name(s.cputype, s.cpusubtype))
                .collect();
            if is_fat {
                println!(
                    "Architectures in the fat file: {} are: {}",
                    inp.display(),
                    names.join(" ")
                );
            } else {
                println!(
                    "Non-fat file: {} is architecture: {}",
                    inp.display(),
                    names.join(" ")
                );
            }
            Ok(())
        }
        "detailed_info" => {
            let (_, inp) = inputs
                .first()
                .context("lipo -detailed_info requires an input file")?;
            let (is_fat, slices) = parse_slices(inp)?;
            if is_fat {
                println!("Fat header in: {}", inp.display());
                println!("nfat_arch {}", slices.len());
                for s in &slices {
                    println!("architecture {}", arch_name(s.cputype, s.cpusubtype));
                    println!("    cputype 0x{:08x}", s.cputype);
                    println!("    cpusubtype 0x{:08x}", s.cpusubtype);
                    println!("    offset {}", s.orig_offset);
                    println!("    size {}", s.bytes.len());
                    println!("    align 2^{} ({})", s.align_pow2, 1u64 << s.align_pow2);
                }
            } else {
                let s = &slices[0];
                println!("input file {} is not a fat file", inp.display());
                println!(
                    "Non-fat file: {} is architecture: {}",
                    inp.display(),
                    arch_name(s.cputype, s.cpusubtype)
                );
            }
            Ok(())
        }
        "thin" => {
            let want = thin_arch.context("lipo -thin requires an architecture")?;
            let out = output.context("lipo -thin requires -output <path>")?;
            let (_, inp) = inputs.first().context("lipo -thin requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let found = slices
                .into_iter()
                .find(|s| arch_name(s.cputype, s.cpusubtype) == want)
                .with_context(|| {
                    format!(
                        "lipo -thin: architecture {want} not found in {}",
                        inp.display()
                    )
                })?;
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(&out, &found.bytes).with_context(|| format!("writing {}", out.display()))?;
            apply_output_mode(&out, output_mode_for_payload(&found.bytes));
            Ok(())
        }
        "extract" => {
            let out = output.context("lipo -extract requires -output <path>")?;
            let (_, inp) = inputs
                .first()
                .context("lipo -extract requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let mut kept = Vec::new();
            for want in &extract_archs {
                let found = slices
                    .iter()
                    .find(|s| arch_name(s.cputype, s.cpusubtype) == *want)
                    .with_context(|| {
                        format!(
                            "lipo -extract: architecture {want} not found in {}",
                            inp.display()
                        )
                    })?;
                kept.push(MachoSlice {
                    cputype: found.cputype,
                    cpusubtype: found.cpusubtype,
                    align_pow2: found.align_pow2,
                    orig_offset: found.orig_offset,
                    bytes: found.bytes.clone(),
                });
            }
            write_fat(&kept, &out)
        }
        "remove" => {
            let out = output.context("lipo -remove requires -output <path>")?;
            let (_, inp) = inputs
                .first()
                .context("lipo -remove requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let present: HashSet<String> = slices
                .iter()
                .map(|s| arch_name(s.cputype, s.cpusubtype))
                .collect();
            for rem in &remove_archs {
                if !present.contains(rem) {
                    bail!(
                        "lipo -remove: architecture {rem} not found in {}",
                        inp.display()
                    );
                }
            }
            let remaining: Vec<MachoSlice> = slices
                .into_iter()
                .filter(|s| !remove_archs.contains(&arch_name(s.cputype, s.cpusubtype)))
                .collect();
            if remaining.is_empty() {
                bail!("lipo -remove: removing {:?} would leave an empty file", remove_archs);
            }
            write_fat(&remaining, &out)
        }
        "verify_arch" => {
            let (_, inp) = inputs
                .first()
                .context("lipo -verify_arch requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let present: HashSet<String> = slices
                .iter()
                .map(|s| arch_name(s.cputype, s.cpusubtype))
                .collect();
            for want in &verify_archs {
                if !present.contains(want) {
                    bail!(
                        "lipo -verify_arch: architecture {want} not found in {}",
                        inp.display()
                    );
                }
            }
            Ok(())
        }
        _ => bail!(
            "lipo: expected one of -create, -archs, -info, -detailed_info, -thin, -extract, -remove, -verify_arch"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_macho64(cputype: u32, cpusubtype: u32) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        b[4..8].copy_from_slice(&cputype.to_le_bytes());
        b[8..12].copy_from_slice(&cpusubtype.to_le_bytes());
        b[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        b
    }

    fn synthetic_macho64_obj(cputype: u32, cpusubtype: u32) -> Vec<u8> {
        let mut b = synthetic_macho64(cputype, cpusubtype);
        b[12..16].copy_from_slice(&MH_OBJECT.to_le_bytes());
        b
    }

    fn synthetic_bsd_archive(obj_name: &str, obj: &[u8]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        let hdr = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            obj_name, "0", "0", "0", "100644", obj.len()
        );
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(obj);
        if out.len() % 2 != 0 {
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn parses_fat64_and_static_archive_slices_and_rejects_overflow() {
        let dir = std::env::temp_dir().join(format!("pkgtools-lipo-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // 1. Static BSD archive slice detection (`!<arch>\n`).
        let arm_ar = synthetic_bsd_archive("foo.o", &synthetic_macho64(CPU_TYPE_ARM64, 0));
        let ar_path = dir.join("libfoo.a");
        fs::write(&ar_path, &arm_ar).unwrap();
        let (is_fat, slices) = parse_slices(&ar_path).unwrap();
        assert!(!is_fat);
        assert_eq!(slices.len(), 1);
        assert_eq!(arch_name(slices[0].cputype, slices[0].cpusubtype), "arm64");
        assert_eq!(output_mode_for_payload(&arm_ar), 0o644);
        assert_eq!(
            output_mode_for_payload(&synthetic_macho64_obj(CPU_TYPE_ARM64, 0)),
            0o644
        );
        assert_eq!(
            output_mode_for_payload(&synthetic_macho64(CPU_TYPE_ARM64, 0)),
            0o755
        );

        // 2. FAT_MAGIC_64 (0xCAFEBABF) with 32-byte fat_arch_64 header entry + 2^15 alignment preserved.
        let payload = synthetic_macho64(CPU_TYPE_X86_64, CPU_SUBTYPE_X86_64_H);
        let mut fat64 = vec![0u8; 8 + 32];
        fat64[0..4].copy_from_slice(&FAT_MAGIC_64.to_be_bytes());
        fat64[4..8].copy_from_slice(&1u32.to_be_bytes());
        fat64[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        fat64[12..16].copy_from_slice(&CPU_SUBTYPE_X86_64_H.to_be_bytes());
        fat64[16..24].copy_from_slice(&(40u64).to_be_bytes());
        fat64[24..32].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        fat64[32..36].copy_from_slice(&15u32.to_be_bytes());
        fat64.extend_from_slice(&payload);
        let fat64_path = dir.join("fat64.bin");
        fs::write(&fat64_path, &fat64).unwrap();
        let (is_fat64, slices64) = parse_slices(&fat64_path).unwrap();
        assert!(is_fat64);
        assert_eq!(slices64.len(), 1);
        assert_eq!(arch_name(slices64[0].cputype, slices64[0].cpusubtype), "x86_64h");
        assert_eq!(slices64[0].align_pow2, 15, "must not downgrade 2^15 alignment to 2^14");

        // 3. Overflowing FAT_MAGIC_64 slice offset + size is cleanly rejected via checked_add.
        let mut bad = fat64.clone();
        bad[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        bad[24..32].copy_from_slice(&16u64.to_be_bytes());
        let bad_path = dir.join("bad64.bin");
        fs::write(&bad_path, &bad).unwrap();
        assert!(parse_slices(&bad_path).is_err());

        // 4. encode_fat with force_64 produces valid FAT_MAGIC_64 round-trip.
        let enc64 = encode_fat(&slices64, true).unwrap();
        assert_eq!(u32::from_be_bytes(enc64[0..4].try_into().unwrap()), FAT_MAGIC_64);
        let (rt_fat, rt_slices) = parse_slices_from_bytes(enc64, Path::new("rt64")).unwrap();
        assert!(rt_fat);
        assert_eq!(rt_slices[0].align_pow2, 15);
        assert_eq!(arch_name(rt_slices[0].cputype, rt_slices[0].cpusubtype), "x86_64h");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn supports_x86_64h_arm64_32_armv7_and_remove_extract_verify_arch() {
        assert_eq!(arch_name(CPU_TYPE_X86_64, CPU_SUBTYPE_X86_64_H), "x86_64h");
        assert_eq!(arch_name(CPU_TYPE_ARM64_32, 1), "arm64_32");
        assert_eq!(arch_name(CPU_TYPE_ARM, 9), "armv7");
        assert_eq!(arch_name(CPU_TYPE_ARM, 11), "armv7s");

        let dir = std::env::temp_dir().join(format!("pkgtools-lipo-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let arm = dir.join("arm64.bin");
        let x64 = dir.join("x86_64.bin");
        let x64h = dir.join("x86_64h.bin");
        let uni = dir.join("uni.bin");
        let removed = dir.join("removed.bin");
        let extracted = dir.join("extracted.bin");
        fs::write(&arm, synthetic_macho64(CPU_TYPE_ARM64, 0)).unwrap();
        fs::write(&x64, synthetic_macho64(CPU_TYPE_X86_64, 3)).unwrap();
        fs::write(&x64h, synthetic_macho64(CPU_TYPE_X86_64, CPU_SUBTYPE_X86_64_H)).unwrap();

        run_lipo(&[
            "-create".into(),
            "-arch".into(),
            "arm64".into(),
            arm.to_string_lossy().into_owned(),
            x64.to_string_lossy().into_owned(),
            x64h.to_string_lossy().into_owned(),
            "-output".into(),
            uni.to_string_lossy().into_owned(),
        ])
        .unwrap();

        run_lipo(&[
            uni.to_string_lossy().into_owned(),
            "-verify_arch".into(),
            "arm64".into(),
            "x86_64h".into(),
        ])
        .unwrap();
        assert!(run_lipo(&[
            uni.to_string_lossy().into_owned(),
            "-verify_arch".into(),
            "armv7".into(),
        ])
        .is_err());

        run_lipo(&[
            "-remove".into(),
            "x86_64".into(),
            uni.to_string_lossy().into_owned(),
            "-output".into(),
            removed.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let (_, rem_slices) = parse_slices(&removed).unwrap();
        let rem_names: Vec<String> = rem_slices
            .iter()
            .map(|s| arch_name(s.cputype, s.cpusubtype))
            .collect();
        assert_eq!(rem_names, vec!["arm64", "x86_64h"]);

        run_lipo(&[
            "-extract".into(),
            "x86_64h".into(),
            uni.to_string_lossy().into_owned(),
            "-output".into(),
            extracted.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let (is_fat, ext_slices) = parse_slices(&extracted).unwrap();
        assert!(is_fat);
        assert_eq!(ext_slices.len(), 1);
        assert_eq!(arch_name(ext_slices[0].cputype, ext_slices[0].cpusubtype), "x86_64h");

        let _ = fs::remove_dir_all(&dir);
    }
}
