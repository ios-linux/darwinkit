//! `x86sim open` (and the app menu entry, and the AppImage with no command): the hub (x86sim serve, started when it is
//! not running) in an app window of its own.
//!
//! The window is a Chromium-family browser's app window (`--app=URL`) with a profile of its own: no tabs, no address bar,
//! and the browser keeps no shortcut of its own there, so Ctrl+W, Ctrl+T, Ctrl+N, F5, F11 and the like reach the
//! device's screen (measured with xdotool, tests/hub-latency/keys.sh; in a normal tab Ctrl+T and Ctrl+W stay the
//! browser's). Keys the desktop itself takes (Super, the compositor's bindings) stay the desktop's, as they did for
//! the old egui window. Without a Chromium-family browser the page opens in the default browser (xdg-open).
//!
//! X86SIM_BROWSER names the browser to use (a path or a command name).
use anyhow::{Context, Result};
use std::path::PathBuf;

/// Browsers whose `--app` window gives the page every key (in this order)
const CHROMIUMS: [&str; 8] = ["chromium", "chromium-browser", "google-chrome-stable", "google-chrome", "brave", "brave-browser", "microsoft-edge-stable", "vivaldi-stable"];

fn on_path(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        return Some(PathBuf::from(cmd)).filter(|p| p.is_file());
    }
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(cmd)).find(|p| p.is_file()))
}

/// The browser for the app window: X86SIM_BROWSER, else the first Chromium-family one installed
pub fn browser() -> Option<PathBuf> {
    if let Some(b) = std::env::var("X86SIM_BROWSER").ok().filter(|b| !b.is_empty()) {
        return on_path(&b);
    }
    CHROMIUMS.iter().find_map(|c| on_path(c))
}

/// The page's address for a route: "" (devices), "versions", "aot", "settings", "setup", "develop", or a device.
/// Always passes the control token so the browser establishes an authenticated HttpOnly session cookie (unauthenticated
/// loopback TCP is never implicitly granted owner access).
fn url(st: &super::State, route: &str) -> String {
    let base = super::share_urls(st, super::Role::Control, None)
        .into_iter()
        .find(|(k, _, _)| k == "local")
        .map(|(_, _, u)| u)
        .unwrap_or_else(|| format!("{}?t={}", st.local_url, st.control_token));
    let base = base.replace("://0.0.0.0:", "://127.0.0.1:");
    if route.is_empty() { base } else { format!("{base}#/{route}") }
}

/// Starts the hub when it is not running, then opens `route` in the app window; returns what it opened
pub fn open(route: &str) -> Result<String> {
    let st = match super::status() {
        Some(st) => st,
        None => super::start(&super::Options::default()).context("starting the hub (x86sim serve)")?,
    };
    let u = url(&st, route);
    let profile = data_dir().join("app-window");
    let _ = std::fs::create_dir_all(&profile);
    if let Some(b) = browser() {
        let mut c = std::process::Command::new(&b);
        c.arg(format!("--app={u}"))
            .arg(format!("--user-data-dir={}", profile.display()))
            .args(["--class=x86sim", "--name=x86sim", "--no-first-run", "--no-default-browser-check", "--window-size=1360,880"]);
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            c.arg("--ozone-platform-hint=auto");
        }
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        detach(&mut c).with_context(|| format!("starting {}", b.display()))?;
        return Ok(format!("opened {u} in an app window ({})", b.file_name().unwrap_or_default().to_string_lossy()));
    }
    let mut c = std::process::Command::new("xdg-open");
    c.arg(&u).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    detach(&mut c).context("xdg-open")?;
    Ok(format!("opened {u} in the default browser (no Chromium-family browser for an app window; X86SIM_BROWSER names one)"))
}

/// Its own session, so the window outlives this command (and the terminal it ran in)
fn detach(c: &mut std::process::Command) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".local/share")).join("x86sim")
}
