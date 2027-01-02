//! React Native and Expo apps: the iOS project from `expo prebuild` (or the app's own ios/), its pods from `pod install`
//! (`x86sim dev setup cocoapods`), the build by the CocoaPods workspace builder (`x86sim tool xcbuild`). Metro for their
//! Debug builds: the JavaScript is served from this computer (localhost:8081, which the phones reach as their own
//! localhost); started by `x86sim dev run`, reloaded by `x86sim dev reload`.
use super::{titled, tool, Say};
use crate::dev::project::entries;
use crate::dev::{command, stream, work_dir, Kind};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The JavaScript package manager the app uses (its lock file)
pub fn package_manager(d: &Path) -> &'static str {
    let has = |f: &str| d.join(f).exists();
    if has("yarn.lock") {
        "yarn"
    } else if has("pnpm-lock.yaml") {
        "pnpm"
    } else if has("bun.lock") || has("bun.lockb") {
        "bun"
    } else {
        "npm"
    }
}

/// `PM install` when the app has no node_modules
pub fn node_modules(d: &Path, say: Say) -> Result<&'static str> {
    let pm = package_manager(d);
    if !d.join("node_modules").is_dir() {
        let mut c = command(pm);
        c.arg("install").current_dir(d);
        titled(c, &format!("{pm} install"), say)?;
    }
    Ok(pm)
}

/// The ios/ workspace pod install made: (ios dir, workspace)
fn workspace(d: &Path) -> Option<(PathBuf, PathBuf)> {
    let ios = d.join("ios");
    let ws = entries(&ios).into_iter().find(|p| p.extension().is_some_and(|e| e == "xcworkspace"))?;
    Some((ios, ws))
}

fn mtime(p: &Path) -> Option<std::time::SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

/// node_modules, ios/ (expo prebuild), pods: what the build needs, done when missing or out of date
fn prepare(d: &Path, kind: Kind, say: Say) -> Result<()> {
    node_modules(d, say)?;
    let ios = d.join("ios");
    if kind == Kind::Expo && !ios.is_dir() {
        let mut c = command("npx");
        c.args(["expo", "prebuild", "--platform", "ios", "--no-install"]).env("CI", "1").current_dir(d);
        titled(c, "expo prebuild --platform ios", say)?;
    }
    anyhow::ensure!(ios.join("Podfile").exists(), "{}: no ios/Podfile (a React Native app has one; Expo makes one with expo prebuild)", d.display());
    let lock = std::fs::read(ios.join("Podfile.lock")).ok();
    let manifest = std::fs::read(ios.join("Pods/Manifest.lock")).ok();
    if lock.is_none() || lock != manifest || mtime(&ios.join("Podfile")) > mtime(&ios.join("Pods/Manifest.lock")) || workspace(d).is_none() {
        let mut c = command(crate::dev::setup::pods::pod().context("CocoaPods is not installed: x86sim dev setup cocoapods")?);
        c.arg("install").current_dir(&ios);
        titled(c, "pod install", say)?;
    }
    Ok(())
}

/// A simulator (or DEVICE: sdk iphoneos) build of a React Native / Expo app: the .app
pub fn build(d: &Path, kind: Kind, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    prepare(d, kind, say)?;
    let (ios, ws) = workspace(d).context("no .xcworkspace in ios/ after pod install")?;
    let scheme = ws.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let sdk = if device { "iphoneos" } else { "iphonesimulator" };
    let cfg = if release { "Release" } else { "Debug" };
    let mut c = tool("xcbuild");
    c.arg("-workspace").arg(&ws).args(["-scheme", &scheme, "-sdk", sdk, "-configuration", cfg]).current_dir(&ios);
    if std::env::var_os("XCBUILD_JOBS").is_none() {
        c.args(["-jobs", "4"]);
    }
    say(&format!("== build {scheme} ({sdk}, {cfg})"));
    let mut app = None;
    let rc = stream(c, &mut |l: &str| {
        if let Some(a) = l.strip_prefix("app: ") {
            app = Some(PathBuf::from(a.trim()));
        }
        // ld64.lld says this for every image; it is not news
        if !l.contains("does not support linking for platform") {
            say(l);
        }
    })?;
    anyhow::ensure!(rc == 0, "the build failed (exit {rc})");
    app.context("the build named no .app")
}

/// Metro's answer on port 8081 (any app's Metro)
pub fn metro_running() -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&"127.0.0.1:8081".parse().unwrap(), std::time::Duration::from_secs(1)) else { return false };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = s.write_all(b"GET /status HTTP/1.0\r\nHost: localhost\r\n\r\n");
    let mut b = String::new();
    let _ = s.read_to_string(&mut b);
    b.contains("packager-status:running")
}

fn metro_files(dir: &Path) -> (PathBuf, PathBuf) {
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (work_dir().join(format!("metro-{name}.log")), work_dir().join(format!("metro-{name}.pid")))
}

fn valid_metro_pid(pid: u32) -> Option<libc::pid_t> {
    (pid > 1 && pid <= i32::MAX as u32).then_some(pid as libc::pid_t)
}

/// Parses `(state_char, starttime_ticks)` from Linux `/proc/<pid>/stat`.
fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let rest = stat.rsplit(')').next()?.trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 is `state`; field 22 is `starttime` (18 fields after `state`).
    let starttime = fields.nth(18)?.parse::<u64>().ok()?;
    Some((state, starttime))
}

fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat).map(|(_, st)| st)
}

/// Parses `<pid>[ <starttime>]` from a Metro pidfile.
fn parse_pid_record(raw: &str) -> Option<(u32, Option<u64>)> {
    let mut parts = raw.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let start = parts.next().and_then(|s| s.parse::<u64>().ok());
    Some((pid, start))
}

fn looks_like_metro(pid: u32) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let cmd = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    cmd.contains("metro") || cmd.contains("expo") || cmd.contains("react-native") || cmd.contains("npx") || cmd.contains("node")
}

fn metro_pid_matches(pid: u32, recorded_start: Option<u64>) -> bool {
    let Some(p) = valid_metro_pid(pid) else { return false };
    if unsafe { libc::kill(p, 0) != 0 } {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    let Some((state, cur_start)) = parse_proc_stat(&stat) else { return false };
    if state == 'Z' {
        return false;
    }
    match recorded_start {
        Some(expected) => cur_start == expected,
        None => looks_like_metro(pid),
    }
}

/// Starts Metro for the app (expo start / react-native start) in the background unless one answers on 8081.
/// Its log and pid are in the dev work dir; it keeps running for edits (Fast Refresh) until `x86sim dev metro --stop`.
pub fn start_metro(dir: &Path, kind: &str, say: &mut dyn FnMut(&str)) -> Result<()> {
    if metro_running() {
        say("Metro already answers on localhost:8081");
        return Ok(());
    }
    let (log, pidf) = metro_files(dir);
    std::fs::create_dir_all(work_dir())?;
    let mut c = command("setsid");
    c.arg("npx");
    if kind == "expo" {
        c.args(["expo", "start", "--port", "8081"]);
    } else {
        c.args(["react-native", "start", "--port", "8081"]);
    }
    c.current_dir(dir).env("BROWSER", "none").env("EXPO_NO_TELEMETRY", "1").env_remove("CI");
    let f = std::fs::File::create(&log)?;
    c.stdin(std::process::Stdio::null()).stdout(f.try_clone()?).stderr(f);
    let mut child = c.spawn().map_err(|e| anyhow::anyhow!("starting Metro: {e}"))?;
    let pid = child.id();
    let record = match proc_starttime(pid) {
        Some(st) => format!("{pid} {st}"),
        None => pid.to_string(),
    };
    std::fs::write(&pidf, record)?;
    std::thread::spawn(move || child.wait());
    say(&format!("== Metro (log {})", log.display()));
    for _ in 0..90 {
        if metro_running() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    anyhow::bail!("Metro did not answer on localhost:8081 within 90 s (log: {})", log.display())
}

/// Stops the Metro this module started for DIR (its process group, by the recorded pid)
pub fn stop_metro(dir: &Path) -> Result<bool> {
    let (_, pidf) = metro_files(dir);
    let Ok(raw) = std::fs::read_to_string(&pidf) else { return Ok(false) };
    let Some((pid, recorded_start)) = parse_pid_record(&raw) else {
        let _ = std::fs::remove_file(&pidf);
        return Ok(false);
    };
    let Some(pgid) = valid_metro_pid(pid) else {
        let _ = std::fs::remove_file(&pidf);
        return Ok(false);
    };
    let matched = metro_pid_matches(pid, recorded_start);
    if matched {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    let _ = std::fs::remove_file(pidf);
    Ok(matched)
}

/// Reloads the JavaScript of every app connected to Metro (what `r` in Metro's terminal does)
pub fn reload() -> Result<()> {
    use std::io::{Read, Write};
    anyhow::ensure!(metro_running(), "Metro is not running on localhost:8081 (x86sim dev run starts it)");
    let mut s = std::net::TcpStream::connect_timeout(
        &"127.0.0.1:8081".parse().unwrap(),
        std::time::Duration::from_secs(1),
    )?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    s.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    s.write_all(b"POST /reload HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")?;
    let mut b = String::new();
    let _ = s.read_to_string(&mut b);
    anyhow::ensure!(b.starts_with("HTTP/1.1 200") || b.starts_with("HTTP/1.0 200"), "Metro refused the reload: {}", b.lines().next().unwrap_or(""));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_metro_pid_rejects_kill_all_and_overflow_values() {
        assert_eq!(valid_metro_pid(0), None);
        assert_eq!(valid_metro_pid(1), None);
        assert_eq!(valid_metro_pid((i32::MAX as u32) + 1), None);
        assert_eq!(valid_metro_pid(u32::MAX), None);
        assert_eq!(valid_metro_pid(2), Some(2));
        assert_eq!(valid_metro_pid(i32::MAX as u32), Some(i32::MAX));
    }

    #[test]
    fn parse_pid_record_and_proc_stat_guard_against_reuse() {
        assert_eq!(parse_pid_record("-1"), None);
        assert_eq!(parse_pid_record("0"), Some((0, None)));
        assert_eq!(parse_pid_record("12345"), Some((12345, None)));
        assert_eq!(parse_pid_record("12345 987654\n"), Some((12345, Some(987654))));
        let stat = "123 (node (metro)) S 1 123 123 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 987654 123456 10";
        assert_eq!(parse_proc_stat(stat), Some(('S', 987654)));
        let me = std::process::id();
        let my_start = proc_starttime(me).expect("proc starttime for current process");
        assert!(metro_pid_matches(me, Some(my_start)));
        assert!(!metro_pid_matches(me, Some(my_start.wrapping_add(1))));
        assert!(!metro_pid_matches(1, Some(1)));
        assert!(!metro_pid_matches(0, None));
    }
}
