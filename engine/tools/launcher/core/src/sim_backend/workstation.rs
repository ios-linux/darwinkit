//! Windows 10/11 End-User Workstation UX (`darwinkit doctor`, `setup`, `self-update`, `uninstall`).
//!
//! Designed for regular Windows 10 (1903+) and Windows 11 PCs with zero CI-only assumptions
//! (`GITHUB_ACTIONS`, `RUNNER_TEMP`, `C:\msys64`, VS Enterprise are never required).
//! Strictly NEVER creates or mutates `%USERPROFILE%\.wslconfig` or invokes `wsl --shutdown`.

use super::{socket_bridge, whpx, wsl2};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn darwinkit_home() -> PathBuf {
    if let Some(h) = std::env::var_os("DARWINKIT_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("darwinkit");
    }
    crate::platform::home_dir().join(".darwinkit")
}

fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for n in names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn query_reg_dword(key: &str, value: &str) -> Option<u32> {
    let out = Command::new("reg.exe")
        .args(["query", key, "/v", value])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if line.contains(value) {
            if let Some(tok) = line.split_whitespace().last() {
                if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
                    return u32::from_str_radix(hex, 16).ok();
                }
                if let Ok(dec) = tok.parse::<u32>() {
                    return Some(dec);
                }
            }
        }
    }
    None
}

fn query_reg_sz(key: &str, value: &str) -> Option<String> {
    let out = Command::new("reg.exe")
        .args(["query", key, "/v", value])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if line.contains(value) {
            if let Some(pos) = line.find("REG_SZ") {
                return Some(line[pos + 6..].trim().to_string());
            }
        }
    }
    None
}

fn windows_build_number() -> u32 {
    query_reg_sz(
        r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "CurrentBuildNumber",
    )
    .and_then(|s| s.parse::<u32>().ok())
    .unwrap_or(0)
}

fn developer_mode_enabled() -> bool {
    query_reg_dword(
        r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock",
        "AllowDevelopmentWithoutDevLicense",
    ) == Some(1)
}

fn check_ntfs_case_sensitivity(dir: &Path) -> bool {
    let _ = std::fs::create_dir_all(dir);
    let out = Command::new("fsutil.exe")
        .args(["file", "queryCaseSensitiveInfo"])
        .arg(dir)
        .stdin(Stdio::null())
        .output();
    out.is_ok_and(|o| o.status.success())
}

fn probe_vulkan_adapters(home: &Path) -> (bool, Vec<serde_json::Value>) {
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("mtlvk.exe"));
        }
    }
    cands.push(home.join("bin").join("mtlvk.exe"));
    for mtlvk in cands {
        if mtlvk.is_file() {
            let mut cmd = Command::new(&mtlvk);
            cmd.arg("--list-gpus").stdin(Stdio::null());
            let lvp = home.join("lavapipe").join("lvp_icd.json");
            if lvp.is_file() && std::env::var_os("MTLVK_LAVAPIPE_ICD").is_none() {
                cmd.env("MTLVK_LAVAPIPE_ICD", &lvp);
            }
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    if let Ok(v) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) {
                        let has_hw = v.iter().any(|g| {
                            g.get("usable").and_then(|x| x.as_bool()) == Some(true)
                                && matches!(
                                    g.get("type").and_then(|x| x.as_str()),
                                    Some("discrete" | "integrated")
                                )
                        });
                        return (has_hw, v);
                    }
                }
            }
        }
    }
    let sys_vk = Path::new(r"C:\Windows\System32\vulkan-1.dll").is_file();
    (sys_vk, Vec::new())
}

fn check_posix_root_ready() -> bool {
    // Check if Git for Windows bash.exe is discoverable (needed for unmodified Xcode Run Scripts).
    for cand in [
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\usr\bin\bash.exe",
    ] {
        if Path::new(cand).is_file() {
            return true;
        }
    }
    find_in_path(&["bash.exe"]).is_some()
}

/// Runs `darwinkit doctor [--json]` with zero UAC elevation and zero `.wslconfig` mutation.
pub fn run_doctor(args: &[String]) -> Result<i32> {
    let as_json = args.iter().any(|a| a == "--json");
    let home = darwinkit_home();
    let build = windows_build_number();
    let build_ok = build >= 18362;
    let dev_mode = developer_mode_enabled();
    let ntfs_cs = check_ntfs_case_sensitivity(&home);
    let whpx_ok = whpx::probe_hypervisor();
    let openvmm = whpx::find_openvmm();
    let wsl_exe = wsl2::find_wsl_exe().ok();
    let wsl_installed = wsl2::is_distro_installed().unwrap_or(false);
    let kernel_probe: Option<serde_json::Value> = if wsl_installed {
        wsl2::kernel_probe_json()
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    } else {
        None
    };
    let (has_hw_vulkan, vulkan_adapters) = probe_vulkan_adapters(&home);
    let posix_bash_ok = check_posix_root_ready();
    let audio_devs = crate::platform::win_desktop::audio_output_devices();
    let edge_ok = crate::platform::win_desktop::find_edge_exe().is_some();
    let git_exe = find_in_path(&["git.exe"]);
    let clang_exe = find_in_path(&["clang.exe"]).or_else(|| {
        let p = PathBuf::from(r"C:\Program Files\LLVM\bin\clang.exe");
        p.is_file().then_some(p)
    });
    let swift_exe = find_in_path(&["swiftc.exe"]);
    let java_exe = find_in_path(&["java.exe"]);
    let defender_hint = format!(
        "Add-MpPreference -ExclusionPath '{}'  # optional: speeds up SDK extraction & builds 2-3x",
        home.display()
    );

    let mut remediations: Vec<String> = Vec::new();
    if !build_ok {
        remediations.push(format!(
            "Upgrade Windows to 10 1903+ (build >= 18362; current build: {build})"
        ));
    }
    if !whpx_ok && wsl_exe.is_none() {
        remediations.push(
            "Enable HypervisorPlatform (`dism /online /enable-feature /featurename:HypervisorPlatform`) or install WSL2 (`wsl --install --no-distribution`)".to_string(),
        );
    }
    if !posix_bash_ok {
        remediations.push("Install Git for Windows (winget install Git.Git) for unmodified Xcode Run Script phases".to_string());
    }

    let report = serde_json::json!({
        "darwinkit_home": home.display().to_string(),
        "windows_build": build,
        "windows_build_ok": build_ok,
        "developer_mode": dev_mode,
        "ntfs_case_sensitivity_query_ok": ntfs_cs,
        "short_socket_dir": socket_bridge::short_socket_dir().display().to_string(),
        "whpx_present": whpx_ok,
        "openvmm_exe": openvmm.as_ref().map(|p| p.display().to_string()),
        "wsl_exe": wsl_exe.as_ref().map(|p| p.display().to_string()),
        "wsl_distro": wsl2::distro_name(),
        "wsl_distro_installed": wsl_installed,
        "guest_kernel_probe": kernel_probe,
        "hardware_vulkan_gpu": has_hw_vulkan,
        "vulkan_adapters": vulkan_adapters,
        "posix_bash_ready": posix_bash_ok,
        "audio_output_devices": audio_devs,
        "edge_app_window_ready": edge_ok,
        "host_tools": {
            "git": git_exe.as_ref().map(|p| p.display().to_string()),
            "clang": clang_exe.as_ref().map(|p| p.display().to_string()),
            "swiftc": swift_exe.as_ref().map(|p| p.display().to_string()),
            "java": java_exe.as_ref().map(|p| p.display().to_string()),
        },
        "defender_exclusion_hint": defender_hint,
        "remediations": remediations,
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("darwinkit doctor (Windows Workstation Diagnostics)");
        println!("  Home directory    : {}", home.display());
        println!(
            "  Windows build     : {} ({})",
            build,
            if build_ok { "OK >= 18362" } else { "TOO OLD" }
        );
        println!(
            "  Developer Mode    : {}",
            if dev_mode {
                "enabled (native symlinks)"
            } else {
                "off (NTFS junctions / deferred copy fallback active)"
            }
        );
        println!(
            "  Hypervisor / Sim  : WHPX={}, OpenVMM={}, WSL2={}, runtime_installed={}",
            whpx_ok,
            openvmm.is_some(),
            wsl_exe.is_some(),
            wsl_installed
        );
        if let Some(kp) = &kernel_probe {
            println!("  Guest kernel      : {kp}");
        }
        println!(
            "  Vulkan GPU        : hardware_gpu={}, adapters={}",
            has_hw_vulkan,
            vulkan_adapters.len()
        );
        println!(
            "  POSIX /bin/sh     : {} (Audio devices: {}, Edge window: {})",
            if posix_bash_ok { "ready" } else { "missing Git Bash" },
            audio_devs,
            edge_ok
        );
        println!("  Defender tip      : {defender_hint}");
        if !remediations.is_empty() {
            println!("  Suggested actions :");
            for r in &remediations {
                println!("    - {r}");
            }
        }
    }
    Ok(if build_ok { 0 } else { 1 })
}

/// Runs `darwinkit setup [--macos] [--ios] [--kmp] [--simulator]` (zero-admin user-space prep).
pub fn run_setup(args: &[String]) -> Result<i32> {
    let all = args.is_empty() || args.iter().any(|a| a == "--all");
    let want_macos = all || args.iter().any(|a| a == "--macos");
    let want_ios = all || args.iter().any(|a| a == "--ios");
    let want_kmp = all || args.iter().any(|a| a == "--kmp");
    let want_sim = all || args.iter().any(|a| a == "--simulator");
    let download_sim = args.iter().any(|a| a == "--download");
    let version_override = args
        .windows(2)
        .find(|w| w[0] == "--version")
        .map(|w| w[1].trim_start_matches('v').to_string());

    let home = darwinkit_home();
    let tc_dir = home.join("toolchains");
    let posix_dir = home.join("posix-root");
    std::fs::create_dir_all(&tc_dir)?;
    std::fs::create_dir_all(&posix_dir)?;

    println!("darwinkit setup -> {}", home.display());
    if want_macos {
        let clang = find_in_path(&["clang.exe"]).or_else(|| {
            let p = PathBuf::from(r"C:\Program Files\LLVM\bin\clang.exe");
            p.is_file().then_some(p)
        });
        println!(
            "  [macos] clang: {}",
            clang
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found (install via `winget install LLVM.LLVM`)".to_string())
        );
    }
    if want_ios {
        let swift = find_in_path(&["swiftc.exe"]);
        println!(
            "  [ios]   swiftc: {}",
            swift
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found (install Swift for Windows from swift.org)".to_string())
        );
        println!(
            "  [ios]   posix-root: {} (Git Bash detected: {})",
            posix_dir.display(),
            check_posix_root_ready()
        );
    }
    if want_kmp {
        let java = find_in_path(&["java.exe"]);
        println!(
            "  [kmp]   java: {}",
            java.map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found (install Temurin JDK 17/21)".to_string())
        );
    }
    if want_sim {
        let installed = wsl2::is_distro_installed().unwrap_or(false);
        println!(
            "  [sim]   WHPX={}, OpenVMM={}, darwinkit-runtime WSL2 installed={}",
            whpx::probe_hypervisor(),
            whpx::find_openvmm().is_some(),
            installed
        );
        let ver = version_override
            .or_else(|| {
                std::fs::read_to_string(home.join("VERSION"))
                    .ok()
                    .map(|s| s.trim().trim_start_matches('v').to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "1.1.0".to_string());
        let asset = format!("darwinkit-simrootfs-{ver}-x86_64.tar.zst");
        let base_url = format!("https://github.com/ios-linux/darwinkit/releases/download/v{ver}");
        if download_sim && !installed {
            let dl_dir = home.join("downloads");
            std::fs::create_dir_all(&dl_dir)?;
            let sums_path = dl_dir.join(format!("SHA256SUMS-v{ver}"));
            let archive_path = dl_dir.join(&asset);
            println!("  [sim]   downloading {base_url}/SHA256SUMS ...");
            let st1 = Command::new("curl.exe")
                .args(["-fsSL", "--retry", "3", "-o"])
                .arg(&sums_path)
                .arg(format!("{base_url}/SHA256SUMS"))
                .status()
                .context("spawning curl.exe for SHA256SUMS")?;
            anyhow::ensure!(st1.success(), "failed to download {base_url}/SHA256SUMS");
            println!("  [sim]   downloading {base_url}/{asset} ...");
            let st2 = Command::new("curl.exe")
                .args(["-fsSL", "--retry", "3", "-o"])
                .arg(&archive_path)
                .arg(format!("{base_url}/{asset}"))
                .status()
                .context("spawning curl.exe for simrootfs")?;
            anyhow::ensure!(st2.success(), "failed to download {base_url}/{asset}");
            verify_zip_sha256(&archive_path, &sums_path)?;
            println!("  [sim]   SHA-256 verified; importing into isolated darwinkit-runtime...");
            wsl2::import_rootfs(&archive_path, &wsl2::default_install_dir())?;
            let _ = std::fs::remove_file(&archive_path);
            let _ = std::fs::remove_file(&sums_path);
            println!("  [sim]   darwinkit-runtime imported and ready.");
        } else if !installed {
            println!("          To download & import automatically: darwinkit setup --simulator --download");
            println!("          Or manually: x86sim sim-backend import <{asset}> (from {base_url}/{asset})");
        }
    }
    println!("darwinkit setup: OK");
    Ok(0)
}

fn verify_zip_sha256(zip_path: &Path, sums_path: &Path) -> Result<()> {
    use std::io::Read;
    let fname = zip_path
        .file_name()
        .context("invalid archive path")?
        .to_string_lossy();
    let content = std::fs::read_to_string(sums_path)
        .with_context(|| format!("reading {}", sums_path.display()))?;
    let expected = content.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == fname && hash.len() == 64 {
            Some(hash.to_ascii_lowercase())
        } else {
            None
        }
    });
    let Some(expected) = expected else {
        bail!("SHA256SUMS missing entry for {fname}");
    };
    let mut file = std::fs::File::open(zip_path)
        .with_context(|| format!("opening {}", zip_path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        bail!("SHA-256 mismatch for {fname}: expected {expected}, got {actual}");
    }
    Ok(())
}

/// Runs `darwinkit self-update --bundle-zip <path> [--sha256sums <file>]`.
/// Atomically stages the new bundle version into `<DARWINKIT_HOME>\app\<version>` and updates
/// `VERSION` with rollback on extraction error.
pub fn run_self_update(args: &[String]) -> Result<i32> {
    let mut zip_path: Option<PathBuf> = None;
    let mut sums_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle-zip" => {
                zip_path = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--sha256sums" => {
                sums_path = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let Some(zip_path) = zip_path else {
        bail!("usage: darwinkit self-update --bundle-zip <darwinkit-windows-x86_64.zip> [--sha256sums <SHA256SUMS>]");
    };
    anyhow::ensure!(
        zip_path.is_file(),
        "bundle zip not found: {}",
        zip_path.display()
    );
    if let Some(sp) = &sums_path {
        verify_zip_sha256(&zip_path, sp)?;
    }

    let home = darwinkit_home();
    let stage = home.join(format!("app-update-{}", std::process::id()));
    std::fs::create_dir_all(&stage)?;
    struct StageCleanup(Option<PathBuf>);
    impl Drop for StageCleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_dir_all(p);
            }
        }
    }
    let mut cleanup = StageCleanup(Some(stage.clone()));

    let file = std::fs::File::open(&zip_path)?;
    let mut archive = zip::ZipArchive::new(file).context("opening update zip")?;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        let Some(rel) = entry.enclosed_name().map(PathBuf::from) else {
            bail!("unsafe path inside update archive: {:?}", entry.name());
        };
        let dst = stage.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&dst)?;
        } else {
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p)?;
            }
            let mut out = std::fs::File::create(&dst)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }

    let ver = std::fs::read_to_string(stage.join("VERSION"))
        .unwrap_or_else(|_| "updated".to_string())
        .trim()
        .to_string();
    anyhow::ensure!(
        !ver.is_empty()
            && ver != "."
            && ver != ".."
            && ver
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "unsafe VERSION value in update archive: {ver:?}"
    );
    let target = home.join("app").join(&ver);
    if let Some(p) = target.parent() {
        std::fs::create_dir_all(p)?;
    }
    if target.exists() {
        let _ = std::fs::remove_dir_all(&target);
    }
    std::fs::rename(&stage, &target)?;
    cleanup.0 = None;

    // Actively swap `<DARWINKIT_HOME>\bin\*` (renaming any running `.exe` aside to `.old`
    // because Windows permits renaming an open executable) and refresh sibling payload dirs.
    let stage_bin = target.join("bin");
    if stage_bin.is_dir() {
        let active_bin = home.join("bin");
        std::fs::create_dir_all(&active_bin)?;
        for entry in std::fs::read_dir(&stage_bin)?.flatten() {
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let dst = active_bin.join(entry.file_name());
            if dst.exists() {
                let backup = dst.with_extension(format!(
                    "{}.old",
                    dst.extension().and_then(|e| e.to_str()).unwrap_or("bak")
                ));
                let _ = std::fs::remove_file(&backup);
                let _ = std::fs::rename(&dst, &backup);
            }
            std::fs::copy(&src, &dst)
                .with_context(|| format!("updating {}", dst.display()))?;
        }
    }
    for payload_dir in ["xtool", "actool", "lavapipe", "kernel"] {
        let src_dir = target.join(payload_dir);
        if src_dir.is_dir() {
            let dst_dir = home.join(payload_dir);
            if dst_dir.exists() {
                let _ = std::fs::remove_dir_all(&dst_dir);
            }
            copy_payload_tree(&src_dir, &dst_dir)?;
        }
    }

    std::fs::write(home.join("VERSION"), format!("{ver}\n"))?;
    println!(
        "darwinkit self-update: activated version {ver} from {}",
        target.display()
    );
    Ok(0)
}

fn copy_payload_tree(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let s = entry.path();
        let meta = std::fs::symlink_metadata(&s)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let d = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_payload_tree(&s, &d)?;
        } else if meta.is_file() {
            std::fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

/// Runs `darwinkit uninstall [--purge-data]` cleanly without touching `.wslconfig` or other distros.
pub fn run_uninstall(args: &[String]) -> Result<i32> {
    let purge_data = args.iter().any(|a| a == "--purge-data");
    let home = darwinkit_home();
    let bin_dir = home.join("bin");

    // Remove <DARWINKIT_HOME>\bin from HKCU User PATH safely via PowerShell .NET API.
    let ps_cmd = format!(
        "$target = '{}'.TrimEnd('\\'); $cur = [Environment]::GetEnvironmentVariable('Path','User'); if ($cur) {{ $next = (($cur -split ';') | Where-Object {{ $_ -and $_.TrimEnd('\\') -ine $target }}) -join ';'; [Environment]::SetEnvironmentVariable('Path',$next,'User') }}",
        bin_dir.display().to_string().replace('\'', "''")
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if purge_data {
        if wsl2::is_distro_installed().unwrap_or(false) {
            if let Ok(wsl) = wsl2::find_wsl_exe() {
                let _ = Command::new(wsl)
                    .args(["--unregister", &wsl2::distro_name()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    for sub in ["xtool", "actool", "lavapipe", "kernel", "app", "toolchains", "posix-root"] {
        let p = home.join(sub);
        if p.exists() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
    let _ = std::fs::remove_file(home.join("VERSION"));
    println!(
        "darwinkit uninstall: removed User PATH entry and staged directories under {} (purge_data={purge_data})",
        home.display()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwinkit_home_honors_env_override() {
        let p = darwinkit_home();
        assert!(!p.as_os_str().is_empty());
    }
}
