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
#[cfg(any(windows, test))]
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

#[cfg(any(windows, test))]
fn validate_windows_component(raw: &str, full_rel: &Path) -> Result<()> {
    if raw.contains('\\') || raw.contains(':') {
        bail!("unsafe Windows archive path {}", full_rel.display());
    }
    if raw.ends_with('.') || raw.ends_with(' ') || is_windows_reserved_name(raw) {
        bail!("unsafe Windows reserved archive component {} in {}", raw, full_rel.display());
    }
    Ok(())
}

/// Validates a single archive relative path component against platform path-traversal traps.
fn validate_component(raw: &str, full_rel: &Path) -> Result<()> {
    if raw.contains('\0') {
        bail!("unsafe archive path (NUL byte) {}", full_rel.display());
    }
    #[cfg(windows)]
    validate_windows_component(raw, full_rel)?;
    Ok(())
}

/// `root`/`rel` for an archive member (see the module doc); an empty `rel` (or only `.`) is `root` itself.
/// Non-UTF-8 paths are refused so platform-specific checks (NUL, `\`, `:`, reserved names) can never be bypassed.
pub fn join(root: &Path, rel: impl AsRef<Path>) -> Result<PathBuf> {
    let rel = rel.as_ref();
    let Some(raw) = rel.to_str() else {
        bail!("unsafe non-UTF-8 archive path {}", rel.display());
    };
    if raw.contains('\0') {
        bail!("unsafe archive path {}", rel.display());
    }
    #[cfg(windows)]
    if raw.contains('\\') || raw.contains(':') {
        bail!("unsafe archive path {}", rel.display());
    }
    let trailing_slash = raw.ends_with('/');
    let mut parts = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(n) => {
                let Some(s) = n.to_str() else {
                    bail!("unsafe non-UTF-8 archive path component in {}", rel.display());
                };
                validate_component(s, rel)?;
                parts.push(n);
            }
            Component::CurDir => {}
            _ => bail!("unsafe archive path {}", rel.display()),
        }
    }
    let mut p = root.to_path_buf();
    for (i, n) in parts.iter().enumerate() {
        p.push(n);
        let check_this = i + 1 < parts.len() || trailing_slash;
        if check_this
            && std::fs::symlink_metadata(&p).is_ok_and(|m| crate::platform::is_reparse_or_symlink(&m))
        {
            bail!("archive path {} goes through the link {}", rel.display(), p.display());
        }
    }
    Ok(p)
}

/// Safely creates directory `root`/`rel` (and all parents under `root`), refusing any symlink or
/// Windows NTFS reparse point on intermediate components AND on the final directory component.
pub fn create_dir_all(root: &Path, rel: impl AsRef<Path>) -> Result<PathBuf> {
    let rel = rel.as_ref();
    let Some(raw) = rel.to_str() else {
        bail!("unsafe non-UTF-8 archive directory path {}", rel.display());
    };
    if raw.contains('\0') {
        bail!("unsafe archive directory path {}", rel.display());
    }
    #[cfg(windows)]
    if raw.contains('\\') || raw.contains(':') {
        bail!("unsafe archive directory path {}", rel.display());
    }
    let mut p = root.to_path_buf();
    for c in rel.components() {
        match c {
            Component::Normal(n) => {
                let Some(s) = n.to_str() else {
                    bail!("unsafe non-UTF-8 archive directory component in {}", rel.display());
                };
                validate_component(s, rel)?;
                p.push(n);
                match std::fs::symlink_metadata(&p) {
                    Ok(meta) => {
                        if crate::platform::is_reparse_or_symlink(&meta) {
                            bail!("refusing to create directory through link {}", p.display());
                        }
                        if !meta.is_dir() {
                            bail!("archive directory path {} collides with non-directory", p.display());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&p)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Component::CurDir => {}
            _ => bail!("unsafe archive directory path {}", rel.display()),
        }
    }
    Ok(p)
}

/// Validates that an archive symlink at `root`/`link_rel` pointing to `target` resolves strictly
/// inside `root` (relative only, no NUL/drive/backslash, never escaping `root` via `..`).
/// Returns the lexically resolved target path under `root`.
pub fn validate_symlink_target(root: &Path, link_rel: &Path, target: &Path) -> Result<PathBuf> {
    let _ = join(root, link_rel)?;
    let Some(target_str) = target.to_str() else {
        bail!("unsafe non-UTF-8 archive symlink target {}", target.display());
    };
    if target_str.is_empty() || target_str.contains('\0') {
        bail!("unsafe archive symlink target {:?}", target_str);
    }
    if target_str.starts_with('/') || target_str.starts_with('\\') || target.is_absolute() {
        bail!("archive symlink {} has absolute target {:?}", link_rel.display(), target_str);
    }
    #[cfg(windows)]
    if target_str.contains('\\') || target_str.contains(':') {
        bail!("archive symlink {} has unsafe Windows target {:?}", link_rel.display(), target_str);
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = link_rel.parent() {
        for c in parent.components() {
            match c {
                Component::Normal(n) => {
                    let s = n.to_str().ok_or_else(|| anyhow::anyhow!("non-UTF-8 parent component"))?;
                    stack.push(s.to_string());
                }
                Component::CurDir => {}
                _ => bail!("unsafe archive symlink parent {}", link_rel.display()),
            }
        }
    }
    let mut seen_normal = false;
    for c in target.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(n) => {
                let s = n.to_str().ok_or_else(|| anyhow::anyhow!("non-UTF-8 symlink target component"))?;
                validate_component(s, target)?;
                seen_normal = true;
                stack.push(s.to_string());
            }
            Component::ParentDir => {
                if seen_normal {
                    bail!(
                        "archive symlink {} -> {:?} contains '..' after normal component (chained-symlink escape)",
                        link_rel.display(),
                        target_str
                    );
                }
                if stack.pop().is_none() {
                    bail!("archive symlink {} -> {:?} escapes extraction root", link_rel.display(), target_str);
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("archive symlink {} -> {:?} has rooted target", link_rel.display(), target_str);
            }
        }
    }
    let mut resolved = root.to_path_buf();
    for part in stack {
        resolved.push(part);
    }
    Ok(resolved)
}

/// A new regular file at `p` (from `join`): any existing link or file at `p` is unlinked first
/// (breaking pre-existing symlinks AND hard links), and the open uses `create_new(true)` so it can
/// never truncate or write through a raced-in symlink/reparse point or hard link.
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
        } else if meta.is_file() {
            // Unlink pre-existing regular file so hard-linked targets outside root can never be truncated.
            std::fs::remove_file(p)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to overwrite non-regular entry {}", p.display()),
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(p)?;
        // Defense-in-depth on the opened handle itself.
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

    #[test]
    fn rejects_non_utf8_final_dir_symlink_hardlink_overwrite_and_escaping_symlinks() {
        let root = tmp("sec8");
        let outside = tmp("sec8-out");
        let victim = outside.join("victim.txt");
        std::fs::write(&victim, b"secret-outside").unwrap();

        // 1. Pre-existing hard link inside root must be unlinked before create_new, never overwriting external target.
        let hl = root.join("hl.txt");
        if std::fs::hard_link(&victim, &hl).is_ok() {
            let p = join(&root, "hl.txt").unwrap();
            std::io::Write::write_all(&mut create_file(&p).unwrap(), b"archive-data").unwrap();
            assert_eq!(std::fs::read(&victim).unwrap(), b"secret-outside", "hard-linked external victim must remain untouched");
            assert_eq!(std::fs::read(&hl).unwrap(), b"archive-data");
        }

        // 2. Final-component directory symlink must be rejected by create_dir_all and trailing-slash join.
        #[cfg(unix)]
        let dlink_ok = std::os::unix::fs::symlink(&outside, root.join("dirlink")).is_ok();
        #[cfg(windows)]
        let dlink_ok = std::os::windows::fs::symlink_dir(&outside, root.join("dirlink")).is_ok();
        if dlink_ok {
            assert!(create_dir_all(&root, "dirlink").is_err(), "final-component dir symlink must fail");
            assert!(create_dir_all(&root, "dirlink/sub").is_err(), "intermediate dir symlink must fail");
            assert!(join(&root, "dirlink/").is_err(), "trailing-slash final dir symlink must fail");
        }

        // 3. Non-UTF-8 paths must be rejected instead of bypassing validation.
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let bad = Path::new(OsStr::from_bytes(b"foo/\xffbar"));
            assert!(join(&root, bad).is_err());
            assert!(create_dir_all(&root, bad).is_err());
        }
        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            let bad = PathBuf::from(OsString::from_wide(&[b'C' as u16, b'O' as u16, b'N' as u16, 0xD800]));
            assert!(join(&root, &bad).is_err());
            assert!(create_dir_all(&root, &bad).is_err());
        }

        // 4. Symlink target containment checks block escaping, absolute, and chained-symlink `..`-after-normal targets.
        assert!(validate_symlink_target(&root, Path::new("a/b/link"), Path::new("../ok")).is_ok());
        assert!(validate_symlink_target(&root, Path::new("a/b/link"), Path::new("../../ok/sub")).is_ok());
        assert!(validate_symlink_target(&root, Path::new("a/link"), Path::new("../../escape")).is_err());
        assert!(validate_symlink_target(&root, Path::new("a/b/c/s1"), Path::new("../../../..")).is_err());
        assert!(
            validate_symlink_target(&root, Path::new("escape"), Path::new("a/b/c/s1/../../../../etc/passwd")).is_err(),
            "chained-symlink '..' after normal component must be rejected"
        );
        assert!(validate_symlink_target(&root, Path::new("a/b/link"), Path::new("../c/../d")).is_err());
        assert!(validate_symlink_target(&root, Path::new("a/link"), Path::new("/etc/passwd")).is_err());
        assert!(validate_windows_component("CON", Path::new("CON")).is_err());
        assert!(validate_windows_component("foo:ads", Path::new("foo:ads")).is_err());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
