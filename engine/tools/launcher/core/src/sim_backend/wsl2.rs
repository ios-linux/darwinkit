//! Isolated WSL2 backend (`darwinkit-runtime`) for Windows hosts.
//!
//! Safety guarantees:
//! - Always invokes `C:\Program Files\WSL\wsl.exe` (fallback `C:\Windows\System32\wsl.exe`),
//!   NEVER `%LOCALAPPDATA%\Microsoft\WindowsApps\wsl.EXE` (`EACCES` trap).
//! - Runs `compact.exe /U` + `attrib -R` on the VHDX install folder to avoid Azure `D:\` `HCS/E_ACCESSDENIED`.
//! - NEVER reads, creates, or mutates `%USERPROFILE%\.wslconfig` outside `GITHUB_ACTIONS=true`
//!   (Fix #2), and NEVER invokes `wsl --shutdown` (only `wsl --terminate darwinkit-runtime`).
//! - Streams `.tar.zst` rootfs archives directly into `wsl --import <distro> <dir> - --version 2`.

use super::win_to_guest_path;
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEFAULT_DISTRO: &str = "darwinkit-runtime";
const HOST_GPU_GUEST_SOCK: &str = "/var/lib/darwinkit/data/var/mtlvk-host.sock";

pub fn distro_name() -> String {
    std::env::var("DARWINKIT_WSL_DISTRO")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_DISTRO.to_string())
}

/// Resolves the real Windows `wsl.exe` binary, avoiding the `WindowsApps\wsl.EXE` alias stub.
pub fn find_wsl_exe() -> Result<PathBuf> {
    if let Some(env_p) = std::env::var_os("DARWINKIT_WSL_EXE").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_p);
        if p.is_file() {
            return Ok(p);
        }
    }
    for cand in [
        r"C:\Program Files\WSL\wsl.exe",
        r"C:\Windows\System32\wsl.exe",
    ] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Ok(p);
        }
    }
    bail!("WSL2 executable not found at C:\\Program Files\\WSL\\wsl.exe or C:\\Windows\\System32\\wsl.exe")
}

/// Default storage location for the isolated `darwinkit-runtime` ext4 VHDX.
/// Uses fast uncompressed `D:\dk\wsl-runtime` on GitHub Actions `windows-2025` runners
/// when `D:\` exists, and `%LOCALAPPDATA%\darwinkit\wsl-runtime` on user PCs.
pub fn default_install_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DARWINKIT_WSL_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let in_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
    if in_ci && Path::new(r"D:\").is_dir() {
        return PathBuf::from(r"D:\dk\wsl-runtime");
    }
    crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share").join("wsl-runtime")
}

/// Ensures NTFS compression and read-only attributes are cleared before mounting a VHDX (Fix #1).
fn prepare_vhdx_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let _ = Command::new("compact.exe")
        .args(["/U", "/Q"])
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("attrib.exe")
        .arg("-R")
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(())
}

/// Runs a `wsl.exe` command with a hard timeout so transient WSL/HCS hangs fail cleanly.
pub(crate) fn run_wsl_capture(args: &[&str], timeout: Duration) -> Result<(i32, String, String)> {
    let wsl = find_wsl_exe()?;
    let mut child = Command::new(&wsl)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {} {:?}", wsl.display(), args))?;
    // Bind helper wsl.exe to a kill-on-close Win32 Job Object so timeouts/exits never orphan helpers.
    let _job = super::win_job::WinJobObject::bind_child(&child);

    let mut out_reader = child.stdout.take();
    let mut err_reader = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = out_reader.take() {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = err_reader.take() {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("wsl.exe {:?} timed out after {}s", args, timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let out_bytes = out_thread.join().unwrap_or_default();
    let err_bytes = err_thread.join().unwrap_or_default();
    let decode = |b: &[u8]| -> String {
        // wsl.exe --list emits UTF-16LE on Windows (often with a 0xFF 0xFE BOM); decode cleanly.
        let is_utf16le =
            b.starts_with(&[0xFF, 0xFE]) || (b.len() >= 2 && b.len() % 2 == 0 && b[1] == 0);
        if is_utf16le {
            let payload = b.strip_prefix(&[0xFF, 0xFE]).unwrap_or(b);
            let u16s: Vec<u16> = payload
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16_lossy(&u16s)
                .trim_start_matches('\u{FEFF}')
                .to_string()
        } else {
            String::from_utf8_lossy(b).into_owned()
        }
    };
    Ok((status.code().unwrap_or(1), decode(&out_bytes), decode(&err_bytes)))
}

/// Probing result for real WSL2 usability (distinguishes the inbox System32 stub from enabled WSL2).
pub fn is_wsl2_functional() -> (bool, Option<String>) {
    let wsl = match find_wsl_exe() {
        Ok(p) => p,
        Err(e) => return (false, Some(e.to_string())),
    };
    let is_store_wsl = wsl
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains(r"\program files\wsl\");
    match run_wsl_capture(&["--status"], Duration::from_secs(15)) {
        Ok((0, out, _)) => {
            let low = out.to_ascii_lowercase();
            if low.contains("not installed")
                || low.contains("0x80370102")
                || low.contains("virtual machine platform")
            {
                let first_line = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("WSL2 not enabled");
                return (false, Some(first_line.trim().to_string()));
            }
            (true, None)
        }
        Ok((rc, out, err)) => {
            let combined = format!("{}\n{}", out.trim(), err.trim());
            let low = combined.to_ascii_lowercase();
            // Store WSL2 with 0 distros can still return rc=0 above, or occasionally mention Default Version: 2
            if is_store_wsl && low.contains("default version") && !low.contains("not enabled") && !low.contains("not installed") {
                return (true, None);
            }
            let detail = combined
                .lines()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim().to_string())
                .unwrap_or_else(|| format!("wsl.exe --status exited with code {rc}"));
            (false, Some(detail))
        }
        Err(e) => (false, Some(e.to_string())),
    }
}

/// Checks whether the isolated `darwinkit-runtime` WSL2 distro is currently registered.
pub fn is_distro_installed() -> Result<bool> {
    let target = distro_name();
    let (rc, stdout, _) = run_wsl_capture(&["--list", "--quiet"], Duration::from_secs(30))?;
    if rc != 0 {
        return Ok(false);
    }
    Ok(stdout
        .lines()
        .map(|l| l.trim().trim_matches('\0'))
        .any(|l| l.eq_ignore_ascii_case(&target)))
}

/// Strictly CI-only `.wslconfig` tuning (Fix #2: NEVER touches `%USERPROFILE%\.wslconfig`
/// on user PCs when `GITHUB_ACTIONS != "true"`).
pub fn maybe_tune_ci_wslconfig(custom_bzimage: Option<&Path>) -> Result<()> {
    if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true") {
        return Ok(());
    }
    if std::env::var("DARWINKIT_CI_TUNE_WSLCONFIG").as_deref() != Ok("1") {
        return Ok(());
    }
    let cfg_path = crate::platform::home_dir().join(".wslconfig");
    let mut body = String::from("[wsl2]\nmemory=12GB\nswap=0\nlocalhostForwarding=true\n");
    if let Some(k) = custom_bzimage.filter(|p| p.is_file()) {
        let escaped = k.to_string_lossy().replace('\\', "\\\\");
        body.push_str(&format!("kernel={escaped}\n"));
    }
    std::fs::write(&cfg_path, body)
        .with_context(|| format!("writing CI-only {}", cfg_path.display()))?;
    Ok(())
}

/// Imports `darwinkit-simrootfs-*.tar.zst` (or `.tar` / `.tar.gz`) into the isolated
/// `darwinkit-runtime` WSL2 distro. Replaces any previous `darwinkit-runtime` registration
/// cleanly without touching any other WSL2 distro or Docker Desktop.
pub fn import_rootfs(archive: &Path, install_dir: &Path) -> Result<()> {
    anyhow::ensure!(
        archive.is_file(),
        "simrootfs archive not found: {}",
        archive.display()
    );
    let wsl = find_wsl_exe()?;
    let distro = distro_name();
    // Apply strictly CI-only `.wslconfig` tuning (memory=12GB, swap=0) before first WSL2 VM boot
    // when both GITHUB_ACTIONS=true and DARWINKIT_CI_TUNE_WSLCONFIG=1 are set (Fix #2).
    // Note: WSL2 `kernel=` requires an uncompressed ELF `vmlinux` (exported alongside `bzImage`
    // by `engine/tools/win-kernel/build-kernel.sh`); prefer explicit `DARWINKIT_WSL_VMLINUX`,
    // then staged `darwinkit-vmlinux` under `<DARWINKIT_HOME>\kernel\` in CI.
    let custom_vmlinux = find_wsl_vmlinux();
    maybe_tune_ci_wslconfig(custom_vmlinux.as_deref())?;

    if is_distro_installed()? {
        let _ = run_wsl_capture(&["--unregister", &distro], Duration::from_secs(60));
    }
    if install_dir.exists() {
        let _ = std::fs::remove_dir_all(install_dir);
    }
    prepare_vhdx_dir(install_dir)?;

    let lower = archive.to_string_lossy().to_ascii_lowercase();
    if lower.ends_with(".zst") || lower.ends_with(".zstd") {
        // Stream-decompress .tar.zst straight into `wsl --import <distro> <dir> - --version 2`.
        let mut child = Command::new(&wsl)
            .args(["--import", &distro])
            .arg(install_dir)
            .args(["-", "--version", "2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("spawning {} --import {}", wsl.display(), distro))?;
        let _import_job = super::win_job::WinJobObject::bind_child(&child);

        let mut stdin = std::io::BufWriter::with_capacity(
            1 << 20,
            child.stdin.take().context("missing stdin pipe for wsl --import")?,
        );
        let file = std::io::BufReader::with_capacity(
            1 << 20,
            std::fs::File::open(archive)
                .with_context(|| format!("opening {}", archive.display()))?,
        );
        let mut decoder = zstd::stream::read::Decoder::with_buffer(file)
            .with_context(|| format!("initializing zstd decoder for {}", archive.display()))?;
        let mut buf = vec![0u8; 1 << 20];
        let copy_res: std::io::Result<()> = (|| {
            loop {
                let n = std::io::Read::read(&mut decoder, &mut buf)?;
                if n == 0 {
                    break;
                }
                stdin.write_all(&buf[..n])?;
            }
            stdin.flush()
        })();
        drop(stdin);

        let status = child.wait()?;
        copy_res.with_context(|| format!("streaming {} to wsl --import", archive.display()))?;
        anyhow::ensure!(
            status.success(),
            "wsl --import {distro} exited with {:?}",
            status.code()
        );
    } else {
        let status = Command::new(&wsl)
            .args(["--import", &distro])
            .arg(install_dir)
            .arg(archive)
            .args(["--version", "2"])
            .status()
            .with_context(|| format!("running {} --import {}", wsl.display(), distro))?;
        anyhow::ensure!(
            status.success(),
            "wsl --import {distro} exited with {:?}",
            status.code()
        );
    }

    // Best-effort sparse VHDX enablement so the guest ext4 disk automatically reclaims host disk space.
    let _ = run_wsl_capture(
        &["--manage", &distro, "--set-sparse", "true", "--allow-unsafe"],
        Duration::from_secs(30),
    );

    // Verify the imported distro boots as non-root 'darwinkit' user and has /usr/local/bin/x86sim.
    let (rc, out, err) = run_wsl_capture(
        &["-d", &distro, "-u", "darwinkit", "--", "test", "-x", "/usr/local/bin/x86sim"],
        Duration::from_secs(60),
    )?;
    if rc != 0 {
        bail!("imported {distro} missing /usr/local/bin/x86sim (rc={rc}): {} {}", out.trim(), err.trim());
    }
    Ok(())
}

/// Returns true if `darwinkit-runtime` is currently running (so we never cold-boot a stopped VM just to trim).
pub fn is_distro_running() -> bool {
    let target = distro_name();
    let Ok((0, stdout, _)) = run_wsl_capture(&["--list", "--running", "--quiet"], Duration::from_secs(10)) else {
        return false;
    };
    stdout
        .lines()
        .map(|l| l.trim().trim_matches('\0'))
        .any(|l| l.eq_ignore_ascii_case(&target))
}

/// Best-effort guest `fstrim /` so sparse WSL2 VHDX images shrink back on NTFS (only if already running).
pub fn trim_rootfs_vhdx() {
    if !is_distro_running() {
        return;
    }
    let distro = distro_name();
    let _ = run_wsl_capture(
        &["-d", &distro, "-u", "root", "--", "fstrim", "/"],
        Duration::from_secs(10),
    );
}

/// Terminates ONLY the isolated `darwinkit-runtime` distro (never `wsl --shutdown`).
pub fn terminate_distro() -> Result<()> {
    let distro = distro_name();
    trim_rootfs_vhdx();
    let (rc, out, err) = run_wsl_capture(&["--terminate", &distro], Duration::from_secs(30))?;
    if rc != 0 {
        bail!("wsl --terminate {distro} failed (rc={rc}): {} {}", out.trim(), err.trim());
    }
    Ok(())
}

/// Runs `/usr/local/bin/darwinkit-kernel-probe` inside an already-verified WSL2 distro (no redundant preflight).
pub fn kernel_probe_json_for_distro(distro: &str) -> Result<String> {
    let (rc, out, err) = run_wsl_capture(
        &["-d", distro, "-u", "darwinkit", "--", "/usr/local/bin/darwinkit-kernel-probe"],
        Duration::from_secs(30),
    )?;
    if rc != 0 {
        let detail = [err.trim(), out.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        bail!(
            "kernel-probe failed in {distro} (rc={rc}): {}",
            if detail.is_empty() { "no output from wsl.exe" } else { &detail }
        );
    }
    Ok(out.trim().to_string())
}

/// Locates the uncompressed Linux 6.12+ ELF `vmlinux` for WSL2 `.wslconfig kernel=`.
pub fn find_wsl_vmlinux() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_WSL_VMLINUX").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let name = if cfg!(target_arch = "aarch64") {
        "darwinkit-arm64-vmlinux"
    } else {
        "darwinkit-vmlinux"
    };
    let staged = super::workstation::darwinkit_home().join("kernel").join(name);
    if staged.is_file() {
        return Some(staged);
    }
    None
}

/// Runs `/usr/local/bin/darwinkit-kernel-probe` inside `darwinkit-runtime` and returns JSON.
pub fn kernel_probe_json() -> Result<String> {
    let (wsl_ok, wsl_note) = is_wsl2_functional();
    if !wsl_ok {
        bail!(
            "WSL2 is not installed or enabled on this PC ({}). Install WSL2 via `wsl --install --no-distribution`.",
            wsl_note.unwrap_or_else(|| "wsl --status failed".to_string())
        );
    }
    let distro = distro_name();
    if !is_distro_installed().unwrap_or(false) {
        bail!(
            "WSL2 simulator runtime '{distro}' is not installed. Run `darwinkit setup --simulator` or `x86sim sim-backend import <darwinkit-simrootfs.tar.zst>`."
        );
    }
    kernel_probe_json_for_distro(&distro)
}

/// Queries the guest Linux kernel inside `darwinkit-runtime` and parses 6.12+ capabilities
/// (`PROCMAP_QUERY`, `PAGEMAP_SCAN`, OverlayFS, EROFS, 16K pages).
pub fn kernel_probe_capabilities() -> Result<super::kernel_probe::KernelCapabilities> {
    let raw = kernel_probe_json()?;
    super::kernel_probe::parse_probe_json(&raw)
}

/// Auto-detects the native Windows `mtlvk.exe` path once per process when a usable hardware
/// Vulkan GPU (discrete/integrated) is present on the Windows host.
fn auto_host_mtlvk_win_path() -> Option<PathBuf> {
    static CACHED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let home = super::workstation::darwinkit_home();
            let exe = super::workstation::find_mtlvk_exe(&home)?;
            let (has_hw_vulkan, adapters) = super::workstation::probe_vulkan_adapters(&home);
            if !has_hw_vulkan || adapters.is_empty() {
                return None;
            }
            Some(exe)
        })
        .clone()
}

fn first_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "--phone" | "-p" | "--device" | "--runtime") {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

fn command_needs_gpu_bridge(args: &[String]) -> bool {
    let Some(first) = first_subcommand(args) else {
        return false;
    };
    matches!(first, "start" | "restart" | "serve" | "boot" | "dev" | "test" | "pool")
}

fn command_stops_device(args: &[String]) -> bool {
    first_subcommand(args) == Some("stop")
}

fn command_spawns_background_daemon(args: &[String]) -> bool {
    let mut i = 0;
    let mut pos = Vec::new();
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(a, "--phone" | "-p" | "--device" | "--runtime") {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        pos.push(a);
        i += 1;
        if pos.len() >= 3 {
            break;
        }
    }
    match pos.as_slice() {
        ["start" | "restart", ..] => true,
        ["aot", "sim", "start" | "restart"] => true,
        ["serve", ..] => args.iter().any(|a| a == "--bg"),
        _ => false,
    }
}

fn env_flag_disabled(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

fn host_gpu_bridge_disabled_from<I>(vars: I) -> bool
where
    I: IntoIterator<Item = (String, String)>,
{
    for (k, v) in vars {
        if k.eq_ignore_ascii_case("A64_MTLVK_SOCKET") && !v.trim().is_empty() {
            return true;
        }
        if k.eq_ignore_ascii_case("MTLVK_DEVICE_ID") && v.trim().eq_ignore_ascii_case("cpu") {
            return true;
        }
        if (k.eq_ignore_ascii_case("DARWINKIT_HOST_MTLVK_EXE")
            || k.eq_ignore_ascii_case("DARWINKIT_HOST_GPU"))
            && env_flag_disabled(&v)
        {
            return true;
        }
    }
    false
}

fn has_custom_mtlvk_socket_from<I>(vars: I) -> bool
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("A64_MTLVK_SOCKET") && !v.trim().is_empty())
}

#[cfg(test)]
fn is_mtlvk_binary_cmdline(cmdline: &str) -> bool {
    let Some(argv0) = cmdline.split('\0').next() else {
        return false;
    };
    argv0 == "mtlvk" || argv0.ends_with("/mtlvk")
}

fn is_mtlvk_stdio_bridge_cmdline(cmdline: &str) -> bool {
    let mut parts = cmdline.split('\0');
    let Some(argv0) = parts.next() else {
        return false;
    };
    let argv1 = parts.next();
    (argv0 == "mtlvk" || argv0.ends_with("/mtlvk")) && argv1 == Some("stdio-bridge")
}

/// Stops any `mtlvk stdio-bridge` or Linux `mtlvk` daemon listening on `HOST_GPU_GUEST_SOCK` and unlinks
/// stale socket/pid/gpu/state files in a single `wsl.exe` invocation (eliminating 4 serial WSL spawns).
fn teardown_host_gpu_bridge(distro: &str) {
    let pid_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".pid");
    let gpu_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".gpu");
    let state_file = format!("{HOST_GPU_GUEST_SOCK}.state");
    let script = format!(
        "if [ -f '{pid_file}' ]; then \
           pid=$(head -n 1 '{pid_file}' | tr -d ' \\t\\r\\n'); \
           case \"$pid\" in ''|*[!0-9]*) pid='' ;; esac; \
           if [ -n \"$pid\" ] && [ -r \"/proc/$pid/cmdline\" ]; then \
             argv0=$(tr '\\0' '\\n' < \"/proc/$pid/cmdline\" | head -n 1); \
             case \"$argv0\" in mtlvk|*/mtlvk) kill \"$pid\" 2>/dev/null || true ;; esac; \
           fi; \
         fi; \
         rm -f '{HOST_GPU_GUEST_SOCK}' '{gpu_file}' '{pid_file}' '{state_file}'"
    );
    let _ = run_wsl_capture(
        &["-d", distro, "-u", "darwinkit", "--", "/bin/sh", "-c", &script],
        Duration::from_secs(5),
    );
}

/// Single-invocation POSIX shell probe for an already-running Windows host-GPU bridge inside WSL2.
/// Parameters: `$1` = socket path, `$2` = pid file, `$3` = gpu metadata file.
/// Prints raw NUL-separated `/proc/$pid/cmdline` on success so the caller verifies `mtlvk stdio-bridge`.
const PROBE_LIVE_HOST_GPU_BRIDGE_SH: &str = concat!(
    "test -S \"$1\" && test -s \"$3\" && ",
    "pid=$(tr -d ' \\t\\r\\n' < \"$2\" 2>/dev/null) && ",
    "case \"$pid\" in ''|*[!0-9]*) exit 1 ;; esac && ",
    "kill -0 \"$pid\" 2>/dev/null && ",
    "cat \"/proc/$pid/cmdline\" 2>/dev/null"
);

/// Single-invocation POSIX shell readiness probe during cold host-GPU bridge startup.
/// Parameters: `$1` = socket path, `$2` = gpu metadata file.
const PROBE_READY_HOST_GPU_BRIDGE_SH: &str = "test -S \"$1\" && test -s \"$2\"";
const WAIT_READY_HOST_GPU_BRIDGE_SH: &str =
    "i=0; while [ \"$i\" -lt 300 ]; do if test -S \"$1\" && test -s \"$2\"; then exit 0; fi; sleep 0.05; i=$((i+1)); done; exit 1";

/// Fused single-`wsl.exe` idle check + teardown of the Windows host-GPU bridge after `x86sim stop`.
fn teardown_host_gpu_bridge_if_idle(distro: &str) {
    let pid_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".pid");
    let gpu_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".gpu");
    let state_file = format!("{HOST_GPU_GUEST_SOCK}.state");
    let script = format!(
        "pgrep -f '[x]86sim ctl boot|[l]aunchd_sim' >/dev/null 2>&1; rc=$?; \
         if [ \"$rc\" -ne 1 ]; then exit 0; fi; \
         if [ -f '{pid_file}' ]; then \
           pid=$(head -n 1 '{pid_file}' | tr -d ' \\t\\r\\n'); \
           case \"$pid\" in ''|*[!0-9]*) pid='' ;; esac; \
           if [ -n \"$pid\" ] && [ -r \"/proc/$pid/cmdline\" ]; then \
             argv0=$(tr '\\0' '\\n' < \"/proc/$pid/cmdline\" | head -n 1); \
             case \"$argv0\" in mtlvk|*/mtlvk) kill \"$pid\" 2>/dev/null || true ;; esac; \
           fi; \
         fi; \
         rm -f '{HOST_GPU_GUEST_SOCK}' '{gpu_file}' '{pid_file}' '{state_file}'"
    );
    let _ = run_wsl_capture(
        &["-d", distro, "-u", "darwinkit", "-e", "/bin/sh", "-c", &script],
        Duration::from_secs(5),
    );
}

/// Cross-process Windows kernel lock (`LockFileEx`) serializing cold host-GPU bridge startup.
/// Automatically released by the Windows kernel if the holder crashes, eliminating the 20 s
/// stale-lockfile stall of `create_new` locks.
struct BridgeStartupLock {
    file: std::fs::File,
}

impl BridgeStartupLock {
    fn acquire(log_dir: &Path) -> Option<Self> {
        Self::acquire_with_timeout(log_dir, Duration::from_secs(20))
    }

    fn acquire_with_timeout(log_dir: &Path, timeout: Duration) -> Option<Self> {
        let _ = std::fs::create_dir_all(log_dir);
        let lock_path = log_dir.join("mtlvk-host.lock");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok()?;
        let deadline = Instant::now() + timeout;
        loop {
            match crate::platform::lock_file_exclusive(&file, true) {
                Ok(true) => {
                    let _ = file.set_len(0);
                    let _ = writeln!(file, "{}", std::process::id());
                    return Some(Self { file });
                }
                Ok(false) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for BridgeStartupLock {
    fn drop(&mut self) {
        crate::platform::unlock_file(&self.file);
    }
}

fn probe_live_host_gpu_bridge(distro: &str, pid_file: &str, gpu_file: &str) -> bool {
    matches!(
        run_wsl_capture(
            &[
                "-d",
                distro,
                "-u",
                "darwinkit",
                "-e",
                "/bin/sh",
                "-c",
                PROBE_LIVE_HOST_GPU_BRIDGE_SH,
                "_",
                HOST_GPU_GUEST_SOCK,
                pid_file,
                gpu_file,
            ],
            Duration::from_secs(5),
        ),
        Ok((0, ref cmd, _)) if is_mtlvk_stdio_bridge_cmdline(cmd)
    )
}

/// Ensures the detached Windows-owned `mtlvk.exe wsl-serve` hardware GPU daemon is running and
/// listening at `HOST_GPU_GUEST_SOCK` inside `darwinkit-runtime`.
///
/// Because the detached Windows `mtlvk.exe` owns its child `wsl.exe` pipe directly, the bridge
/// stays alive indefinitely across `x86sim.exe start` exits (no `WSL_INTEROP` teardown).
fn ensure_host_gpu_bridge(wsl: &Path, distro: &str, args: &[String]) -> Option<String> {
    if !command_needs_gpu_bridge(args) {
        return None;
    }
    if host_gpu_bridge_disabled_from(std::env::vars()) {
        // Explicit CPU fallback (DARWINKIT_HOST_GPU=0 / DARWINKIT_HOST_MTLVK_EXE=0 / MTLVK_DEVICE_ID=cpu):
        // unless the caller supplied a custom A64_MTLVK_SOCKET or another simulator is actively running,
        // clear any idle host GPU bridge and stale mtlvk-host.gpu metadata so Linux llvmpipe starts cleanly.
        if !has_custom_mtlvk_socket_from(std::env::vars()) {
            teardown_host_gpu_bridge_if_idle(distro);
        }
        return None;
    }
    let mtlvk_exe = auto_host_mtlvk_win_path()?;

    // Fast path: reuse existing live Windows host-GPU bridge socket in ONE `wsl.exe -e /bin/sh -c`
    // round-trip instead of 5 sequential `wsl.exe` spawns (saves ~300-600ms per Windows command).
    let pid_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".pid");
    let gpu_file = HOST_GPU_GUEST_SOCK.replace(".sock", ".gpu");
    if probe_live_host_gpu_bridge(distro, &pid_file, &gpu_file) {
        return Some(HOST_GPU_GUEST_SOCK.to_string());
    }

    // Before acquiring the lock and spawning `mtlvk.exe`, verify the WSL2 distro actually exists
    // so a missing distro never hangs 18 s waiting on a nonexistent guest socket.
    if !is_distro_installed().unwrap_or(false) {
        return None;
    }

    let log_dir = super::workstation::darwinkit_home().join("logs");
    let _startup_lock = BridgeStartupLock::acquire(&log_dir);
    // Re-check after acquiring lock: a sibling Windows command may have just started the bridge.
    if probe_live_host_gpu_bridge(distro, &pid_file, &gpu_file) {
        return Some(HOST_GPU_GUEST_SOCK.to_string());
    }

    // Stop any leftover Linux `mtlvk` daemon or stale bridge artifacts before spawning a fresh
    // Windows host-GPU bridge so the readiness poll below can never match stale files (darwinkit#35).
    teardown_host_gpu_bridge(distro);

    // Launch detached Windows `mtlvk.exe wsl-serve` owning its own persistent Hyper-V vmbus pipe.
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let _ = std::fs::create_dir_all(&log_dir);
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_dir.join("mtlvk-host.log"))
        .ok();

    let mut srv = Command::new(&mtlvk_exe);
    srv.args([
        "wsl-serve",
        &wsl.to_string_lossy(),
        distro,
        HOST_GPU_GUEST_SOCK,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    if let Some(f) = log_file {
        srv.stderr(Stdio::from(f));
    } else {
        srv.stderr(Stdio::null());
    }
    let mut srv_child = srv.spawn().ok()?;

    // Wait for socket + gpu metadata inside a single `wsl.exe` invocation while also polling
    // `srv_child.try_wait()` so an early `mtlvk.exe` startup crash aborts in <100 ms instead of 18 s.
    let mut waiter = Command::new(wsl);
    waiter
        .args([
            "-d",
            distro,
            "-u",
            "darwinkit",
            "-e",
            "/bin/sh",
            "-c",
            WAIT_READY_HOST_GPU_BRIDGE_SH,
            "_",
            HOST_GPU_GUEST_SOCK,
            &gpu_file,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let Ok(mut wait_child) = waiter.spawn() else {
        let _ = srv_child.kill();
        let _ = srv_child.wait();
        return None;
    };
    let _wait_job = super::win_job::WinJobObject::bind_child(&wait_child);
    let deadline = Instant::now() + Duration::from_secs(18);
    while Instant::now() < deadline {
        if let Ok(Some(st)) = wait_child.try_wait() {
            if st.success() {
                return Some(HOST_GPU_GUEST_SOCK.to_string());
            }
            let _ = srv_child.kill();
            let _ = srv_child.wait();
            return None;
        }
        if let Ok(Some(_)) = srv_child.try_wait() {
            let _ = wait_child.kill();
            let _ = wait_child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = wait_child.kill();
    let _ = wait_child.wait();
    let _ = srv_child.kill();
    let _ = srv_child.wait();
    None
}

fn collect_forwarded_env(host_gpu_sock: Option<&str>) -> Vec<String> {
    collect_forwarded_env_from(std::env::vars(), host_gpu_sock)
}

fn collect_forwarded_env_from<I>(vars: I, host_gpu_sock: Option<&str>) -> Vec<String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut out = Vec::new();
    let mut has_dserver_inline = false;
    let mut has_direct_vkmtl = false;

    for (k, v) in vars {
        let forward = k.starts_with("X86SIM_")
            || k.starts_with("A64_")
            || k.starts_with("MTLVK_")
            || k.eq_ignore_ascii_case("LP_NUM_THREADS")
            || k.eq_ignore_ascii_case("DSERVER_INLINE")
            || k.eq_ignore_ascii_case("DARWINKIT_FORCE_DIRECT_VKMTL")
            || k.eq_ignore_ascii_case("DARWINKIT_BRIDGE_TRANSPORT")
            || k.eq_ignore_ascii_case("SIMFB_HZ")
            || k.eq_ignore_ascii_case("X86SIM_DIRECT_VKMTL")
            || k == "SECS";
        if !forward {
            continue;
        }
        let is_dserver_inline = k.eq_ignore_ascii_case("DSERVER_INLINE");
        let is_direct_vkmtl = k.eq_ignore_ascii_case("X86SIM_DIRECT_VKMTL");
        if is_dserver_inline {
            has_dserver_inline = true;
        }
        if is_direct_vkmtl {
            has_direct_vkmtl = true;
        }
        if v.is_empty() {
            continue;
        }
        // Keep guest ext4 paths for X86SIM_DATA/CACHE/SCRATCH/APPLESIM unless explicitly POSIX
        if matches!(
            k.as_str(),
            "X86SIM_DATA" | "X86SIM_CACHE" | "X86SIM_SCRATCH" | "X86SIM_APPLESIM" | "X86SIM_APPIMAGE_DIR"
        ) && !v.starts_with('/')
        {
            continue;
        }
        let out_key = if is_dserver_inline {
            "DSERVER_INLINE"
        } else if is_direct_vkmtl {
            "X86SIM_DIRECT_VKMTL"
        } else if k.eq_ignore_ascii_case("LP_NUM_THREADS") {
            "LP_NUM_THREADS"
        } else if k.eq_ignore_ascii_case("DARWINKIT_FORCE_DIRECT_VKMTL") {
            "DARWINKIT_FORCE_DIRECT_VKMTL"
        } else if k.eq_ignore_ascii_case("DARWINKIT_BRIDGE_TRANSPORT") {
            "DARWINKIT_BRIDGE_TRANSPORT"
        } else if k.eq_ignore_ascii_case("SIMFB_HZ") {
            "SIMFB_HZ"
        } else {
            k.as_str()
        };
        out.push(format!("{out_key}={v}"));
    }
    // Under WSL2 Hyper-V virtualized futexes, darlingserver's inline cmsg path spins on high-core
    // hosts and causes ~300-600 ms UI stalls; default to DSERVER_INLINE=0 unless explicitly set.
    if !has_dserver_inline {
        out.push("DSERVER_INLINE=0".to_string());
    }
    if let Some(sock) = host_gpu_sock {
        // Direct in-process libvkmtl.dylib connects directly to $X86SIM_MTLVK_SOCKET (which routes
        // straight to the Windows host hardware GPU bridge), eliminating the backboardd -> MTLSimDriver
        // -> darlingserver -> metalhostd Mach IPC hop while still honoring explicit user overrides.
        if !has_direct_vkmtl {
            out.push("X86SIM_DIRECT_VKMTL=backboardd,Qualification".to_string());
        }
        out.push(format!("A64_MTLVK_SOCKET={sock}"));
    }
    out
}

/// Executes `/usr/local/bin/x86sim <args...>` inside the isolated `darwinkit-runtime` distro,
/// transparently mapping Windows paths in arguments to `/mnt/<drive>/...`.
pub fn run_x86sim(args: &[String]) -> Result<i32> {
    run_x86sim_in_dir(args, None)
}

pub fn run_x86sim_in_dir(args: &[String], guest_cwd: Option<&str>) -> Result<i32> {
    let wsl = find_wsl_exe()?;
    let distro = distro_name();

    let host_gpu_sock = ensure_host_gpu_bridge(&wsl, &distro, args);

    let mut cmd = Command::new(&wsl);
    cmd.args(["-d", &distro, "-u", "darwinkit"]);
    if let Some(cd) = guest_cwd {
        cmd.args(["--cd", cd]);
    }
    // Use `-e` (direct exec, bypassing the guest login shell) so `$rc`/`$@` in the SIGHUP guard
    // and any user arguments containing spaces/`$`/quotes are passed verbatim to `/usr/bin/env`.
    cmd.args(["-e", "/usr/bin/env"]);
    for kv in collect_forwarded_env(host_gpu_sock.as_deref()) {
        cmd.arg(kv);
    }
    if command_spawns_background_daemon(args) {
        // Ignore SIGHUP across fork/exec and hold the WSL2 session briefly after `x86sim start`
        // returns 0 so an external `setsid(1)` child (including inside published AppImages) cannot
        // be terminated by WSL2 PTY teardown before completing `setsid(2)`.
        cmd.args([
            "/bin/sh",
            "-c",
            r#"trap '' HUP; /usr/local/bin/x86sim "$@"; rc=$?; [ "$rc" -eq 0 ] && sleep 0.25; exit "$rc""#,
            "_",
        ]);
    } else {
        cmd.arg("/usr/local/bin/x86sim");
    }
    for a in args {
        cmd.arg(win_to_guest_path(a));
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("running {} -d {distro} x86sim", wsl.display()))?;
    // Bind foreground commands to a kill-on-close Job Object (leave detached background starts unbound).
    let _fg_job = if command_spawns_background_daemon(args) {
        None
    } else {
        super::win_job::WinJobObject::bind_child(&child)
    };
    let status = child
        .wait()
        .with_context(|| format!("waiting for {} -d {distro} x86sim", wsl.display()))?;
    let code = status.code().unwrap_or(1);
    if code != 0 && !is_distro_installed().unwrap_or(true) {
        bail!(
            "WSL2 simulator runtime '{distro}' is not installed. Run `x86sim sim-backend import <darwinkit-simrootfs.tar.zst>` or `darwinkit setup --simulator`."
        );
    }
    if code == 0 && command_stops_device(args) {
        teardown_host_gpu_bridge_if_idle(&distro);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarded_env_defaults_wsl2_smoothness_knobs_and_honors_overrides() {
        let env_with_gpu = collect_forwarded_env_from(Vec::<(String, String)>::new(), Some("/tmp/x86sim-mtlvk-host.sock"));
        assert!(env_with_gpu.iter().any(|s| s == "DSERVER_INLINE=0"));
        assert!(env_with_gpu.iter().any(|s| s == "X86SIM_DIRECT_VKMTL=backboardd,Qualification"));
        assert!(env_with_gpu.iter().any(|s| s == "A64_MTLVK_SOCKET=/tmp/x86sim-mtlvk-host.sock"));

        let env_cpu_only = collect_forwarded_env_from(Vec::<(String, String)>::new(), None);
        assert!(env_cpu_only.iter().any(|s| s == "DSERVER_INLINE=0"));
        assert!(!env_cpu_only.iter().any(|s| s.starts_with("X86SIM_DIRECT_VKMTL=")));

        let env_overrides = collect_forwarded_env_from(
            vec![
                ("DSERVER_INLINE".into(), "1".into()),
                ("X86SIM_DIRECT_VKMTL".into(), "0".into()),
                ("simfb_hz".into(), "120".into()),
                ("darwinkit_bridge_transport".into(), "stdio".into()),
                ("X86SIM_DATA".into(), "D:\\darwinkit\\data".into()),
                ("X86SIM_CACHE".into(), "/var/cache/x86sim".into()),
            ],
            Some("/tmp/x86sim-mtlvk-host.sock"),
        );
        assert!(env_overrides.iter().any(|s| s == "DSERVER_INLINE=1"));
        assert!(!env_overrides.iter().any(|s| s == "DSERVER_INLINE=0"));
        assert!(env_overrides.iter().any(|s| s == "X86SIM_DIRECT_VKMTL=0"));
        assert!(!env_overrides.iter().any(|s| s == "X86SIM_DIRECT_VKMTL=backboardd,Qualification"));
        assert!(env_overrides.iter().any(|s| s == "SIMFB_HZ=120"));
        assert!(env_overrides.iter().any(|s| s == "DARWINKIT_BRIDGE_TRANSPORT=stdio"));
        assert!(!env_overrides.iter().any(|s| s.starts_with("X86SIM_DATA=")));
        assert!(env_overrides.iter().any(|s| s == "X86SIM_CACHE=/var/cache/x86sim"));
    }

    #[test]
    fn host_gpu_bridge_disable_and_stop_detection() {
        assert!(!host_gpu_bridge_disabled_from(Vec::<(String, String)>::new()));
        assert!(host_gpu_bridge_disabled_from(vec![("DARWINKIT_HOST_GPU".into(), "0".into())]));
        assert!(host_gpu_bridge_disabled_from(vec![("darwinkit_host_gpu".into(), "false".into())]));
        assert!(host_gpu_bridge_disabled_from(vec![("DARWINKIT_HOST_MTLVK_EXE".into(), "0".into())]));
        assert!(host_gpu_bridge_disabled_from(vec![("MTLVK_DEVICE_ID".into(), "CPU".into())]));
        assert!(host_gpu_bridge_disabled_from(vec![("A64_MTLVK_SOCKET".into(), "/tmp/custom.sock".into())]));
        assert!(!host_gpu_bridge_disabled_from(vec![("DARWINKIT_HOST_GPU".into(), "1".into())]));

        assert!(command_stops_device(&["stop".into(), "local-rtx-dev".into()]));
        assert!(command_stops_device(&["--phone".into(), "local-rtx-dev".into(), "stop".into()]));
        assert!(!command_stops_device(&["start".into(), "local-rtx-dev".into()]));
        assert!(command_needs_gpu_bridge(&["--phone".into(), "local-rtx-dev".into(), "start".into()]));

        // Host bridge vs Linux Lavapipe daemon vs unrelated process cmdline matching.
        assert!(is_mtlvk_stdio_bridge_cmdline(
            "/opt/darwinkit/usr/share/x86sim/payload/linux/mtlvk/target/release/mtlvk\0stdio-bridge\0/var/lib/darwinkit/data/var/mtlvk-host.sock\0"
        ));
        assert!(!is_mtlvk_stdio_bridge_cmdline(
            "/var/lib/darwinkit/data/linux/mtlvk/target/release/mtlvk\0/var/lib/darwinkit/data/var/mtlvk-host.sock\0"
        ));
        assert!(is_mtlvk_binary_cmdline(
            "/var/lib/darwinkit/data/linux/mtlvk/target/release/mtlvk\0/var/lib/darwinkit/data/var/mtlvk-host.sock\0"
        ));
        assert!(!is_mtlvk_binary_cmdline(
            "/usr/bin/tail\0-f\0/var/lib/darwinkit/data/var/mtlvk-host.log\0"
        ));
        assert!(has_custom_mtlvk_socket_from(vec![("a64_mtlvk_socket".into(), " /tmp/s ".into())]));
        assert!(!has_custom_mtlvk_socket_from(vec![("A64_MTLVK_SOCKET".into(), "   ".into())]));
        assert!(PROBE_LIVE_HOST_GPU_BRIDGE_SH.contains("test -S \"$1\""));
        assert!(PROBE_LIVE_HOST_GPU_BRIDGE_SH.contains("/proc/$pid/cmdline"));
        assert!(PROBE_READY_HOST_GPU_BRIDGE_SH.contains("test -s \"$2\""));
    }

    #[test]
    fn background_daemon_subcommands_are_detected_for_wsl2_sighup_guard() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(command_spawns_background_daemon(&s(&["start", "ci-dev", "--wait", "120"])));
        assert!(command_spawns_background_daemon(&s(&["--phone", "ci-dev", "restart"])));
        assert!(command_spawns_background_daemon(&s(&["aot", "sim", "start"])));
        assert!(command_spawns_background_daemon(&s(&["serve", "--bg"])));
        assert!(!command_spawns_background_daemon(&s(&["serve"])));
        assert!(!command_spawns_background_daemon(&s(&["stop", "ci-dev"])));
        assert!(!command_spawns_background_daemon(&s(&["--phone", "ci-dev", "wait", "home", "600"])));
    }

    #[test]
    fn bridge_startup_lock_uses_kernel_lock_and_releases_immediately_on_drop() {
        let dir = std::env::temp_dir().join(format!("x86sim-wsl-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let lock1 = BridgeStartupLock::acquire_with_timeout(&dir, Duration::from_millis(500))
            .expect("first LockFileEx acquisition must succeed");
        // Contending handle cannot acquire while lock1 is held.
        assert!(
            BridgeStartupLock::acquire_with_timeout(&dir, Duration::from_millis(60)).is_none(),
            "second acquisition must fail while LockFileEx is held"
        );
        drop(lock1);

        // Immediately re-acquirable after drop (no 20s stale-lockfile wait).
        let t0 = Instant::now();
        let lock2 = BridgeStartupLock::acquire_with_timeout(&dir, Duration::from_millis(500))
            .expect("re-acquisition after drop must succeed immediately");
        assert!(t0.elapsed() < Duration::from_millis(400));
        drop(lock2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
