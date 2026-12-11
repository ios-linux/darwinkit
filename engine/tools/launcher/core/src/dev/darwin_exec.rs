//! General unprivileged macOS x86_64 / Fat Mach-O host binary runner (`x86sim tool darwin-exec`).
//!
//! Executes macOS host build-phase tools (e.g., `nimbus-fml`, `swiftgen`, `sourcery`) inside a
//! warm Darling prefix with `/Volumes/SystemRoot` cwd & absolute-path mapping.
use super::metal::{darling_bin, darling_path, sh_quote, translate_single_arg, PrefixLock};
use super::tools::strings;
use super::var;
use crate::aot::scratch;
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xca_fe_ba_be;
const FAT_CIGAM: u32 = 0xbe_ba_fe_ca;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;

/// Returns true iff `path` is an x86_64 Mach-O or a Fat Mach-O (`nfat_arch <= 16`) containing an x86_64 slice.
/// Rejects Java `.class` files (which share `0xCAFEBABE` magic with major version >= 45).
pub fn is_macho_x86_64_executable(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 256];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    is_macho_x86_64_bytes(&buf[..n])
}

pub fn is_macho_x86_64_bytes(data: &[u8]) -> bool {
    if data.len() < 8 {
        return false;
    }
    let magic_le = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if magic_le == MH_MAGIC_64 {
        let cputype = u32::from_le_bytes(data[4..8].try_into().unwrap());
        return cputype == CPU_TYPE_X86_64;
    }
    let magic_be = u32::from_be_bytes(data[0..4].try_into().unwrap());
    if magic_be == FAT_MAGIC || magic_le == FAT_CIGAM {
        let nfat = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        if nfat == 0 || nfat > 16 {
            return false;
        }
        for idx in 0..nfat {
            let off = 8 + idx * 20;
            if off + 4 > data.len() {
                break;
            }
            let cputype = u32::from_be_bytes(data[off..off + 4].try_into().unwrap());
            if cputype == CPU_TYPE_X86_64 {
                return true;
            }
        }
    }
    false
}

/// `x86sim tool darwin-exec <binary> [args...]`
pub fn run(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    let Some((prog, rest)) = args.split_first() else {
        bail!("usage: x86sim tool darwin-exec <macho-binary> [args...]");
    };
    let prog_path = if Path::new(prog).is_absolute() {
        PathBuf::from(prog)
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(prog)
    };
    let real_prog = std::fs::canonicalize(&prog_path).with_context(|| format!("binary not found: {}", prog_path.display()))?;
    anyhow::ensure!(
        is_macho_x86_64_executable(&real_prog),
        "{} is not an x86_64 or universal Mach-O binary",
        real_prog.display()
    );
    let darling = darling_bin()?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let translated: Vec<String> = rest.iter().map(|a| sh_quote(&translate_single_arg(a))).collect();
    let script = format!("cd {} && exec {} {}", sh_quote(&darling_path(&cwd)), sh_quote(&darling_path(&real_prog)), translated.join(" "));
    let dprefix = var("X86SIM_DARWIN_EXEC_DPREFIX").map(PathBuf::from).unwrap_or_else(|| scratch().join("darwin-exec-prefix"));
    let _lock = PrefixLock::acquire(&dprefix)?;
    std::fs::create_dir_all(&dprefix)?;
    let st = Command::new(&darling).args(["shell", "/bin/sh", "-c", &script]).env("DPREFIX", &dprefix).status().context("darling shell failed")?;
    Ok(st.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_macho_and_rejects_java_class_and_elf() {
        let mut thin_x64 = vec![0u8; 16];
        thin_x64[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        thin_x64[4..8].copy_from_slice(&CPU_TYPE_X86_64.to_le_bytes());
        assert!(is_macho_x86_64_bytes(&thin_x64));

        let mut fat_universal = vec![0u8; 48];
        fat_universal[0..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
        fat_universal[4..8].copy_from_slice(&2u32.to_be_bytes());
        fat_universal[8..12].copy_from_slice(&0x0100_000cu32.to_be_bytes()); // arm64
        fat_universal[28..32].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes()); // x86_64
        assert!(is_macho_x86_64_bytes(&fat_universal));

        // Java .class file: CAFEBABE + minor=0, major=61 (JDK 17)
        let java_class = [0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x3D, 0, 0, 0, 0];
        assert!(!is_macho_x86_64_bytes(&java_class));

        let elf = [0x7F, b'E', b'L', b'F', 2, 1, 1, 0];
        assert!(!is_macho_x86_64_bytes(&elf));
    }
}
