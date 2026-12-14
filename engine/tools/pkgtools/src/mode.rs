//! Cross-platform POSIX mode synthesis & Mach-O / script detection for macOS bundles.

use std::fs::Metadata;
use std::path::Path;

/// Detect whether a regular file should be marked executable (0o755) inside a macOS
/// `.app` bundle, `.dmg`, or `.pkg` when building on Windows (where NTFS lacks Unix mode bits).
pub fn synthesize_file_mode(path: &Path, rel_posix: &str, meta: &Metadata) -> u16 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = (path, rel_posix);
        let perm = (meta.permissions().mode() & 0o777) as u16;
        let perm = if perm == 0 { 0o644 } else { perm };
        return 0o100000 | perm;
    }

    #[cfg(not(unix))]
    {
        let _ = meta;
        if should_be_executable_on_windows(path, rel_posix) {
            0o100755
        } else {
            0o100644
        }
    }
}

pub fn synthesize_dir_mode(meta: &Metadata) -> u16 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perm = (meta.permissions().mode() & 0o777) as u16;
        let perm = if perm == 0 { 0o755 } else { perm };
        return 0o040000 | perm;
    }

    #[cfg(not(unix))]
    {
        let _ = meta;
        0o040755
    }
}

#[cfg(not(unix))]
fn should_be_executable_on_windows(path: &Path, rel_posix: &str) -> bool {
    use std::io::Read;
    let norm = rel_posix.trim_start_matches("./").trim_start_matches('/');
    // Files directly under Contents/MacOS/ or top-level installer Scripts (preinstall/postinstall)
    if norm.contains("/Contents/MacOS/") || norm.starts_with("Contents/MacOS/") {
        return true;
    }
    if matches!(
        norm.rsplit('/').next(),
        Some("preinstall" | "postinstall" | "preupgrade" | "postupgrade")
    ) {
        return true;
    }
    if norm.ends_with(".sh") || norm.ends_with(".command") {
        return true;
    }
    // Inspect first 4 bytes for Mach-O magics or `#!` shebang
    if let Ok(mut f) = std::fs::File::open(path) {
        let mut magic = [0u8; 4];
        if let Ok(n) = f.read(&mut magic) {
            if n >= 2 && magic[0] == b'#' && magic[1] == b'!' {
                return true;
            }
            if n == 4 {
                let be = u32::from_be_bytes(magic);
                if matches!(
                    be,
                    0xFEEDFACF
                        | 0xCFFAEDFE
                        | 0xFEEDFACE
                        | 0xCEFAEDFE
                        | 0xCAFEBABE
                        | 0xBEBAFECA
                        | 0xCAFEBABF
                        | 0xBFBAFECA
                ) {
                    return true;
                }
            }
        }
    }
    false
}
