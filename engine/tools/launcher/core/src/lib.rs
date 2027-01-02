//! x86Sim launcher core: the chunked AOT image (static discovery, incremental builds driven through libarm64jit's
//! builder), per-device feature toggles and sim control. Shared by the `x86sim aot` CLI, the `x86sim mcp` server and
//! hub (`x86sim serve`).
/// Bytes as lowercase hex
pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write;
    b.iter().fold(String::with_capacity(b.len() * 2), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// Converts a floating-point seconds value into a `Duration` without ever panicking on `NaN`,
/// `±inf`, negative values, or overflow (`Duration::from_secs_f64` panics on all of those).
pub fn safe_duration_secs(secs: f64, default_s: f64, max_s: f64) -> std::time::Duration {
    let cap = if max_s.is_finite() && max_s >= 0.0 { max_s } else { 86_400.0 };
    let val = if secs.is_finite() {
        secs
    } else if default_s.is_finite() {
        default_s
    } else {
        0.0
    };
    std::time::Duration::from_secs_f64(val.clamp(0.0, cap))
}

/// Strips Windows extended-length verbatim prefixes from a path string:
/// - `\\?\UNC\server\share` / `\\?\unc\...` -> `\\server\share`
/// - `//?/UNC/server/share` / `//?/unc/...` -> `//server/share`
/// - `\\?\C:\foo` / `//?/C:/foo` -> `C:\foo` / `C:/foo`
/// Normal Windows and POSIX paths are returned unchanged.
pub fn strip_win_verbatim_str(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return std::borrow::Cow::Owned(format!(r"\\{unc}"));
    }
    if let Some(unc) = raw
        .strip_prefix("//?/UNC/")
        .or_else(|| raw.strip_prefix("//?/unc/"))
    {
        return std::borrow::Cow::Owned(format!("//{unc}"));
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        return std::borrow::Cow::Borrowed(rest);
    }
    std::borrow::Cow::Borrowed(raw)
}

/// Strips Windows extended-length verbatim prefixes (`\\?\UNC\server\share` -> `\\server\share`,
/// `\\?\C:\foo` -> `C:\foo`) returned by `std::fs::canonicalize` on Windows while leaving normal
/// Windows and POSIX paths unchanged.
pub fn strip_win_verbatim_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    match strip_win_verbatim_str(&raw) {
        std::borrow::Cow::Borrowed(s) if s.len() == raw.len() => path.to_path_buf(),
        stripped => std::path::PathBuf::from(stripped.into_owned()),
    }
}

/// Resolves the canonical target of `exe` (following WinGet `Links\*.exe` and POSIX symlinks)
/// and strips any Windows `\\?\` verbatim prefix.
pub fn canonicalize_exe_path(exe: &std::path::Path) -> std::path::PathBuf {
    let resolved = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    strip_win_verbatim_prefix(&resolved)
}

/// Canonicalized `std::env::current_exe()` safe for sibling/parent lookups under WinGet symlinks.
pub fn canonical_current_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(canonicalize_exe_path(&exe))
}

/// Resolves the DarwinKit release version from compile-time `DARWINKIT_VERSION`, runtime
/// `X86SIM_VERSION`, an adjacent `VERSION` file, or Cargo's package version as final fallback.
pub fn darwinkit_version() -> String {
    if let Some(v) = option_env!("DARWINKIT_VERSION") {
        let t = v.trim().trim_start_matches('v');
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(v) = std::env::var("X86SIM_VERSION") {
        let t = v.trim().trim_start_matches('v');
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(exe) = canonical_current_exe() {
        for cand in [
            exe.parent().and_then(|d| d.parent()).map(|r| r.join("VERSION")),
            exe.parent().map(|d| d.join("VERSION")),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(s) = std::fs::read_to_string(&cand) {
                let t = s.trim().trim_start_matches('v');
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

pub mod platform;
pub mod proc_guard;
pub mod sim_backend;
pub mod aar;
pub mod applesim;
/// Deterministic simulator chaos fault-injection runner (`x86sim ctl chaos`, Wave S)
pub mod chaos;
/// Host-only 0o700 Unix-socket native DAP adapter with Windows sourceMap translation (`darwinkit debug --dap`)
pub mod dap;
pub mod dev;
pub mod dyldcache;
/// a command's failure with its exit status (x86sim ctl)
pub mod exit;
/// Event-driven cgroups v2 PSI + pidfd_open + reversible bg/cgroup.freeze Jetsam supervisor (Wave S)
pub mod jetsam;
pub mod macho;
/// Windows -> Linux/WSL2 MCP path proxy preserving Wave O0 SEC-9 containment checks
pub mod mcp_path;
pub mod safepath;
/// Self-contained offline HTML DVR trace generator + FRM1/FRM2 frame decoder (`darwinkit-trace.html`)
#[path = "share/dvr.rs"]
pub mod share_dvr;
/// Single multiplexed SSE state stream for the Web Hub
#[path = "share/sse.rs"]
pub mod share_sse;
/// WebRTC preview signaling, TURN ephemeral credentials, RTP H.264 packetizer & PR bug-capture formatter
#[path = "share/webrtc.rs"]
pub mod share_webrtc;
pub mod symbols;
pub mod xip;

#[cfg(unix)]
pub mod account;
#[cfg(unix)]
pub mod aot;
#[cfg(unix)]
pub mod ax;
/// cancelling a call under way (MCP notifications/cancelled)
#[cfg(unix)]
pub mod cancel;
#[cfg(unix)]
pub mod axact;
/// Accessibility Inspector: properties, element at a point, accessibility actions; the audit
#[cfg(unix)]
pub mod axaudit;
#[cfg(unix)]
pub mod axinspect;
#[cfg(unix)]
pub mod boot;
#[cfg(unix)]
pub mod bootwatch;
// ---- captures: a device's screen, last seconds, snapshot and logs in one folder (x86sim capture, sim_capture) ----
#[cfg(unix)]
pub mod capture;
#[cfg(unix)]
pub mod appcache;
#[cfg(unix)]
pub mod apps;
#[cfg(unix)]
pub mod appstate;
#[cfg(unix)]
pub mod desktop;
#[cfg(unix)]
pub mod devicemodel;
#[cfg(unix)]
pub mod devicetypes;
/// x86sim debug: LLDB on an app in a phone (the stub in libarm64jit; the MCP session through lldb-dap)
#[cfg(unix)]
pub mod debug;
#[cfg(unix)]
pub mod devlife;
/// simctl's device settings and lifecycle (ui, status_bar, pasteboard, locale, erase, clone, app logs): x86sim ctl devctl
#[cfg(unix)]
pub mod devctl;
#[cfg(unix)]
pub mod devices;
#[cfg(unix)]
pub mod devapp;
#[cfg(unix)]
pub mod devdelete;
#[cfg(unix)]
pub mod discover;
#[cfg(unix)]
pub mod features;
#[cfg(unix)]
pub mod framecheck;
#[cfg(unix)]
pub mod gpu;
#[cfg(unix)]
pub mod health;
#[cfg(unix)]
pub mod hid;
#[cfg(unix)]
pub mod host;
#[cfg(unix)]
pub mod hostcheck;
/// Screen compare: a device's screen or a PNG against a baseline, with tolerance, threshold and masks
#[cfg(unix)]
pub mod compare;
/// the configuration cli/lib/config.sh settles
#[cfg(unix)]
pub mod config;
#[cfg(unix)]
pub mod hot;
#[cfg(unix)]
pub mod instance;
#[cfg(unix)]
pub mod jitconf;
#[cfg(unix)]
pub mod json;
#[cfg(unix)]
pub mod limits;
/// SpringBoard liveness: a phone whose shell stopped answering is "hung"
#[cfg(unix)]
pub mod liveness;
#[cfg(unix)]
pub mod documents;
#[cfg(unix)]
pub mod key;
#[cfg(unix)]
pub mod keymap;
/// simctl diagnose's archive
#[cfg(unix)]
pub mod diagnose;
#[cfg(unix)]
pub mod log;
#[cfg(unix)]
pub mod logs;
/// Watch / iPhone pairs (simctl pair): together boots, pending changes, a new watch for a phone
#[cfg(unix)]
pub mod pairs;
/// The AOT placement table of a device's apps (placeapp, mkplacement)
#[cfg(unix)]
pub mod placement;
#[cfg(unix)]
pub mod pool;
#[cfg(unix)]
pub mod queue;
#[cfg(unix)]
pub mod procs;
/// Permission prompts answered from the screen's text (x86sim dismiss)
#[cfg(unix)]
pub mod prompts;
#[cfg(unix)]
pub mod profile;
#[cfg(unix)]
pub mod rawview;
#[cfg(unix)]
pub mod record;
/// Screenshots that point at elements: marks (outlines with refs), one element cropped
#[cfg(unix)]
pub mod marks;
#[cfg(unix)]
pub mod mksimdevice;
/// Network capture of native apps (host/simnet): records, capture on / off, mocks
#[cfg(unix)]
pub mod net;
/// Text in pixels: OCR of frames (snapshot ocr=true, views with no elements)
#[cfg(unix)]
pub mod ocr;
/// host/openurl's queue: URLs to open, requests and their answers (simctl / devctl), os_log files
#[cfg(unix)]
pub mod openurl;
#[cfg(unix)]
pub mod ring;
/// Web Inspector: Safari and WKWebView pages over webinspectord (RWI)
#[cfg(unix)]
pub mod rwi;
#[cfg(unix)]
pub mod repath;
#[cfg(unix)]
pub mod rtdelete;
#[cfg(unix)]
pub mod runtimefetch;
#[cfg(unix)]
pub mod rundir;
#[cfg(unix)]
pub mod saved;
/// x86sim test: XCTest / XCUITest / Swift Testing runs in a device, as xcodebuild test-without-building; the .xcresult
#[cfg(unix)]
pub mod xctest;
/// the services a phone's boot starts (jetsam, simaudio, mdnsresponder, fmrelay, prefetch): x86sim ctl <tool>
pub mod services;
#[cfg(unix)]
pub mod setup;
#[cfg(unix)]
pub mod simenv;
/// Share: phones in a browser (x86sim serve)
#[cfg(unix)]
pub mod share;
#[cfg(unix)]
pub mod sim;
/// simctl's developer commands for a device (x86sim ctl simctl): host/openurl requests, apps, the screen, spawn
#[cfg(unix)]
pub mod simctl;
/// persistent host-side AF_UNIX control daemon eliminating per-command cold-spawn overhead (Wave P / E8)
#[cfg(unix)]
pub mod simctld;
/// the Swift toolchain's lldb set up for x86sim debug
#[cfg(unix)]
pub mod swiftlldb;
/// simctl getenv / logverbose / upgrade / monitor / darwinup for a device (x86sim ctl simdevice)
#[cfg(unix)]
pub mod simdevice;
#[cfg(unix)]
pub mod update;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn strip_win_verbatim_prefix_handles_drive_unc_and_posix() {
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\darwinkit\bin\x86sim.exe")),
            PathBuf::from(r"C:\Users\dev\darwinkit\bin\x86sim.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\UNC\server\share\bin\x86sim.exe")),
            PathBuf::from(r"\\server\share\bin\x86sim.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\unc\server\share\bin\x86sim.exe")),
            PathBuf::from(r"\\server\share\bin\x86sim.exe")
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new("/opt/darwinkit/bin/x86sim")),
            PathBuf::from("/opt/darwinkit/bin/x86sim")
        );
        assert_eq!(strip_win_verbatim_str("//?/UNC/server/share/dir").as_ref(), "//server/share/dir");
        assert_eq!(strip_win_verbatim_str("//?/C:/dk/bin").as_ref(), "C:/dk/bin");
    }

    #[test]
    fn canonicalize_exe_path_follows_symlinks_without_verbatim_prefix() {
        let dir = std::env::temp_dir().join(format!("x86sim-canon-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real_dir = dir.join("pkg/bin");
        let link_dir = dir.join("links");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();

        let target = real_dir.join("x86sim.bin");
        std::fs::write(&target, b"bin").unwrap();
        let link = link_dir.join("x86sim.bin");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        if linked {
            let resolved = canonicalize_exe_path(&link);
            let expected = strip_win_verbatim_prefix(&std::fs::canonicalize(&target).unwrap());
            assert_eq!(resolved, expected);
            assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
