//! The Files app's "On My iPhone" (On My iPad, ...): the local File Provider storage, a folder in the device's data
//! directory (data/Containers/Shared/AppGroup/<UUID>/File Provider Storage of the app group
//! group.com.apple.FileProvider.LocalStorage, as on Apple's simulator). Documents put there show in Files and open
//! from it; `x86sim documents` and the MCP tool sim_documents add, list and remove them.
//!
//! Names are kept as given. Files lists composed (NFC) and decomposed (NFD) names alike and opens both (checked on
//! iOS 27.2: a decomposed name's label comes back decomposed, which label matching folds, ax::canon); a name given
//! here finds an entry written in either form.
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::instance::Instance;

const GROUP: &str = "group.com.apple.FileProvider.LocalStorage";
const FILES_APP: &str = "com.apple.DocumentsApp";

/// What Files calls the storage on this device ("On My iPhone")
pub fn title(inst: &Instance) -> String {
    let m = inst.model.to_lowercase();
    let what = if m.contains("ipad") {
        "iPad"
    } else if m.contains("vision") {
        "Apple Vision Pro"
    } else {
        "iPhone"
    };
    format!("On My {what}")
}

/// The app group's container, by its metadata (containermanagerd makes it, with a random UUID, the first time
/// anything asks for it: Files, or an app's document picker)
fn group_dir(inst: &Instance) -> Option<PathBuf> {
    let root = inst.dir.join("data/Containers/Shared/AppGroup");
    if std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    for e in std::fs::read_dir(&root).ok()?.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
            continue;
        }
        let meta = e.path().join(".com.apple.mobile_container_manager.metadata.plist");
        if !std::fs::symlink_metadata(&meta).is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        let Ok(b) = std::fs::read(&meta) else { continue };
        // XML or binary plist: the identifier's bytes are in it either way (ASCII)
        if b.windows(GROUP.len()).any(|w| w == GROUP.as_bytes()) {
            return Some(e.path());
        }
    }
    None
}

fn ensure_real_storage_dir(g: &Path) -> Result<PathBuf> {
    let d = g.join("File Provider Storage");
    if let Ok(m) = std::fs::symlink_metadata(&d) {
        anyhow::ensure!(m.file_type().is_dir() && !m.file_type().is_symlink(), "refusing to follow symbolic link at {}", d.display());
    } else {
        std::fs::create_dir(&d).with_context(|| d.display().to_string())?;
    }
    Ok(d)
}

/// The storage folder. Not made yet (a fresh device whose Files never ran): on a running device Files is opened once
/// so that it is made, then sent back home; an off device gets an error saying so.
pub fn storage(inst: &Instance) -> Result<PathBuf> {
    if let Some(g) = group_dir(inst) {
        return ensure_real_storage_dir(&g);
    }
    let running = crate::instance::summaries_unprobed(0).into_iter().any(|s| s.id == inst.id && s.state == "running");
    if !running {
        bail!("{} has no {} storage yet: it is made the first time Files runs (start the device; this opens Files once)", inst.name, title(inst));
    }
    crate::apps::launch(inst, FILES_APP, &[]).context("opening Files to make its storage")?;
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_secs(30) {
        if let Some(g) = group_dir(inst) {
            let _ = crate::apps::terminate(inst, FILES_APP);
            return ensure_real_storage_dir(&g);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("{}: Files ran but its storage ({GROUP}) did not appear in 30 s", inst.name)
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// A relative path inside the storage: no "..", no absolute part, no NUL
fn rel(p: &str) -> Result<PathBuf> {
    anyhow::ensure!(!p.contains('\0'), "{p:?}: NUL byte not allowed in storage path");
    let mut out = PathBuf::new();
    for c in Path::new(p.trim_matches('/')).components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => bail!("{p:?}: give a path inside the storage (no \"..\")"),
        }
    }
    Ok(out)
}

fn ensure_not_symlink(p: &Path) -> Result<()> {
    if let Ok(m) = std::fs::symlink_metadata(p) {
        anyhow::ensure!(!m.file_type().is_symlink(), "refusing to follow symbolic link inside storage: {}", p.display());
    }
    Ok(())
}

/// The entry of `dir` named `name` in whatever normalization it was written (an older copy written composed)
fn existing(dir: &Path, name: &str) -> Option<PathBuf> {
    let want = nfc(name);
    std::fs::read_dir(dir).ok()?.flatten().find(|e| nfc(&e.file_name().to_string_lossy()) == want).map(|e| e.path())
}

/// `p` inside the storage, each component found as it is on disk (any normalization), else as given.
/// Refuses any existing symbolic link component inside the storage so guest-planted links cannot escape.
fn resolve(base: &Path, p: &str) -> Result<PathBuf> {
    let bm = std::fs::symlink_metadata(base).with_context(|| base.display().to_string())?;
    anyhow::ensure!(bm.file_type().is_dir() && !bm.file_type().is_symlink(), "storage root is not a real directory: {}", base.display());
    let mut cur = base.to_path_buf();
    for c in rel(p)?.components() {
        let n = c.as_os_str().to_string_lossy().into_owned();
        cur = existing(&cur, &n).unwrap_or_else(|| cur.join(&n));
        ensure_not_symlink(&cur)?;
    }
    Ok(cur)
}

/// Creates directories under `base` up to `dir`, verifying no component is a symbolic link.
fn create_dir_no_symlinks(base: &Path, dir: &Path) -> Result<()> {
    let rel_dir = dir.strip_prefix(base).with_context(|| format!("{} outside {}", dir.display(), base.display()))?;
    let mut cur = base.to_path_buf();
    ensure_not_symlink(&cur)?;
    for c in rel_dir.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                anyhow::ensure!(m.file_type().is_dir() && !m.file_type().is_symlink(), "refusing to traverse non-directory or symlink {}", cur.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).with_context(|| cur.display().to_string())?;
            }
            Err(e) => return Err(e).with_context(|| cur.display().to_string()),
        }
    }
    Ok(())
}

/// Removes a directory tree without ever following a symbolic link.
fn remove_dir_no_symlinks(dir: &Path) -> Result<()> {
    let m = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
    anyhow::ensure!(m.file_type().is_dir() && !m.file_type().is_symlink(), "refusing to remove_dir through symlink {}", dir.display());
    for e in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
        let e = e?;
        let p = e.path();
        let ft = e.file_type()?;
        if ft.is_symlink() || !ft.is_dir() {
            std::fs::remove_file(&p).with_context(|| p.display().to_string())?;
        } else {
            remove_dir_no_symlinks(&p)?;
        }
    }
    std::fs::remove_dir(dir).with_context(|| dir.display().to_string())
}

/// Opens a destination file inside the storage strictly without following symbolic links (`O_NOFOLLOW`).
fn create_dst_nofollow(dst: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    ensure_not_symlink(dst)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)
        .with_context(|| dst.display().to_string())
}

/// A copy of `src` (a file or a folder) at `dst`. A symbolic link in `src` is copied as what it points at (a link would
/// lead Files out of the device); `dst` never follows symbolic links (`O_NOFOLLOW` + `symlink_metadata`).
fn copy_tree(src: &Path, dst: &Path) -> Result<u64> {
    let m = std::fs::symlink_metadata(src).with_context(|| src.display().to_string())?;
    if m.file_type().is_symlink() {
        let to = std::fs::canonicalize(src).with_context(|| src.display().to_string())?;
        return copy_tree(&to, dst);
    }
    ensure_not_symlink(dst)?;
    if m.is_dir() {
        match std::fs::symlink_metadata(dst) {
            Ok(dm) => anyhow::ensure!(dm.file_type().is_dir() && !dm.file_type().is_symlink(), "refusing to copy into symlink {}", dst.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(dst).with_context(|| dst.display().to_string())?,
            Err(e) => return Err(e).with_context(|| dst.display().to_string()),
        }
        let mut n = 0;
        for e in std::fs::read_dir(src)?.flatten() {
            n += copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(n)
    } else if m.is_file() {
        let mut r = std::fs::File::open(src).with_context(|| src.display().to_string())?;
        let mut w = create_dst_nofollow(dst)?;
        std::io::copy(&mut r, &mut w).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
        Ok(1)
    } else {
        bail!("{}: not a file or folder", src.display())
    }
}

/// `x86sim documents --json`, MCP sim_documents: list gives `host_dir` and `entries`, add `added`, remove `removed`
#[derive(Debug, Serialize, Default, schemars::JsonSchema)]
pub struct Documents {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    /// the storage's name in the Files app (On My iPhone, On My iPad ...)
    pub storage: String,
    /// where it is on this host
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entries: Option<Vec<Entry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<Vec<Entry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<Entry>,
}

impl Documents {
    pub fn of(inst: &Instance) -> Documents {
        Documents { phone: inst.name.clone(), storage: title(inst), ..Default::default() }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Entry {
    /// the path inside the storage, composed (as typed, as Files shows it)
    pub path: String,
    pub folder: bool,
    pub bytes: u64,
    /// the file on this machine
    pub host_path: PathBuf,
}

/// Puts `src` (files or folders on this machine) into the storage, in `folder` (made if needed; "" the top). An
/// entry of the same name (in any normalization) is replaced. Returns what was added.
pub fn add(inst: &Instance, src: &[PathBuf], folder: &str) -> Result<Vec<Entry>> {
    let base = storage(inst)?;
    add_in(&base, src, folder)
}

fn add_in(base: &Path, src: &[PathBuf], folder: &str) -> Result<Vec<Entry>> {
    anyhow::ensure!(!src.is_empty(), "documents add: give one or more files or folders");
    let dir = resolve(base, folder)?;
    create_dir_no_symlinks(base, &dir)?;
    let mut out = vec![];
    for s in src {
        let name = s.file_name().with_context(|| format!("{}: no file name", s.display()))?;
        if let Some(old) = existing(&dir, &name.to_string_lossy()) {
            let om = std::fs::symlink_metadata(&old)?;
            anyhow::ensure!(!om.file_type().is_symlink(), "refusing to replace symbolic link inside storage: {}", old.display());
            if om.file_type().is_dir() {
                remove_dir_no_symlinks(&old)?;
            } else {
                std::fs::remove_file(&old)?;
            }
        }
        let dst = dir.join(name);
        copy_tree(s, &dst)?;
        out.push(entry(base, &dst));
    }
    Ok(out)
}

fn entry(base: &Path, p: &Path) -> Entry {
    let m = std::fs::symlink_metadata(p).ok();
    let folder = m.as_ref().is_some_and(|m| m.file_type().is_dir());
    let bytes = if folder { 0 } else { m.map(|m| m.len()).unwrap_or(0) };
    Entry { path: nfc(&p.strip_prefix(base).unwrap_or(p).to_string_lossy()), folder, bytes, host_path: p.to_path_buf() }
}

/// What the storage holds under `folder` ("" the top), every level down; Files' hidden files (".Trash", ".DS_Store",
/// names starting with ".") and guest-planted symbolic links are left out.
pub fn list(inst: &Instance, folder: &str) -> Result<(PathBuf, Vec<Entry>)> {
    let base = storage(inst)?;
    let out = list_in(&base, folder).with_context(|| format!("{}: listing {folder:?} in {}", inst.name, title(inst)))?;
    Ok((base, out))
}

fn list_in(base: &Path, folder: &str) -> Result<Vec<Entry>> {
    let top = resolve(base, folder)?;
    let tm = std::fs::symlink_metadata(&top).with_context(|| format!("no folder {folder:?}"))?;
    anyhow::ensure!(tm.file_type().is_dir() && !tm.file_type().is_symlink(), "no folder {folder:?}");
    let mut out = vec![];
    let mut stack = vec![top];
    while let Some(d) = stack.pop() {
        let mut es: Vec<_> = std::fs::read_dir(&d)?.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).collect();
        es.sort_by_key(|e| nfc(&e.file_name().to_string_lossy()).to_lowercase());
        for e in es.into_iter().rev() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(e.path());
            }
            out.push(entry(base, &e.path()));
        }
    }
    out.sort_by_key(|e| e.path.to_lowercase());
    Ok(out)
}

/// Removes `path` (a file or folder in the storage, named in any normalization). Returns what was removed.
pub fn remove(inst: &Instance, path: &str) -> Result<Entry> {
    let base = storage(inst)?;
    remove_in(&base, path).with_context(|| format!("{}: removing {path:?} in {}", inst.name, title(inst)))
}

fn remove_in(base: &Path, path: &str) -> Result<Entry> {
    anyhow::ensure!(!rel(path)?.as_os_str().is_empty(), "documents remove: name a file or folder (not the whole storage)");
    let p = resolve(base, path)?;
    let meta = p.symlink_metadata().with_context(|| format!("no {path:?}"))?;
    anyhow::ensure!(!meta.file_type().is_symlink(), "refusing to follow symbolic link inside storage: {path:?}");
    let e = entry(base, &p);
    if meta.file_type().is_dir() {
        remove_dir_no_symlinks(&p)?;
    } else {
        std::fs::remove_file(&p)?;
    }
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_kept_and_matched_in_any_form() {
        let d = crate::aot::scratch().join(format!("documents-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // a folder named composed with a file named decomposed in it
        let src = d.join("src/Caf\u{e9} M\u{fc}ller");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("re\u{301}sume\u{301}.txt"), b"hi").unwrap();
        let base = d.join("store");
        std::fs::create_dir_all(&base).unwrap();
        let dst = base.join("Caf\u{e9} M\u{fc}ller");
        assert_eq!(copy_tree(&src, &dst).unwrap(), 1);
        let file = base.join("Caf\u{e9} M\u{fc}ller/re\u{301}sume\u{301}.txt");
        assert!(file.is_file());
        // found by the other form of each name
        assert_eq!(resolve(&base, "Cafe\u{301} Mu\u{308}ller/r\u{e9}sum\u{e9}.txt").unwrap(), file);
        assert_eq!(entry(&base, &file).path, "Caf\u{e9} M\u{fc}ller/r\u{e9}sum\u{e9}.txt");
        // not there: as given
        assert_eq!(resolve(&base, "new/x").unwrap(), base.join("new/x"));
        assert!(rel("../x").is_err() && rel("/etc/x").is_ok_and(|p| p == Path::new("etc/x")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn guest_symlinks_cannot_escape_storage_on_add_list_or_remove() {
        let d = std::env::temp_dir().join(format!("documents-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let base = d.join("storage");
        let outside = d.join("host_secret_dir");
        let payload = d.join("payload.txt");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"keep-me").unwrap();
        std::fs::write(&payload, b"pwned").unwrap();

        // Guest plants a directory symlink and a file symlink inside File Provider Storage
        std::os::unix::fs::symlink(&outside, base.join("esc_dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), base.join("payload.txt")).unwrap();
        std::fs::create_dir_all(base.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("nested/link")).unwrap();

        // resolve refuses every symlink component (intermediate and leaf)
        assert!(resolve(&base, "esc_dir").is_err());
        assert!(resolve(&base, "esc_dir/new.txt").is_err());
        assert!(resolve(&base, "nested/link/new.txt").is_err());
        assert!(resolve(&base, "payload.txt").is_err());

        // add refuses writing through a folder symlink or overwriting a file symlink
        assert!(add_in(&base, std::slice::from_ref(&payload), "esc_dir").is_err());
        assert!(add_in(&base, std::slice::from_ref(&payload), "nested/link").is_err());
        assert!(add_in(&base, std::slice::from_ref(&payload), "").is_err());
        assert_eq!(std::fs::read(outside.join("secret.txt")).unwrap(), b"keep-me");
        assert!(!outside.join("payload.txt").exists());

        // list refuses traversing a symlink folder and skips symlink entries without disclosing host files
        assert!(list_in(&base, "esc_dir").is_err());
        let listed = list_in(&base, "").unwrap();
        assert!(!listed.iter().any(|e| e.path.contains("esc_dir") || e.path.contains("secret.txt") || e.path.contains("payload.txt")), "{listed:?}");

        // remove refuses symlink directory/file and leaves host outside files intact
        assert!(remove_in(&base, "esc_dir").is_err());
        assert!(remove_in(&base, "payload.txt").is_err());
        assert!(remove_in(&base, "nested/link").is_err());
        assert_eq!(std::fs::read(outside.join("secret.txt")).unwrap(), b"keep-me");

        // removing a real dir containing a guest symlink unlinks the symlink without deleting the target
        assert!(remove_in(&base, "nested").is_ok());
        assert_eq!(std::fs::read(outside.join("secret.txt")).unwrap(), b"keep-me");

        let _ = std::fs::remove_dir_all(&d);
    }
}
