//! Windows NT platform helpers (x86_64 and aarch64).
//!
//! Includes Win32 file locking, PE64 executable lookup, symlink/junction/copy
//! materialization for non-Developer-Mode workstations, and the Fix #3 MSYS2
//! shadow `posix-root` manager for unmodified Xcode `/bin/sh` Run Script phases.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXE_SUFFIX: &str = ".exe";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

pub fn ignore_sigpipe() {}

pub fn name_process(_name: &str) {}

pub fn current_tid() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    // SAFETY: plain Win32 thread ID query.
    unsafe { GetCurrentThreadId() as u64 }
}

/// Spawns `cmd` synchronously and returns its exit code (Windows equivalent of `exec`).
pub fn exec_replace(cmd: &mut Command) -> Result<i32> {
    let status = cmd
        .status()
        .with_context(|| format!("{}", cmd.get_program().to_string_lossy()))?;
    Ok(status.code().unwrap_or(1))
}

pub fn is_executable(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    if path.extension().is_none() {
        for ext in ["exe", "cmd", "bat", "com"] {
            if path.with_extension(ext).is_file() {
                return true;
            }
        }
    }
    false
}

pub fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Creates a symlink on Windows (directory or file), falling back to a **copy** (never a
/// hard link) if unprivileged symlink creation fails (non-Developer-Mode Windows 10/11 PCs).
/// Hard-linking is never used because a subsequent write/truncate on `dst` would mutate `src`.
pub fn symlink_auto(src: &Path, dst: &Path) -> std::io::Result<()> {
    let is_dir = if src.is_absolute() {
        src.is_dir()
    } else {
        dst.parent().map(|p| p.join(src).is_dir()).unwrap_or(false)
    };
    let res = if is_dir {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    };
    if res.is_ok() {
        return Ok(());
    }
    let resolved = if src.is_absolute() {
        src.to_path_buf()
    } else {
        dst.parent().unwrap_or_else(|| Path::new(".")).join(src)
    };
    if is_dir {
        copy_dir_recursive(&resolved, dst)
    } else {
        std::fs::copy(&resolved, dst).map(|_| ())
    }
}

/// Archive-safe symlink creation on Windows: `target` must already be validated to resolve strictly
/// inside `root` (`safepath::validate_symlink_target`). Canonicalizes both `dst.parent()` AND
/// `dst.parent().join(target)` against `root.canonicalize()` BEFORE creating a symlink OR falling
/// back to a copy (when Developer Mode is OFF) — never hard-linking and never escaping `root` even
/// through pre-existing intermediate symlinks.
pub fn symlink_archive_confined(root: &Path, target: &Path, dst: &Path) -> std::io::Result<()> {
    let canon_root = std::fs::canonicalize(root)?;
    let dst_parent = dst.parent().unwrap_or(root);
    let canon_parent = std::fs::canonicalize(dst_parent)?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing archive symlink with parent outside root: {}", canon_parent.display()),
        ));
    }
    let joined_target = dst_parent.join(target);
    let canon_src = std::fs::canonicalize(&joined_target)?;
    if !canon_src.starts_with(&canon_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing archive symlink outside root: {}", canon_src.display()),
        ));
    }
    let meta = std::fs::symlink_metadata(&canon_src)?;
    if is_reparse_or_symlink(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing archive symlink through reparse point: {}", canon_src.display()),
        ));
    }
    let is_dir = meta.is_dir();
    let res = if is_dir {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    };
    if res.is_ok() {
        return Ok(());
    }
    if is_dir {
        copy_dir_recursive(&canon_src, dst)
    } else if meta.is_file() {
        std::fs::copy(&canon_src, dst).map(|_| ())
    } else {
        Ok(())
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let s = entry.path();
        let meta = std::fs::symlink_metadata(&s)?;
        if is_reparse_or_symlink(&meta) {
            continue;
        }
        let d = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else if meta.is_file() {
            std::fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

pub fn home_dir() -> PathBuf {
    for var in ["USERPROFILE", "HOME"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            return PathBuf::from(v);
        }
    }
    PathBuf::from("C:\\")
}

pub fn xdg_dir(var: &str, fallback_rel: &str) -> PathBuf {
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(local).join("darwinkit");
        match var {
            "XDG_DATA_HOME" => return base.join("data"),
            "XDG_CACHE_HOME" => return base.join("cache"),
            "XDG_CONFIG_HOME" => {
                // Match SwiftPM's default ~/.config/swiftpm when already populated.
                let legacy = home_dir().join(".config");
                if legacy.join("swiftpm/swift-sdks").is_dir() {
                    return legacy;
                }
                return base.join("config");
            }
            _ => {}
        }
    }
    home_dir().join(fallback_rel)
}

pub fn lock_file_exclusive(file: &File, nonblocking: bool) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_bytes_low: u32,
            n_bytes_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    let flags = if nonblocking {
        LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
    } else {
        LOCKFILE_EXCLUSIVE_LOCK
    };
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
    if ok != 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if nonblocking && err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        return Ok(false);
    }
    Err(err)
}

pub fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn UnlockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_reserved: u32,
            n_bytes_low: u32,
            n_bytes_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    unsafe {
        UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
    }
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let probe = |candidate: PathBuf| -> Option<PathBuf> {
        if candidate.is_file() {
            return Some(candidate);
        }
        if candidate.extension().is_none() {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = candidate.with_extension(ext);
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
        None
    };
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return probe(PathBuf::from(name));
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if let Some(found) = probe(dir.join(name)) {
            return Some(found);
        }
    }
    None
}

pub fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

/// Locates `darwinkit-shim.exe` next to the current `x86sim.exe` or via `DARWINKIT_SHIM_EXE`.
pub fn find_shim_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_SHIM_EXE").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(cur) = crate::canonical_current_exe() {
        let sib = cur.with_file_name("darwinkit-shim.exe");
        if sib.is_file() {
            return Some(sib);
        }
    }
    find_on_path("darwinkit-shim.exe")
}

/// Writes a PE64 tool shim `<dir>\<file>.exe` + `<dir>\<file>.shim` invoking `<x86sim> tool <tool_name>`.
/// Falls back to a `.cmd` wrapper only when `darwinkit-shim.exe` is unavailable (e.g., unit tests).
pub fn write_pe_tool_shim(dir: &Path, file: &str, x86sim_exe: &Path, tool_name: &str) -> Result<bool> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let stem = file.strip_suffix(".exe").unwrap_or(file);
    let sidecar = dir.join(format!("{stem}.shim"));
    let body = format!(
        "mode=passthrough\ntarget={}\narg=tool\narg={tool_name}\n",
        x86sim_exe.display()
    );
    if let Some(shim_src) = find_shim_exe() {
        let exe_dst = dir.join(format!("{stem}.exe"));
        let sidecar_same = std::fs::read_to_string(&sidecar).is_ok_and(|s| s == body);
        let exe_same = match (std::fs::metadata(&shim_src), std::fs::metadata(&exe_dst)) {
            (Ok(sm), Ok(dm)) => {
                sm.len() == dm.len() && sm.modified().ok() == dm.modified().ok()
            }
            _ => false,
        };
        if sidecar_same && exe_same {
            return Ok(false);
        }
        std::fs::write(&sidecar, &body).with_context(|| format!("writing {}", sidecar.display()))?;
        std::fs::copy(&shim_src, &exe_dst)
            .with_context(|| format!("copying {} -> {}", shim_src.display(), exe_dst.display()))?;
        return Ok(true);
    }
    // Unit-test / dev fallback when darwinkit-shim.exe isn't staged next to the test binary.
    let cmd_dst = dir.join(format!("{stem}.cmd"));
    let cmd_body = format!("@echo off\r\n\"{}\" tool {tool_name} %*\r\n", x86sim_exe.display());
    if std::fs::read_to_string(&cmd_dst).is_ok_and(|s| s == cmd_body) {
        return Ok(false);
    }
    std::fs::write(&cmd_dst, &cmd_body).with_context(|| format!("writing {}", cmd_dst.display()))?;
    Ok(true)
}

/// Fix #3: Per-user shadow MSYS2 `posix-root` providing real `/bin/sh`, `/usr/bin/plutil`,
/// and `/usr/libexec/PlistBuddy` without ever modifying `C:\Program Files\Git`.
#[derive(Debug, Clone)]
pub struct PosixRoot {
    pub root: PathBuf,
    pub bash_exe: PathBuf,
    pub usr_bin: PathBuf,
    pub libexec_dir: PathBuf,
}

fn find_git_usr_bin() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("DARWINKIT_GIT_USR_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.join("msys-2.0.dll").is_file() && p.join("bash.exe").is_file() {
            return Some(p);
        }
    }
    let candidates = [
        PathBuf::from(r"C:\Program Files\Git\usr\bin"),
        PathBuf::from(r"C:\Program Files (x86)\Git\usr\bin"),
        xdg_dir("XDG_DATA_HOME", ".local/share").join("toolchains/git/usr/bin"),
    ];
    for c in candidates {
        if c.join("msys-2.0.dll").is_file() && c.join("bash.exe").is_file() {
            return Some(c);
        }
    }
    if let Some(git) = find_on_path("git.exe") {
        // Usually <GitRoot>\cmd\git.exe or <GitRoot>\mingw64\bin\git.exe -> <GitRoot>\usr\bin
        for anc in git.ancestors().skip(1).take(3) {
            let ub = anc.join("usr/bin");
            if ub.join("msys-2.0.dll").is_file() && ub.join("bash.exe").is_file() {
                return Some(ub);
            }
        }
    }
    None
}

fn escape_fstab_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "\\040")
}

/// Canonical path for the per-user MSYS2 shadow `posix-root` (`<DARWINKIT_HOME>\posix-root`).
pub fn posix_root_dir() -> PathBuf {
    crate::sim_backend::workstation::darwinkit_home().join("posix-root")
}

/// Returns true only when `posix-root` is genuinely populated with bash, msys-2.0.dll,
/// plutil, PlistBuddy, and etc/fstab.
pub fn posix_root_is_populated() -> bool {
    let root = posix_root_dir();
    let usr_bin = root.join("usr").join("bin");
    let libexec = root.join("shims-libexec");
    usr_bin.join("bash.exe").is_file()
        && usr_bin.join("msys-2.0.dll").is_file()
        && (usr_bin.join("plutil.exe").is_file() || usr_bin.join("plutil.cmd").is_file())
        && (libexec.join("PlistBuddy.exe").is_file() || libexec.join("PlistBuddy.cmd").is_file())
        && root.join("etc").join("fstab").is_file()
}

/// Ensures the user-local MSYS2 shadow root exists and exposes real `/usr/bin/plutil`
/// and `/usr/libexec/PlistBuddy` (mounted via `etc/fstab`).
pub fn ensure_posix_root(x86sim_exe: &Path) -> Result<PosixRoot> {
    let Some(git_usr_bin) = find_git_usr_bin() else {
        bail!("Git for Windows (msys-2.0.dll + bash.exe) was not found; install Git for Windows or run `darwinkit setup --ios`");
    };
    let root = posix_root_dir();
    let usr_bin = root.join("usr").join("bin");
    let usr_libexec_mnt = root.join("usr").join("libexec");
    let etc_dir = root.join("etc");
    let tmp_dir = root.join("tmp");
    let libexec_dir = root.join("shims-libexec");
    std::fs::create_dir_all(&usr_bin)?;
    std::fs::create_dir_all(&usr_libexec_mnt)?;
    std::fs::create_dir_all(&etc_dir)?;
    std::fs::create_dir_all(&tmp_dir)?;
    std::fs::create_dir_all(&libexec_dir)?;

    // Copy msys-2.0.dll, immediate MSYS runtime DLLs, bash.exe, and sh.exe physically
    // into posix-root\usr\bin so Windows never resolves a symlink back to C:\Program Files\Git\usr\bin
    // (which would load Git's msys-2.0.dll instead of ours and trigger cygheap mismatch / exit 127).
    let copy_if_stale = |src: &Path, dst: &Path| -> Result<()> {
        let need = match (std::fs::metadata(src), std::fs::symlink_metadata(dst)) {
            (Ok(sm), Ok(dm)) => dm.file_type().is_symlink() || sm.len() != dm.len(),
            _ => true,
        };
        if need {
            let _ = std::fs::remove_file(dst);
            std::fs::copy(src, dst)
                .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
        }
        Ok(())
    };
    copy_if_stale(&git_usr_bin.join("msys-2.0.dll"), &usr_bin.join("msys-2.0.dll"))?;
    for core_name in ["bash.exe", "sh.exe"] {
        let src = git_usr_bin.join(core_name);
        if src.is_file() {
            copy_if_stale(&src, &usr_bin.join(core_name))?;
        }
    }

    // Populate Git's usr/bin utilities (sed, awk, grep, coreutils, DLLs) via
    // local copy for msys-*.dll and symlink (with hardlink/copy fallback) for utilities.
    let marker = root.join(".git-usr-bin-source-v2");
    let msys_stamp = std::fs::metadata(git_usr_bin.join("msys-2.0.dll"))
        .ok()
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{mt}", m.len())
        })
        .unwrap_or_default();
    let src_tag = format!("{}|{}", git_usr_bin.to_string_lossy(), msys_stamp);
    let need_populate = std::fs::read_to_string(&marker).ok().as_deref() != Some(src_tag.as_str())
        || !usr_bin.join("sed.exe").exists();
    if need_populate {
        for entry in std::fs::read_dir(&git_usr_bin)?.flatten() {
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "msys-2.0.dll" | "bash.exe" | "sh.exe" | "plutil.exe" | "plutil"
            ) {
                continue;
            }
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let dst = usr_bin.join(&name);
            if lower.ends_with(".dll") {
                let _ = copy_if_stale(&src, &dst);
                continue;
            }
            if dst.symlink_metadata().is_ok() {
                continue;
            }
            let _ = symlink_auto(&src, &dst);
        }
        let _ = std::fs::write(&marker, src_tag.as_bytes());
    }

    // Write native PE64 shims for /usr/bin/{plutil,xcrun,xcodebuild,xcode-select} and /usr/libexec/PlistBuddy.
    for tool in ["plutil", "xcrun", "xcodebuild", "xcode-select", "ditto"] {
        write_pe_tool_shim(&usr_bin, tool, x86sim_exe, tool)?;
    }
    write_pe_tool_shim(&libexec_dir, "PlistBuddy", x86sim_exe, "PlistBuddy")?;

    let fstab_path = etc_dir.join("fstab");
    let fstab = format!(
        "none / cygdrive binary,posix=0,noacl,user 0 0\n\
         {} /usr/libexec ntfs binary,noacl 0 0\n",
        escape_fstab_path(&libexec_dir)
    );
    if std::fs::read_to_string(&fstab_path).ok().as_deref() != Some(fstab.as_str()) {
        std::fs::write(&fstab_path, fstab.as_bytes())?;
    }

    Ok(PosixRoot {
        root,
        bash_exe: usr_bin.join("bash.exe"),
        usr_bin,
        libexec_dir,
    })
}

/// Converts a Windows path (`D:\foo\bar`, `\\?\C:\foo\bar`, or `\\?\UNC\server\share\dir`)
/// to an MSYS2 POSIX path (`/d/foo/bar`, `/c/foo/bar`, or `//server/share/dir`) for sourcing
/// inside MSYS2 bash.
pub fn to_msys_path(p: &str) -> String {
    let stripped: std::borrow::Cow<'_, str> = if let Some(unc) = p
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| p.strip_prefix(r"\\?\unc\"))
        .or_else(|| p.strip_prefix("//?/UNC/"))
        .or_else(|| p.strip_prefix("//?/unc/"))
    {
        std::borrow::Cow::Owned(format!("//{unc}"))
    } else if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix("//?/")) {
        std::borrow::Cow::Borrowed(rest)
    } else {
        std::borrow::Cow::Borrowed(p)
    };
    let s = stripped.replace('\\', "/");
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = s[2..].trim_start_matches('/');
        if rest.is_empty() {
            format!("/{drive}")
        } else {
            format!("/{drive}/{rest}")
        }
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlink_archive_confined_never_hardlinks_or_escapes_root() {
        let base = std::env::temp_dir().join(format!("x86sim-win-sec8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let victim = outside.join("victim.txt");
        std::fs::write(&victim, b"secret-outside").unwrap();
        let inside_src = root.join("src.txt");
        std::fs::write(&inside_src, b"inside-data").unwrap();

        // Confined fallback on an inside file succeeds; overwriting dst via safepath::create_file
        // must never mutate inside_src (no hard link sharing the same file identity).
        let dst = root.join("alias.txt");
        symlink_archive_confined(&root, Path::new("src.txt"), &dst).unwrap();
        std::io::Write::write_all(&mut crate::safepath::create_file(&dst).unwrap(), b"overwritten").unwrap();
        assert_eq!(std::fs::read(&inside_src).unwrap(), b"inside-data");

        // Attempting to materialize a symlink whose canonical target lies outside root is always rejected
        // (both with Developer Mode ON and OFF).
        let esc_dst = root.join("escape.txt");
        assert!(symlink_archive_confined(&root, Path::new("../outside/victim.txt"), &esc_dst).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"secret-outside");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn to_msys_path_strips_verbatim_drive_and_unc_prefixes() {
        assert_eq!(to_msys_path(r"D:\foo\bar"), "/d/foo/bar");
        assert_eq!(to_msys_path(r"\\?\C:\Users\dev\app"), "/c/Users/dev/app");
        assert_eq!(to_msys_path(r"\\?\D:\"), "/d");
        assert_eq!(to_msys_path(r"\\?\UNC\server\share\dir"), "//server/share/dir");
        assert_eq!(to_msys_path(r"\\?\unc\server\share\dir"), "//server/share/dir");
        assert_eq!(to_msys_path("//?/C:/dk/bin"), "/c/dk/bin");
        assert_eq!(to_msys_path("/already/posix"), "/already/posix");
    }
}
