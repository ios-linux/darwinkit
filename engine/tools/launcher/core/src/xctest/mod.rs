//! x86sim test: XCTest / XCUITest / Swift Testing bundles run in a device as `xcodebuild test-without-building` runs
//! them in Apple's simulator, and what Xcode writes of such a run: its console, the .xcresult bundle, the result
//! stream. Apple's simulator is the bar (tests/xctest-parity holds its goldens).
//!
//! - `model`: a run's results (results.json), what every other part reads
//! - `targets` (.xctestrun, explicit bundles, Swift packages), `config` (the XCTestConfiguration a test process gets,
//!   test selection), `runner` (the test processes in the device: launch, follow, relaunch, parallel workers),
//!   `parser` (XCTest's log lines, Swift Testing's events), `symbols` (issue call stacks, crash reports)
//! - `bundle` / `writer` / `actionlog` / `coverage` / `stream`: the .xcresult (Xcode 27.2's format) and the result stream
//! - `report`: the console's closing lines, junit.xml, -enumerate-tests' listing
//! - `shard`: one run spread over several devices (x86Sim's own); `xcrt`: Apple's xcresulttool run in a device
pub mod actionlog;
pub mod args;
pub mod bisect;
pub mod bundle;
pub mod config;
pub mod coverage;
pub mod keyed;
pub mod model;
pub mod parser;
pub mod report;
pub mod runner;
pub mod shard;
pub mod stream;
pub mod symbols;
pub mod targets;
pub mod writer;
pub mod xcrt;

use std::path::{Path, PathBuf};

pub use args::{main, run_json, Args, Xcodebuild};

/// Linux's / as processes in a device see it
pub const DV: &str = crate::rundir::DARLING_VIEW;

/// A Linux path as processes in the device see it
pub fn dv(p: impl AsRef<Path>) -> String {
    format!("{DV}{}", crate::devlife::realpath(p.as_ref()).display())
}

/// A device path back on Linux (unchanged when it is not under the view)
pub fn undv(p: &str) -> &str {
    p.strip_prefix(DV).filter(|r| r.starts_with('/')).unwrap_or(p)
}

/// (x86sim platform, simulator platform name, target triple, platform identifier, description, sdk, OS name)
pub struct Platform {
    pub id: &'static str,
    pub name: &'static str,
    pub triple: &'static str,
    pub ident: &'static str,
    pub desc: &'static str,
    pub sdk: &'static str,
    pub os: &'static str,
}

pub const PLATFORMS: [Platform; 4] = [
    Platform { id: "ios", name: "iPhoneSimulator", triple: "arm64-apple-ios-simulator", ident: "com.apple.platform.iphonesimulator", desc: "iOS Simulator", sdk: "iphonesimulator", os: "iOS" },
    Platform { id: "tvos", name: "AppleTVSimulator", triple: "arm64-apple-tvos-simulator", ident: "com.apple.platform.appletvsimulator", desc: "tvOS Simulator", sdk: "appletvsimulator", os: "tvOS" },
    Platform {
        id: "watchos",
        name: "WatchSimulator",
        triple: "arm64-apple-watchos-simulator",
        ident: "com.apple.platform.watchsimulator",
        desc: "watchOS Simulator",
        sdk: "watchsimulator",
        os: "watchOS",
    },
    Platform { id: "xros", name: "XRSimulator", triple: "arm64-apple-xros-simulator", ident: "com.apple.platform.xrsimulator", desc: "visionOS Simulator", sdk: "xrsimulator", os: "visionOS" },
];

pub fn platform(id: &str) -> &'static Platform {
    PLATFORMS.iter().find(|p| p.id == id).unwrap_or(&PLATFORMS[0])
}

/// (platform, runtime) of a device folder: its `runtime` file ("ios-27.2-23C54-arm64")
pub fn device_platform(dev: &Path) -> (String, String) {
    let rt = std::fs::read_to_string(dev.join("runtime")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "ios".into());
    let p = rt.split('-').next().unwrap_or("");
    (if PLATFORMS.iter().any(|x| x.id == p) { p } else { "ios" }.to_string(), rt)
}

/// A device named on the command line (instance::pick: name, folder, path or UDID), its real folder
pub fn device_path(name: &str) -> Option<PathBuf> {
    crate::instance::pick(name).map(|i| crate::devlife::realpath(&i.dir))
}

/// A device's name (its `name` file, else its folder's)
pub fn device_name(dev: &Path) -> String {
    std::fs::read_to_string(dev.join("name")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| file_name(dev))
}

pub fn file_name(p: impl AsRef<Path>) -> String {
    p.as_ref().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// $X86SIM_SCRATCH/xctest/<sub>
pub fn scratch(sub: &str) -> PathBuf {
    crate::aot::scratch().join("xctest").join(sub)
}

/// A float as Python's repr writes it (what Xcode's typed values and the parity goldens were made from): the shortest
/// round-trip digits, fixed between 1e-4 and 1e16, else "1e-05" / "1.5e+16"
pub fn py_float(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    // the shortest digits that round-trip; on a decimal tie between two of them, the even one (as Python's repr):
    // the correctly rounded number of that many digits
    let short = format!("{:e}", x.abs());
    let n = short.split('e').next().unwrap_or("").chars().filter(char::is_ascii_digit).count().max(1);
    let exact = format!("{:.*e}", n - 1, x.abs());
    let e = if exact.parse::<f64>() == Ok(x.abs()) { exact } else { short };
    let (m, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = m.chars().filter(|c| *c != '.').collect();
    let sign = if x < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let s = if exp < 0 {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        } else if digits.len() as i32 > exp + 1 {
            format!("{}.{}", &digits[..exp as usize + 1], &digits[exp as usize + 1..])
        } else {
            format!("{digits}{}.0", "0".repeat((exp + 1) as usize - digits.len()))
        };
        return format!("{sign}{s}");
    }
    let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
    format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// Python's sum() of floats (Neumaier's compensated sum, as CPython 3.12+ adds them)
pub fn fsum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let (mut f, mut c) = (0.0f64, 0.0f64);
    for x in xs {
        let t = f + x;
        c += if f.abs() >= x.abs() { (f - t) + x } else { (x - t) + f };
        f = t;
    }
    if c != 0.0 && c.is_finite() {
        f += c;
    }
    f
}

/// Python's round(x, n) as near as needed (times and durations)
pub fn round(x: f64, n: i32) -> f64 {
    let p = 10f64.powi(n);
    (x * p).round() / p
}

/// strftime of a Unix time (whole seconds, as Python's time.localtime / time.gmtime take them)
pub fn strftime(t: f64, fmt: &str, utc: bool) -> String {
    let secs = t.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        if utc {
            libc::gmtime_r(&secs, &mut tm);
        } else {
            libc::localtime_r(&secs, &mut tm);
        }
    }
    let f = std::ffi::CString::new(fmt).unwrap_or_default();
    let mut buf = [0u8; 256];
    let n = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), f.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// "%Y-%m-%d %H:%M:%S.mmm" in local time (Xcode's log stamps)
pub fn local_ms(t: f64) -> String {
    format!("{}.{:03}", strftime(t, "%Y-%m-%d %H:%M:%S", false), ((t % 1.0) * 1000.0) as i64)
}

/// Python's urllib.parse.quote(s, safe) with the unreserved characters always safe
pub fn quote(s: &str, safe: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) || safe.as_bytes().contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A test URL's component, as Xcode quotes it
pub fn url_part(s: &str) -> String {
    quote(s, "()-._~!$&'*+,;=:@")
}

/// The Swift toolchain's llvm-profdata / llvm-cov / llvm-symbolizer / swift-demangle / dsymutil: PATH's swift's, then
/// sdks/swift-*, then PATH
pub fn llvm_tool(name: &str) -> Option<PathBuf> {
    let mut c = vec![];
    if let Some(sw) = which("swift") {
        c.push(crate::devlife::realpath(&sw).with_file_name(name));
    }
    let sdks = crate::aot::repo_root().join("sdks");
    let mut sw: Vec<PathBuf> = std::fs::read_dir(&sdks).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| file_name(p).starts_with("swift-")).collect();
    sw.sort();
    c.extend(sw.into_iter().rev().map(|d| d.join("usr/bin").join(name)));
    c.extend(which(name));
    c.into_iter().find(|p| is_exe(p))
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|p| is_exe(p)))
}

fn is_exe(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// {linkage name: Xcode's name for it} (swift-demangle --simplified); names it leaves alone stay as they are
pub fn demangle(names: &[String]) -> std::collections::HashMap<String, String> {
    let mut v: Vec<String> = names.iter().filter(|n| !n.is_empty()).cloned().collect();
    v.sort();
    v.dedup();
    let mut out: std::collections::HashMap<String, String> = v.iter().map(|n| (n.clone(), n.clone())).collect();
    let Some(tool) = llvm_tool("swift-demangle") else { return out };
    if v.is_empty() {
        return out;
    }
    let mut c = std::process::Command::new(tool);
    c.arg("--simplified");
    if let Some(o) = output_with_input(&mut c, (v.join("\n") + "\n").as_bytes(), std::time::Duration::from_secs(60)) {
        for (n, d) in v.iter().zip(String::from_utf8_lossy(&o.stdout).split('\n')) {
            if !d.is_empty() {
                out.insert(n.clone(), d.to_string());
            }
        }
    }
    out
}

/// A command's output with `input` on its stdin, for up to `limit` (killed then: None)
pub fn output_with_input(cmd: &mut std::process::Command, input: &[u8], limit: std::time::Duration) -> Option<std::process::Output> {
    use std::io::{Read, Write};
    use std::process::Stdio;
    let mut c = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let (mut sin, data) = (c.stdin.take()?, input.to_vec());
    std::thread::spawn(move || sin.write_all(&data));
    fn read<R: Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut b = vec![];
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut b);
            }
            b
        })
    }
    let (o, e) = (read(c.stdout.take()), read(c.stderr.take()));
    let t0 = std::time::Instant::now();
    loop {
        if let Ok(Some(status)) = c.try_wait() {
            return Some(std::process::Output { status, stdout: o.join().unwrap_or_default(), stderr: e.join().unwrap_or_default() });
        }
        if t0.elapsed() >= limit {
            let _ = c.kill();
            let _ = c.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Python's json.dumps of a string with ensure_ascii (non-ASCII as \uXXXX, surrogate pairs above the BMP)
pub fn json_ascii(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o += "\\\"",
            '\\' => o += "\\\\",
            '\n' => o += "\\n",
            '\r' => o += "\\r",
            '\t' => o += "\\t",
            '\u{8}' => o += "\\b",
            '\u{c}' => o += "\\f",
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut b = [0u16; 2];
                for u in c.encode_utf16(&mut b) {
                    o += &format!("\\u{u:04x}");
                }
            }
            c => o.push(c),
        }
    }
    o + "\""
}

/// A JSON value as Python's str() shows it (userInfo values)
pub fn py_str(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        serde_json::Value::Null => "None".into(),
        serde_json::Value::Number(n) => n.as_i64().map(|i| i.to_string()).unwrap_or_else(|| py_float(n.as_f64().unwrap_or(0.0))),
        v => v.to_string(),
    }
}

pub use crate::services::now;

/// A name made safe for a file: each run of characters outside [A-Za-z0-9._-] one "_"
pub fn safe_name(s: &str) -> String {
    let mut o = String::new();
    let mut run = false;
    for c in s.chars() {
        let ok = c.is_ascii_alphanumeric() || "._-".contains(c);
        if ok {
            o.push(c);
        } else if !run {
            o.push('_');
        }
        run = !ok;
    }
    o
}

/// "-[Class test]" -> (Class without its module, test)
pub fn objc_test(s: &str) -> Option<(String, String)> {
    let (c, n) = s.strip_prefix("-[")?.strip_suffix(']')?.split_once(' ')?;
    (!c.is_empty() && !n.is_empty() && !n.contains(' ') && !c.contains(char::is_whitespace)).then(|| (short_class(c).to_string(), n.to_string()))
}

/// "Module.Class" -> "Class"
pub fn short_class(c: &str) -> &str {
    c.rsplit('.').next().unwrap_or(c)
}

/// shutil.move: a rename, or a copy and delete across file systems (the work dir is on /tmp)
pub(crate) fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to).or_else(|_| std::fs::copy(from, to).and_then(|_| std::fs::remove_file(from)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_as_python() {
        for (x, s) in [
            (0.1, "0.1"),
            (12.0, "12.0"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (1.5e16, "1.5e+16"),
            (123456.789, "123456.789"),
            (-2.5, "-2.5"),
            (1e16, "1e+16"),
            (0.000123, "0.000123"),
            (0.0009164810180664062, "0.0009164810180664062"),
            (0.031000137329101562, "0.031000137329101562"),
        ] {
            assert_eq!(py_float(x), s);
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(url_part("Suite/Inner f()"), "Suite%2FInner%20f()");
        assert_eq!(json_ascii("a\"é😀"), "\"a\\\"\\u00e9\\ud83d\\ude00\"");
        assert_eq!(safe_name("a b//c"), "a_b_c");
        assert_eq!(safe_name("a_ b"), "a__b");
    }
}
