//! The Files app's "On My iPhone" (On My iPad, ...): the local File Provider storage, a folder in the device's data
//! directory (data/Containers/Shared/AppGroup/<UUID>/File Provider Storage of the app group
//! group.com.apple.FileProvider.LocalStorage, as on Apple's simulator). Documents put there show in Files and open
//! from it; `x86sim documents` and the MCP tool sim_documents add, list and remove them.
//!
//! Names are kept as given. Files lists composed (NFC) and decomposed (NFD) names alike and opens both (checked on
//! iOS 27.2: a decomposed name's label comes back decomposed, which label matching folds, ax::canon); a name given
//! here finds an entry written in either form.
//!
//! All traversals inside the device container use `dirfd`-relative Unix syscalls (`openat(..., O_DIRECTORY | O_NOFOLLOW)`,
//! `fstatat(..., AT_SYMLINK_NOFOLLOW)`, `mkdirat`, `unlinkat`) so a concurrent guest app cannot swap an intermediate
//! directory or file for a symlink to escape onto the host filesystem.
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use crate::instance::Instance;

const GROUP: &str = "group.com.apple.FileProvider.LocalStorage";
const FILES_APP: &str = "com.apple.DocumentsApp";

fn is_symlink_mode(m: libc::mode_t) -> bool {
    (m & libc::S_IFMT) == libc::S_IFLNK
}

fn is_dir_mode(m: libc::mode_t) -> bool {
    (m & libc::S_IFMT) == libc::S_IFDIR
}

fn cstr_component(name: &OsStr) -> Result<CString> {
    let b = name.as_bytes();
    anyhow::ensure!(
        !b.is_empty() && b != b"." && b != b".." && !b.contains(&b'/') && !b.contains(&0),
        "invalid storage path component {:?}",
        name
    );
    CString::new(b).context("invalid storage path component")
}

fn open_dir_nofollow(path: &Path) -> Result<OwnedFd> {
    let c = CString::new(path.as_os_str().as_bytes()).with_context(|| path.display().to_string())?;
    // SAFETY: c is a valid NUL-terminated path string
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| path.display().to_string());
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn dup_dir_fd(dir: &OwnedFd) -> std::io::Result<OwnedFd> {
    // SAFETY: static NUL-terminated "." relative to an open directory fd
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            b".\0".as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_subdir_at(parent: &OwnedFd, name: &OsStr) -> std::io::Result<OwnedFd> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c is a valid single-component NUL-terminated name relative to parent
    let fd = unsafe { libc::openat(parent.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstatat_nofollow(dir: &OwnedFd, name: &OsStr) -> std::io::Result<libc::stat> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is NUL-terminated and st is a valid out-parameter
    if unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

struct DirGuard(*mut libc::DIR);
impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: self.0 is a live DIR* obtained from fdopendir
        unsafe { libc::closedir(self.0) };
    }
}

fn read_dir_entries_at(dir: &OwnedFd) -> std::io::Result<Vec<(OsString, libc::stat)>> {
    let raw = dup_dir_fd(dir)?.into_raw_fd();
    // SAFETY: raw is a fresh O_DIRECTORY fd transferred to fdopendir
    let dp = unsafe { libc::fdopendir(raw) };
    if dp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed so raw is still owned by us
        unsafe { libc::close(raw) };
        return Err(err);
    }
    let _guard = DirGuard(dp);
    let mut out = vec![];
    loop {
        // SAFETY: dp is valid for the lifetime of _guard
        let ent = unsafe { libc::readdir(dp) };
        if ent.is_null() {
            break;
        }
        // SAFETY: d_name is NUL-terminated inside dirent
        let bytes = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsString::from_vec(bytes.to_vec());
        if let Ok(st) = fstatat_nofollow(dir, &name) {
            out.push((name, st));
        }
    }
    Ok(out)
}

fn open_file_read_at(dir: &OwnedFd, name: &OsStr) -> std::io::Result<std::fs::File> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c is NUL-terminated and O_NOFOLLOW refuses symlinks atomically
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

fn open_file_write_at(dir: &OwnedFd, name: &OsStr) -> std::io::Result<std::fs::File> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c is NUL-terminated and O_NOFOLLOW refuses symlinks atomically
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd >= 0 is exclusively owned by us
    let f = unsafe { std::fs::File::from_raw_fd(fd) };
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

fn mkdir_at(dir: &OwnedFd, name: &OsStr) -> std::io::Result<()> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: c is NUL-terminated and dir is an open directory fd
    if unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o755) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn unlink_at(dir: &OwnedFd, name: &OsStr, is_dir: bool) -> std::io::Result<()> {
    let c = cstr_component(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: c is NUL-terminated and dir is an open directory fd
    if unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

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
/// anything asks for it: Files, or an app's document picker). Walks `data`, `Containers`, `Shared`, `AppGroup`,
/// and `<UUID>` via `openat(..., O_DIRECTORY | O_NOFOLLOW)` so no ancestor can be swapped for a symlink.
fn group_dir_in(dev_dir: &Path) -> Option<(OwnedFd, PathBuf)> {
    let mut cur_fd = open_dir_nofollow(dev_dir).ok()?;
    let mut cur_path = dev_dir.to_path_buf();
    for comp in ["data", "Containers", "Shared", "AppGroup"] {
        cur_fd = open_subdir_at(&cur_fd, OsStr::new(comp)).ok()?;
        cur_path.push(comp);
    }
    for (name, st) in read_dir_entries_at(&cur_fd).ok()? {
        if !is_dir_mode(st.st_mode) {
            continue;
        }
        let Ok(uuid_fd) = open_subdir_at(&cur_fd, &name) else { continue };
        let Ok(f) = open_file_read_at(&uuid_fd, OsStr::new(".com.apple.mobile_container_manager.metadata.plist")) else {
            continue;
        };
        let mut b = Vec::new();
        if f.take(1024 * 1024).read_to_end(&mut b).is_err() {
            continue;
        }
        // XML or binary plist: the identifier's bytes are in it either way (ASCII)
        if b.windows(GROUP.len()).any(|w| w == GROUP.as_bytes()) {
            return Some((uuid_fd, cur_path.join(&name)));
        }
    }
    None
}

fn ensure_real_storage_dir_at(group_fd: &OwnedFd, group_path: &Path) -> Result<(OwnedFd, PathBuf)> {
    let name = OsStr::new("File Provider Storage");
    let d = group_path.join(name);
    match open_subdir_at(group_fd, name) {
        Ok(fd) => Ok((fd, d)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            mkdir_at(group_fd, name).with_context(|| d.display().to_string())?;
            let fd = open_subdir_at(group_fd, name).with_context(|| format!("refusing to follow symbolic link at {}", d.display()))?;
            Ok((fd, d))
        }
        Err(e) => Err(e).with_context(|| format!("refusing to follow symbolic link at {}", d.display())),
    }
}

fn storage_fd(inst: &Instance) -> Result<(OwnedFd, PathBuf)> {
    if let Some((g_fd, g_path)) = group_dir_in(&inst.dir) {
        return ensure_real_storage_dir_at(&g_fd, &g_path);
    }
    let running = crate::instance::summaries_unprobed(0).into_iter().any(|s| s.id == inst.id && s.state == "running");
    if !running {
        bail!("{} has no {} storage yet: it is made the first time Files runs (start the device; this opens Files once)", inst.name, title(inst));
    }
    crate::apps::launch(inst, FILES_APP, &[]).context("opening Files to make its storage")?;
    let t0 = std::time::Instant::now();
    while t0.elapsed() < std::time::Duration::from_secs(30) {
        if let Some((g_fd, g_path)) = group_dir_in(&inst.dir) {
            let _ = crate::apps::terminate(inst, FILES_APP);
            return ensure_real_storage_dir_at(&g_fd, &g_path);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("{}: Files ran but its storage ({GROUP}) did not appear in 30 s", inst.name)
}

/// The storage folder. Not made yet (a fresh device whose Files never ran): on a running device Files is opened once
/// so that it is made, then sent back home; an off device gets an error saying so.
pub fn storage(inst: &Instance) -> Result<PathBuf> {
    Ok(storage_fd(inst)?.1)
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

/// The entry of open `dir` named `name` in whatever normalization it was written (an older copy written composed).
fn existing_at(dir: &OwnedFd, name: &str) -> Result<Option<(OsString, libc::stat)>> {
    let want = nfc(name);
    for (entry_name, st) in read_dir_entries_at(dir)? {
        if nfc(&entry_name.to_string_lossy()) == want {
            return Ok(Some((entry_name, st)));
        }
    }
    Ok(None)
}

/// Walks `comps` under `base_fd` using `openat(..., O_DIRECTORY | O_NOFOLLOW)`, optionally creating missing dirs
/// via `mkdirat`. Never follows a symbolic link at any intermediate or final component.
fn walk_dirs_at(base_fd: &OwnedFd, base_path: &Path, comps: &[OsString], create: bool) -> Result<(OwnedFd, PathBuf)> {
    let mut cur_fd = dup_dir_fd(base_fd).with_context(|| base_path.display().to_string())?;
    let mut cur_path = base_path.to_path_buf();
    for comp in comps {
        let name_str = comp.to_string_lossy();
        if let Some((actual, st)) = existing_at(&cur_fd, &name_str)? {
            let next_path = cur_path.join(&actual);
            anyhow::ensure!(!is_symlink_mode(st.st_mode), "refusing to follow symbolic link inside storage: {}", next_path.display());
            anyhow::ensure!(is_dir_mode(st.st_mode), "not a directory inside storage: {}", next_path.display());
            cur_fd = open_subdir_at(&cur_fd, &actual).with_context(|| next_path.display().to_string())?;
            cur_path = next_path;
        } else {
            let next_path = cur_path.join(comp);
            if !create {
                bail!("no folder {}", next_path.display());
            }
            match mkdir_at(&cur_fd, comp) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| next_path.display().to_string()),
            }
            cur_fd = open_subdir_at(&cur_fd, comp).with_context(|| format!("refusing to follow symbolic link at {}", next_path.display()))?;
            cur_path = next_path;
        }
    }
    Ok((cur_fd, cur_path))
}

/// Removes a directory tree relative to `parent` without ever following a symbolic link.
fn remove_dir_tree_at(parent: &OwnedFd, name: &OsStr, display: &Path) -> Result<()> {
    let dir_fd = open_subdir_at(parent, name).with_context(|| format!("refusing to remove_dir through symlink {}", display.display()))?;
    for (child_name, st) in read_dir_entries_at(&dir_fd).with_context(|| display.display().to_string())? {
        let child_display = display.join(&child_name);
        if is_symlink_mode(st.st_mode) || !is_dir_mode(st.st_mode) {
            unlink_at(&dir_fd, &child_name, false).with_context(|| child_display.display().to_string())?;
        } else {
            remove_dir_tree_at(&dir_fd, &child_name, &child_display)?;
        }
    }
    drop(dir_fd);
    unlink_at(parent, name, true).with_context(|| display.display().to_string())
}

/// A copy of `src` (a file or a folder) into `dst_parent`/`dst_name`. A symbolic link in `src` is copied as what it
/// points at (a link would lead Files out of the device); destination writes strictly use `openat(..., O_NOFOLLOW)`
/// and `mkdirat` relative to `dst_parent`.
fn copy_tree_at(src: &Path, dst_parent: &OwnedFd, dst_name: &OsStr, dst_path: &Path) -> Result<u64> {
    let m = std::fs::symlink_metadata(src).with_context(|| src.display().to_string())?;
    if m.file_type().is_symlink() {
        let to = std::fs::canonicalize(src).with_context(|| src.display().to_string())?;
        return copy_tree_at(&to, dst_parent, dst_name, dst_path);
    }
    if m.is_dir() {
        match fstatat_nofollow(dst_parent, dst_name) {
            Ok(st) => anyhow::ensure!(
                is_dir_mode(st.st_mode) && !is_symlink_mode(st.st_mode),
                "refusing to copy into symlink or non-directory {}",
                dst_path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => mkdir_at(dst_parent, dst_name).with_context(|| dst_path.display().to_string())?,
            Err(e) => return Err(e).with_context(|| dst_path.display().to_string()),
        }
        let dst_dir_fd = open_subdir_at(dst_parent, dst_name).with_context(|| dst_path.display().to_string())?;
        let mut n = 0;
        for e in std::fs::read_dir(src)?.flatten() {
            let child_name = e.file_name();
            n += copy_tree_at(&e.path(), &dst_dir_fd, &child_name, &dst_path.join(&child_name))?;
        }
        Ok(n)
    } else if m.is_file() {
        let mut r = std::fs::File::open(src).with_context(|| src.display().to_string())?;
        let mut w = open_file_write_at(dst_parent, dst_name).with_context(|| dst_path.display().to_string())?;
        std::io::copy(&mut r, &mut w).with_context(|| format!("copying {} to {}", src.display(), dst_path.display()))?;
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

fn entry_from_stat(base: &Path, p: &Path, st: &libc::stat) -> Entry {
    let folder = is_dir_mode(st.st_mode);
    let bytes = if folder { 0 } else { u64::try_from(st.st_size).unwrap_or(0) };
    Entry { path: nfc(&p.strip_prefix(base).unwrap_or(p).to_string_lossy()), folder, bytes, host_path: p.to_path_buf() }
}

/// Puts `src` (files or folders on this machine) into the storage, in `folder` (made if needed; "" the top). An
/// entry of the same name (in any normalization) is replaced. Returns what was added.
pub fn add(inst: &Instance, src: &[PathBuf], folder: &str) -> Result<Vec<Entry>> {
    let (base_fd, base) = storage_fd(inst)?;
    add_in_fd(&base_fd, &base, src, folder)
}

fn add_in_fd(base_fd: &OwnedFd, base: &Path, src: &[PathBuf], folder: &str) -> Result<Vec<Entry>> {
    anyhow::ensure!(!src.is_empty(), "documents add: give one or more files or folders");
    let comps: Vec<OsString> = rel(folder)?.components().map(|c| c.as_os_str().to_os_string()).collect();
    let (dir_fd, dir_path) = walk_dirs_at(base_fd, base, &comps, true)?;
    let mut out = vec![];
    for s in src {
        let name = s.file_name().with_context(|| format!("{}: no file name", s.display()))?;
        if let Some((old_name, st)) = existing_at(&dir_fd, &name.to_string_lossy())? {
            let old_path = dir_path.join(&old_name);
            anyhow::ensure!(!is_symlink_mode(st.st_mode), "refusing to replace symbolic link inside storage: {}", old_path.display());
            if is_dir_mode(st.st_mode) {
                remove_dir_tree_at(&dir_fd, &old_name, &old_path)?;
            } else {
                unlink_at(&dir_fd, &old_name, false).with_context(|| old_path.display().to_string())?;
            }
        }
        let dst_path = dir_path.join(name);
        copy_tree_at(s, &dir_fd, name, &dst_path)?;
        let st = fstatat_nofollow(&dir_fd, name).with_context(|| dst_path.display().to_string())?;
        out.push(entry_from_stat(base, &dst_path, &st));
    }
    Ok(out)
}

/// What the storage holds under `folder` ("" the top), every level down; Files' hidden files (".Trash", ".DS_Store",
/// names starting with ".") and guest-planted symbolic links are left out.
pub fn list(inst: &Instance, folder: &str) -> Result<(PathBuf, Vec<Entry>)> {
    let (base_fd, base) = storage_fd(inst)?;
    let out = list_in_fd(&base_fd, &base, folder).with_context(|| format!("{}: listing {folder:?} in {}", inst.name, title(inst)))?;
    Ok((base, out))
}

fn list_in_fd(base_fd: &OwnedFd, base: &Path, folder: &str) -> Result<Vec<Entry>> {
    let comps: Vec<OsString> = rel(folder)?.components().map(|c| c.as_os_str().to_os_string()).collect();
    let (top_fd, top_path) = walk_dirs_at(base_fd, base, &comps, false).with_context(|| format!("no folder {folder:?}"))?;
    let mut out = vec![];
    let mut stack = vec![(top_fd, top_path)];
    while let Some((d_fd, d_path)) = stack.pop() {
        let mut es: Vec<_> = read_dir_entries_at(&d_fd)?
            .into_iter()
            .filter(|(name, _)| !name.to_string_lossy().starts_with('.'))
            .collect();
        es.sort_by_key(|(name, _)| nfc(&name.to_string_lossy()).to_lowercase());
        for (name, st) in es.into_iter().rev() {
            if is_symlink_mode(st.st_mode) {
                continue;
            }
            let p = d_path.join(&name);
            if is_dir_mode(st.st_mode) {
                let Ok(sub_fd) = open_subdir_at(&d_fd, &name) else { continue };
                stack.push((sub_fd, p.clone()));
            }
            out.push(entry_from_stat(base, &p, &st));
        }
    }
    out.sort_by_key(|e| e.path.to_lowercase());
    Ok(out)
}

/// Removes `path` (a file or folder in the storage, named in any normalization). Returns what was removed.
pub fn remove(inst: &Instance, path: &str) -> Result<Entry> {
    let (base_fd, base) = storage_fd(inst)?;
    remove_in_fd(&base_fd, &base, path).with_context(|| format!("{}: removing {path:?} in {}", inst.name, title(inst)))
}

fn remove_in_fd(base_fd: &OwnedFd, base: &Path, path: &str) -> Result<Entry> {
    let comps: Vec<OsString> = rel(path)?.components().map(|c| c.as_os_str().to_os_string()).collect();
    anyhow::ensure!(!comps.is_empty(), "documents remove: name a file or folder (not the whole storage)");
    let (parent_fd, parent_path) = walk_dirs_at(base_fd, base, &comps[..comps.len() - 1], false)?;
    let leaf = &comps[comps.len() - 1];
    let (actual, st) = existing_at(&parent_fd, &leaf.to_string_lossy())?
        .with_context(|| format!("no {path:?}"))?;
    anyhow::ensure!(!is_symlink_mode(st.st_mode), "refusing to follow symbolic link inside storage: {path:?}");
    let p = parent_path.join(&actual);
    let e = entry_from_stat(base, &p, &st);
    if is_dir_mode(st.st_mode) {
        remove_dir_tree_at(&parent_fd, &actual, &p)?;
    } else {
        unlink_at(&parent_fd, &actual, false).with_context(|| p.display().to_string())?;
    }
    Ok(e)
}

#[cfg(test)]
fn add_in(base: &Path, src: &[PathBuf], folder: &str) -> Result<Vec<Entry>> {
    let base_fd = open_dir_nofollow(base)?;
    add_in_fd(&base_fd, base, src, folder)
}

#[cfg(test)]
fn list_in(base: &Path, folder: &str) -> Result<Vec<Entry>> {
    let base_fd = open_dir_nofollow(base)?;
    list_in_fd(&base_fd, base, folder)
}

#[cfg(test)]
fn remove_in(base: &Path, path: &str) -> Result<Entry> {
    let base_fd = open_dir_nofollow(base)?;
    remove_in_fd(&base_fd, base, path)
}

/// `p` inside the storage, each existing component resolved via `openat(..., O_NOFOLLOW)` in whatever normalization
/// it has on disk, refusing any symbolic link along the way.
#[cfg(test)]
fn resolve(base: &Path, p: &str) -> Result<PathBuf> {
    let mut cur_fd = Some(open_dir_nofollow(base)?);
    let mut cur_path = base.to_path_buf();
    for c in rel(p)?.components() {
        let comp = c.as_os_str();
        if let Some(fd) = cur_fd.take() {
            if let Some((actual, st)) = existing_at(&fd, &comp.to_string_lossy())? {
                anyhow::ensure!(
                    !is_symlink_mode(st.st_mode),
                    "refusing to follow symbolic link inside storage: {}",
                    cur_path.join(&actual).display()
                );
                cur_path.push(&actual);
                if is_dir_mode(st.st_mode) {
                    cur_fd = Some(open_subdir_at(&fd, &actual)?);
                }
            } else {
                cur_path.push(comp);
            }
        } else {
            cur_path.push(comp);
        }
    }
    Ok(cur_path)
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
        let added = add_in(&base, std::slice::from_ref(&src), "").unwrap();
        assert_eq!(added.len(), 1);
        let file = base.join("Caf\u{e9} M\u{fc}ller/re\u{301}sume\u{301}.txt");
        assert!(file.is_file());
        // found by the other form of each name
        assert_eq!(resolve(&base, "Cafe\u{301} Mu\u{308}ller/r\u{e9}sum\u{e9}.txt").unwrap(), file);
        let listed = list_in(&base, "").unwrap();
        assert!(listed.iter().any(|e| e.path == "Caf\u{e9} M\u{fc}ller/r\u{e9}sum\u{e9}.txt" && e.bytes == 2 && !e.folder));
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

    #[test]
    fn group_dir_rejects_symlinked_ancestors_and_nested_openat_ops() {
        let d = std::env::temp_dir().join(format!("documents-ancestor-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dev = d.join("dev");
        let uuid = dev.join("data/Containers/Shared/AppGroup/1111-2222");
        std::fs::create_dir_all(&uuid).unwrap();
        std::fs::write(uuid.join(".com.apple.mobile_container_manager.metadata.plist"), GROUP).unwrap();

        // Real ancestor chain succeeds and nested openat add/list/remove work cleanly
        let (g_fd, g_path) = group_dir_in(&dev).expect("real ancestor chain should succeed");
        let (s_fd, s_path) = ensure_real_storage_dir_at(&g_fd, &g_path).unwrap();
        let src = d.join("hello.txt");
        std::fs::write(&src, b"abc").unwrap();
        let added = add_in_fd(&s_fd, &s_path, std::slice::from_ref(&src), "deep/sub").unwrap();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].path, "deep/sub/hello.txt");
        let listed = list_in_fd(&s_fd, &s_path, "deep").unwrap();
        assert!(listed.iter().any(|e| e.path == "deep/sub/hello.txt" && e.bytes == 3));
        assert!(remove_in_fd(&s_fd, &s_path, "deep").is_ok());
        assert!(list_in_fd(&s_fd, &s_path, "").unwrap().is_empty());

        // Symlinked File Provider Storage is rejected
        std::fs::remove_dir_all(&s_path).unwrap();
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &s_path).unwrap();
        assert!(ensure_real_storage_dir_at(&g_fd, &g_path).is_err());
        std::fs::remove_file(&s_path).unwrap();

        // Symlinked data/Containers/Shared is rejected by group_dir_in
        let fake_shared = d.join("fake_shared");
        std::fs::create_dir_all(fake_shared.join("AppGroup/3333")).unwrap();
        std::fs::write(fake_shared.join("AppGroup/3333/.com.apple.mobile_container_manager.metadata.plist"), GROUP).unwrap();
        let dev_shared_link = d.join("dev_shared_link");
        std::fs::create_dir_all(dev_shared_link.join("data/Containers")).unwrap();
        std::os::unix::fs::symlink(&fake_shared, dev_shared_link.join("data/Containers/Shared")).unwrap();
        assert!(group_dir_in(&dev_shared_link).is_none());

        // Symlinked data/Containers is rejected by group_dir_in
        let fake_containers = d.join("fake_containers");
        std::fs::create_dir_all(fake_containers.join("Shared/AppGroup/4444")).unwrap();
        std::fs::write(fake_containers.join("Shared/AppGroup/4444/.com.apple.mobile_container_manager.metadata.plist"), GROUP).unwrap();
        let dev_cont_link = d.join("dev_cont_link");
        std::fs::create_dir_all(dev_cont_link.join("data")).unwrap();
        std::os::unix::fs::symlink(&fake_containers, dev_cont_link.join("data/Containers")).unwrap();
        assert!(group_dir_in(&dev_cont_link).is_none());

        // Symlinked metadata plist inside UUID dir is rejected by group_dir_in
        let dev_meta_link = d.join("dev_meta_link");
        let uuid_meta = dev_meta_link.join("data/Containers/Shared/AppGroup/5555");
        std::fs::create_dir_all(&uuid_meta).unwrap();
        let real_meta = d.join("real_meta.plist");
        std::fs::write(&real_meta, GROUP).unwrap();
        std::os::unix::fs::symlink(&real_meta, uuid_meta.join(".com.apple.mobile_container_manager.metadata.plist")).unwrap();
        assert!(group_dir_in(&dev_meta_link).is_none());

        let _ = std::fs::remove_dir_all(&d);
    }
}
