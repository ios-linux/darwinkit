//! Windows & Cross-Platform `SimBackend`: routes iOS Simulator lifecycle, runtime, HID/AX sockets,
//! Metal shader compilation, and `darwin-exec` through either:
//! - `WhpxMicroVm` (`openvmm.exe` direct Linux 6.12+ kernel boot via WHP with `virtio-net` +
//!   `virtio-blk` save/restore `kind=clone` `PAGE_WRITECOPY` snapshots & `virtio-pmem` shared RAM)
//! - `Wsl2` (isolated named distro `darwinkit-runtime` via `C:\Program Files\WSL\wsl.exe`,
//!   accelerated via `AF_HYPERV` `HV_PROTOCOL_RAW` sockets & bound with Win32 Job Objects).

pub mod frm2;
pub mod kernel_probe;
pub mod socket_bridge;
pub mod whpx;
pub mod win_audio;
#[cfg(windows)]
pub mod win_dxgi;
#[cfg(windows)]
pub mod win_job;
#[cfg(windows)]
pub mod win_viewer;
#[cfg(windows)]
pub mod workstation;
#[cfg(windows)]
pub mod wsl2;

#[cfg(windows)]
use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimBackendKind {
    WhpxMicroVm,
    Wsl2,
}

impl SimBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SimBackendKind::WhpxMicroVm => "whpx",
            SimBackendKind::Wsl2 => "wsl2",
        }
    }
}

/// Converts a Windows drive path (`D:\foo\bar`, `C:/Users/me/app`, `\\?\D:\foo`, or
/// flag-prefixed `-o\\?\D:\foo`) to a WSL2/guest mount path (`/mnt/d/foo/bar`). Normalizes
/// `\\?\UNC\server\share` to `\\server\share` and leaves POSIX paths, URLs, and non-path flags unchanged.
pub fn win_to_guest_path(raw: &str) -> String {
    let stripped = crate::strip_win_verbatim_str(raw);
    let trimmed = stripped.as_ref();
    if let Some((prefix, rest)) = split_flag_win_path(trimmed) {
        return format!("{prefix}{}", drive_to_mnt(&rest));
    }
    if is_win_drive_path(trimmed) {
        drive_to_mnt(trimmed)
    } else if raw.starts_with(r"\\?\UNC\")
        || raw.starts_with(r"\\?\unc\")
        || raw.starts_with("//?/UNC/")
        || raw.starts_with("//?/unc/")
    {
        trimmed.to_string()
    } else {
        raw.to_string()
    }
}

fn is_win_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn drive_to_mnt(s: &str) -> String {
    let drive = (s.as_bytes()[0] as char).to_ascii_lowercase();
    let tail = s[2..].replace('\\', "/");
    let tail = tail.trim_start_matches('/');
    if tail.is_empty() {
        format!("/mnt/{drive}")
    } else {
        format!("/mnt/{drive}/{tail}")
    }
}

fn split_flag_win_path(s: &str) -> Option<(&str, std::borrow::Cow<'_, str>)> {
    for prefix in ["-I", "-o", "-F", "-L", "-isysroot", "-MF", "@"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let clean = crate::strip_win_verbatim_str(rest);
            if is_win_drive_path(&clean) {
                return Some((prefix, clean));
            }
        }
    }
    if let Some(eq) = s.find('=') {
        let rest = &s[eq + 1..];
        let clean = crate::strip_win_verbatim_str(rest);
        if s.starts_with('-') && is_win_drive_path(&clean) {
            return Some((&s[..=eq], clean));
        }
    }
    None
}

/// Selects the active simulator backend on Windows based on `DARWINKIT_SIM_BACKEND`,
/// `GITHUB_ACTIONS`, WHPX (`WinHvPlatform.dll`) + `openvmm.exe` readiness, and WSL2 availability.
#[cfg(windows)]
pub fn select_backend() -> SimBackendKind {
    match std::env::var("DARWINKIT_SIM_BACKEND")
        .unwrap_or_else(|_| "auto".to_string())
        .to_ascii_lowercase()
        .as_str()
    {
        "whpx" | "openvmm" => SimBackendKind::WhpxMicroVm,
        "wsl" | "wsl2" => SimBackendKind::Wsl2,
        _ => {
            let in_ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
            if !in_ci && whpx::is_snapshot_ready() {
                SimBackendKind::WhpxMicroVm
            } else {
                SimBackendKind::Wsl2
            }
        }
    }
}

/// Dispatches `x86sim <args...>` on Windows through the active `SimBackend`.
#[cfg(windows)]
pub fn dispatch_x86sim(args: &[String]) -> Result<i32> {
    if let Some(first) = args.first().map(String::as_str) {
        if first == "sim-backend" {
            return handle_backend_command(&args[1..]);
        }
        if first == "doctor" {
            return workstation::run_doctor(&args[1..]);
        }
        if first == "setup" {
            return workstation::run_setup(&args[1..]);
        }
        if first == "self-update" {
            return workstation::run_self_update(&args[1..]);
        }
        if first == "uninstall" {
            return workstation::run_uninstall(&args[1..]);
        }
        if first == "view" {
            return win_viewer::run_view(&args[1..]);
        }
        if first == "dev" {
            return crate::dev::run_windows_dev(&args[1..]);
        }
        if first == "ocr" {
            return crate::dev::run_windows_ocr(&args[1..]);
        }
        if first == "open" {
            let sub_args = &args[1..];
            if sub_args
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: darwinkit open [PORT]");
                println!();
                println!("Starts the iOS Simulator web hub on 127.0.0.1:<PORT> (default: 7380) and opens");
                println!("a frameless Microsoft Edge workstation window.");
                return Ok(0);
            }
            let mut port: u16 = 7380;
            if let Some(a) = sub_args.first() {
                if a.starts_with('-') {
                    eprintln!("darwinkit open: unknown option '{a}' (try `darwinkit open --help`)");
                    return Ok(2);
                }
                port = a.parse::<u16>().map_err(|_| {
                    anyhow::anyhow!("invalid port '{a}' (expected TCP port 1-65535; try `darwinkit open --help`)")
                })?;
                if port == 0 {
                    anyhow::bail!("invalid port '0' (expected TCP port 1-65535; try `darwinkit open --help`)");
                }
            }
            if sub_args.len() > 1 {
                eprintln!(
                    "darwinkit open: unexpected argument '{}' (try `darwinkit open --help`)",
                    sub_args[1]
                );
                return Ok(2);
            }
            let url = format!("http://127.0.0.1:{port}");
            let url_bg = url.clone();
            std::thread::spawn(move || {
                let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                while std::time::Instant::now() < deadline {
                    if std::net::TcpStream::connect_timeout(
                        &addr,
                        std::time::Duration::from_millis(200),
                    )
                    .is_ok()
                    {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let _ = crate::platform::win_desktop::open_workstation_window(&url_bg);
            });
            return wsl2::run_x86sim(&open_serve_args(port));
        }
    }
    dispatch_guest_x86sim(args)
}

/// Dispatches a simulator guest command strictly to the selected `SimBackend` (`whpx` or `wsl2`)
/// without re-entering host-side subcommand interceptors (`dev`, `ocr`, `doctor`, `view`).
#[cfg(windows)]
pub fn dispatch_guest_x86sim(args: &[String]) -> Result<i32> {
    let explicit_whpx = matches!(
        std::env::var("DARWINKIT_SIM_BACKEND")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "whpx" | "openvmm"
    );
    match select_backend() {
        SimBackendKind::Wsl2 => wsl2::run_x86sim(args),
        SimBackendKind::WhpxMicroVm => {
            if explicit_whpx || whpx::is_snapshot_ready() {
                whpx::run_x86sim(args)
            } else {
                wsl2::run_x86sim(args)
            }
        }
    }
}

/// Routes a guest tool command (`metal`, `metallib`, `darwin-exec`) through `SimBackend` on Windows,
/// honoring `select_backend()` (WHPX microVM or WSL2).
#[cfg(windows)]
pub fn run_guest_tool(tool_name: &str, argv: &[String]) -> Result<i32> {
    let mut forwarded = Vec::with_capacity(argv.len() + 2);
    forwarded.push("tool".to_string());
    forwarded.push(tool_name.to_string());
    for a in argv {
        forwarded.push(win_to_guest_path(a));
    }
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| win_to_guest_path(&p.to_string_lossy()));
    match select_backend() {
        SimBackendKind::WhpxMicroVm if whpx::is_snapshot_ready() => whpx::run_x86sim(&forwarded),
        _ => wsl2::run_x86sim_in_dir(&forwarded, cwd.as_deref()),
    }
}

#[cfg(windows)]
fn handle_backend_command(args: &[String]) -> Result<i32> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "-h" | "--help" | "help" => {
            println!("Usage: x86sim sim-backend <status|import|terminate|kernel-probe|bridge|whpx-save|whpx-restore> [ARGS]");
            println!();
            println!("Subcommands:");
            println!("  status                            Show WHPX/WSL2/AF_HYPERV backend readiness (JSON)");
            println!("  import <simrootfs.tar.zst> [dir]  Import isolated darwinkit-runtime WSL2 rootfs");
            println!("  terminate                         Stop only darwinkit-runtime (never wsl --shutdown)");
            println!("  kernel-probe                      Verify guest Linux kernel >= 6.12 (PROCMAP_QUERY + PAGEMAP_SCAN)");
            println!("  bridge <guest_sock> [win_sock]    Bridge Win32 AF_UNIX socket via AF_HYPERV/TCP/WSL2");
            println!("  whpx-save <snapshot_dir>          Save OpenVMM WHPX virtio-net+blk snapshot");
            println!("  whpx-restore <snapshot_dir>       Restore OpenVMM WHPX snapshot (kind=clone PAGE_WRITECOPY)");
            Ok(0)
        }
        "status" => {
            let rest = &args[1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: x86sim sim-backend status");
                return Ok(0);
            }
            if let Some(bad) = rest.first() {
                eprintln!("x86sim sim-backend status: unknown argument '{bad}'");
                return Ok(2);
            }
            let selected = select_backend();
            let whpx_cap = whpx::probe_hypervisor();
            let openvmm = whpx::find_openvmm();
            let bzimage = whpx::find_bzimage();
            let vmlinux = wsl2::find_wsl_vmlinux();
            let af_hyperv_ok = socket_bridge::probe_af_hyperv_supported();
            let wsl_exe = wsl2::find_wsl_exe().ok();
            let (wsl_functional, wsl_status_note) = wsl2::is_wsl2_functional();
            let distro_installed = if wsl_functional {
                wsl2::is_distro_installed().unwrap_or(false)
            } else {
                false
            };
            let status = serde_json::json!({
                "selected": selected.as_str(),
                "whpx_present": whpx_cap,
                "whpx_snapshot_ready": whpx::is_snapshot_ready(),
                "openvmm_exe": openvmm.map(|p| p.display().to_string()),
                "kernel_bzimage": bzimage.map(|p| p.display().to_string()),
                "kernel_vmlinux": vmlinux.map(|p| p.display().to_string()),
                "af_hyperv_supported": af_hyperv_ok,
                "wsl_exe": wsl_exe.map(|p| p.display().to_string()),
                "wsl_functional": wsl_functional,
                "wsl_status_note": wsl_status_note,
                "wsl_distro": wsl2::distro_name(),
                "wsl_distro_installed": distro_installed,
                "short_socket_dir": socket_bridge::short_socket_dir().display().to_string(),
            });
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(0)
        }
        "import" => {
            let rest = &args[1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: x86sim sim-backend import <simrootfs.tar.zst> [install_dir]");
                return Ok(0);
            }
            if let Some(flag) = rest.iter().find(|a| a.starts_with('-')) {
                eprintln!("x86sim sim-backend import: unknown option '{flag}'");
                return Ok(2);
            }
            let archive = rest.first().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: x86sim sim-backend import <simrootfs.tar.zst> [install_dir]"
                )
            })?;
            let install_dir = rest
                .get(1)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(wsl2::default_install_dir);
            wsl2::import_rootfs(std::path::Path::new(archive), &install_dir)?;
            Ok(0)
        }
        "terminate" => {
            let rest = &args[1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: x86sim sim-backend terminate");
                println!("Stops only the isolated darwinkit-runtime WSL2 distro (never wsl --shutdown).");
                return Ok(0);
            }
            if let Some(bad) = rest.first() {
                eprintln!("x86sim sim-backend terminate: unknown argument '{bad}'");
                return Ok(2);
            }
            wsl2::terminate_distro()?;
            Ok(0)
        }
        "kernel-probe" => {
            let rest = &args[1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: x86sim sim-backend kernel-probe");
                return Ok(0);
            }
            if let Some(bad) = rest.first() {
                eprintln!("x86sim sim-backend kernel-probe: unknown argument '{bad}'");
                return Ok(2);
            }
            let caps = wsl2::kernel_probe_capabilities()?;
            println!("{}", serde_json::to_string_pretty(&caps)?);
            Ok(0)
        }
        "bridge" => {
            let rest = &args[1..];
            if rest
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
            {
                println!("Usage: x86sim sim-backend bridge <guest_unix_sock> [win_short_sock]");
                return Ok(0);
            }
            if let Some(flag) = rest.iter().find(|a| a.starts_with('-')) {
                eprintln!("x86sim sim-backend bridge: unknown option '{flag}'");
                return Ok(2);
            }
            let guest_sock = rest.first().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: x86sim sim-backend bridge <guest_unix_sock> [win_short_sock]"
                )
            })?;
            let win_sock = rest
                .get(1)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| socket_bridge::short_socket_path("simhid"));
            socket_bridge::serve_wsl_bridge(guest_sock, &win_sock)?;
            Ok(0)
        }
        "whpx-save" => {
            let snap_dir = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("usage: x86sim sim-backend whpx-save <snapshot_dir>")
            })?;
            let manifest = whpx::save_snapshot(std::path::Path::new(snap_dir))?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            Ok(0)
        }
        "whpx-restore" => {
            let snap_dir = args.get(1).ok_or_else(|| {
                anyhow::anyhow!("usage: x86sim sim-backend whpx-restore <snapshot_dir>")
            })?;
            let (mut child, _job) = whpx::restore_snapshot_clone(std::path::Path::new(snap_dir))?;
            let st = child.wait()?;
            Ok(st.code().unwrap_or(1))
        }
        other => anyhow::bail!(
            "unknown sim-backend subcommand '{other}' (expected status|import|terminate|kernel-probe|bridge|whpx-save|whpx-restore)"
        ),
    }
}

#[cfg(any(windows, test))]
fn open_serve_args(port: u16) -> Vec<String> {
    vec![
        "serve".to_string(),
        "--listen".to_string(),
        format!("127.0.0.1:{port}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_serve_uses_listen_flag() {
        assert_eq!(
            open_serve_args(7380),
            vec!["serve", "--listen", "127.0.0.1:7380"]
        );
    }

    #[test]
    fn converts_windows_paths_to_guest_mnt() {
        assert_eq!(
            win_to_guest_path(r"D:\dk\app\Hello.app"),
            "/mnt/d/dk/app/Hello.app"
        );
        assert_eq!(
            win_to_guest_path("C:/Users/dev/out.png"),
            "/mnt/c/Users/dev/out.png"
        );
        assert_eq!(
            win_to_guest_path(r"\\?\D:\dk\Xcode.app"),
            "/mnt/d/dk/Xcode.app"
        );
        assert_eq!(
            win_to_guest_path(r"\\?\UNC\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(
            win_to_guest_path(r"-oD:\dk\default.metallib"),
            "-o/mnt/d/dk/default.metallib"
        );
        assert_eq!(
            win_to_guest_path(r"-o\\?\D:\dk\default.metallib"),
            "-o/mnt/d/dk/default.metallib"
        );
        assert_eq!(
            win_to_guest_path(r"--out=D:\dk\applesim"),
            "--out=/mnt/d/dk/applesim"
        );
        assert_eq!(
            win_to_guest_path(r"--out=\\?\D:\dk\applesim"),
            "--out=/mnt/d/dk/applesim"
        );
        assert_eq!(
            win_to_guest_path("/var/lib/darwinkit/data"),
            "/var/lib/darwinkit/data"
        );
        assert_eq!(win_to_guest_path("org.ioslinux.hello"), "org.ioslinux.hello");
    }
}
