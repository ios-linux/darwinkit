//! Unix (Linux / macOS) platform helpers.

use anyhow::{Context, Result};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXE_SUFFIX: &str = "";

pub fn ignore_sigpipe() {
    // SAFETY: plain signal disposition reset before worker threads.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
}

pub fn name_process(name: &str) {
    #[cfg(target_os = "linux")]
    if let Ok(c) = std::ffi::CString::new(name) {
        // SAFETY: plain NUL-terminated Linux prctl(PR_SET_NAME).
        unsafe { libc::prctl(libc::PR_SET_NAME, c.as_ptr()) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = name;
}

pub fn current_tid() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain gettid syscall.
        unsafe { libc::syscall(libc::SYS_gettid) as u64 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::id() as u64
    }
}

/// Replaces the current process image with `cmd` (or returns an error).
pub fn exec_replace(cmd: &mut Command) -> Result<i32> {
    let e = cmd.exec();
    Err(e).with_context(|| format!("{}", cmd.get_program().to_string_lossy()))
}

pub fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

pub fn set_executable(path: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

pub fn symlink_auto(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn xdg_dir(var: &str, fallback_rel: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(fallback_rel))
}

/// Acquires an exclusive `flock`. Returns `Ok(true)` if acquired, `Ok(false)` if
/// `nonblocking == true` and another process holds the lock.
pub fn lock_file_exclusive(file: &File, nonblocking: bool) -> std::io::Result<bool> {
    let op = if nonblocking {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if nonblocking && err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(false);
    }
    Err(err)
}

pub fn unlock_file(file: &File) {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
}

pub fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}
