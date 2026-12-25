//! Pure-Rust Mach-O universal (`lipo`) implementation supporting `-create`, `-archs`, `-info`, `-thin`.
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

const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_TYPE_I386: u32 = 0x0000_0007;

struct MachoSlice {
    cputype: u32,
    cpusubtype: u32,
    align_pow2: u32,
    bytes: Vec<u8>,
}

fn arch_name(cputype: u32, cpusubtype: u32) -> String {
    match cputype {
        CPU_TYPE_ARM64 => {
            if (cpusubtype & 0x00FF_FFFF) == 2 {
                "arm64e".to_string()
            } else {
                "arm64".to_string()
            }
        }
        CPU_TYPE_X86_64 => "x86_64".to_string(),
        CPU_TYPE_I386 => "i386".to_string(),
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

fn parse_slices(path: &Path) -> Result<(bool, Vec<MachoSlice>)> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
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
                align_pow2: align.clamp(12, 14),
                bytes: data[slice_off..slice_end].to_vec(),
            });
        }
        return Ok((true, out));
    }

    let le_magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
        let cputype = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let cpusubtype = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let align_pow2 = if cputype == CPU_TYPE_ARM64 { 14 } else { 12 };
        return Ok((
            false,
            vec![MachoSlice {
                cputype,
                cpusubtype,
                align_pow2,
                bytes: data,
            }],
        ));
    }

    if let Some((cputype, cpusubtype)) = parse_archive_cpu(&data) {
        let align_pow2 = if cputype == CPU_TYPE_ARM64 { 14 } else { 12 };
        return Ok((
            false,
            vec![MachoSlice {
                cputype,
                cpusubtype,
                align_pow2,
                bytes: data,
            }],
        ));
    }

    bail!("{}: unrecognized Mach-O magic 0x{le_magic:08x}", path.display());
}

fn write_fat(slices: &[MachoSlice], out_path: &Path) -> Result<()> {
    let mut seen = HashSet::new();
    for s in slices {
        if !seen.insert((s.cputype, s.cpusubtype & 0x00FF_FFFF)) {
            bail!(
                "lipo: duplicate architecture {}",
                arch_name(s.cputype, s.cpusubtype)
            );
        }
    }

    let hdr_len = 8 + slices.len() * 20;
    let mut out = vec![0u8; hdr_len];
    out[0..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
    out[4..8].copy_from_slice(&(slices.len() as u32).to_be_bytes());

    let mut offsets = Vec::with_capacity(slices.len());
    for s in slices {
        let align = 1usize << s.align_pow2;
        let rem = out.len() % align;
        if rem != 0 {
            out.resize(out.len() + (align - rem), 0);
        }
        let off = out.len();
        out.extend_from_slice(&s.bytes);
        offsets.push((off, s.bytes.len()));
    }

    for (i, (s, (off, sz))) in slices.iter().zip(offsets.iter()).enumerate() {
        let off_u32 = u32::try_from(*off)
            .with_context(|| format!("lipo: fat slice offset {off} exceeds 32-bit Mach-O fat limit"))?;
        let sz_u32 = u32::try_from(*sz)
            .with_context(|| format!("lipo: fat slice size {sz} exceeds 32-bit Mach-O fat limit"))?;
        let pos = 8 + i * 20;
        out[pos..pos + 4].copy_from_slice(&s.cputype.to_be_bytes());
        out[pos + 4..pos + 8].copy_from_slice(&s.cpusubtype.to_be_bytes());
        out[pos + 8..pos + 12].copy_from_slice(&off_u32.to_be_bytes());
        out[pos + 12..pos + 16].copy_from_slice(&sz_u32.to_be_bytes());
        out[pos + 16..pos + 20].copy_from_slice(&s.align_pow2.to_be_bytes());
    }

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(out_path, out).with_context(|| format!("writing {}", out_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(out_path, fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

pub fn run_lipo(args: &[String]) -> Result<()> {
    if args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        println!("Usage: lipo <-create <in...> -output <out> | -archs <in> | -info <in> | -thin <arch> <in> -output <out>>");
        return Ok(());
    }
    if args.iter().any(|a| matches!(a.as_str(), "-V" | "-version" | "--version")) {
        let ver = option_env!("DARWINKIT_VERSION").filter(|s| !s.is_empty()).unwrap_or(env!("CARGO_PKG_VERSION"));
        println!("darwinkit-pkgtools lipo {ver}");
        return Ok(());
    }
    let mut mode = "";
    let mut thin_arch: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut inputs: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-create" => mode = "create",
            "-archs" => mode = "archs",
            "-info" => mode = "info",
            "-thin" => {
                mode = "thin";
                i += 1;
                thin_arch = Some(args.get(i).context("-thin requires an architecture")?.clone());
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
            path => inputs.push(PathBuf::from(path)),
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
            for inp in &inputs {
                let (_, mut s) = parse_slices(inp)?;
                slices.append(&mut s);
            }
            write_fat(&slices, &out)
        }
        "archs" => {
            let inp = inputs.first().context("lipo -archs requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let names: Vec<String> = slices
                .iter()
                .map(|s| arch_name(s.cputype, s.cpusubtype))
                .collect();
            println!("{}", names.join(" "));
            Ok(())
        }
        "info" => {
            let inp = inputs.first().context("lipo -info requires an input file")?;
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
        "thin" => {
            let want = thin_arch.context("lipo -thin requires an architecture")?;
            let out = output.context("lipo -thin requires -output <path>")?;
            let inp = inputs.first().context("lipo -thin requires an input file")?;
            let (_, slices) = parse_slices(inp)?;
            let found = slices
                .into_iter()
                .find(|s| arch_name(s.cputype, s.cpusubtype) == want)
                .with_context(|| format!("lipo -thin: architecture {want} not found in {}", inp.display()))?;
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            fs::write(&out, &found.bytes).with_context(|| format!("writing {}", out.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o755));
            }
            Ok(())
        }
        _ => bail!("lipo: expected one of -create, -archs, -info, -thin"),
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

        // 2. FAT_MAGIC_64 (0xCAFEBABF) with 32-byte fat_arch_64 header entry.
        let payload = synthetic_macho64(CPU_TYPE_X86_64, 3);
        let mut fat64 = vec![0u8; 8 + 32];
        fat64[0..4].copy_from_slice(&FAT_MAGIC_64.to_be_bytes());
        fat64[4..8].copy_from_slice(&1u32.to_be_bytes());
        fat64[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        fat64[12..16].copy_from_slice(&3u32.to_be_bytes());
        fat64[16..24].copy_from_slice(&(40u64).to_be_bytes());
        fat64[24..32].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        fat64[32..36].copy_from_slice(&12u32.to_be_bytes());
        fat64.extend_from_slice(&payload);
        let fat64_path = dir.join("fat64.bin");
        fs::write(&fat64_path, &fat64).unwrap();
        let (is_fat64, slices64) = parse_slices(&fat64_path).unwrap();
        assert!(is_fat64);
        assert_eq!(slices64.len(), 1);
        assert_eq!(arch_name(slices64[0].cputype, slices64[0].cpusubtype), "x86_64");

        // 3. Overflowing FAT_MAGIC_64 slice offset + size is cleanly rejected via checked_add.
        let mut bad = fat64.clone();
        bad[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        bad[24..32].copy_from_slice(&16u64.to_be_bytes());
        let bad_path = dir.join("bad64.bin");
        fs::write(&bad_path, &bad).unwrap();
        assert!(parse_slices(&bad_path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
