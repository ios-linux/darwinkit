//! `x86sim dev device`: a project's app on a real iPhone. Over USB (the proven path: build, icon, sign and install
//! with xtool; LLDB with --lldb / --attach, lldb.rs), Wi-Fi (`--network`, blocked by iOS for Linux hosts before iOS
//! 27), an RSD address (`--rsd`, a signed package) or the tailnet (`--over-tailnet`, tunnel.rs); on the last two the
//! app's console (`--console`) and its crash reports, symbolicated (`--symbolicate`, symbolicate.rs). A React Native /
//! Expo app gets a Release device build installed with xtool. pymobiledevice3 (its venv), xtool, ipsw and lldb are
//! the external tools `x86sim dev setup` installs; this drives them.
pub mod lldb;
pub mod symbolicate;
pub mod tunnel;

use super::home;
use anyhow::{bail, Context, Result};
use clap::Parser;
use std::io::BufRead;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(name = "x86sim dev device", args_override_self = true, args_conflicts_with_subcommands = true)]
/// Build, sign, install and launch the project's app on a real iPhone (USB by default)
struct Args {
    /// USB: then LLDB on the app (userspace tunnel, no root; LLDB_CMDS, LLDB_LOAD_LEVEL, LLDB_PYTHONHOME, LLDB_PLAIN)
    #[arg(long)]
    lldb: bool,
    /// USB: LLDB on the app already on the phone (no build, no reinstall)
    #[arg(long)]
    attach: bool,
    /// with --lldb: a kernel tunnel (sudo) and `debugserver lldb`
    #[arg(long)]
    sudo: bool,
    /// Wi-Fi, phone on the same network (iOS 26 refuses hosts it has no tunnel with)
    #[arg(long)]
    network: bool,
    /// install and launch a signed .app / .ipa through a RemoteServiceDiscovery address
    #[arg(long, num_args = 3, value_names = ["HOST", "PORT", "PACKAGE"])]
    rsd: Option<Vec<String>>,
    /// install and launch a signed package over the tailnet, iOS 27 (pair once: `tailnet-pair`; needs sudo)
    #[arg(long = "over-tailnet", num_args = 2, value_names = ["HOST", "PACKAGE"])]
    over_tailnet: Option<Vec<String>>,
    #[arg(short, long)]
    udid: Option<String>,
    /// --rsd / --over-tailnet: stream the app's output for SECONDS (20), then report and stop it
    #[arg(long, num_args = 0..=1, default_missing_value = "20", value_name = "SECONDS")]
    console: Option<String>,
    /// --rsd / --over-tailnet: pull the phone's crash reports into DIR (./crash-<UTC time>) and print them symbolicated
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "DIR")]
    symbolicate: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// Print an iOS .ips crash report with its frames resolved against local Mach-O files
    Symbolicate {
        report: PathBuf,
        /// a Mach-O (thin or fat) to resolve frames against; repeatable
        #[arg(long = "binary", value_name = "PATH")]
        binaries: Vec<PathBuf>,
    },
    /// One time, phone on USB: a RemotePairing record that works from any host (copy it to each)
    TailnetPair,
    /// A RemotePairing tunnel to the phone at HOST; prints "RSD <address> <port>" for --rsd and holds it
    Tailnet {
        host: String,
        /// RemotePairing port (default: scan 49152-49167)
        #[arg(long)]
        port: Option<u16>,
        /// seconds to hold the tunnel
        #[arg(long, default_value_t = 3600)]
        hold: u64,
        #[arg(long)]
        udid: Option<String>,
    },
    /// Print the lldb that evaluates Swift expressions for an iOS app and the iPhoneOS SDK for target.sdk-path
    LldbShadow,
}

/// What a run drives
pub(super) struct Dev {
    pub xt: PathBuf,
    pub pmd3: PathBuf,
    pub ipsw: PathBuf,
    /// the Swift toolchain's bin dir (its lldb)
    pub toolchain: Option<PathBuf>,
    /// ["--udid", U] or nothing
    pub udid: Vec<String>,
    pub sudo: bool,
    pub attach: bool,
    /// this run's temp dir (logs, the LLDB wrapper, an unpacked .ipa)
    pub tmp: PathBuf,
}

/// A failure whose message was already printed (or never had one): only its exit status
pub(super) fn quiet(code: i32) -> anyhow::Error {
    crate::exit::fail(code, "")
}

/// OK, else a quiet failure with CODE
pub(super) fn status(ok: bool, code: i32) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(quiet(code))
    }
}

/// An exit status as a shell reports it (128 + signal)
pub(super) fn rc(s: ExitStatus) -> i32 {
    s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))
}

/// Runs a command; a failure ends the run with its status
pub(super) fn run(c: &mut Command) -> Result<()> {
    let s = c.status().map_err(|e| crate::exit::fail(127, format!("{}: {e}", c.get_program().to_string_lossy())))?;
    status(s.success(), rc(s))
}

/// A program on PATH
pub(super) fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// omarchy-apple-dev's cache dir (the DDI, the phones' Swift runtimes), kept so nothing is fetched again
pub(super) fn cache() -> PathBuf {
    home().join(".cache/omarchy-apple-dev")
}

/// DIR's entries, sorted
pub(super) fn ls(dir: impl AsRef<Path>) -> Vec<PathBuf> {
    super::project::entries(dir.as_ref())
}

pub(super) fn name(p: &Path) -> String {
    p.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned())
}

/// DIR's entries ending in .EXT
pub(super) fn ls_ext(dir: impl AsRef<Path>, ext: &str) -> Vec<PathBuf> {
    ls(dir).into_iter().filter(|p| p.extension().is_some_and(|e| e == ext)).collect()
}

/// Polls F every 100 ms for up to SECS: whether it came true
pub(super) fn poll(secs: f64, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while !f() {
        if t.elapsed().as_secs_f64() >= secs {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// The first xtool/*.app
pub(super) fn first_app() -> Option<PathBuf> {
    ls_ext("xtool", "app").into_iter().next()
}

pub(super) fn executable(app: &Path) -> Result<String> {
    let d: plist::Dictionary = plist::from_file(app.join("Info.plist")).with_context(|| format!("cannot read Info.plist of {}", app.display()))?;
    d.get("CFBundleExecutable").and_then(|v| v.as_string()).map(String::from).with_context(|| format!("cannot read Info.plist of {}", app.display()))
}

/// xtool.yml's bundleID (no file: status 2, no such line: 1, as the shell's grep)
pub(super) fn yml_bundle_id() -> Result<String> {
    let y = std::fs::read_to_string("xtool.yml").map_err(|_| crate::exit::fail(2, "xtool.yml: no such file"))?;
    let l = y.lines().find(|l| l.starts_with("bundleID:")).ok_or_else(|| quiet(1))?;
    Ok(l.split_whitespace().nth(1).unwrap_or("").to_string())
}

/// A process killed when dropped (a tunnel: sudo passes the signal on; as root when we may not signal sudo)
pub(super) struct Killed(pub Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let pid = self.0.id() as i32;
        // SAFETY: plain kill of our own child
        if self.0.try_wait().is_ok_and(|s| s.is_none()) && unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let _ = Command::new("sudo").args(["-n", "kill", &pid.to_string()]).status();
        }
        let _ = self.0.wait();
    }
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_int(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

impl Dev {
    /// The installed bundle id for B (xtool may prefix it: XTL-<team>.<id>), or "". CONN: --rsd HOST PORT.
    pub fn installed_bid(&self, b: &str, conn: &[&str]) -> Result<String> {
        let o = Command::new(&self.pmd3).args(["apps", "list"]).args(&self.udid).args(conn).stderr(Stdio::null()).output()?;
        let apps: indexmap::IndexMap<String, serde::de::IgnoredAny> = serde_json::from_slice(&o.stdout).context("apps list did not return JSON; check the --rsd or --udid arguments")?;
        Ok(apps.into_keys().find(|k| k == b || k.ends_with(&format!(".{b}"))).unwrap_or_default())
    }

    /// xtool dev build, then the app icon (xtool has no asset catalogs, so a dev build would install without it)
    fn build(&self) -> Result<PathBuf> {
        run(Command::new(&self.xt).args(["dev", "build"]))?;
        let app = first_app().filter(|a| a.is_dir()).context("ERROR: xtool dev build left no xtool/*.app")?;
        let env = crate::dev::project::env_file(Path::new("."));
        if let Err(e) = crate::dev::build::xtool::compile_icon(Path::new("."), &app, &env, &mut |l| println!("{l}")) {
            eprintln!("{e:#}");
            eprintln!("WARNING: the app icon did not compile; the app installs without it");
        }
        Ok(app)
    }

    fn usb(&self, a: &Args) -> Result<()> {
        println!("== 1. Device visible over USB? ==");
        let usb = Command::new("lsusb").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let apple: Vec<&str> = usb.lines().filter(|l| l.to_lowercase().contains("apple")).collect();
        if apple.is_empty() {
            println!("WARNING: no Apple USB device found by lsusb.");
        }
        apple.iter().for_each(|l| println!("{l}"));
        println!("== 2. Trust and pair ==");
        if Command::new(&self.pmd3).args(["lockdown", "info"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
            println!("Lockdown reachable, pairing OK.");
        } else {
            println!("Pairing needed: run '{} lockdown pair' and accept the prompt on the phone.", self.pmd3.display());
        }
        println!("== 3. List devices via xtool ==");
        run(Command::new(&self.xt).arg("devices"))?;
        println!("== 4. Build, sign, install, launch ==");
        if !a.lldb {
            let app = self.build()?;
            return run(Command::new(&self.xt).arg("install").args(&self.udid).arg(app));
        }
        if !a.attach {
            self.build()?;
        }
        println!("== 5. LLDB ==");
        lldb::session(self)
    }

    /// Install PKG through an RSD address, then launch it, watch its console, pull its crash reports
    fn rsd(&self, a: &Args, host: &str, port: &str, pkg: &str) -> Result<()> {
        println!("== Install/launch via RSD {host}:{port} ==");
        run(Command::new(&self.pmd3).args(["apps", "install", pkg, "--rsd", host, port]))?;
        let bid = yml_bundle_id()?;
        if bid.is_empty() {
            println!("No bundle_id in xtool.yml; launch it by hand:");
            if a.console.is_some() {
                bail!("--console needs a bundle_id in xtool.yml");
            }
        } else if let Some(secs) = &a.console {
            self.console(&bid, secs.parse().unwrap_or(u64::MAX), host, port)?;
        } else {
            run(Command::new(&self.pmd3).args(["developer", "core-device", "launch-application", &bid, "", "--rsd", host, port]))?;
        }
        match &a.symbolicate {
            Some(dir) => self.symbolicate(pkg, dir, host, port),
            None => Ok(()),
        }
    }

    /// --console: the app's own output for SECS, then whether it still runs and printed a fatal line, then stopped. A
    /// fatal line is a report about the app; a launch that never started is an error. Ctrl-C stops the app (130).
    fn console(&self, bid: &str, secs: u64, host: &str, port: &str) -> Result<()> {
        let conn = ["--rsd", host, port];
        // our own app only: the one this run installed, not a same-named app already there
        let ibid = self.installed_bid(bid, &conn)?;
        if ibid.is_empty() {
            eprintln!("Refusing to stream: {bid} is not the bundle id this run installed.");
            return Err(quiet(1));
        }
        // the tool's answers within 30 s
        let t30 = |args: &[&str]| Command::new("timeout").arg("30").arg(&self.pmd3).args(args).args(conn).stdin(Stdio::null()).stderr(Stdio::null()).output();
        let pkill = || drop(t30(&["developer", "dvt", "pkill", "--bundle", &ibid]));
        println!("== Console stream of {ibid} for {secs} s ==");
        let (r, w) = std::io::pipe()?;
        // unbuffered: the pid line must reach us before the stream is cut
        let mut c = Command::new(&self.pmd3);
        c.args(["developer", "dvt", "launch", &ibid, "--stream"]).args(conn).env("PYTHONUNBUFFERED", "1").stdout(w.try_clone()?).stderr(w).process_group(0);
        let mut ch = c.spawn()?;
        drop(c);
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            for l in std::io::BufReader::new(r).lines().map_while(Result::ok) {
                println!("{l}");
                text += &l;
                text.push('\n');
            }
            text
        });
        INTERRUPTED.store(false, Ordering::Relaxed);
        let t = Instant::now();
        let lrc = loop {
            if let Some(s) = ch.try_wait()? {
                break rc(s);
            }
            let int = INTERRUPTED.load(Ordering::Relaxed);
            if int || t.elapsed() >= Duration::from_secs(secs) {
                // SAFETY: the stream's own group
                unsafe { libc::kill(-(ch.id() as i32), libc::SIGTERM) };
                ch.wait()?;
                if int {
                    pkill();
                    eprintln!("interrupted");
                    return Err(quiet(130));
                }
                break 124;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let text = reader.join().unwrap_or_default();
        let mut code = if lrc == 124 { 0 } else { lrc };
        match lldb::launched_pid(&text) {
            None => {
                // a locked phone refuses launches, an install-address mismatch refuses silently
                eprintln!("launch did not start: no 'Process launched with pid' line within {secs} s (phone locked or app refused?)");
                println!("running after {secs} s: unknown");
                println!("fatal text seen: unknown");
                if code == 0 {
                    code = 1;
                }
            }
            Some(pid) => {
                let ps: Vec<serde_json::Value> = t30(&["developer", "dvt", "proclist"]).ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
                let running = ps.iter().any(|p| p["pid"].as_i64().map(|p| p.to_string()) == Some(pid.clone()));
                let fatal = text.contains("uncaught exception") || text.contains("Terminating app");
                println!("running after {secs} s: {}", if running { "yes" } else { "no" });
                println!("fatal text seen: {}", if fatal { "yes" } else { "no" });
            }
        }
        pkill();
        if lrc != 0 && lrc != 124 {
            eprintln!("launch failed: developer dvt launch exited with {lrc}");
        }
        status(code == 0, code)
    }

    /// --symbolicate: the phone's crash reports pulled into DIR, each printed through symbolicate.rs with the app's
    /// binary and its Frameworks' Mach-O files. Only a failed pull is an error; no report for this app is a note.
    fn symbolicate(&self, pkg: &str, dir: &str, host: &str, port: &str) -> Result<()> {
        let dir = if dir.is_empty() {
            format!("./crash-{}", crate::xctest::strftime(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64(), "%Y%m%dT%H%M%SZ", true))
        } else {
            dir.to_string()
        };
        let fail = |m: String| -> anyhow::Error {
            eprintln!("{m}");
            quiet(1)
        };
        // an .app directory or a signed .ipa (unpacked into the run's temp dir)
        let app_root = if pkg.ends_with(".ipa") {
            let to = self.tmp.join("ipa");
            std::fs::File::open(pkg).map_err(anyhow::Error::from).and_then(|f| Ok(zip::ZipArchive::new(f)?.extract(&to)?)).map_err(|_| fail(format!("cannot unpack {pkg}")))?;
            ls_ext(to.join("Payload"), "app").into_iter().next().unwrap_or_else(|| to.join("Payload/*.app"))
        } else {
            PathBuf::from(pkg)
        };
        let exe = executable(&app_root).map_err(|e| fail(e.to_string()))?;
        if !app_root.join(&exe).is_file() {
            return Err(fail(format!("no executable {exe} in {}", app_root.display())));
        }
        let mut bins = vec![app_root.join(&exe)];
        for ext in ["framework", "dylib"] {
            bins.extend(ls_ext(app_root.join("Frameworks"), ext).into_iter().map(|f| if f.is_dir() { f.join(f.file_stem().unwrap()) } else { f }).filter(|f| f.is_file()));
        }
        std::fs::create_dir_all(&dir)?;
        println!("== Pulling crash reports into {dir}");
        if !Command::new(&self.pmd3).args(["crash", "pull", &dir, "--rsd", host, port]).status().is_ok_and(|s| s.success()) {
            return Err(fail("crash pull failed".into()));
        }
        let reports = ls_ext(&dir, "ips");
        if reports.is_empty() {
            println!("no .ips report in {dir}");
        }
        let mut got = false;
        for r in reports {
            let name = name(&r);
            println!("== Crash report: {name}");
            if let Err(e) = symbolicate::print(&r, &bins) {
                eprintln!("error: {e:#}");
                eprintln!("warning: could not symbolicate {name}");
            }
            // line 1 of a report is a JSON header; its app_name names the app
            let first = std::fs::File::open(&r).ok().and_then(|f| std::io::BufReader::new(f).lines().next()?.ok()).unwrap_or_default();
            got |= first.match_indices("\"app_name\":").any(|(i, k)| first[i + k.len()..].trim_start_matches(' ').starts_with(&format!("\"{exe}\"")));
        }
        if !got {
            println!("no crash report matches app {exe} in {dir}");
        }
        Ok(())
    }
}

/// The environment a run uses: dev::env() with the Swift toolchain's bin dir (its lldb) first on PATH
fn environment() -> Option<PathBuf> {
    for (k, v) in super::env() {
        std::env::set_var(k, v);
    }
    let toolchain = which("swift").and_then(|s| s.canonicalize().ok()).and_then(|s| s.parent().map(Path::to_path_buf))?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(toolchain.clone()).chain(std::env::split_paths(&path))).unwrap_or(path));
    Some(toolchain)
}

/// A tool where setup puts it, else on PATH
fn tool(at: PathBuf, name: &str) -> PathBuf {
    if std::fs::metadata(&at).is_ok_and(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0) {
        return at;
    }
    which(name).unwrap_or(at)
}

fn parse(args: &[String]) -> Result<Args> {
    Args::try_parse_from(std::iter::once("x86sim dev device").chain(args.iter().map(String::as_str))).map_err(|e| {
        use clap::error::ErrorKind::*;
        // a missing option value exits 1 (as the shell script's ${N:?} did), other usage errors 2
        let code = match e.kind() {
            DisplayHelp | DisplayVersion => 0,
            WrongNumberOfValues | InvalidValue => 1,
            _ => 2,
        };
        crate::exit::fail(code, e.render().to_string().trim_end())
    })
}

/// `x86sim dev device [ARGS]` in the project DIR (the CLI and MCP dev_device). Errors carry the exit status.
pub fn main(dir: &Path, args: &[String]) -> Result<()> {
    std::env::set_current_dir(dir).with_context(|| format!("cd {}", dir.display()))?;
    let xtool = || tool(home().join(".local/bin/xtool"), "xtool");
    let sub = ["symbolicate", "tailnet-pair", "tailnet", "lldb-shadow"];
    let kind = super::project(Path::new(".")).map(|p| p.kind).ok().filter(|_| !args.first().is_some_and(|a| sub.contains(&a.as_str())));
    if kind == Some(super::Kind::Flutter) {
        // KEY=VALUE dart defines; the release device build, signed with the Apple ID and installed by xtool
        if let Some(a) = args.iter().find(|a| !a.contains('=')) {
            return Err(crate::exit::fail(2, format!("{a}: a Flutter app takes KEY=VALUE dart defines (x86sim dev flutter build --help)")));
        }
        environment();
        return super::build::flutter::build(Path::new("."), args, true, &mut |l| println!("{l}")).map(drop);
    }
    if kind.is_some_and(|k| k.is_js()) {
        environment();
        // a Release device build (its JavaScript bundled), signed with the Apple ID and installed by xtool
        let app = super::device_build(Path::new("."), true, &mut |l| println!("{l}"))?;
        return run(Command::new(xtool()).arg("install").arg(app).args(args));
    }
    let mut a = parse(args)?;
    // the user's own PATH (its swift-demangle)
    if let Some(Cmd::Symbolicate { report, binaries }) = &a.cmd {
        return symbolicate::print(report, binaries);
    }
    let toolchain = environment();
    let (pmd3, xt) = (tool(super::setup::device::venv().join("bin/pymobiledevice3"), "pymobiledevice3"), xtool());
    match a.cmd.take() {
        Some(Cmd::TailnetPair) => return tunnel::pair(&pmd3),
        Some(Cmd::Tailnet { host, port, hold, udid }) => return run(&mut tunnel::command(&pmd3, udid.as_deref(), &host, port, hold)?),
        Some(Cmd::LldbShadow) => {
            let (l, s) = lldb::shadow()?;
            println!("{}\n{}", l.display(), s.display());
            return Ok(());
        }
        _ => {}
    }
    let over_rsd = a.rsd.is_some() || a.over_tailnet.is_some();
    let usage = |m: &str| Err(crate::exit::fail(2, m));
    if let Some(s) = &a.console {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || s == "0" {
            return usage("--console needs a number of seconds of 1 or more");
        }
        if !over_rsd {
            return usage("--console works with --rsd or --over-tailnet; they hold the RSD address");
        }
    }
    if a.symbolicate.is_some() && !over_rsd {
        return usage("--symbolicate works with --rsd or --over-tailnet; they hold the RSD address");
    }
    a.lldb |= a.attach;
    if a.sudo && !a.lldb {
        return usage("--sudo only applies to --lldb");
    }
    let mut udid = vec![];
    if let Some(u) = &a.udid {
        udid = vec!["--udid".into(), u.clone()];
        // pymobiledevice3 subcommands that take no --udid (debugserver ...) read it from here
        std::env::set_var("PYMOBILEDEVICE3_UDID", u);
    }
    let tmp = super::setup::pods::tempdir(&std::env::temp_dir(), "x86sim-device")?;
    let d = Dev { xt, pmd3, ipsw: tool(home().join(".local/bin/ipsw"), "ipsw"), toolchain, udid, sudo: a.sudo, attach: a.attach, tmp: tmp.0.clone() };
    // Ctrl-C reaches the tools in the foreground (lldb handles its own); the console stream stops the app on it
    // SAFETY: a handler that only stores a flag
    unsafe { libc::signal(libc::SIGINT, on_int as *const () as libc::sighandler_t) };
    if let Some(t) = &a.over_tailnet {
        // the tunnel lives until this run ends
        let (_tunnel, host, port) = tunnel::open(&d.pmd3, a.udid.as_deref(), &t[0], &d.tmp.join("tunnel.log"))?;
        println!("== Tunnel to {} up: RSD {host} {port} ==", t[0]);
        return d.rsd(&a, &host, &port, &t[1]);
    }
    if let Some(r) = &a.rsd {
        return d.rsd(&a, &r[0], &r[1], &r[2]);
    }
    if a.network {
        println!("== WiFi deploy (phone on the same network) -- UNVERIFIED ==");
        println!("Expects: paired over USB once, Developer Mode on, same LAN segment.");
        run(Command::new(&d.xt).args(["devices", "--network"]))?;
        let app = d.build()?;
        return run(Command::new(&d.xt).args(["install", "--network"]).args(&d.udid).arg(app));
    }
    d.usb(&a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(args: &[&str]) -> i32 {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).map_or_else(|e| crate::exit::code(&e), |_| 0)
    }

    #[test]
    fn arguments() {
        let a = parse(&["--rsd", "h", "1", "p", "--console", "--symbolicate"].map(String::from)).unwrap();
        assert_eq!((a.rsd.unwrap(), a.console.as_deref(), a.symbolicate.as_deref()), (vec!["h".into(), "1".into(), "p".into()], Some("20"), Some("")));
        let a = parse(&["--over-tailnet", "100.1.2.3", "A.ipa", "--console=5", "--symbolicate", "out", "-u", "U"].map(String::from)).unwrap();
        assert_eq!((a.console.as_deref(), a.symbolicate.as_deref(), a.udid.as_deref()), (Some("5"), Some("out"), Some("U")));
        // the shell script's exit statuses: a missing value 1, anything unknown 2
        assert_eq!([code(&["--rsd", "h", "1"]), code(&["--over-tailnet", "h"]), code(&["--udid"]), code(&["--bogus"]), code(&["--lldb", "--attach"])], [1, 1, 1, 2, 0]);
        assert_eq!(lldb::launched_pid("x\nProcess launched with pid 4242\n"), Some("4242".into()));
        assert_eq!(lldb::launched_pid("Process launched with pid \n"), None);
    }
}
