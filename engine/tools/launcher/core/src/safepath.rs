//! Where an archive member may be written: under the extraction root, never through a symbolic link
//! or Windows NTFS reparse point / junction.
//!
//! The archives read here (Xcode.xip's pkgs, Apple Archives, a runtime's disk image listing) name their members by
//! relative paths, and some hold symbolic links. A member is written only at `root`/`rel` where `rel` has nothing but
//! normal components, no folder between `root` and it is already a link (one the archive made earlier could point
//! anywhere), and a link at the member's own place is replaced, not written through.
use anyhow::{bail, Result};
use std::fs::{File, OpenOptions};
use std::path::{Component, Path, PathBuf};

/// Reserved Win32 DOS device names (case-insensitive, stem before first `.`).
#[cfg(windows)]
fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

/// Validates a single archive relative path component against platform path-traversal traps.
fn validate_component(raw: &str, full_rel: &Path) -> Result<()> {
    if raw.contains('\0') {
        bail!("unsafe archive path (NUL byte) {}", full_rel.display());
    }
    #[cfg(windows)]
    {
        if raw.contains('\\') || raw.contains(':') {
            bail!("unsafe Windows archive path {}", full_rel.display());
        }
        if raw.ends_with('.') || raw.ends_with(' ') || is_windows_reserved_name(raw) {
            bail!("unsafe Windows reserved archive component {} in {}", raw, full_rel.display());
        }
    }
    Ok(())
}

/// `root`/`rel` for an archive member (see the module doc); an empty `rel` (or only `.`) is `root` itself
pub fn join(root: &Path, rel: impl AsRef<Path>) -> Result<PathBuf> {
    let rel = rel.as_ref();
    // Reject Windows drive prefixes or raw backslashes even before component splitting.
    if let Some(raw) = rel.to_str() {
        if raw.contains('\0') {
            bail!("unsafe archive path {}", rel.display());
        }
        #[cfg(windows)]
        if raw.contains('\\') || raw.contains(':') {
            bail!("unsafe archive path {}", rel.display());
        }
    }
    let mut parts = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(n) => {
                if let Some(s) = n.to_str() {
                    validate_component(s, rel)?;
                }
                parts.push(n);
            }
            Component::CurDir => {}
            _ => bail!("unsafe archive path {}", rel.display()),
        }
    }
    let mut p = root.to_path_buf();
    for (i, n) in parts.iter().enumerate() {
        p.push(n);
        if i + 1 < parts.len()
            && std::fs::symlink_metadata(&p).is_ok_and(|m| crate::platform::is_reparse_or_symlink(&m))
        {
            bail!("archive path {} goes through the link {}", rel.display(), p.display());
        }
    }
    Ok(p)
}

/// A new (or truncated) regular file at `p` (from `join`): a link there is removed first, and the open never follows one
pub fn create_file(p: &Path) -> std::io::Result<File> {
    if let Ok(meta) = std::fs::symlink_metadata(p) {
        if crate::platform::is_reparse_or_symlink(&meta) {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
                if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    std::fs::remove_dir(p)?;
                } else {
                    std::fs::remove_file(p)?;
                }
            }
            #[cfg(not(windows))]
            std::fs::remove_file(p)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)?;
        // Inspect the opened handle's own metadata (no path-based TOCTOU) to ensure we never
        // opened a symlink/reparse point raced in between remove and open.
        if let Ok(meta) = file.metadata() {
            if crate::platform::is_reparse_or_symlink(&meta) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to write through reparse point {}", p.display()),
                ));
            }
        }
        Ok(file)
    }
}

/// `create_dir_all` for `p`'s parent (from `join`, so no link on the way below the root)
pub fn create_parent(p: &Path) -> std::io::Result<()> {
    match p.parent() {
        Some(d) => std::fs::create_dir_all(d),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("x86sim-safepath-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn traversal_and_absolute_paths_are_refused() {
        let root = tmp("trav");
        assert!(join(&root, "../x").is_err());
        assert!(join(&root, "a/../../x").is_err());
        assert!(join(&root, "/etc/passwd").is_err());
        assert_eq!(join(&root, "./a/b").unwrap(), root.join("a/b"));
        assert_eq!(join(&root, "").unwrap(), root);
        #[cfg(windows)]
        {
            assert!(join(&root, "C:/Windows/System32/evil.dll").is_err());
            assert!(join(&root, r"\\server\share\x").is_err());
            assert!(join(&root, r"a\b").is_err());
            assert!(join(&root, "foo.txt:ads").is_err());
            assert!(join(&root, "CON").is_err());
            assert!(join(&root, "sub/nul.txt").is_err());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn members_never_go_through_links() {
        let root = tmp("link");
        let outside = tmp("outside");
        #[cfg(unix)]
        let link_ok = std::os::unix::fs::symlink(&outside, root.join("esc")).is_ok();
        #[cfg(windows)]
        let link_ok = std::os::windows::fs::symlink_dir(&outside, root.join("esc")).is_ok();

        if link_ok {
            // a folder link on the way is refused
            assert!(join(&root, "esc/x").is_err());
            // a link at the member's own place is replaced, the target left alone
            std::fs::write(outside.join("victim"), b"keep").unwrap();
            #[cfg(unix)]
            let file_link = std::os::unix::fs::symlink(outside.join("victim"), root.join("f")).is_ok();
            #[cfg(windows)]
            let file_link = std::os::windows::fs::symlink_file(outside.join("victim"), root.join("f")).is_ok();
            if file_link {
                let p = join(&root, "f").unwrap();
                std::io::Write::write_all(&mut create_file(&p).unwrap(), b"new").unwrap();
                assert_eq!(std::fs::read(outside.join("victim")).unwrap(), b"keep");
                assert_eq!(std::fs::read(root.join("f")).unwrap(), b"new");
                assert!(!crate::platform::is_reparse_or_symlink(&std::fs::symlink_metadata(root.join("f")).unwrap()));
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
