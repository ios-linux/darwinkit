//! `x86sim dev device --lldb / --attach`: LLDB on the app on a USB iPhone. Mounts the personalized Developer Disk
//! Image, gives LLDB the phone's Swift runtime on disk (Linux LLDB misreads String from process memory), stops and
//! reinstalls the app (not with --attach), then attaches: by default over pymobiledevice3's in-process userspace
//! tunnel (no root) through a local debugserver forwarder; with --sudo through a kernel tunnel and `debugserver lldb`.
use super::{cache, ls, name, poll, quiet, rc, run, status, Dev, Killed};
use crate::dev::pins;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use sha2::Digest;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The Developer Disk Image (DDI_DIR, else the pinned one, downloaded and checked)
fn ddi() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("DDI_DIR").filter(|d| !d.is_empty()) {
        return Ok(d.into());
    }
    let dir = cache().join("iOS_DDI");
    let pin = pins::get("ddi");
    for (f, sha) in &pin.files {
        let p = dir.join(f);
        let sum = |p: &Path| -> Option<String> {
            let mut h = sha2::Sha256::new();
            std::io::copy(&mut std::fs::File::open(p).ok()?, &mut h).ok()?;
            Some(format!("{:x}", h.finalize()))
        };
        if sum(&p).as_ref() != Some(sha) {
            std::fs::create_dir_all(p.parent().unwrap())?;
            run(Command::new("curl")
                .args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", &format!("{}/{f}", pin.url())])
                .arg("-o")
                .arg(&p)
                .stdin(std::process::Stdio::null()))?;
            anyhow::ensure!(sum(&p).as_ref() == Some(sha), "{}: checksum mismatch, pinned {sha}", p.display());
        }
    }
    Ok(dir)
}

/// The image and trust cache of the DDI's build identity for this chip
fn identity(ddi: &Path, chip: i64) -> Result<(String, String)> {
    let m: plist::Value = plist::from_file(ddi.join("Restore/BuildManifest.plist"))?;
    let path = |b: &plist::Value, k: &str| b.as_dictionary()?.get("Manifest")?.as_dictionary()?.get(k)?.as_dictionary()?.get("Info")?.as_dictionary()?.get("Path")?.as_string().map(String::from);
    for b in m.as_dictionary().and_then(|d| d.get("BuildIdentities")).and_then(|v| v.as_array()).into_iter().flatten() {
        let ap = b.as_dictionary().and_then(|d| d.get("ApChipID")).and_then(|v| v.as_string()).and_then(|s| i64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
        if let (Some(dmg), Some(tc), true) = (path(b, "PersonalizedDMG"), path(b, "LoadableTrustCache"), ap == Some(chip)) {
            return Ok((dmg, tc));
        }
    }
    bail!("the Developer Disk Image has no build identity for chip {chip:#x}")
}

/// Strict allowlist for USB device version/build strings (`^[0-9A-Za-z._-]+$`, no `..` traversal).
fn validate_ios_token<'a>(label: &str, raw: &'a str) -> Result<&'a str> {
    anyhow::ensure!(
        !raw.is_empty()
            && raw.len() <= 64
            && raw != "."
            && raw != ".."
            && !raw.contains("..")
            && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "unsafe USB device {label}: {raw:?}"
    );
    Ok(raw)
}

/// Validates a string interpolated inside a double-quoted LLDB command or Python `SBFileSpec("...")`.
fn validate_lldb_quoted(label: &str, val: &str) -> Result<()> {
    anyhow::ensure!(
        !val.bytes().any(|b| b < 0x20 || b == 0x7f || matches!(b, b'"' | b'\\' | b'`')),
        "unsafe characters in LLDB {label}: {val:?}"
    );
    Ok(())
}

fn sysroot_dir(cache_dir: &Path, info: &Value) -> Result<PathBuf> {
    let v = |k: &str| -> Result<&str> {
        let s = info[k].as_str().with_context(|| format!("lockdown info has no {k}"))?;
        validate_ios_token(k, s)
    };
    let pv = v("ProductVersion")?;
    let bv = v("BuildVersion")?;
    Ok(cache_dir.join("DeviceSupport").join(format!("{pv} ({bv})")))
}

/// Static wrapper script executed under `sudo` for `--lldb --sudo`.
/// Reads `X86SIM_LLDB_SYSROOT` and optional `X86SIM_LLDB_PYTHONHOME` from the environment with zero
/// string interpolation and no `sed` metacharacter interpretation.
const LLDB_WRAP_SCRIPT: &str = r#"#!/bin/bash
set -euo pipefail
if [ -n "${X86SIM_LLDB_PYTHONHOME:-}" ]; then
  export PYTHONHOME="$X86SIM_LLDB_PYTHONHOME"
  export LD_LIBRARY_PATH="$X86SIM_LLDB_PYTHONHOME/lib"
fi
exec lldb "$@" < <(
  while IFS= read -r line || [ -n "$line" ]; do
    if [ "$line" = "platform select remote-ios" ]; then
      printf 'platform select remote-ios --sysroot "%s"\n' "$X86SIM_LLDB_SYSROOT"
    else
      printf '%s\n' "$line"
    fi
  done
)
"#;

fn write_lldb_wrap(tmp_dir: &Path) -> Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let wrap = tmp_dir.join("lldb-wrap");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&wrap)
        .with_context(|| format!("creating {}", wrap.display()))?;
    f.write_all(LLDB_WRAP_SCRIPT.as_bytes())?;
    Ok(wrap)
}

/// The phone's Swift runtime and libobjc out of its shared cache, once per iOS build
fn sysroot(d: &Dev, info: &Value, rsd: &[String]) -> Result<PathBuf> {
    let sym = sysroot_dir(&cache(), info)?;
    if sym.join("Symbols/usr/lib/swift/libswiftCore.dylib").is_file() {
        return Ok(sym);
    }
    println!("Copying the shared cache from the iPhone (once per iOS build, a few GB)");
    run(Command::new(&d.pmd3).args(["developer", "fetch-symbols", "download"]).arg(sym.join("dsc")).args(rsd))?;
    let dsc = find(&sym.join("dsc"), "dyld_shared_cache_arm64e").context("fetch-symbols left no dyld_shared_cache_arm64e")?;
    let o = Command::new(&d.ipsw).args(["dyld", "info"]).arg(&dsc).arg("--dylibs").stderr(Stdio::null()).output()?;
    let libs: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| l.rsplit(' ').next().and_then(|t| t.find('/').map(|i| t[i..].to_string())))
        .filter(|p| (p.starts_with("/usr/lib/swift/") || p.starts_with("/usr/lib/libobjc")) && !p.contains(".."))
        .collect();
    anyhow::ensure!(!libs.is_empty(), "ipsw dyld info listed no Swift runtime in {}", dsc.display());
    for p in libs {
        let (dir, name) = p.rsplit_once('/').unwrap();
        let to = sym.join(format!("Symbols{dir}"));
        std::fs::create_dir_all(&to)?;
        run(Command::new(&d.ipsw).args(["dyld", "extract"]).arg(&dsc).args([name, "--slide", "-o"]).arg(&to).stdout(Stdio::null()))?;
    }
    Ok(sym)
}

/// The first file named NAME under DIR (any depth)
fn find(dir: &Path, n: &str) -> Option<PathBuf> {
    ls(dir).into_iter().find_map(|p| if p.is_dir() { find(&p, n) } else { (name(&p) == n).then_some(p) })
}

/// The debugserver forwarder: a session of its own (Ctrl-C at LLDB's prompt must not reach it). Stopped with SIGINT
/// once LLDB's connection is closed, never SIGKILL (killing a pymobiledevice3 client mid-request can crash usbmuxd).
struct Forwarder {
    child: Child,
    log: PathBuf,
}

impl Forwarder {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        let pid = self.child.id() as i32;
        if self.child.try_wait().is_ok_and(|s| s.is_none()) {
            if self.log().contains("connection established") {
                poll(5.0, || self.log().contains("was closed"));
            }
            // SAFETY: signals to our own child
            unsafe { libc::kill(pid, libc::SIGINT) };
            if !poll(5.0, || self.child.try_wait().is_ok_and(|s| s.is_some())) {
                eprintln!("WARNING: debugserver forwarder {pid} ignored SIGINT; sending SIGTERM");
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.log);
    }
}

/// A TCP port in LISTEN state on this host (as `ss -ltn`; connecting would make the forwarder dial the phone)
fn listening(port: u16) -> bool {
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|f| {
        std::fs::read_to_string(f).unwrap_or_default().lines().skip(1).any(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            c.len() > 3 && c[3] == "0A" && c[1].rsplit(':').next().and_then(|p| u16::from_str_radix(p, 16).ok()) == Some(port)
        })
    })
}

/// "Process launched with pid N" in pymobiledevice3's output
pub(super) fn launched_pid(out: &str) -> Option<String> {
    out.lines().find_map(|l| l.strip_prefix("Process launched with pid ").filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).map(String::from))
}

pub(super) fn session(d: &Dev) -> Result<()> {
    let ddi = ddi()?;
    let o = Command::new(&d.pmd3).args(["lockdown", "info"]).args(&d.udid).stderr(Stdio::inherit()).output()?;
    status(o.status.success(), rc(o.status))?;
    let info: Value = serde_json::from_slice(&o.stdout).context("lockdown info did not return JSON")?;
    // the userspace tunnel by default (no root); --sudo: a kernel tunnel instead
    let us: Vec<String> = if d.sudo { vec![] } else { vec!["--userspace".into()] };
    let pmd3 = |args: &[&str]| {
        let mut c = if d.sudo { Command::new("sudo") } else { Command::new(&d.pmd3) };
        if d.sudo {
            c.arg(&d.pmd3);
        }
        c.args(args).args(&d.udid).args(&us);
        c
    };
    let mounted = pmd3(&["mounter", "list"]).stderr(Stdio::null()).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().contains("personalized"));
    if !mounted {
        let (dmg, tc) = identity(&ddi, info["ChipID"].as_i64().context("lockdown info has no ChipID")?)?;
        let r = ddi.join("Restore");
        if !pmd3(&["mounter", "mount-personalized"]).arg(r.join(dmg)).arg(r.join(tc)).arg(r.join("BuildManifest.plist")).status()?.success() {
            bail!("mount-personalized failed{}", if d.sudo { "" } else { "; retry with --sudo" });
        }
    }
    let mut rsd = us.clone();
    let mut _tunnel = None;
    if d.sudo {
        let log = d.tmp.join("tunnel.log");
        let f = std::fs::File::create(&log)?;
        _tunnel = Some(Killed(Command::new("sudo").arg(&d.pmd3).args(["lockdown", "start-tunnel"]).args(&d.udid).stdout(f.try_clone()?).stderr(f).spawn()?));
        let text = || std::fs::read_to_string(&log).unwrap_or_default();
        poll(30.0, || text().contains("RSD Port"));
        let t = text();
        let after = |k: &str| t.lines().find_map(|l| l.split_once(k)).map(|(_, v)| v.split(' ').next().unwrap_or("").to_string());
        let port = after("RSD Port: ").map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>()).unwrap_or_default();
        if port.is_empty() {
            print!("{t}");
            return Err(quiet(1));
        }
        rsd = vec!["--rsd".into(), after("RSD Address: ").unwrap_or_default(), port];
    }
    let sym = sysroot(d, &info, &rsd)?;
    // stop the running app (needs the DDI), then install over it; --attach leaves it alone
    let yml = super::yml_bundle_id().unwrap_or_default();
    let bid = d.installed_bid(&yml, &[])?;
    if !d.attach {
        if !bid.is_empty() {
            let _ = Command::new(&d.pmd3).args(["developer", "dvt", "pkill", "--bundle", &bid]).args(&rsd).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        run(Command::new(&d.xt).arg("install").args(&d.udid).arg(super::first_app().unwrap_or_default()))?;
    }
    let bid = d.installed_bid(&yml, &[])?;
    anyhow::ensure!(!bid.is_empty(), "app not found on the device after install");
    // LLDB_CMDS: LLDB commands to run after the attach, one per line
    let cmds: Vec<String> = std::env::var("LLDB_CMDS").unwrap_or_default().lines().filter(|l| !l.is_empty()).map(String::from).collect();
    let pyhome = std::env::var("LLDB_PYTHONHOME").ok().filter(|p| !p.is_empty());
    if d.sudo {
        // pymobiledevice3 sends its own "platform select remote-ios": LLDB through a static wrapper
        // that reads X86SIM_LLDB_SYSROOT (and optional X86SIM_LLDB_PYTHONHOME) from the environment.
        let sym_str = sym.to_str().context("sysroot path is not valid UTF-8")?;
        validate_lldb_quoted("sysroot", sym_str)?;
        if let Some(p) = &pyhome {
            validate_lldb_quoted("PYTHONHOME", p)?;
        }
        let wrap = write_lldb_wrap(&d.tmp)?;
        let mut c = Command::new("sudo");
        c.arg("env")
            .arg(format!("PATH={}", std::env::var("PATH").unwrap_or_default()))
            .arg(format!("X86SIM_LLDB_SYSROOT={sym_str}"));
        if let Some(p) = &pyhome {
            c.arg(format!("X86SIM_LLDB_PYTHONHOME={p}"));
        }
        c.arg(&d.pmd3).args(["developer", "debugserver", "lldb", &bid]).args(&rsd).arg("--lldb-command").arg(&wrap);
        for l in &cmds {
            c.args(["-c", l]);
        }
        return run(&mut c);
    }
    userspace(d, &bid, &us, &sym, &cmds, pyhome)
}

/// `debugserver lldb` refuses the userspace tunnel (its lldb cannot reach the in-process tunnel address): forward
/// debugserver to a local port and drive LLDB with the same steps it sends, with two changes: `process connect` runs
/// async (synchronous, LLDB waits forever for a stop from a debugserver that has no process yet), and
/// memory-module-load-level is minimal (LLDB_LOAD_LEVEL; images not in the sysroot are otherwise read from process
/// memory in 512-byte reads, minutes over the tunnel: system frames then show module names only).
fn userspace(d: &Dev, bid: &str, us: &[String], sym: &Path, cmds: &[String], pyhome: Option<String>) -> Result<()> {
    let mut lldb = d.toolchain.as_ref().map(|t| t.join("lldb")).filter(|l| l.is_file()).unwrap_or_else(|| "lldb".into());
    let mut sdk = None;
    // Swift expressions (p / po) need the iOS SDK's Swift resource dir (see shadow()); LLDB_PLAIN=1: frame variable only
    if std::env::var("LLDB_PLAIN").unwrap_or_default().is_empty() {
        match shadow() {
            Ok((l, s)) => (lldb, sdk) = (l, Some(s)),
            Err(e) => eprintln!("note: Swift expressions (p/po) unavailable: {e:#}"),
        }
    }
    let o = Command::new(&d.pmd3).args(["apps", "list"]).args(&d.udid).stderr(Stdio::null()).output()?;
    let apps: Value = serde_json::from_slice(&o.stdout).context("apps list did not return JSON")?;
    let remote = apps[bid]["Path"].as_str().with_context(|| format!("apps list has no path for {bid}"))?;
    // none: status 2, as ls gave it
    let app = super::first_app().ok_or_else(|| crate::exit::fail(2, "no xtool/*.app"))?;
    let exe = super::executable(&app)?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    // the forwarder first, so a suspended launch is attached quickly (launch watchdog)
    let log = d.tmp.join("forwarder.log");
    let f = std::fs::File::create(&log)?;
    let mut c = Command::new(&d.pmd3);
    c.args(["developer", "debugserver", "start-server", "--local-port", &port.to_string()]).args(us).stdin(Stdio::null()).stdout(f.try_clone()?).stderr(f);
    // SAFETY: setsid in the child before exec
    unsafe { c.pre_exec(|| (libc::setsid() >= 0).then_some(()).ok_or_else(std::io::Error::last_os_error)) };
    let mut fwd = Forwarder { child: c.spawn()?, log };
    poll(60.0, || fwd.child.try_wait().is_ok_and(|s| s.is_some()) || (fwd.log().contains("Started port forwarding") && listening(port)));
    if !listening(port) {
        eprint!("debugserver forwarder did not start:\n{}", fwd.log());
        return Err(quiet(1));
    }
    let o = Command::new(&d.pmd3).args(["developer", "dvt", "process-id-for-bundle-id", bid]).args(us).stderr(Stdio::inherit()).output()?;
    status(o.status.success(), rc(o.status))?;
    let mut pid = String::from_utf8_lossy(&o.stdout).lines().last().unwrap_or("").trim().to_string();
    let mut launched = false;
    if !pid.parse::<i64>().is_ok_and(|p| p > 0) {
        // not running (stopped before the install): launched suspended, so startup breakpoints hit
        let o = Command::new(&d.pmd3).args(["developer", "dvt", "launch", bid, "--suspended", "--no-kill-existing"]).args(us).stderr(Stdio::inherit()).output()?;
        pid = launched_pid(&String::from_utf8_lossy(&o.stdout)).context("dvt launch --suspended printed no pid")?;
        launched = true;
    }
    let sym_str = sym.to_str().context("sysroot path is not valid UTF-8")?;
    validate_lldb_quoted("sysroot", sym_str)?;
    let local_exe = std::env::current_dir()?.join(&app).join(&exe);
    let local_exe_str = local_exe.to_str().context("app executable path is not valid UTF-8")?;
    validate_lldb_quoted("executable path", local_exe_str)?;
    let remote_exe = format!("{remote}/{exe}");
    validate_lldb_quoted("remote executable path", &remote_exe)?;
    println!("Attaching to pid {pid}");
    let mut c = Command::new(&lldb);
    let mut o = |s: String| {
        c.args(["-o", &s]);
    };
    o(format!("settings set target.memory-module-load-level {}", std::env::var("LLDB_LOAD_LEVEL").ok().filter(|l| !l.is_empty()).as_deref().unwrap_or("minimal")));
    o(format!("platform select remote-ios --sysroot \"{sym_str}\""));
    if let Some(s) = sdk {
        let sdk_str = s.to_str().context("SDK path is not valid UTF-8")?;
        validate_lldb_quoted("SDK path", sdk_str)?;
        // the shadow lldb's SwiftShims and stdlib modules are in the SDK
        o(format!("settings set target.sdk-path \"{sdk_str}\""));
    }
    o(format!("target create \"{local_exe_str}\""));
    o(format!("script lldb.target.module[0].SetPlatformFileSpec(lldb.SBFileSpec(\"{remote_exe}\"))"));
    o("script lldb.debugger.SetAsync(True)".into());
    o(format!("process connect connect://127.0.0.1:{port}"));
    // waits for the connection; none: LLDB quits with 1
    o("script import time; ok = any(lldb.target.GetProcess().IsValid() or time.sleep(0.1) for _ in range(100)); ok or lldb.debugger.HandleCommand('quit 1'); assert ok, 'process connect: no debugserver connection'".into());
    o("script lldb.debugger.SetAsync(False)".into());
    o(format!("process attach --pid {pid}"));
    for l in cmds {
        o(l.clone());
    }
    if let Some(p) = pyhome {
        c.env("LD_LIBRARY_PATH", format!("{p}/lib")).env("PYTHONHOME", p);
    }
    let code = rc(c.status().with_context(|| format!("running {}", lldb.display()))?);
    if code != 0 && launched {
        eprintln!("lldb exited with {code}; pid {pid} may be left suspended (relaunch the app)");
    }
    drop(fwd);
    status(code == 0, code)
}

// ---------------------------------------------------------------------------------------------------------------
// the shadow toolchain

/// An lldb that evaluates Swift expressions for an iOS app, and the iPhoneOS SDK for `target.sdk-path`.
///
/// For an iOS target, Linux LLDB looks for an Xcode Swift resource dir, finds none and falls back to its own Linux
/// usr/lib/swift, whose CoreFoundation module shadows the SDK's: every expression fails ("missing required module
/// 'SwiftShims'"). LLDB takes the resource dir from <dir of liblldb.so>/swift after resolving links, with no setting
/// for it, so a shadow of the toolchain holds a real liblldb (a hard link, or a copy across filesystems or with
/// LLDB_IOS_SHADOW_COPY=1) next to a lib/swift made of the SDK's XcodeDefault toolchain entries (what xtool builds
/// against) plus the toolchain's linux/ and host/; LLDB's Python package is mirrored with its _lldb.so pointing at
/// the shadow liblldb (Python must not map the toolchain's copy too); everything else links to the toolchain. It
/// lives in $XDG_CACHE_HOME/omarchy-apple-dev/lldb-ios/<hash of the toolchain path>; a stamp written last records
/// what it was built from, and any difference rebuilds it (one builder at a time; a lock).
pub fn shadow() -> Result<(PathBuf, PathBuf)> {
    let swift = super::which("swift").context("no swift on PATH")?;
    let real = swift.canonicalize()?.parent().and_then(Path::parent).context("swift's toolchain")?.to_path_buf();
    let bundle = crate::dev::sdk_bundle();
    let rd = bundle.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift");
    let sdk = bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
    anyhow::ensure!(rd.is_dir(), "no SDK resource dir at {}", rd.display());
    anyhow::ensure!(sdk.is_dir(), "no iPhoneOS SDK at {}", sdk.display());
    anyhow::ensure!(real.join("bin/lldb").is_file(), "no lldb in {}/bin", real.display());
    let is_versioned = |n: &str| n.strip_prefix("liblldb.so.").is_some_and(|v| v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty()));
    let lib = ls(real.join("lib")).iter().map(|p| name(p)).find(|n| is_versioned(n)).with_context(|| format!("no liblldb.so.X.Y.Z in {}/lib", real.display()))?;
    // LLDB's Python package: the one whose _lldb*.so is this liblldb
    let real_lib = real.join("lib").join(&lib).canonicalize()?;
    let mut inits = vec![];
    walk(&real, &real, 6, &mut inits);
    inits.sort();
    let pkg = inits.into_iter().find(|d| lldb_sos(&real.join(d)).iter().any(|so| so.canonicalize().is_ok_and(|p| p == real_lib)));
    let cache = crate::dev::xdg("XDG_CACHE_HOME", ".cache").join("omarchy-apple-dev/lldb-ios");
    let key = crate::hex(&sha2::Sha256::digest(real.as_os_str().as_encoded_bytes())[..6]);
    let shadow = cache.join(key);
    let copy = std::env::var("LLDB_IOS_SHADOW_COPY").ok().filter(|c| !c.is_empty()).unwrap_or("0".into());
    let st = |p: &Path| -> Result<String> {
        let m = std::fs::metadata(p)?;
        Ok(format!("{} {}", m.len(), std::os::unix::fs::MetadataExt::mtime(&m)))
    };
    let stamp = format!(
        "version 1\ntoolchain {}\nresources {}\npython {}\ncopy {copy}\nlldb {}\n{lib} {}\n",
        real.display(),
        rd.display(),
        pkg.as_deref().unwrap_or("none"),
        st(&real.join("bin/lldb"))?,
        st(&real.join("lib").join(&lib))?
    );
    let out = (shadow.join("usr/bin/lldb"), sdk);
    let current = || std::fs::read_to_string(shadow.join(".stamp")).is_ok_and(|s| s == stamp);
    if current() {
        return Ok(out);
    }
    std::fs::create_dir_all(&cache)?;
    let lock = std::fs::File::create(cache.join(".lock"))?;
    // SAFETY: flock on an open file; released when it closes
    unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) };
    if current() {
        return Ok(out);
    }
    // holding the lock, no other build runs: clear what killed builds left
    for p in ls(&cache).into_iter().filter(|p| name(p).starts_with(".build.") || name(p).starts_with(".old.")) {
        let _ = std::fs::remove_dir_all(p);
    }
    let tmp = crate::dev::setup::pods::tempdir(&cache, ".build")?;
    build_shadow(&real, &rd, &lib, pkg.as_deref(), copy == "1", &tmp.0)?;
    std::fs::write(tmp.0.join(".stamp"), &stamp)?;
    // an lldb still running from the old tree keeps its mapped files
    if shadow.exists() {
        let old = cache.join(format!(".old.{}", std::process::id()));
        let _ = std::fs::rename(&shadow, &old);
        let _ = std::fs::remove_dir_all(&old);
    }
    std::fs::rename(&tmp.0, &shadow).with_context(|| format!("could not put the tree in place at {}", shadow.display()))?;
    Ok(out)
}

/// Package dirs (relative to ROOT) holding `*-packages/lldb/__init__.py`, at most DEPTH levels down (not lib/swift)
fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        if rel == "lib/swift" {
            continue;
        }
        if e.file_type().is_ok_and(|t| t.is_dir()) && depth > 1 {
            walk(root, &p, depth - 1, out);
        } else if rel.ends_with("/lldb/__init__.py") && rel.rsplit('/').nth(2).is_some_and(|d| d.ends_with("-packages")) {
            out.push(rel.trim_end_matches("/__init__.py").to_string());
        }
    }
}

fn lldb_sos(dir: &Path) -> Vec<PathBuf> {
    ls(dir).into_iter().filter(|p| name(p).starts_with("_lldb") && name(p).ends_with(".so")).collect()
}

fn build_shadow(real: &Path, rd: &Path, lib: &str, pkg: Option<&str>, copy: bool, tmp: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;
    let u = tmp.join("usr");
    std::fs::create_dir_all(u.join("bin"))?;
    std::fs::create_dir_all(u.join("lib/swift"))?;
    let place = |from: &Path, to: &Path| -> Result<()> {
        if copy || std::fs::hard_link(from, to).is_err() {
            std::fs::copy(from, to)?;
        }
        Ok(())
    };
    place(&real.join("bin/lldb"), &u.join("bin/lldb"))?;
    place(&real.join("lib").join(lib), &u.join("lib").join(lib))?;
    // liblldb.so.21.0.0 <- liblldb.so.21.0 <- liblldb.so, all inside the shadow
    let mid = &lib[..lib.rfind('.').unwrap()];
    symlink(lib, u.join("lib").join(mid))?;
    symlink(mid, u.join("lib/liblldb.so"))?;
    let entries = |d: &Path, dots: bool| -> Vec<(String, PathBuf)> { ls(d).into_iter().map(|p| (name(&p), p)).filter(|(n, _)| dots || !n.starts_with('.')).collect() };
    let exists = |p: &Path| p.symlink_metadata().is_ok();
    for (n, e) in entries(&real.join("lib"), false) {
        if n != "swift" && !n.starts_with("liblldb.so") {
            symlink(e, u.join("lib").join(n))?;
        }
    }
    for (n, e) in entries(rd, false) {
        if n != "host" && n != "linux" {
            symlink(e, u.join("lib/swift").join(n))?;
        }
    }
    symlink(real.join("lib/swift/linux"), u.join("lib/swift/linux"))?;
    symlink(real.join("lib/swift/host"), u.join("lib/swift/host"))?;
    // the dirs on the way to the Python package are real dirs whose other entries link to the toolchain
    if let Some(pkg) = pkg {
        let mut path = PathBuf::new();
        for part in pkg.split('/') {
            path.push(part);
            if u.join(&path).symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                std::fs::remove_file(u.join(&path))?;
            }
            std::fs::create_dir_all(u.join(&path))?;
            for (n, e) in entries(&real.join(&path), true) {
                if !exists(&u.join(&path).join(&n)) {
                    symlink(e, u.join(&path).join(n))?;
                }
            }
        }
        // _lldb.so links to liblldb by a relative path: the same link inside the shadow
        for so in lldb_sos(&real.join(pkg)) {
            if let Ok(t) = std::fs::read_link(&so) {
                let to = u.join(pkg).join(so.file_name().unwrap());
                let _ = std::fs::remove_file(&to);
                symlink(t, to)?;
            }
        }
    }
    for (n, e) in entries(real, false) {
        if !exists(&u.join(&n)) {
            symlink(e, u.join(n))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sysroot_dir_validates_usb_product_and_build_versions() {
        let base = Path::new("/cache");
        let ok = sysroot_dir(base, &json!({"ProductVersion": "18.3.1", "BuildVersion": "22D68_rc-1"})).unwrap();
        assert_eq!(ok, PathBuf::from("/cache/DeviceSupport/18.3.1 (22D68_rc-1)"));

        for bad in [
            json!({"ProductVersion": "../../etc", "BuildVersion": "22D68"}),
            json!({"ProductVersion": "18.3", "BuildVersion": "$(id)"}),
            json!({"ProductVersion": "18.3\";id;\"", "BuildVersion": "22D68"}),
            json!({"ProductVersion": "18.3", "BuildVersion": "22D68|touch /tmp/pwn"}),
            json!({"ProductVersion": "..", "BuildVersion": "22D68"}),
            json!({"ProductVersion": "18..3", "BuildVersion": "22D68"}),
            json!({"ProductVersion": "18.3\nplatform shell id", "BuildVersion": "22D68"}),
            json!({"ProductVersion": "", "BuildVersion": "22D68"}),
        ] {
            assert!(sysroot_dir(base, &bad).is_err(), "must reject malicious lockdown info {bad}");
        }
    }

    #[test]
    fn lldb_quoted_validation_blocks_injection() {
        validate_lldb_quoted("sysroot", "/home/u/.cache/DeviceSupport/18.3 (22D68)").unwrap();
        for bad in ["a\"b", "a\\b", "a`id`b", "a\nb", "a\rb", "a\0b"] {
            assert!(validate_lldb_quoted("sysroot", bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn lldb_wrap_is_static_0700_exclusive_and_never_executes_shell_metachars() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::dev::setup::pods::tempdir(&std::env::temp_dir(), "x86sim-lldbwrap-test").unwrap();
        let wrap = write_lldb_wrap(&tmp.0).unwrap();
        assert_eq!(std::fs::symlink_metadata(&wrap).unwrap().permissions().mode() & 0o777, 0o700);
        // Exclusive creation: a second write refuses to overwrite an existing wrapper.
        assert!(write_lldb_wrap(&tmp.0).is_err());

        // Provide a fake `lldb` binary on PATH that echoes stdin, and pass shell/sed metacharacters in
        // X86SIM_LLDB_SYSROOT to verify they are printed verbatim without execution or `sed` expansion.
        let fake_bin = tmp.0.join("bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let fake_lldb = fake_bin.join("lldb");
        std::fs::write(&fake_lldb, "#!/bin/sh\ncat\n").unwrap();
        std::fs::set_permissions(&fake_lldb, std::fs::Permissions::from_mode(0o755)).unwrap();

        let marker = tmp.0.join("pwned");
        let hostile_sysroot = format!("/tmp/x&$(touch {})|1", marker.display());
        let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());
        let mut child = Command::new(&wrap)
            .env("PATH", path_env)
            .env("X86SIM_LLDB_SYSROOT", &hostile_sysroot)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"platform select remote-ios\nbt\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!marker.exists(), "command substitution inside sysroot must never execute");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout, format!("platform select remote-ios --sysroot \"{hostile_sysroot}\"\nbt\n"));
    }
}
