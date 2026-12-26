//! `x86sim dev setup`: what the dev toolchain installs, user-local and without sudo (system packages are shown as a
//! command). Install locations are the ones omarchy-apple-dev used, so nothing is downloaded again.
use super::{build, load_settings, new_project, save_settings, BuildOpts};
use super::{command, dev_home, env, home, linux_id, pins, sdk_bundle, stream, swift, which, work_dir, SWIFT_VERSION};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub mod curses;
pub mod device;
pub mod dotnet;
pub mod flutter;
pub mod gen;
pub mod job;
pub mod nosdk;
pub mod pods;
pub mod rust;
pub mod sdk;
pub mod swiftbuild;

/// What setup steps report through, line by line
pub type Say<'a> = &'a mut dyn FnMut(&str);

/// The install mode (the `mode` setting, ~/.config/omarchy-apple-dev/mode): full (the SDK from Xcode.xip) or no-xcode
/// (a sysroot cut from an iPhone or Apple's public iOS update); "" before the first setup
pub fn mode() -> String {
    std::fs::read_to_string(mode_file()).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn mode_file() -> PathBuf {
    home().join(".config/omarchy-apple-dev/mode")
}

/// A command with env() and the Swift toolchain's own bin dir first on PATH (its clang and lldb: a system clang of
/// another version breaks SwiftUI builds against the SDK)
pub fn tc_command(prog: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = command(prog);
    if let Some(dir) = which("swift").and_then(|s| std::fs::canonicalize(s).ok()).and_then(|s| s.parent().map(Path::to_path_buf)) {
        let path = env().into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
        c.env("PATH", format!("{}:{path}", dir.display()));
    }
    c
}

/// Downloads a pinned file (curl) and checks its SHA-256
pub fn download(pin: &pins::Pin, to: &Path, say: Say) -> Result<()> {
    use sha2::Digest;
    let url = pin.url();
    let want = pin.sha256()?.to_string();
    let mut c = Command::new("curl");
    c.args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-o"]).arg(to).arg(&url).stdin(Stdio::null());
    anyhow::ensure!(stream(c, say)? == 0, "download failed: {url}");
    let mut h = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(to)?, &mut h)?;
    let got = format!("{:x}", h.finalize());
    if got != want {
        let _ = std::fs::remove_file(to);
        anyhow::bail!("checksum mismatch for {url}: {got}, pinned {want}");
    }
    Ok(())
}

/// swift.org's build for this distribution (directory, file suffix)
fn swift_flavor() -> (&'static str, &'static str) {
    let (id, like, ver) = linux_id();
    let fam = format!("{id} {like}");
    if fam.contains("ubuntu") || fam.contains("debian") {
        if id == "debian" {
            return ("debian12", "debian12");
        }
        if ver.starts_with("22.") {
            return ("ubuntu2204", "ubuntu22.04");
        }
        return ("ubuntu2404", "ubuntu24.04");
    }
    // Fedora, RHEL and everything else (Arch: with the narrow-curses aliases, curses.rs)
    ("ubi9", "ubi9")
}

pub fn swift_url() -> String {
    let (d, f) = swift_flavor();
    format!("https://download.swift.org/swift-{SWIFT_VERSION}-release/{d}/swift-{SWIFT_VERSION}-RELEASE/swift-{SWIFT_VERSION}-RELEASE-{f}.tar.gz")
}

/// Installs swift.org's toolchain into dev_home()/toolchains and links dev_home()/swift to it (no root). env() puts it
/// first on PATH for everything the toolchain runs.
pub fn install_swift(say: &mut dyn FnMut(&str)) -> Result<()> {
    let base = dev_home();
    let (_, f) = swift_flavor();
    let name = format!("swift-{SWIFT_VERSION}-RELEASE-{f}");
    let dest = base.join("toolchains").join(&name);
    std::fs::create_dir_all(base.join("toolchains"))?;
    if !dest.join("usr/bin/swift").exists() {
        let url = std::env::var("X86SIM_DEV_SWIFT_URL").unwrap_or_else(|_| swift_url());
        let tgz = base.join(format!("{name}.tar.gz"));
        say(&format!("== swift: download {url}"));
        let mut c = Command::new("curl");
        c.args(["-fL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-C", "-", "--progress-bar", "-o"])
            .arg(&tgz)
            .arg(&url)
            .stdin(Stdio::null());
        anyhow::ensure!(stream(c, say)? == 0, "download failed");
        say(&format!("== swift: unpack into {}", dest.display()));
        let tmp = base.join("toolchains").join(format!(".{name}.tmp"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        // keep the usr/ level: SwiftPM finds the toolchain by walking up from the binary to usr/lib/swift
        let mut t = Command::new("tar");
        t.arg("-xzf").arg(&tgz).arg("--strip-components=1").arg("-C").arg(&tmp);
        anyhow::ensure!(stream(t, say)? == 0, "unpacking failed");
        anyhow::ensure!(tmp.join("usr/bin/swift").exists(), "no usr/bin/swift in the archive");
        std::fs::rename(&tmp, &dest)?;
        let _ = std::fs::remove_file(&tgz);
    }
    let link = base.join("swift");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(dest.strip_prefix(&base).unwrap_or(&dest), &link)?;
    say("== swift: check");
    // a toolchain built for RHEL / Ubuntu needs the narrow curses sonames (Arch has only the wide ones)
    let runs =
        |bin: &str| Command::new(dest.join("usr/bin").join(bin)).arg("--version").envs(env()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !runs("swift-frontend") || !runs("swift") {
        say("the toolchain misses libraries this system names differently: adding aliases");
        curses::compat(&dest, say)?;
        anyhow::ensure!(runs("swift"), "swift still does not start (see the unresolved libraries above)");
    }
    let (p, ver) = swift().context("swift still not found")?;
    say(&format!("Swift {ver} at {}", p.display()));
    Ok(())
}

/// Sets up the Swift toolchain's lldb for `x86sim debug` (crate::swiftlldb). Returns 0, or 1 with the reason said.
pub fn setup_lldb(say: &mut dyn FnMut(&str)) -> Result<i32> {
    match crate::swiftlldb::setup(say) {
        Ok(_) => Ok(0),
        Err(e) => {
            say(&format!("swift lldb: {e:#}"));
            Ok(1)
        }
    }
}

/// Warns about the system tools the toolchain needs that are missing (x86Sim never installs system packages)
fn warn_user_tools(say: Say) {
    for t in ["zip", "python3", "git", "cc", "pkg-config", "pdftocairo", "heif-convert"] {
        if which(t).is_none() {
            say(&format!("WARNING: {t} is missing; ask an admin for it"));
        }
    }
    let pc = Command::new("pkg-config").args(["--exists", "libimobiledevice-1.0", "openssl"]).stdin(Stdio::null()).stderr(Stdio::null()).status();
    if !pc.is_ok_and(|s| s.success()) {
        say("WARNING: libimobiledevice or openssl headers are missing (xtool build); ask an admin for them");
    }
    // lldb links one libpython3.x (3.12 for Swift 6.4); device runs with LLDB need it
    if let Ok(root) = sdk::toolchain_root() {
        for l in std::fs::read_dir(root.join("usr/lib")).into_iter().flatten().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("liblldb.so")) {
            let o = Command::new("ldd").arg(l.path()).stderr(Stdio::null()).output();
            let text = o.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
            let mut miss: Vec<&str> = text.lines().filter(|l| l.contains("not found")).filter_map(|l| l.split_whitespace().next()).collect();
            miss.sort();
            miss.dedup();
            if !miss.is_empty() {
                say(&format!("WARNING: lldb needs {}; ask an admin for it", miss.join(" ")));
            }
        }
    }
}

/// The toolchain (xtool, rcodesign, ipsw, pymobiledevice3), then the build files for the mode: the Darwin SDK from an
/// Xcode.xip (full), or the sysroot from an iPhone / Apple's iOS update (no-xcode); CocoaPods and the Rust targets
/// with it. `repair` rewrites the tool files other programs run (the upgrade from an older install) and re-registers
/// the SDK into the Swift toolchain on PATH (after a toolchain swap); nothing is downloaded. Returns the exit status
/// (1 when the SDK still needs an Xcode.xip).
pub fn run_installer(mode: Option<&str>, xip: Option<&Path>, repair: bool, say: Say) -> Result<i32> {
    if let Some(x) = xip {
        anyhow::ensure!(x.is_file(), "{} is not a file", x.display());
    }
    let mut rc = match toolchain(mode, xip, repair, say) {
        Ok(rc) => rc,
        Err(e) => {
            say(&format!("error: {e:#}"));
            1
        }
    };
    // Apple's simulator parts the phones run (SimulatorHID, CoreSimulatorBridge) and Apple's xcresulttool and xctest
    // agents from the same Xcode, in one read of the archive: needed, so a failure fails the step
    if let Some(x) = xip.filter(|_| rc == 0) {
        say("== xcode: Apple's simulator parts, xcresulttool for the phones");
        if let Err(e) = crate::xctest::xcrt::setup(x, say) {
            say(&format!("Apple's simulator parts / xcresulttool: {e:#}; retry: x86sim dev setup sdk --xip <Xcode.xip>"));
            rc = 1;
        }
    }
    // the same Xcode's 3D device models (the iPhone Duo's, for the 3D phone): a failure here fails nothing else
    if let Some(x) = xip.filter(|_| rc == 0) {
        say("== xcode: 3D device models");
        if let Err(e) = crate::devicemodel::extract(x, say) {
            say(&format!("device models: {e:#} (the 3D phone keeps its own model)"));
        }
    }
    Ok(rc)
}

fn toolchain(mode: Option<&str>, xip: Option<&Path>, repair: bool, say: Say) -> Result<i32> {
    let mode = match mode.filter(|m| !m.is_empty()).map(String::from).unwrap_or_else(self::mode) {
        m if m.is_empty() => "full".to_string(),
        m => m,
    };
    anyhow::ensure!(matches!(mode.as_str(), "full" | "no-xcode"), "unknown mode '{mode}': use full or no-xcode");
    let expected = &pins::get("xtool").sdk_stamp;
    if repair {
        // every tool file other programs run (an older install's pointed into omarchy-apple-dev's checkout)
        say(&format!("== tool files: {} rewritten", super::tools::write_wrappers()?));
        // the venv first: the no-Xcode repair needs it too
        device::ensure_venv(say)?;
        if mode == "no-xcode" {
            say("Mode no-xcode: rebuilding the sysroot (from a connected iPhone, or Apple's public iOS update download)");
            return nosdk::setup(say);
        }
        let (p, v) = swift().context("no swift on PATH: x86sim dev setup swift")?;
        say(&format!("Swift {v} ({})", p.display()));
        sdk::keep_installed_actool()?;
        let (note, plan) = sdk::repair_plan(&sdk::cache_dir(), expected, xip, sdk::source_app().as_deref());
        if let Some(n) = note {
            say(&n);
        }
        let from = match plan {
            sdk::Plan::Register(c) => {
                sdk::register(&c, say)?;
                c.display().to_string()
            }
            sdk::Plan::Build(src) => sdk::build_and_register(&src, say)?.display().to_string(),
            _ => {
                say(&format!("No usable cached SDK in {}, no Xcode.xip given, and no ~/xcode-apple-sdk-src/Xcode.app: nothing to repair from. Run x86sim dev setup sdk --xip <Xcode {}.xip> once to build the cache for next time.", sdk::cache_dir().display(), matching_xcode()));
                return Ok(1);
            }
        };
        sdk::complete(say)?;
        if swiftbuild::sweetpad().is_some() {
            swiftbuild::complete_bundle(&sdk_bundle(), say)?;
        }
        sdk::survive_status(&from, say);
        return Ok(0);
    }
    std::fs::create_dir_all(mode_file().parent().unwrap())?;
    std::fs::write(mode_file(), format!("{mode}\n"))?;
    say(&format!("== Mode: {mode}"));
    say(&format!("== 1-2. User-only install: using {}", which("swift").map(|p| p.display().to_string()).unwrap_or_else(|| "no swift on PATH".into())));
    let (_, v) = swift().context("no swift on PATH: x86sim dev setup swift")?;
    say(&format!("Swift version {v}"));
    warn_user_tools(say);

    say("== 3. xtool (built from source), rcodesign and ipsw");
    sdk::install_xtool(say)?;
    let mut c = command(home().join(".local/bin/xtool"));
    c.arg("--version");
    stream(c, say)?;
    device::install_rcodesign(say)?;
    device::install_ipsw(say)?;

    say("== 4. pymobiledevice3 in a venv");
    device::ensure_venv(say)?;

    if mode == "no-xcode" {
        say("== 5. Build files, no Xcode download (iPhone or Apple's public iOS update)");
        let rc = nosdk::setup(say)?;
        if rc != 0 {
            return Ok(rc);
        }
        say("== 5b. Swift standard library for iOS, built from source (about 4 minutes)");
        nosdk::build_stdlib(say)?;
        say("== 5c. Swift framework overlays for iOS");
        nosdk::overlays(say)?;
        say("== 7. Apple ID sign-in (interactive, needed before device deploys): x86sim dev auth");
        return Ok(0);
    }

    say("== 6. Darwin SDK registration");
    let bundle = sdk_bundle();
    let (note, plan) = sdk::plan(sdk::registered(), &bundle, expected, xip, sdk::source_app().as_deref());
    if let Some(n) = note {
        say(&n);
    }
    match plan {
        sdk::Plan::Keep => say(&format!("Darwin SDK already registered and current ({expected}); skipping install.")),
        sdk::Plan::Build(src) => drop(sdk::build_and_register(&src, say)?),
        _ => {
            say(&format!("One download left: the iOS SDK comes from Apple, inside Xcode.xip (any OS with a browser, a free Apple ID): download Xcode {} from https://developer.apple.com/download/all/?q=Xcode, then x86sim dev setup sdk --xip /path/to/Xcode.xip (or x86sim dev setup xcode downloads it). Installed before? x86sim dev setup repair may find the cached SDK in {}.", matching_xcode(), sdk::cache_dir().display()));
            return Ok(1);
        }
    }
    sdk::complete(say)?;
    // the SDK bundle's Developer/usr/bin, version.plist, bridging headers (and sweetpad next to ibtool) are
    // completed whenever Swift Build is installed
    if swiftbuild::sweetpad().is_some() {
        swiftbuild::complete_bundle(&bundle, say)?;
    }

    say("== 6b. CocoaPods (React Native, Expo, Flutter plugins with a Podfile)");
    if pods::install(say).map_or(true, |rc| rc != 0) {
        say("WARNING: CocoaPods did not install; retry with x86sim dev setup cocoapods");
    }
    if which("rustup").is_some() {
        say("== 6c. Rust iOS targets");
        if rust::install(say).map_or(true, |rc| rc != 0) {
            say("Rust iOS setup failed; run x86sim dev setup rust after fixing it.");
        }
    }
    say("== 7. Apple ID sign-in (interactive, needed before device deploys): x86sim dev auth");
    Ok(0)
}

/// The Xcode whose Swift matches the toolchain's
fn matching_xcode() -> String {
    match swift().map(|(_, v)| v) {
        Some(v) if v.starts_with("6.4") => "27".into(),
        Some(v) if v.starts_with("6.3") => "26".into(),
        Some(v) => format!("whose Swift matches {v}"),
        None => "27".into(),
    }
}

/// Builds a fresh `xtool new` project for the simulator in the work dir: the whole toolchain end to end
pub fn verify(say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let d = work_dir().join("verify");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d)?;
    say("== verify: new project");
    let p = new_project("Verify", &d, say)?;
    say("== verify: build");
    let app = build(&p, &BuildOpts { platform: "ios".into(), release: false }, say);
    // a check, not a project of the user's: out of the recent list again
    let mut s = load_settings();
    let root = d.canonicalize().unwrap_or(d);
    s.recent.retain(|d| !d.starts_with(&root));
    let _ = save_settings(&s);
    app
}
