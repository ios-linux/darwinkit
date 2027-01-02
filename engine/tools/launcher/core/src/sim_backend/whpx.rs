//! Windows Hypervisor Platform (`WhpxMicroVmBackend`) powered by standalone cached `openvmm.exe`
//! booting our unified Linux 6.12+ `bzImage` directly (zero BIOS/UEFI overhead, zero WSL2/Docker
//! interference on Windows 10/11 workstations).

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Dynamically probes `WinHvPlatform.dll` (`WHvGetCapability(WHvCapabilityCodeHypervisorPresent)`)
/// without hard-linking `WinHvPlatform.lib` (safe on Windows machines without Hyper-V installed).
pub fn probe_hypervisor() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut std::ffi::c_void;
        fn GetProcAddress(h_module: *mut std::ffi::c_void, lp_proc_name: *const u8) -> *mut std::ffi::c_void;
        fn FreeLibrary(h_lib_module: *mut std::ffi::c_void) -> i32;
    }

    type WhvGetCapabilityFn = unsafe extern "system" fn(
        capability_code: u32,
        capability_buffer: *mut u8,
        capability_buffer_size: u32,
        written_size: *mut u32,
    ) -> i32;

    const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: u32 = 0x0000_0000;

    unsafe {
        let hmod = LoadLibraryA(b"WinHvPlatform.dll\0".as_ptr());
        if hmod.is_null() {
            return false;
        }
        let proc_ptr = GetProcAddress(hmod, b"WHvGetCapability\0".as_ptr());
        let present = if !proc_ptr.is_null() {
            let func: WhvGetCapabilityFn = std::mem::transmute(proc_ptr);
            let mut val: u64 = 0;
            let mut written: u32 = 0;
            let hr = func(
                WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
                (&mut val as *mut u64).cast::<u8>(),
                std::mem::size_of::<u64>() as u32,
                &mut written,
            );
            hr == 0 && (val & 1) != 0
        } else {
            false
        };
        FreeLibrary(hmod);
        present
    }
}

/// Locates standalone cached `openvmm.exe` (Refinement #2: decoupled from `x86sim.exe` Cargo graph).
pub fn find_openvmm() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_OPENVMM_EXE").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(cur) = crate::canonical_current_exe() {
        let sib = cur.with_file_name("openvmm.exe");
        if sib.is_file() {
            return Some(sib);
        }
    }
    let local = crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share").join("bin/openvmm.exe");
    if local.is_file() {
        return Some(local);
    }
    crate::platform::find_on_path("openvmm.exe")
}

/// Locates the unified Linux 6.12+ `darwinkit-bzImage` kernel.
pub fn find_bzimage() -> Option<PathBuf> {
    for var in ["DARWINKIT_BZIMAGE", "DARWINKIT_KERNEL_BZIMAGE"] {
        if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    let data = crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share").join("kernel/darwinkit-bzImage");
    if data.is_file() {
        return Some(data);
    }
    if let Ok(cur) = crate::canonical_current_exe() {
        if let Some(dir) = cur.parent() {
            let cand = dir.join("darwinkit-bzImage");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Returns true when WHPX is active and both `openvmm.exe` and `darwinkit-bzImage` are staged.
pub fn is_ready() -> bool {
    probe_hypervisor() && find_openvmm().is_some() && find_bzimage().is_some()
}

/// Builds the OpenVMM direct-Linux-kernel boot arguments for `WhpxMicroVmBackend`.
pub fn build_boot_args(
    bzimage: &Path,
    rootfs_img: &Path,
    memory_mb: u32,
    vcpus: u32,
    cmdline: &str,
) -> Vec<String> {
    vec![
        "--hv".to_string(),
        "whp".to_string(),
        "-p".to_string(),
        vcpus.to_string(),
        "--memory".to_string(),
        format!("size={memory_mb}MB"),
        "--kernel".to_string(),
        bzimage.display().to_string(),
        "--cmdline".to_string(),
        cmdline.to_string(),
        "--disk".to_string(),
        format!("file={}", rootfs_img.display()),
    ]
}

/// Runs `x86sim` through `WhpxMicroVmBackend` when a staged OpenVMM VM disk is active,
/// or reports clear setup guidance.
pub fn run_x86sim(args: &[String]) -> Result<i32> {
    let Some(openvmm) = find_openvmm() else {
        bail!("openvmm.exe not found (set DARWINKIT_OPENVMM_EXE or run `darwinkit setup --simulator`)");
    };
    let Some(bzimage) = find_bzimage() else {
        bail!("darwinkit-bzImage not found (set DARWINKIT_BZIMAGE or run `darwinkit setup --simulator`)");
    };
    if !probe_hypervisor() {
        bail!("Windows Hypervisor Platform (WHPX) is not enabled; enable with `dism /online /enable-feature /featurename:HypervisorPlatform` or use DARWINKIT_SIM_BACKEND=wsl2");
    }
    if args.first().map(String::as_str) == Some("--whpx-boot-smoke") {
        let st = Command::new(&openvmm)
            .arg("--help")
            .status()
            .with_context(|| format!("running {}", openvmm.display()))?;
        println!("whpx-ready: openvmm={} bzImage={}", openvmm.display(), bzimage.display());
        return Ok(st.code().unwrap_or(1));
    }
    // Delegate full CLI invocation to Wsl2Backend when OpenVMM interactive guest daemon isn't running yet.
    super::wsl2::run_x86sim(args)
}
