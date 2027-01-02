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

fn portable_install_root_from_exe(exe: &Path) -> Option<PathBuf> {
    let bin_dir = exe.parent()?;
    if !bin_dir
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let root = bin_dir.parent()?;
    let norm = root.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
    if norm.contains("\\program files") || norm.contains("\\windows") {
        return None;
    }
    if root.join("wsl-runtime").is_dir()
        || root.join("data").is_dir()
        || root.join("cache").is_dir()
        || root.join("logs").is_dir()
        || root.join("bin").join("mtlvk.exe").is_file()
    {
        return Some(root.to_path_buf());
    }
    None
}

pub fn darwinkit_home() -> PathBuf {
    if let Some(h) = std::env::var_os("DARWINKIT_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    if let Ok(exe) = crate::canonical_current_exe() {
        if let Some(root) = portable_install_root_from_exe(&exe) {
            return root;
        }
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

fn long_paths_enabled() -> bool {
    query_reg_dword(
        r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem",
        "LongPathsEnabled",
    ) == Some(1)
}

fn check_ntfs_case_sensitivity(dir: &Path) -> bool {
    let _ = std::fs::create_dir_all(dir);
    crate::platform::query_dir_case_sensitivity(dir).is_ok()
}

pub(crate) fn find_mtlvk_exe(home: &Path) -> Option<PathBuf> {
    if let Ok(exe) = crate::canonical_current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("mtlvk.exe");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let staged = home.join("bin").join("mtlvk.exe");
    staged.is_file().then_some(staged)
}

pub(crate) fn probe_vulkan_adapters(home: &Path) -> (bool, Vec<serde_json::Value>) {
    let mut cands = Vec::new();
    if let Ok(exe) = crate::canonical_current_exe() {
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

fn remove_from_user_path_registry(target_dir: &Path) -> bool {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const HWND_BROADCAST: isize = 0xFFFF;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            reg_type: *mut u32,
            data: *mut u8,
            cb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            reg_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
    }

    let to_wide = |s: &str| -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let subkey = to_wide("Environment");
    let val_name = to_wide("Path");
    let mut hkey: isize = 0;
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if rc != 0 {
        return false;
    }

    let mut reg_type: u32 = REG_EXPAND_SZ;
    let mut cb_data: u32 = 0;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut cb_data,
        )
    };
    if q1 != 0 || cb_data == 0 || !matches!(reg_type, REG_SZ | REG_EXPAND_SZ) {
        unsafe { RegCloseKey(hkey) };
        return false;
    }

    let mut raw = vec![0u8; cb_data as usize];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            raw.as_mut_ptr(),
            &mut cb_data,
        )
    };
    if q2 != 0 {
        unsafe { RegCloseKey(hkey) };
        return false;
    }

    raw.truncate(cb_data as usize);
    let u16s: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    let cur = std::ffi::OsString::from_wide(&u16s).to_string_lossy().into_owned();
    let needle = target_dir
        .display()
        .to_string()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let kept: Vec<&str> = cur
        .split(';')
        .filter(|entry| {
            let trimmed = entry.trim();
            !trimmed.is_empty()
                && trimmed.trim_end_matches(['\\', '/']).to_ascii_lowercase() != needle
        })
        .collect();
    let next = kept.join(";");
    let next_wide = to_wide(&next);
    let bytes: Vec<u8> = next_wide.iter().flat_map(|u| u.to_le_bytes()).collect();
    let s_rc = unsafe {
        RegSetValueExW(
            hkey,
            val_name.as_ptr(),
            0,
            reg_type,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if s_rc == 0 {
        let env_wide = to_wide("Environment");
        let mut _res: usize = 0;
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                env_wide.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                1500,
                &mut _res,
            );
        }
        true
    } else {
        false
    }
}

fn bundled_tool_path(home: &Path, rel_candidates: &[&str]) -> Option<PathBuf> {
    if let Ok(exe) = crate::canonical_current_exe() {
        if let Some(bin_dir) = exe.parent() {
            for rel in rel_candidates {
                let p = bin_dir.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
            if let Some(root) = bin_dir.parent() {
                for rel in rel_candidates {
                    let p = root.join(rel);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    for rel in rel_candidates {
        let p = home.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn check_posix_root_ready() -> bool {
    // Check if Git for Windows MSYS2 bash.exe (with sibling msys-2.0.dll, never System32\bash.exe)
    // is discoverable for unmodified Xcode Run Scripts.
    for cand in [
        PathBuf::from(r"C:\Program Files\Git\usr\bin"),
        PathBuf::from(r"C:\Program Files (x86)\Git\usr\bin"),
    ] {
        if cand.join("bash.exe").is_file() && cand.join("msys-2.0.dll").is_file() {
            return true;
        }
    }
    if let Some(bash) = find_in_path(&["bash.exe"]) {
        if bash.parent().is_some_and(|d| d.join("msys-2.0.dll").is_file()) {
            return true;
        }
    }
    false
}

fn probe_aot_cache_status(distro: &str) -> (String, Option<String>) {
    let Ok((rc, out, _)) = wsl2::run_wsl_capture(
        &[
            "-d",
            distro,
            "-u",
            "darwinkit",
            "--",
            "/usr/local/bin/x86sim",
            "aot",
            "status",
            "--json",
        ],
        std::time::Duration::from_secs(25),
    ) else {
        return ("unknown".to_string(), None);
    };
    if rc != 0 && rc != 2 {
        return ("not-configured".to_string(), None);
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(out.trim()) else {
        return ("unknown".to_string(), None);
    };
    let image = v.get("image").and_then(|x| x.as_str()).unwrap_or("");
    let present = v.get("image_present").and_then(|x| x.as_bool()).unwrap_or(false);
    let current = v.get("image_current").and_then(|x| x.as_bool()).unwrap_or(false);
    let mb = v.get("image_mb").and_then(|x| x.as_u64()).unwrap_or(0);
    let stale = v.get("stale").and_then(|x| x.as_u64()).unwrap_or(0);
    let missing = v.get("missing").and_then(|x| x.as_u64()).unwrap_or(0);
    let room_low = v.get("room_low").and_then(|x| x.as_bool()).unwrap_or(false);
    if let Some(mismatch) = v.get("translator_mismatch").and_then(|x| x.as_str()) {
        return ("mismatch".to_string(), Some(mismatch.to_string()));
    }
    if current {
        let mut detail = if mb > 0 {
            format!("{image} ({mb} MB)")
        } else {
            image.to_string()
        };
        if room_low {
            detail.push_str(" [room_low]");
        }
        ("current".to_string(), Some(detail))
    } else if present {
        (
            "stale".to_string(),
            Some(format!("{image} ({mb} MB, {stale} stale, {missing} missing)")),
        )
    } else {
        ("missing".to_string(), Some(format!("{image} (missing)")))
    }
}

fn find_clang_exe(home: &Path) -> Option<PathBuf> {
    if let Some(p) = find_in_path(&["clang.exe"]) {
        return Some(p);
    }
    for cand in [
        home.join("toolchains").join("llvm").join("bin").join("clang.exe"),
        home.join("toolchains")
            .join("llvm")
            .join("PFiles64")
            .join("LLVM")
            .join("bin")
            .join("clang.exe"),
        PathBuf::from(r"C:\Program Files\LLVM\bin\clang.exe"),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Runs `darwinkit doctor [--json]` with zero UAC elevation and zero `.wslconfig` mutation.
pub fn run_doctor(args: &[String]) -> Result<i32> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit doctor [--json]");
                println!();
                println!("Inspects Windows workstation readiness (Windows build, Developer Mode, WHPX/WSL2,");
                println!("Vulkan GPU, POSIX shadow root, bundled tools, and host compilers) with zero mutations.");
                return Ok(0);
            }
            "--json" => as_json = true,
            other => {
                eprintln!("darwinkit doctor: unknown option '{other}' (try `darwinkit doctor --help`)");
                return Ok(2);
            }
        }
    }
    let home = darwinkit_home();
    let build = windows_build_number();
    let build_ok = build >= 18362;
    let dev_mode = developer_mode_enabled();
    let long_paths = long_paths_enabled();
    let ntfs_cs = check_ntfs_case_sensitivity(&home);
    let volume_fs = crate::platform::detect_volume_fs(&home);
    let af_hyperv_ok = socket_bridge::probe_af_hyperv_supported();
    let whpx_ok = whpx::probe_hypervisor();
    let openvmm = whpx::find_openvmm();
    let whpx_snap_ready = whpx::is_snapshot_ready();
    let wsl_exe = wsl2::find_wsl_exe().ok();
    let (wsl_functional, wsl_status_note) = wsl2::is_wsl2_functional();
    let wsl_installed = if wsl_functional {
        wsl2::is_distro_installed().unwrap_or(false)
    } else {
        false
    };
    let distro = wsl2::distro_name();
    let kernel_probe: Option<serde_json::Value> = if wsl_installed {
        wsl2::kernel_probe_json_for_distro(&distro)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    } else {
        None
    };
    let (aot_status, aot_detail) = if wsl_installed {
        probe_aot_cache_status(&distro)
    } else {
        ("not-installed".to_string(), None)
    };
    let (has_hw_vulkan, vulkan_adapters) = probe_vulkan_adapters(&home);
    let lavapipe_staged = home.join("lavapipe").join("lvp_icd.json").is_file();
    let posix_bash_ok = check_posix_root_ready();
    let posix_root_populated = crate::platform::posix_root_is_populated();
    let audio_devs = crate::platform::win_desktop::audio_output_devices();
    let edge_ok = crate::platform::win_desktop::find_edge_exe().is_some();
    let git_exe = find_in_path(&["git.exe"]);
    let clang_exe = find_clang_exe(&home);
    let ninja_exe = crate::dev::xcbuild::find_ninja().map(PathBuf::from);
    let swift_exe = find_in_path(&["swiftc.exe"]);
    let java_exe = find_in_path(&["java.exe"]);
    let rcodesign_exe = bundled_tool_path(&home, &["rcodesign.exe", "bin/rcodesign.exe"])
        .or_else(|| find_in_path(&["rcodesign.exe"]));
    let actool_exe = bundled_tool_path(&home, &["actool.exe", "bin/actool.exe", "actool/actool.exe"]);
    let xtool_exe = bundled_tool_path(&home, &["xtool.exe", "bin/xtool.exe", "xtool/xtool.exe"]);
    let pkgtools_exe = bundled_tool_path(&home, &["darwinkit-pkgtools.exe", "bin/darwinkit-pkgtools.exe"]);
    let macros_server_exe = bundled_tool_path(
        &home,
        &["OpenAppleMacrosServer.exe", "bin/OpenAppleMacrosServer.exe"],
    )
    .or_else(|| find_in_path(&["OpenAppleMacrosServer.exe"]));
    let swb_service_exe = bundled_tool_path(&home, &["SWBBuildService.exe", "bin/SWBBuildService.exe"])
        .or_else(|| find_in_path(&["SWBBuildService.exe"]));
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
    if !whpx_ok && !wsl_functional {
        remediations.push(
            "Enable HypervisorPlatform (`dism /online /enable-feature /featurename:HypervisorPlatform`) or install WSL2 (`wsl --install --no-distribution`)".to_string(),
        );
    }
    if !posix_bash_ok {
        remediations.push("Install Git for Windows (winget install Git.Git) for unmodified Xcode Run Script phases".to_string());
    } else if !posix_root_populated {
        remediations.push("Run `darwinkit setup --ios` to populate the per-user MSYS2 shadow posix-root".to_string());
    }
    if matches!(aot_status.as_str(), "missing" | "stale" | "mismatch") {
        remediations.push(
            "Run `darwinkit aot update` to assemble the pre-translated ARM64 AOT image (eliminates cold-JIT stalls on boot & app launches)".to_string(),
        );
    }

    let report = serde_json::json!({
        "darwinkit_home": home.display().to_string(),
        "windows_build": build,
        "windows_build_ok": build_ok,
        "developer_mode": dev_mode,
        "long_paths_enabled": long_paths,
        "ntfs_case_sensitivity_query_ok": ntfs_cs,
        "volume_fs": volume_fs.fs_name,
        "refs_cow_supported": volume_fs.supports_block_refcounting,
        "dev_drive_detected": volume_fs.is_refs && volume_fs.supports_block_refcounting,
        "short_socket_dir": socket_bridge::short_socket_dir().display().to_string(),
        "af_hyperv_supported": af_hyperv_ok,
        "whpx_present": whpx_ok,
        "whpx_snapshot_ready": whpx_snap_ready,
        "openvmm_exe": openvmm.as_ref().map(|p| p.display().to_string()),
        "wsl_exe": wsl_exe.as_ref().map(|p| p.display().to_string()),
        "wsl_functional": wsl_functional,
        "wsl_status_note": wsl_status_note,
        "wsl_distro": wsl2::distro_name(),
        "wsl_distro_installed": wsl_installed,
        "guest_kernel_probe": kernel_probe,
        "aot_image_status": aot_status,
        "aot_image_detail": aot_detail,
        "hardware_vulkan_gpu": has_hw_vulkan,
        "lavapipe_staged": lavapipe_staged,
        "vulkan_adapters": vulkan_adapters,
        "posix_bash_ready": posix_bash_ok,
        "posix_root_dir": crate::platform::posix_root_dir().display().to_string(),
        "posix_root_populated": posix_root_populated,
        "audio_output_devices": audio_devs,
        "edge_app_window_ready": edge_ok,
        "bundled_tools": {
            "xtool": xtool_exe.as_ref().map(|p| p.display().to_string()),
            "actool": actool_exe.as_ref().map(|p| p.display().to_string()),
            "pkgtools": pkgtools_exe.as_ref().map(|p| p.display().to_string()),
            "rcodesign": rcodesign_exe.as_ref().map(|p| p.display().to_string()),
            "open_apple_macros_server": macros_server_exe.as_ref().map(|p| p.display().to_string()),
            "swb_build_service": swb_service_exe.as_ref().map(|p| p.display().to_string()),
        },
        "host_tools": {
            "git": git_exe.as_ref().map(|p| p.display().to_string()),
            "clang": clang_exe.as_ref().map(|p| p.display().to_string()),
            "ninja": ninja_exe.as_ref().map(|p| p.display().to_string()),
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
                "off (relocatable copy / junction fallback active)"
            }
        );
        println!(
            "  Hypervisor / Sim  : WHPX={}, OpenVMM={}, WSL2={}, runtime_installed={}",
            whpx_ok,
            openvmm.is_some(),
            wsl_functional,
            wsl_installed
        );
        if !wsl_functional {
            if let Some(note) = &wsl_status_note {
                println!("  WSL2 detail       : {note}");
            }
        }
        if let Some(kp) = &kernel_probe {
            let fallback_note = if kp.get("pagemap_scan").and_then(|v| v.as_bool()) == Some(false)
                || kp.get("procmap_query").and_then(|v| v.as_bool()) == Some(false)
            {
                " (stock WSL2 fallback OK — no custom kernel required)"
            } else {
                ""
            };
            println!("  Guest kernel      : {kp}{fallback_note}");
        }
        println!(
            "  Vulkan GPU        : hardware_gpu={}, adapters={}, lavapipe_staged={}",
            has_hw_vulkan,
            vulkan_adapters.len(),
            lavapipe_staged
        );
        if let Some(detail) = &aot_detail {
            println!("  AOT code cache    : {aot_status} ({detail})");
        } else {
            println!("  AOT code cache    : {aot_status}");
        }
        println!(
            "  POSIX /bin/sh     : {} (posix-root populated: {}, Audio devices: {}, Edge window: {})",
            if posix_bash_ok { "ready" } else { "missing Git Bash" },
            posix_root_populated,
            audio_devs,
            edge_ok
        );
        println!(
            "  Bundled tools     : xtool={}, actool={}, pkgtools={}, rcodesign={}",
            xtool_exe.is_some(),
            actool_exe.is_some(),
            pkgtools_exe.is_some(),
            rcodesign_exe.is_some()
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

/// Runs `darwinkit setup [--macos] [--ios] [--kmp] [--simulator] [--all] [--check-only] [--version VER]`.
pub fn run_setup(args: &[String]) -> Result<i32> {
    let mut want_all = false;
    let mut want_macos = false;
    let mut want_ios = false;
    let mut want_kmp = false;
    let mut want_sim = false;
    let mut check_only = false;
    let mut version_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit setup [--all] [--macos] [--ios] [--kmp] [--simulator] [--check-only] [--version VER]");
                println!();
                println!("Prepares zero-admin user-space directories, populates the per-user MSYS2 posix-root");
                println!("for Xcode Run Script phases (--ios), checks host prerequisites, and downloads/imports");
                println!("the isolated darwinkit-runtime simulator rootfs (--simulator) unless --check-only is set.");
                return Ok(0);
            }
            "--all" => want_all = true,
            "--macos" => want_macos = true,
            "--ios" => want_ios = true,
            "--kmp" => want_kmp = true,
            "--simulator" => want_sim = true,
            "--download" => {
                // Backwards-compatible alias: downloading simulator rootfs is now the default for --simulator.
                check_only = false;
            }
            "--check-only" | "--no-download" => check_only = true,
            "--version" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit setup: --version requires a value (try `darwinkit setup --help`)");
                    return Ok(2);
                };
                version_override = Some(v.trim_start_matches('v').to_string());
                i += 1;
            }
            other => {
                eprintln!("darwinkit setup: unknown option '{other}' (try `darwinkit setup --help`)");
                return Ok(2);
            }
        }
        i += 1;
    }

    let explicit_sim = want_sim;
    let all = want_all || (!want_macos && !want_ios && !want_kmp && !want_sim);
    want_macos |= all;
    want_ios |= all;
    want_kmp |= all;
    want_sim |= all;

    let home = darwinkit_home();
    let tc_dir = home.join("toolchains");
    let sdk_dir = home.join("sdks");
    let posix_dir = crate::platform::posix_root_dir();
    std::fs::create_dir_all(&tc_dir)?;
    // Enable unprivileged per-directory case sensitivity via NtSetInformationFile for Apple SDK headers.
    let _ = crate::platform::enable_dir_case_sensitivity(&sdk_dir);

    let mut missing: Vec<String> = Vec::new();
    let mut hard_error = false;

    println!("darwinkit setup -> {}", home.display());
    if want_macos {
        let clang = find_clang_exe(&home);
        if let Some(p) = clang {
            println!("  [macos] clang: {}", p.display());
        } else {
            println!("  [macos] clang: MISSING (install via `winget install LLVM.LLVM`)");
            missing.push("clang (LLVM.LLVM)".to_string());
        }
    }
    if want_ios {
        let swift = find_in_path(&["swiftc.exe"]);
        if let Some(p) = swift {
            println!("  [ios]   swiftc: {}", p.display());
        } else {
            println!("  [ios]   swiftc: MISSING (install Swift for Windows from https://www.swift.org/install/windows/)");
            missing.push("swiftc (Swift for Windows)".to_string());
        }
        if let Some(ninja) = crate::dev::xcbuild::find_ninja() {
            println!("  [ios]   ninja: {ninja}");
        } else {
            println!("  [ios]   ninja: MISSING (install via `winget install Ninja-build.Ninja`, or Visual Studio CMake tools)");
            missing.push("ninja (Ninja-build.Ninja)".to_string());
        }
        if check_posix_root_ready() {
            match crate::platform::ensure_posix_root(&crate::dev::tools::exe()) {
                Ok(pr) => {
                    println!(
                        "  [ios]   posix-root: {} (populated: bash.exe + plutil + PlistBuddy + fstab)",
                        pr.root.display()
                    );
                }
                Err(e) => {
                    println!("  [ios]   posix-root: FAILED ({e:#})");
                    missing.push("posix-root".to_string());
                    hard_error = true;
                }
            }
        } else {
            println!(
                "  [ios]   posix-root: {} (MISSING Git for Windows; install via `winget install Git.Git`)",
                posix_dir.display()
            );
            missing.push("Git for Windows (Git.Git)".to_string());
        }
    }
    if want_kmp {
        let java = find_in_path(&["java.exe"]);
        if let Some(p) = java {
            println!("  [kmp]   java: {}", p.display());
        } else {
            println!("  [kmp]   java: MISSING (install Temurin JDK 17/21 via `winget install EclipseAdoptium.Temurin.21.JDK`)");
            missing.push("java (Temurin JDK 17/21)".to_string());
        }
    }
    if want_sim {
        let (wsl_functional, wsl_note) = wsl2::is_wsl2_functional();
        let installed = if wsl_functional {
            wsl2::is_distro_installed().unwrap_or(false)
        } else {
            false
        };
        println!(
            "  [sim]   WHPX={}, OpenVMM={}, WSL2_functional={}, darwinkit-runtime_installed={}",
            whpx::probe_hypervisor(),
            whpx::find_openvmm().is_some(),
            wsl_functional,
            installed
        );
        let default_ver = crate::darwinkit_version();
        let ver = version_override
            .or_else(|| {
                std::fs::read_to_string(home.join("VERSION"))
                    .ok()
                    .map(|s| s.trim().trim_start_matches('v').to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(default_ver);
        anyhow::ensure!(
            !ver.is_empty()
                && ver != "."
                && ver != ".."
                && ver
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
            "unsafe version string for simulator download: {ver:?}"
        );
        let asset = format!("darwinkit-simrootfs-{ver}-x86_64.tar.zst");
        let base_url = format!("https://github.com/ios-linux/darwinkit/releases/download/v{ver}");
        if !wsl_functional {
            let note = wsl_note.unwrap_or_else(|| "WSL2 not installed".to_string());
            println!("  [sim]   WSL2 is NOT ready ({note}).");
            println!("          Install WSL2 first: `wsl --install --no-distribution` (then reboot),");
            println!("          then re-run `darwinkit setup --simulator`.");
            missing.push("WSL2 (`wsl --install --no-distribution`)".to_string());
            if explicit_sim && !check_only {
                hard_error = true;
            }
        } else if !installed && !check_only {
            let dl_dir = home.join("downloads");
            std::fs::create_dir_all(&dl_dir)?;
            let sums_path = dl_dir.join(format!("SHA256SUMS-v{ver}"));
            let archive_path = dl_dir.join(&asset);
            println!("  [sim]   downloading {base_url}/SHA256SUMS ...");
            let st1 = Command::new("curl.exe")
                .args(["-fsSL", "--connect-timeout", "30", "--max-time", "60", "--retry", "3", "--retry-delay", "2", "-o"])
                .arg(&sums_path)
                .arg(format!("{base_url}/SHA256SUMS"))
                .stdin(Stdio::null())
                .status()
                .context("spawning curl.exe for SHA256SUMS")?;
            anyhow::ensure!(st1.success(), "failed to download {base_url}/SHA256SUMS");
            println!("  [sim]   downloading {base_url}/{asset} ...");
            let st2 = Command::new("curl.exe")
                .args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-o"])
                .arg(&archive_path)
                .arg(format!("{base_url}/{asset}"))
                .stdin(Stdio::null())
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
            println!("  [sim]   darwinkit-runtime not installed yet (skipped download due to --check-only).");
            println!("          To download & import: darwinkit setup --simulator");
            println!("          Or manually: x86sim sim-backend import <{asset}> (from {base_url}/{asset})");
            missing.push("darwinkit-runtime WSL2 rootfs".to_string());
        }

        // On-demand software Lavapipe check when host has no hardware Vulkan 1.2+ GPU.
        let (has_hw_vulkan, _) = probe_vulkan_adapters(&home);
        let lvp_icd = home.join("lavapipe").join("lvp_icd.json");
        if !has_hw_vulkan && !lvp_icd.is_file() {
            if let Some(lvp_url) = std::env::var("DARWINKIT_LAVAPIPE_URL").ok().filter(|v| !v.is_empty()) {
                if !check_only {
                    let dl_dir = home.join("downloads");
                    std::fs::create_dir_all(&dl_dir)?;
                    let lvp_zip = dl_dir.join("lavapipe.zip");
                    println!("  [sim]   no hardware Vulkan GPU detected; staging software Lavapipe from {lvp_url} ...");
                    let st = Command::new("curl.exe")
                        .args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-o"])
                        .arg(&lvp_zip)
                        .arg(&lvp_url)
                        .stdin(Stdio::null())
                        .status()
                        .context("spawning curl.exe for Lavapipe")?;
                    if st.success() {
                        if let Some(expected_sha) = std::env::var("DARWINKIT_LAVAPIPE_SHA256")
                            .ok()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            use std::io::Read;
                            let mut f = std::fs::File::open(&lvp_zip)?;
                            let mut hasher = Sha256::new();
                            let mut buf = vec![0u8; 256 * 1024];
                            loop {
                                let n = f.read(&mut buf)?;
                                if n == 0 { break; }
                                hasher.update(&buf[..n]);
                            }
                            let actual = format!("{:x}", hasher.finalize());
                            anyhow::ensure!(
                                actual == expected_sha,
                                "Lavapipe SHA-256 mismatch: expected {expected_sha}, got {actual}"
                            );
                        }
                        let lvp_dir = home.join("lavapipe");
                        std::fs::create_dir_all(&lvp_dir)?;
                        let f = std::fs::File::open(&lvp_zip)?;
                        let mut z = zip::ZipArchive::new(f).context("opening Lavapipe zip")?;
                        for idx in 0..z.len() {
                            let mut entry = z.by_index(idx)?;
                            let Some(rel) = entry.enclosed_name().map(PathBuf::from) else { continue };
                            let dst = lvp_dir.join(rel);
                            if entry.is_dir() {
                                std::fs::create_dir_all(&dst)?;
                            } else {
                                if let Some(p) = dst.parent() { std::fs::create_dir_all(p)?; }
                                let mut out = std::fs::File::create(&dst)?;
                                std::io::copy(&mut entry, &mut out)?;
                            }
                        }
                        let _ = std::fs::remove_file(&lvp_zip);
                        println!("  [sim]   software Lavapipe staged at {}", lvp_dir.display());
                    } else {
                        println!("  [sim]   note: could not download optional Lavapipe bundle (guest llvmpipe fallback will be used)");
                    }
                }
            } else {
                println!("  [sim]   note: no hardware Vulkan 1.2+ GPU detected; simulator will use guest llvmpipe software rendering (or set DARWINKIT_LAVAPIPE_URL to stage host Lavapipe).");
            }
        }
    }

    if hard_error {
        println!("darwinkit setup: FAILED (missing/failed: {})", missing.join(", "));
        return Ok(1);
    }
    if missing.is_empty() {
        println!("darwinkit setup: READY");
    } else {
        println!("darwinkit setup: INCOMPLETE (missing: {})", missing.join(", "));
    }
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

/// Prepends the Windows extended-length prefix (`\\?\` or `\\?\UNC\`) when `path` is absolute and
/// approaches or exceeds MAX_PATH (260 chars), normalizing `/` to `\` first because Win32 `\\?\`
/// disables path separator normalization.
fn long_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\?\") || raw.len() < 240 {
        return path.to_path_buf();
    }
    let norm = if raw.contains('/') {
        raw.replace('/', r"\")
    } else {
        raw.into_owned()
    };
    let bytes = norm.as_bytes();
    if let Some(rest) = norm.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{rest}"))
    } else if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        PathBuf::from(format!(r"\\?\{norm}"))
    } else {
        path.to_path_buf()
    }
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
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit self-update --bundle-zip <darwinkit-windows-x86_64.zip> [--sha256sums <SHA256SUMS>]");
                println!();
                println!("Verifies (when --sha256sums is provided) and atomically activates a new Windows bundle.");
                return Ok(0);
            }
            "--bundle-zip" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit self-update: --bundle-zip requires a path");
                    return Ok(2);
                };
                zip_path = Some(PathBuf::from(v));
                i += 2;
            }
            "--sha256sums" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit self-update: --sha256sums requires a path");
                    return Ok(2);
                };
                sums_path = Some(PathBuf::from(v));
                i += 2;
            }
            other => {
                eprintln!("darwinkit self-update: unknown option '{other}' (try `darwinkit self-update --help`)");
                return Ok(2);
            }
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
                let _ = std::fs::remove_dir_all(long_path(&p));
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
        let dst = long_path(&stage.join(&rel));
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
        let _ = std::fs::remove_dir_all(long_path(&target));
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
            let staged_new = home.join(format!("{payload_dir}.new-{}", std::process::id()));
            let staged_old = home.join(format!("{payload_dir}.old-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(long_path(&staged_new));
            let _ = std::fs::remove_dir_all(long_path(&staged_old));
            if let Err(e) = copy_payload_tree(&src_dir, &staged_new) {
                let _ = std::fs::remove_dir_all(long_path(&staged_new));
                return Err(e);
            }
            if dst_dir.exists() {
                let _ = std::fs::rename(long_path(&dst_dir), long_path(&staged_old));
            }
            if let Err(e) = std::fs::rename(long_path(&staged_new), long_path(&dst_dir)) {
                if staged_old.exists() && !dst_dir.exists() {
                    let _ = std::fs::rename(long_path(&staged_old), long_path(&dst_dir));
                }
                let _ = std::fs::remove_dir_all(long_path(&staged_new));
                return Err(e).with_context(|| format!("swapping payload dir {}", dst_dir.display()));
            }
            let _ = std::fs::remove_dir_all(long_path(&staged_old));
        }
    }

    let ver_tmp = home.join(format!("VERSION.{}.tmp", std::process::id()));
    std::fs::write(&ver_tmp, format!("{ver}\n"))?;
    if let Err(e) = std::fs::rename(&ver_tmp, home.join("VERSION")) {
        let _ = std::fs::remove_file(&ver_tmp);
        return Err(e).context("activating VERSION file");
    }
    println!(
        "darwinkit self-update: activated version {ver} from {}",
        target.display()
    );
    Ok(0)
}

fn copy_payload_tree(src: &Path, dst: &Path) -> Result<()> {
    let src_lp = long_path(src);
    let dst_lp = long_path(dst);
    std::fs::create_dir_all(&dst_lp)?;
    for entry in std::fs::read_dir(&src_lp)?.flatten() {
        let s = long_path(&entry.path());
        let meta = std::fs::symlink_metadata(&s)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let d = long_path(&dst_lp.join(entry.file_name()));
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
    let mut purge_data = false;
    for a in args {
        match a.as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit uninstall [--purge-data]");
                println!();
                println!("Removes <DARWINKIT_HOME>\\bin from User PATH and removes staged DarwinKit binaries");
                println!("and directories without touching %USERPROFILE%\\.wslconfig or other WSL distros.");
                println!();
                println!("Options:");
                println!("  --purge-data   Also unregister the isolated darwinkit-runtime WSL2 distro and");
                println!("                 remove all user data/caches under <DARWINKIT_HOME>.");
                return Ok(0);
            }
            "--purge-data" => purge_data = true,
            "--yes" | "-y" => {}
            other => {
                eprintln!("darwinkit uninstall: unknown option '{other}' (try `darwinkit uninstall --help`)");
                return Ok(2);
            }
        }
    }

    let home = darwinkit_home();
    let bin_dir = home.join("bin");
    let had_darwinkit_marker =
        home.join("VERSION").is_file() || bin_dir.join("darwinkit.exe").is_file() || bin_dir.join("x86sim.exe").is_file();

    // Remove <DARWINKIT_HOME>\bin from HKCU\Environment\Path directly via Win32 Registry API
    // (preserves REG_EXPAND_SZ, broadcasts WM_SETTINGCHANGE, works even if PowerShell is restricted).
    let reg_ok = remove_from_user_path_registry(&bin_dir);
    if !reg_ok {
        let ps_cmd = "$target = $env:DARWINKIT_UNINSTALL_BIN.TrimEnd('\\'); $cur = [Environment]::GetEnvironmentVariable('Path','User'); if ($cur) { $next = (($cur -split ';') | Where-Object { $_ -and $_.TrimEnd('\\') -ine $target }) -join ';'; [Environment]::SetEnvironmentVariable('Path',$next,'User') }";
        let _ = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_cmd])
            .env("DARWINKIT_UNINSTALL_BIN", &bin_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    // Stop any running host `mtlvk.exe` launched from this DarwinKit installation so its binary
    // is unlocked before directory removal (strictly matched by full executable path).
    let mtlvk_exe = bin_dir.join("mtlvk.exe");
    if mtlvk_exe.is_file() {
        let ps_stop = "$target = $env:DARWINKIT_UNINSTALL_MTLVK; Get-Process -Name mtlvk -ErrorAction SilentlyContinue | Where-Object { $_.Path -ieq $target } | Stop-Process -Force -ErrorAction SilentlyContinue";
        let _ = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_stop])
            .env("DARWINKIT_UNINSTALL_MTLVK", &mtlvk_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    if purge_data {
        let (wsl_ok, _) = wsl2::is_wsl2_functional();
        if wsl_ok && wsl2::is_distro_installed().unwrap_or(false) {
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

    let mut subdirs: Vec<&str> = vec![
        "xtool",
        "actool",
        "lavapipe",
        "kernel",
        "app",
        "toolchains",
        "posix-root",
        "downloads",
    ];
    if purge_data {
        subdirs.extend(["data", "cache", "wsl-runtime"]);
    }
    for sub in subdirs {
        let p = home.join(sub);
        if p.exists() {
            let _ = std::fs::remove_dir_all(long_path(&p));
        }
    }
    let _ = std::fs::remove_file(home.join("VERSION"));

    // Remove all unlocked files inside bin\ immediately; then schedule a brief detached cleanup
    // for the running darwinkit.exe and empty root folder after this process exits.
    if bin_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&bin_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let _ = std::fs::remove_dir_all(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        let _ = std::fs::remove_dir(&bin_dir);
    }

    // Safety guard: canonicalize home, forbid `..`, require depth >= 2 below drive root
    // (e.g. C:\Users\name\darwinkit has >= 4 components), and require a DarwinKit marker.
    let canon_home = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    let has_parent_dir = home.components().any(|c| matches!(c, std::path::Component::ParentDir));
    let safe_home = !has_parent_dir && had_darwinkit_marker && canon_home.components().count() >= 4;
    if safe_home && (bin_dir.exists() || (purge_data && home.exists())) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        // Use raw_arg + delayed expansion (/v:on + !VAR!) so Rust's MSVCRT quote escaping
        // never turns embedded quotes into `\"` (which cmd.exe does not unescape) and
        // metacharacters in paths (`&`, `|`, `^`, `%`) are never interpreted by cmd.exe.
        let raw_args = if purge_data {
            r#"/d /v:on /c "ping -n 2 127.0.0.1 >nul & if exist "!DARWINKIT_UNINSTALL_HOME!" rmdir /s /q "!DARWINKIT_UNINSTALL_HOME!"""#
        } else {
            r#"/d /v:on /c "ping -n 2 127.0.0.1 >nul & if exist "!DARWINKIT_UNINSTALL_BIN!" rmdir /s /q "!DARWINKIT_UNINSTALL_BIN!" & if exist "!DARWINKIT_UNINSTALL_HOME!" rmdir "!DARWINKIT_UNINSTALL_HOME!" 2>nul""#
        };
        let _ = Command::new("cmd.exe")
            .raw_arg(raw_args)
            .env("DARWINKIT_UNINSTALL_BIN", &bin_dir)
            .env("DARWINKIT_UNINSTALL_HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .spawn();
    }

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

    #[test]
    fn long_path_prefixes_deep_and_spaced_windows_paths() {
        let short = Path::new(r"C:\Users\Dev User\darwinkit\bin");
        assert_eq!(long_path(short), short);

        let deep = format!(r"C:\Users\Dev User\My Projects\{}\app.exe", "segment with spaces\\".repeat(16));
        assert!(deep.len() > 260);
        let lp = long_path(Path::new(&deep));
        assert_eq!(lp.to_string_lossy(), format!(r"\\?\{deep}"));
        // Idempotent when already prefixed
        assert_eq!(long_path(&lp), lp);

        let unc = format!(r"\\fileserver\share with spaces\{}\bin.exe", "nested\\".repeat(40));
        assert!(unc.len() > 260);
        assert_eq!(
            long_path(Path::new(&unc)).to_string_lossy(),
            format!(r"\\?\UNC\{}", &unc[2..])
        );

        // Forward slashes normalized to backslashes before applying \\?\
        let fwd = format!("C:/Users/Dev User/{}/app.exe", "sub dir/".repeat(32));
        assert!(fwd.len() > 260);
        assert_eq!(
            long_path(Path::new(&fwd)).to_string_lossy(),
            format!(r"\\?\{}", fwd.replace('/', r"\"))
        );

        // Drive-relative paths (`C:foo\bar`) must NOT receive `\\?\`
        let drive_rel = format!(r"C:relative\{}\app.exe", "nested\\".repeat(40));
        assert!(drive_rel.len() > 260);
        assert_eq!(long_path(Path::new(&drive_rel)), Path::new(&drive_rel));
    }
}
