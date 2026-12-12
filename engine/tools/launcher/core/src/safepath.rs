//! Where an archive member may be written: under the extraction root, never through a symbolic link.
//!
//! The archives read here (Xcode.xip's pkgs, Apple Archives, a runtime's disk image listing) name their members by
//! relative paths, and some hold symbolic links. A member is written only at `root`/`rel` where `rel` has nothing but
//! normal components, no folder between `root` and it is already a link (one the archive made earlier could point
//! anywhere), and a link at the member's own place is replaced, not written through.
use anyhow::{bail, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

/// `root`/`rel` for an archive member (see the module doc); an empty `rel` (or only `.`) is `root` itself
pub fn join(root: &Path, rel: impl AsRef<Path>) -> Result<PathBuf> {
    let rel = rel.as_ref();
    let mut parts = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(n) => parts.push(n),
            Component::CurDir => {}
            _ => bail!("unsafe archive path {}", rel.display()),
        }
    }
    let mut p = root.to_path_buf();
    for (i, n) in parts.iter().enumerate() {
        p.push(n);
        if i + 1 < parts.len() && std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("archive path {} goes through the link {}", rel.display(), p.display());
        }
    }
    Ok(p)
}

/// A new (or truncated) regular file at `p` (from `join`): a link there is removed first, and the open never follows one
pub fn create_file(p: &Path) -> std::io::Result<File> {
    if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::remove_file(p)?;
    }
    OpenOptions::new().write(true).create(true).truncate(true).custom_flags(libc::O_NOFOLLOW).open(p)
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
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn members_never_go_through_links() {
        let root = tmp("link");
        let outside = tmp("outside");
        std::os::unix::fs::symlink(&outside, root.join("esc")).unwrap();
        // a folder link on the way is refused
        assert!(join(&root, "esc/x").is_err());
        // a link at the member's own place is replaced, the target left alone
        std::fs::write(outside.join("victim"), b"keep").unwrap();
        std::os::unix::fs::symlink(outside.join("victim"), root.join("f")).unwrap();
        let p = join(&root, "f").unwrap();
        std::io::Write::write_all(&mut create_file(&p).unwrap(), b"new").unwrap();
        assert_eq!(std::fs::read(outside.join("victim")).unwrap(), b"keep");
        assert_eq!(std::fs::read(root.join("f")).unwrap(), b"new");
        assert!(!std::fs::symlink_metadata(root.join("f")).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
