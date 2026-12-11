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
    for e in std::fs::read_dir(&root).ok()?.flatten() {
        let meta = e.path().join(".com.apple.mobile_container_manager.metadata.plist");
        let Ok(b) = std::fs::read(&meta) else { continue };
        // XML or binary plist: the identifier's bytes are in it either way (ASCII)
        if b.windows(GROUP.len()).any(|w| w == GROUP.as_bytes()) {
            return Some(e.path());
        }
    }
    None
}

/// The storage folder. Not made yet (a fresh device whose Files never ran): on a running device Files is opened once
/// so that it is made, then sent back home; an off device gets an error saying so.
pub fn storage(inst: &Instance) -> Result<PathBuf> {
    if let Some(g) = group_dir(inst) {
        let d = g.join("File Provider Storage");
        std::fs::create_dir_all(&d).with_context(|| d.display().to_string())?;
        return Ok(d);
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
            let d = g.join("File Provider Storage");
            std::fs::create_dir_all(&d)?;
            return Ok(d);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("{}: Files ran but its storage ({GROUP}) did not appear in 30 s", inst.name)
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// A relative path inside the storage: no "..", no absolute part
fn rel(p: &str) -> Result<PathBuf> {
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

/// The entry of `dir` named `name` in whatever normalization it was written (an older copy written composed)
fn existing(dir: &Path, name: &str) -> Option<PathBuf> {
    let want = nfc(name);
    std::fs::read_dir(dir).ok()?.flatten().find(|e| nfc(&e.file_name().to_string_lossy()) == want).map(|e| e.path())
}

/// `p` inside the storage, each component found as it is on disk (any normalization), else as given
fn resolve(base: &Path, p: &str) -> Result<PathBuf> {
    let mut cur = base.to_path_buf();
    for c in rel(p)?.components() {
        let n = c.as_os_str().to_string_lossy().into_owned();
        cur = existing(&cur, &n).unwrap_or_else(|| cur.join(&n));
    }
    Ok(cur)
}

/// A copy of `src` (a file or a folder) at `dst`. A symbolic link is copied as what it points at (a link would lead
/// Files out of the device).
fn copy_tree(src: &Path, dst: &Path) -> Result<u64> {
    let m = std::fs::symlink_metadata(src).with_context(|| src.display().to_string())?;
    if m.file_type().is_symlink() {
        let to = std::fs::canonicalize(src).with_context(|| src.display().to_string())?;
        return copy_tree(&to, dst);
    }
    if m.is_dir() {
        std::fs::create_dir_all(dst)?;
        let mut n = 0;
        for e in std::fs::read_dir(src)?.flatten() {
            n += copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(n)
    } else if m.is_file() {
        std::fs::copy(src, dst).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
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
    anyhow::ensure!(!src.is_empty(), "documents add: give one or more files or folders");
    let base = storage(inst)?;
    let dir = resolve(&base, folder)?;
    std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    let mut out = vec![];
    for s in src {
        let name = s.file_name().with_context(|| format!("{}: no file name", s.display()))?;
        if let Some(old) = existing(&dir, &name.to_string_lossy()) {
            if old.is_dir() { std::fs::remove_dir_all(&old)? } else { std::fs::remove_file(&old)? }
        }
        let dst = dir.join(name);
        copy_tree(s, &dst)?;
        out.push(entry(&base, &dst));
    }
    Ok(out)
}

fn entry(base: &Path, p: &Path) -> Entry {
    let m = std::fs::metadata(p).ok();
    let folder = m.as_ref().is_some_and(|m| m.is_dir());
    let bytes = if folder { 0 } else { m.map(|m| m.len()).unwrap_or(0) };
    Entry { path: nfc(&p.strip_prefix(base).unwrap_or(p).to_string_lossy()), folder, bytes, host_path: p.to_path_buf() }
}

/// What the storage holds under `folder` ("" the top), every level down; Files' hidden files (".Trash", ".DS_Store",
/// names starting with ".") left out
pub fn list(inst: &Instance, folder: &str) -> Result<(PathBuf, Vec<Entry>)> {
    let base = storage(inst)?;
    let top = resolve(&base, folder)?;
    anyhow::ensure!(top.is_dir(), "{}: no folder {folder:?} in {}", inst.name, title(inst));
    let mut out = vec![];
    let mut stack = vec![top];
    while let Some(d) = stack.pop() {
        let mut es: Vec<_> = std::fs::read_dir(&d)?.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).collect();
        es.sort_by_key(|e| nfc(&e.file_name().to_string_lossy()).to_lowercase());
        for e in es.into_iter().rev() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            }
            out.push(entry(&base, &e.path()));
        }
    }
    out.sort_by_key(|e| e.path.to_lowercase());
    Ok((base, out))
}

/// Removes `path` (a file or folder in the storage, named in any normalization). Returns what was removed.
pub fn remove(inst: &Instance, path: &str) -> Result<Entry> {
    let base = storage(inst)?;
    anyhow::ensure!(!rel(path)?.as_os_str().is_empty(), "documents remove: name a file or folder (not the whole storage)");
    let p = resolve(&base, path)?;
    anyhow::ensure!(p.symlink_metadata().is_ok(), "{}: no {path:?} in {}", inst.name, title(inst));
    let e = entry(&base, &p);
    if p.is_dir() { std::fs::remove_dir_all(&p)? } else { std::fs::remove_file(&p)? }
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
}
