//! Cross-platform OS abstraction layer for `x86sim` / `darwinkit`.
//!
//! Isolates Unix-specific syscalls (`exec`, `flock`, `prctl`, `SIGPIPE`, POSIX permissions,
//! symlinks) and provides first-class Windows NT equivalents (`CreateProcessW`, `LockFileEx`,
//! Win32 reparse-point checks, PE64 shim emission, and Fix #3 MSYS2 shadow `posix-root`).

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
pub mod win_desktop;

use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock time as seconds since Unix epoch.
pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Whether stdin is attached to an interactive terminal.
pub fn is_stdin_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}
