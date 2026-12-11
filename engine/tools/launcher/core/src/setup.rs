//! First-run setup (the AppImage's wizard, docs/RELEASE.md): host checks, the one privileged step (Darling into
//! /opt/x86sim, bin/darling setuid root), an iOS runtime (downloaded from Apple, or one already on disk linked in),
//! and the setup state. In a checkout (no X86SIM_APP) the same checks run against the repo's darling-prefix.
use crate::aot::{repo_root, scratch};
use anyhow::{Context, Result};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The iOS build the wizard offers first (the runtime everything is tested on)
pub const DEFAULT_BUILD: &str = "24B8117";
pub const DEFAULT_VERSION: &str = "27.2";
/// free space a download needs: the 8 GB archive, the decrypted image and the ~23 GB unpacked tree side by side
pub const DOWNLOAD_NEED_GB: f64 = 45.0;
/// /opt/x86sim/darling: the install prefix the release's Darling is built with (build/release/build.sh)
pub const OPT_DARLING: &str = "/opt/x86sim/darling";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Ok,
    Warn,
    Fail,
}

/// `x86sim aot setup check --json`: what the first-run setup still needs
#[derive(Debug, Clone, Default, serde::Serialize, schemars::JsonSchema)]
pub struct Checks {
    pub schema: crate::json::Schema<1>,
    /// x86Sim's version
    pub version: String,
    /// the checkout / data folder
    pub data: std::path::PathBuf,
    pub checks: Vec<Check>,
    /// setup has something to do
    pub needed: bool,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
    /// what to do about it (empty when nothing)
    pub fix: String,
}

fn check(name: &'static str, level: Level, detail: impl Into<String>, fix: impl Into<String>) -> Check {
    Check { name, level, detail: detail.into(), fix: fix.into() }
}

/// Running from the AppImage (its AppRun sets X86SIM_APP to the payload copy in the data dir)
pub fn appimage() -> Option<PathBuf> {
    std::env::var_os("X86SIM_APP").map(PathBuf::from)
}

pub fn version() -> String {
    std::env::var("X86SIM_VERSION").unwrap_or_else(|_| format!("{} (checkout)", env!("CARGO_PKG_VERSION")))
}

fn on_path(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

fn read(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum DarlingState {
    /// installed, setuid root, the version this AppImage carries
    Ready,
    /// no bin/darling
    Missing,
    /// installed but not setuid root
    NotSetuid,
    /// installed from another AppImage version (an update brings a new Darling)
    Outdated { installed: String },
}

/// bin/darling of what boots: the data dir's darling-prefix (-> /opt/x86sim/darling in the AppImage)
pub fn darling_bin() -> PathBuf {
    repo_root().join("darling-prefix/bin/darling")
}

pub fn darling_state() -> DarlingState {
    let bin = darling_bin();
    let Ok(md) = std::fs::metadata(&bin) else { return DarlingState::Missing };
    if !userns() && !nonroot() && (md.uid() != 0 || md.mode() & 0o4000 == 0) {
        return DarlingState::NotSetuid;
    }
    if let Ok(want) = std::env::var("X86SIM_DARLING_ID") {
        let have = std::fs::read_to_string(repo_root().join("darling-prefix/.x86sim-complete")).unwrap_or_default().trim().to_string();
        if have != want.trim() {
            return DarlingState::Outdated { installed: have };
        }
    }
    DarlingState::Ready
}

/// Darling runs without root, through a user namespace (the AppImage's userns mode, build/release/darling-userns.sh)
pub fn userns() -> bool {
    repo_root().join("darling-prefix/.x86sim-userns").exists()
}

/// Darling runs without root and without namespaces (the AppImage's nonroot mode, build/release/darling-nonroot.sh)
pub fn nonroot() -> bool {
    repo_root().join("darling-prefix/.x86sim-nonroot").exists()
}

/// The command the privileged step runs (shown to the user, also for running it by hand with sudo)
pub fn install_command(stage: &Path) -> Option<Vec<String>> {
    let app = appimage()?;
    let id = std::env::var("X86SIM_DARLING_ID").ok()?;
    Some(vec!["sh".into(), app.join("install-helper.sh").to_string_lossy().into(), "install".into(), stage.to_string_lossy().into(), id.trim().into()])
}

pub fn stage_dir() -> PathBuf {
    scratch().join("darling-stage")
}

/// The privileged step (blocking; run it on a thread): copy the AppImage's Darling tree out of the AppImage mount (root
/// can't read a user's FUSE mount) and install it with pkexec. Progress lines go to `say`.
pub fn install_darling(say: &dyn Fn(&str)) -> Result<()> {
    let src = std::env::var_os("X86SIM_DARLING_STAGE").map(PathBuf::from).context("not running from the AppImage")?;
    let stage = stage_dir();
    say("Copying Darling out of the AppImage…");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(stage.parent().unwrap())?;
    let st = Command::new("cp").arg("-a").arg(&src).arg(&stage).status()?;
    anyhow::ensure!(st.success(), "copying {} failed", src.display());
    let cmd = install_command(&stage).context("no install helper")?;
    say("Waiting for your password (system dialog)…");
    let tool = if on_path("pkexec") { "pkexec" } else { anyhow::bail!("pkexec is not installed; run this in a terminal instead:\n  sudo {}", cmd.join(" ")) };
    let out = Command::new(tool).args(&cmd).stdin(Stdio::null()).output()?;
    let _ = std::fs::remove_dir_all(&stage);
    match out.status.code() {
        Some(0) => {}
        Some(126) | Some(127) => anyhow::bail!("not authorized (the password dialog was cancelled or refused)"),
        _ => anyhow::bail!("install failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
    anyhow::ensure!(darling_state() == DarlingState::Ready, "installed, but {} is not ready ({:?})", OPT_DARLING, darling_state());
    Ok(())
}

/// Host checks: CPU, kernel, memory, disk, GPU, tools. Cheap (a few file reads and one dlopen); run on a thread.
pub fn checks() -> Vec<Check> {
    let mut v = vec![];
    // CPU: the translator's code uses SSE4.1, POPCNT and CMPXCHG16B
    let cpu = read("/proc/cpuinfo");
    let flags: Vec<&str> = cpu.lines().find(|l| l.starts_with("flags")).map(|l| l.split_whitespace().collect()).unwrap_or_default();
    let missing: Vec<&str> = ["sse4_1", "popcnt", "cx16"].into_iter().filter(|f| !flags.contains(f)).collect();
    let model = cpu.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split(':').nth(1)).unwrap_or("").trim().to_string();
    let cores = cpu.lines().filter(|l| l.starts_with("processor")).count();
    v.push(if std::env::consts::ARCH != "x86_64" {
        check("Processor", Level::Fail, format!("{} (x86-64 needed)", std::env::consts::ARCH), "x86Sim runs on 64-bit Intel and AMD processors.")
    } else if !missing.is_empty() {
        check("Processor", Level::Fail, format!("{model}: no {}", missing.join(", ")), "The translator needs SSE4.1, POPCNT and CMPXCHG16B (any x86-64 CPU since about 2009).")
    } else {
        check("Processor", if cores >= 4 { Level::Ok } else { Level::Warn }, format!("{model}, {cores} threads"), if cores >= 4 { "" } else { "4 or more threads recommended." })
    });
    // kernel: overlayfs (Darling's container), PROCMAP_QUERY (6.11+, faster darlingserver)
    let rel = read("/proc/sys/kernel/osrelease").trim().to_string();
    let mut it = rel.split(|c: char| !c.is_ascii_digit()).filter_map(|x| x.parse::<u32>().ok());
    let (maj, min) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    let overlay = overlay_available(&rel);
    v.push(if !overlay {
        check("Linux kernel", Level::Fail, format!("{rel}: no overlayfs"), "Darling mounts each device's system with overlayfs: use a kernel with CONFIG_OVERLAY_FS.")
    } else if (maj, min) < (5, 15) {
        check("Linux kernel", Level::Warn, rel, "Linux 5.15 or newer recommended (developed on 6.x and 7.x).")
    } else if (maj, min) < (6, 11) {
        check("Linux kernel", Level::Ok, format!("{rel} (6.11+ is a little faster)"), "")
    } else {
        check("Linux kernel", Level::Ok, rel, "")
    });
    // memory
    let kb: f64 = read("/proc/meminfo").lines().find(|l| l.starts_with("MemTotal:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let gb = kb / 1024.0 / 1024.0;
    v.push(match gb {
        g if g >= 15.0 => check("Memory", Level::Ok, format!("{g:.0} GB"), ""),
        g if g >= 7.5 => check("Memory", Level::Warn, format!("{g:.0} GB"), "A device uses about 1-3 GB; 16 GB recommended."),
        g => check("Memory", Level::Fail, format!("{g:.1} GB"), "At least 8 GB needed."),
    });
    // disk: the data dir (runtimes) and the cache (AOT images, prefixes)
    let have_rt = crate::host::runtimes().iter().any(|r| r.present);
    let d = crate::host::disk(&repo_root());
    let need = if have_rt { 10.0 } else { DOWNLOAD_NEED_GB };
    v.push(check(
        "Disk space",
        if d.free_gb >= need {
            Level::Ok
        } else if d.free_gb >= need * 0.6 {
            Level::Warn
        } else {
            Level::Fail
        },
        format!("{:.0} GB free in {}", d.free_gb, repo_root().display()),
        if d.free_gb >= need { String::new() } else { format!("About {need:.0} GB needed{}.", if have_rt { "" } else { " to download and unpack iOS (30 GB once unpacked)" }) },
    ));
    // GPU: a Vulkan loader and a driver (ICD); software rendering otherwise
    let loader = unsafe { !libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL).is_null() };
    let mut icds: Vec<String> = vulkan_icd_files()
        .iter()
        .map(|f| f.file_name().unwrap_or_default().to_string_lossy().into_owned())
        .filter(|n| !n.contains("lvp"))
        .map(|n| n.trim_end_matches(".json").trim_end_matches(".x86_64").trim_end_matches("_icd").to_string())
        .collect();
    icds.sort();
    icds.dedup();
    let dev = Path::new("/dev/nvidiactl").exists() || std::fs::read_dir("/dev/dri").into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("renderD"));
    v.push(if loader && !icds.is_empty() && dev {
        check("Graphics (Vulkan)", Level::Ok, format!("drivers: {}", icds.join(", ")), "")
    } else {
        let why = if !loader {
            "no Vulkan loader (libvulkan.so.1)"
        } else if icds.is_empty() {
            "no Vulkan driver"
        } else {
            "no GPU device node"
        };
        check(
            "Graphics (Vulkan)",
            Level::Warn,
            why,
            "Install your GPU's Vulkan driver (NVIDIA's driver, or Mesa RADV / ANV) and vulkan-icd-loader. Without it devices draw on the CPU (a device's GPU setting has CPU for that): slower.",
        )
    });
    // AMD (Mesa RADV) refuses to import guest buffers by address: mtlvk hands them over as udmabufs instead, which
    // needs /dev/udmabuf (kernel CONFIG_UDMABUF) open to this user; without it buffers are copied each time they change
    let amd = std::fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("renderD") && std::fs::read_to_string(e.path().join("device/vendor")).is_ok_and(|v| v.trim() == "0x1002"));
    if amd {
        let open = std::fs::OpenOptions::new().read(true).write(true).open("/dev/udmabuf");
        v.push(match open {
            Ok(_) => check("GPU buffers (AMD)", Level::Ok, "shared through /dev/udmabuf", ""),
            Err(e) => {
                let why = if e.kind() == std::io::ErrorKind::NotFound { "/dev/udmabuf missing: kernel without udmabuf".to_string() } else { format!("/dev/udmabuf: {e}") };
                check("GPU buffers (AMD)", Level::Warn, format!("{why}: copied, slower"), "Load the udmabuf module and give your user read/write access to /dev/udmabuf (e.g. the kvm group).")
            }
        });
    }
    // tools the scripts run
    let miss: Vec<&str> = ["curl", "openssl", "setsid", "ip", "ipsw", "7z"].into_iter().filter(|t| !on_path(t)).collect();
    v.push(if miss.is_empty() {
        check("Programs", Level::Ok, "curl, openssl, setsid, ip, ipsw, 7-Zip", "")
    } else {
        check("Programs", Level::Fail, format!("missing: {}", miss.join(", ")), "Install them with your package manager (ip is in iproute2; ipsw and 7-Zip come with the AppImage).")
    });
    // shared libraries the shipped binaries need from the host (issue #16: darlingserver linked against
    // libxml2.so.2, which Arch replaced with libxml2.so.16, and every pre-translate worker failed)
    let mut bins: Vec<PathBuf> = vec![];
    if let Some(dir) = darling_bin().parent() {
        bins.extend(["darling", "darlingserver"].map(|b| dir.join(b)));
    }
    bins.extend(std::env::current_exe().ok());
    let mut unresolved: Vec<String> = vec![];
    for b in bins.iter().filter(|b| b.is_file()) {
        let Ok(out) = Command::new("ldd").arg(b).stdin(Stdio::null()).stderr(Stdio::null()).output() else { continue };
        for l in String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.contains("not found")) {
            let lib = l.split_whitespace().next().unwrap_or("").to_string();
            let name = b.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let entry = format!("{lib} (for {name})");
            if !unresolved.contains(&entry) {
                unresolved.push(entry);
            }
        }
    }
    if !unresolved.is_empty() {
        v.push(check("Shared libraries", Level::Fail, format!("missing: {}", unresolved.join(", ")), "Install the package that provides them with your package manager."));
    }
    // systemd is optional: with a user manager each phone runs in a scope with a disk IO cap, low CPU weight and the
    // optional memory cap (core boot/container.rs scope); without one (no systemd, or a session without a user manager)
    // phones run uncapped
    v.push(if crate::sim::user_systemd() {
        check("Resource limits", Level::Ok, "systemd user manager: devices get a disk IO cap and low CPU priority", "")
    } else {
        check(
            "Resource limits",
            Level::Warn,
            "no systemd user manager: devices run without the disk IO cap, CPU weight or X86SIM_MEM_MAX",
            "Optional. A cold boot may make the desktop stutter while it reads the runtime from disk.",
        )
    });
    // Apple's simulator parts from the user's Xcode.xip (SimulatorHID: without it a phone has no input at all)
    v.push(match crate::applesim::problem(None) {
        None => check("Apple's simulator parts", Level::Ok, format!("CoreSimulator {} from Xcode.xip", crate::applesim::version().unwrap_or_default()), ""),
        Some(why) => {
            check("Apple's simulator parts", Level::Fail, why, format!("Phones need Apple's SimulatorHID and CoreSimulatorBridge from Xcode.xip (a free Apple ID): {}.", crate::applesim::FIX))
        }
    });
    // the privileged step
    v.push(match darling_state() {
        DarlingState::Ready if userns() => check("Darling", Level::Ok, "runs without root (user namespace)", ""),
        DarlingState::Ready if nonroot() => check("Darling", Level::Ok, "runs without root or namespaces (nonroot mode: each device's prefix is a copy)", ""),
        DarlingState::Ready => check("Darling", Level::Ok, format!("installed ({})", darling_bin().display()), ""),
        DarlingState::Missing => check(
            "Darling",
            Level::Fail,
            "not installed yet",
            match userns_blocker() {
                Some(why) => format!("Install it below (asks for your password once). No-root mode is not available: {why}."),
                None => "Install it below (asks for your password once).".to_string(),
            },
        ),
        DarlingState::NotSetuid => check("Darling", Level::Fail, "bin/darling is not setuid root", "Install it below (asks for your password once)."),
        DarlingState::Outdated { installed } => {
            check("Darling", Level::Warn, format!("an older build is installed ({})", if installed.is_empty() { "unknown" } else { &installed }), "Update it below (asks for your password once).")
        }
    });
    v
}

/// overlayfs (Darling's container): registered, or built as a module (a mount loads it, also in a user namespace; #35).
/// Modules are looked for where distributions keep them (NixOS: /run/current-system/kernel-modules), then in the
/// kernel's own config.
fn overlay_available(rel: &str) -> bool {
    if read("/proc/filesystems").lines().any(|l| l.trim_end().ends_with("overlay")) {
        return true;
    }
    let roots = ["/lib/modules", "/usr/lib/modules", "/run/current-system/kernel-modules/lib/modules", "/run/booted-system/kernel-modules/lib/modules"];
    if roots.iter().any(|r| Path::new(&format!("{r}/{rel}/kernel/fs/overlayfs")).exists()) {
        return true;
    }
    roots.iter().any(|r| read(&format!("{r}/{rel}/modules.builtin")).lines().any(|l| l.ends_with("/overlay.ko")))
        || Command::new("zcat")
            .arg("/proc/config.gz")
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l == "CONFIG_OVERLAY_FS=y" || l == "CONFIG_OVERLAY_FS=m"))
}

/// The Vulkan driver manifests the loader would find: VK_DRIVER_FILES / VK_ICD_FILENAMES (files or directories) when
/// set, else vulkan/icd.d under XDG_CONFIG_DIRS, /etc, XDG_DATA_HOME and XDG_DATA_DIRS, plus NixOS's
/// /run/opengl-driver (which AppRun adds to XDG_DATA_DIRS; #35). VK_ADD_DRIVER_FILES adds to either.
fn vulkan_icd_files() -> Vec<PathBuf> {
    let list = |v: &str| std::env::var(v).ok().filter(|s| !s.is_empty()).map(|s| s.split(':').filter(|x| !x.is_empty()).map(PathBuf::from).collect::<Vec<_>>());
    let mut places = match list("VK_DRIVER_FILES").or_else(|| list("VK_ICD_FILENAMES")) {
        Some(v) => v,
        None => {
            let mut dirs: Vec<PathBuf> = vec![];
            let xdg = |v: &str, d: &str| std::env::var(v).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| d.to_string());
            dirs.extend(xdg("XDG_CONFIG_DIRS", "/etc/xdg").split(':').filter(|x| !x.is_empty()).map(PathBuf::from));
            dirs.push(PathBuf::from("/etc"));
            if let Some(h) = std::env::var_os("XDG_DATA_HOME").filter(|h| !h.is_empty()).map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))) {
                dirs.push(h);
            }
            dirs.extend(xdg("XDG_DATA_DIRS", "/usr/local/share:/usr/share").split(':').filter(|x| !x.is_empty()).map(PathBuf::from));
            dirs.extend(["/usr/local/share", "/usr/share", "/run/opengl-driver/share"].map(PathBuf::from));
            dirs.into_iter().map(|d| d.join("vulkan/icd.d")).collect()
        }
    };
    places.extend(list("VK_ADD_DRIVER_FILES").unwrap_or_default());
    let mut files = vec![];
    for p in places {
        if p.is_dir() {
            files.extend(std::fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.extension().is_some_and(|x| x == "json")));
        } else if p.is_file() {
            files.push(p);
        }
    }
    files.sort();
    files.dedup();
    files
}

/// Why the AppImage's no-root (userns) mode cannot run here, as AppRun probes it (#13, #35): None when it can.
pub fn userns_blocker() -> Option<&'static str> {
    let ok = |args: &[&str]| Command::new("unshare").args(args).arg("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !ok(&["-r", "-m"]) {
        Some("this system blocks unprivileged user namespaces")
    } else if !Path::new("/opt").is_dir() {
        Some("/opt does not exist (create it once: sudo mkdir /opt; on NixOS systemd.tmpfiles.rules = [ \"d /opt 0755 root root -\" ])")
    } else if !ok(&["-r", "-m", "-p", "-f", "--mount-proc"]) {
        Some("a new process namespace cannot mount its /proc here (a container that masks parts of /proc)")
    } else {
        None
    }
}

/// Links an iOS runtime that's already on disk (another checkout's runtimes/<dir>, or a previous install) into
/// runtimes/ instead of downloading it again. `src`: the runtimes/<dir> (with RuntimeRoot) or its RuntimeRoot.
/// Returns the dir name.
pub fn link_runtime(src: &Path) -> Result<String> {
    let src = if src.file_name().is_some_and(|n| n == "RuntimeRoot") { src.parent().unwrap().to_path_buf() } else { src.to_path_buf() };
    let src = src.canonicalize().with_context(|| format!("{} not found", src.display()))?;
    let rr = src.join("RuntimeRoot");
    anyhow::ensure!(crate::dyldcache::Cache::cache_dir(&rr).join(crate::dyldcache::CACHE_NAME).exists(), "{} has no simulator runtime (no RuntimeRoot with a dyld cache)", src.display());
    let name = src.file_name().unwrap().to_string_lossy().into_owned();
    // Platforms 1: tvOS / watchOS runtimes too (tvos-<version>-<build>-arm64, watchos-...)
    anyhow::ensure!(crate::sim::parse_runtime_dir(&name).is_some(), "{name}: expected a runtimes/ios-<version>-<build>-arm64 dir (or tvos-..., watchos-...)");
    let dst = repo_root().join("runtimes").join(&name);
    anyhow::ensure!(dst.symlink_metadata().is_err(), "runtimes/{name} already exists");
    std::fs::create_dir_all(repo_root().join("runtimes"))?;
    // relative: the scripts hand these paths to Darling as /Volumes/SystemRoot/<path>, where an absolute link target
    // would resolve against the container's own root (launchd_sim "No such file or directory")
    let base = repo_root().join("runtimes").canonicalize()?;
    std::os::unix::fs::symlink(relative(&src, &base), &dst)?;
    Ok(name)
}

/// `to` relative to the directory `from` (both absolute, canonical)
fn relative(to: &Path, from: &Path) -> PathBuf {
    let (t, f): (Vec<_>, Vec<_>) = (to.components().collect(), from.components().collect());
    let common = t.iter().zip(&f).take_while(|(a, b)| a == b).count();
    let mut r: PathBuf = std::iter::repeat_n("..", f.len() - common).collect();
    r.extend(&t[common..]);
    r
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct State {
    /// version that finished setup (or skipped it)
    pub done_version: String,
}

fn state_path() -> PathBuf {
    repo_root().join("setup.json")
}

pub fn load_state() -> State {
    std::fs::read(state_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn mark_done() -> Result<()> {
    crate::aot::write_json(&state_path(), &State { done_version: version() })
}

/// Whether the launcher should open on the setup page: from the AppImage, until it was finished once, or whenever
/// something it can't run without is missing (Darling not installed / outdated, no iOS runtime)
pub fn needed() -> bool {
    if appimage().is_none() {
        return false;
    }
    load_state().done_version.is_empty() || darling_state() != DarlingState::Ready || !crate::host::runtimes().iter().any(|r| r.present)
}
