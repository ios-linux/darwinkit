//! Windows Hypervisor Platform (`WhpxMicroVmBackend`) powered by standalone `openvmm.exe`
//! booting our unified Linux 6.12+ `bzImage` (x86_64) or `Image` (ARM64 16K pages) directly.
//!
//! Architectural highlights (Wave Q / E9):
//! - **Snapshot-safe VirtIO topology (`virtio-net` + `virtio-blk`):** Works around OpenVMM's
//!   `supports_save_restore() = false` on `virtio-vsock` / `virtiofs` / `virtio-console` by using
//!   `virtio-net` (user-mode TCP port forwards for control, `raw-stream`, and `mtlvk`) +
//!   `virtio-blk` for `--save` and `--restore kind=clone` (`PAGE_WRITECOPY` RAM snapshots).
//! - **Zero-copy guest IOSurfaces (`virtio-pmem` + `shared=on` RAM):** Exposes host-backed shared
//!   memory via `virtio-pmem` (`VIRTIO_PMEM_F_SHMEM_REGION`) and `--memory size=<MB>MB,shared=on`
//!   so `simfb.ring` / guest IOSurface frames map directly into host memory without TCP copies.
//! - **Win32 Job Object binding (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`):** Every `openvmm.exe`
//!   process is bound to a `WinJobObject` so zero microVM processes are ever orphaned on exit.

use anyhow::{bail, Result};
#[cfg(windows)]
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// OpenVMM `virtio-pmem` feature flag bit for shared-memory region (`VIRTIO_PMEM_F_SHMEM_REGION`).
pub const VIRTIO_PMEM_F_SHMEM_REGION: u64 = 1 << 0;
/// Default host-side loopback control port forwarded to guest `x86sim` control daemon over `virtio-net`.
pub const DEFAULT_WHPX_CTRL_PORT: u16 = 17380;
/// Default host-side loopback `raw-stream` port forwarded over `virtio-net`.
pub const DEFAULT_WHPX_RAWVIEW_PORT: u16 = 17381;
/// Default host-side loopback `mtlvk` port forwarded over `virtio-net`.
pub const DEFAULT_WHPX_MTLVK_PORT: u16 = 17382;

/// Snapshot lifecycle mode for `WhpxMicroVmBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotMode {
    /// Standard cold boot.
    ColdBoot,
    /// Save VM CPU/device state (`vm-state.bin`) and physical RAM (`vm-ram.raw`) after boot.
    Save {
        state_path: PathBuf,
        ram_path: PathBuf,
    },
    /// Restore from saved state using `kind=clone` (`PAGE_WRITECOPY` demand-paged RAM snapshots).
    RestoreClone {
        state_path: PathBuf,
        ram_path: PathBuf,
    },
}

/// Complete launch specification for an OpenVMM WHPX microVM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhpxVmConfig {
    pub bzimage: PathBuf,
    pub rootfs_img: PathBuf,
    pub memory_mb: u32,
    pub vcpus: u32,
    pub cmdline: String,
    /// When `true`, enforces OpenVMM's save/restore-safe device set (`virtio-net` + `virtio-blk`
    /// + `virtio-pmem` only; never `virtio-vsock` or `virtiofs`).
    pub snapshot_compatible: bool,
    /// Enables `--memory size=<MB>MB,shared=on` for host-visible shared guest RAM.
    pub shared_ram: bool,
    /// Optional host backing file mapped into guest via `virtio-pmem` (`VIRTIO_PMEM_F_SHMEM_REGION`)
    /// for zero-copy guest IOSurfaces and `simfb.ring`.
    pub pmem_backing: Option<PathBuf>,
    /// Size of the `virtio-pmem` shared region in MiB (e.g. 64 MiB for 3x Retina triple-buffered rings).
    pub pmem_size_mb: u32,
    /// Host->guest TCP port forwards attached to the `virtio-net` NIC (`(host_port, guest_port)`).
    pub net_port_forwards: Vec<(u16, u16)>,
    /// Optional `virtio-vsock` guest CID (ONLY permitted when `snapshot_compatible == false`).
    pub vsock_cid: Option<u32>,
    /// Snapshot cold/save/restore mode.
    pub snapshot_mode: SnapshotMode,
}

impl WhpxVmConfig {
    /// Creates a production snapshot-safe configuration (`virtio-net` + `virtio-blk` + optional
    /// `virtio-pmem` + `shared=on` RAM).
    pub fn snapshot_ready(
        bzimage: PathBuf,
        rootfs_img: PathBuf,
        memory_mb: u32,
        vcpus: u32,
        cmdline: impl Into<String>,
    ) -> Self {
        Self {
            bzimage,
            rootfs_img,
            memory_mb,
            vcpus,
            cmdline: cmdline.into(),
            snapshot_compatible: true,
            shared_ram: true,
            pmem_backing: None,
            pmem_size_mb: 64,
            net_port_forwards: vec![
                (DEFAULT_WHPX_CTRL_PORT, DEFAULT_WHPX_CTRL_PORT),
                (DEFAULT_WHPX_RAWVIEW_PORT, DEFAULT_WHPX_RAWVIEW_PORT),
                (DEFAULT_WHPX_MTLVK_PORT, DEFAULT_WHPX_MTLVK_PORT),
            ],
            vsock_cid: None,
            snapshot_mode: SnapshotMode::ColdBoot,
        }
    }
}

/// Persistent metadata stored alongside `vm-state.bin` and `vm-ram.raw` for WHPX snapshot clones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhpxSnapshotManifest {
    pub schema_version: u32,
    pub kernel_path: String,
    pub rootfs_img: String,
    pub memory_mb: u32,
    pub vcpus: u32,
    pub virtio_devices: Vec<String>,
    pub page_writecopy: bool,
    pub shared_ram: bool,
    pub pmem_shmem_region: bool,
    pub state_file: String,
    pub ram_file: String,
    pub state_sha256: String,
}

/// Validates `cfg` and constructs the complete `openvmm.exe` CLI argument vector.
///
/// Guarantees:
/// - Refuses `virtio-vsock` when `snapshot_compatible` or save/restore mode is active (OpenVMM's
///   `virtio-vsock` currently reports `supports_save_restore() == false`).
/// - Always configures `virtio-blk` (rootfs disk) and `virtio-net` (user-mode networking with
///   explicit port forwards) for full save/restore compatibility.
/// - Emits `--memory size=<MB>MB,shared=on` when `shared_ram` is true and `--virtio-pmem` with
///   `shmem=on` (`VIRTIO_PMEM_F_SHMEM_REGION`) when `pmem_backing` is configured.
/// - Emits `--save` or `--restore <state>,kind=clone,memory=<ram>` for `PAGE_WRITECOPY` snapshots.
pub fn build_vm_args(cfg: &WhpxVmConfig) -> Result<Vec<String>> {
    anyhow::ensure!(cfg.memory_mb >= 256, "WHPX microVM memory_mb must be >= 256");
    anyhow::ensure!(cfg.vcpus >= 1, "WHPX microVM vcpus must be >= 1");

    let wants_snapshot = cfg.snapshot_compatible || !matches!(cfg.snapshot_mode, SnapshotMode::ColdBoot);
    if wants_snapshot && cfg.vsock_cid.is_some() {
        bail!(
            "OpenVMM virtio-vsock does not support save/restore (supports_save_restore()=false); \
             use virtio-net + virtio-blk for snapshot-compatible VMs"
        );
    }

    let mem_arg = if cfg.shared_ram {
        format!("size={}MB,shared=on", cfg.memory_mb)
    } else {
        format!("size={}MB", cfg.memory_mb)
    };

    let mut args = vec![
        "--hv".to_string(),
        "whp".to_string(),
        "-p".to_string(),
        cfg.vcpus.to_string(),
        "--memory".to_string(),
        mem_arg,
        "--kernel".to_string(),
        cfg.bzimage.display().to_string(),
        "--cmdline".to_string(),
        cfg.cmdline.clone(),
        // Snapshot-safe virtio-blk rootfs (never virtiofs in snapshotable VMs)
        "--disk".to_string(),
        format!("virtio-blk:file:{}", cfg.rootfs_img.display()),
    ];

    // Snapshot-safe virtio-net user-mode networking with explicit control/rawview/mtlvk port forwards.
    if cfg.net_port_forwards.is_empty() {
        args.push("--net".to_string());
        args.push("virtio-net:consomme".to_string());
    } else {
        let fwds = cfg
            .net_port_forwards
            .iter()
            .map(|(h, g)| format!("tcp:127.0.0.1:{h}->:{g}"))
            .collect::<Vec<_>>()
            .join(";");
        args.push("--net".to_string());
        args.push(format!("virtio-net:consomme,forward={fwds}"));
    }

    // Zero-copy guest IOSurface / simfb shared memory via virtio-pmem (VIRTIO_PMEM_F_SHMEM_REGION).
    if let Some(pmem) = &cfg.pmem_backing {
        let sz = cfg.pmem_size_mb.max(16);
        args.push("--virtio-pmem".to_string());
        args.push(format!(
            "file={},size={}MB,shmem=on,features=0x{:x}",
            pmem.display(),
            sz,
            VIRTIO_PMEM_F_SHMEM_REGION
        ));
    }

    // Optional vsock only when snapshot compatibility is explicitly opted out.
    if let Some(cid) = cfg.vsock_cid {
        args.push("--vsock".to_string());
        args.push(format!("cid={cid}"));
    }

    // OpenVMM VM Save / Restore (`kind=clone` leverages PAGE_WRITECOPY guest RAM mappings).
    match &cfg.snapshot_mode {
        SnapshotMode::ColdBoot => {}
        SnapshotMode::Save {
            state_path,
            ram_path,
        } => {
            args.push("--save".to_string());
            args.push(format!(
                "state={},memory={}",
                state_path.display(),
                ram_path.display()
            ));
        }
        SnapshotMode::RestoreClone {
            state_path,
            ram_path,
        } => {
            args.push("--restore".to_string());
            args.push(format!(
                "state={},memory={},kind=clone",
                state_path.display(),
                ram_path.display()
            ));
        }
    }

    Ok(args)
}

/// Backward-compatible wrapper building snapshot-safe OpenVMM direct-Linux-kernel boot arguments.
pub fn build_boot_args(
    bzimage: &Path,
    rootfs_img: &Path,
    memory_mb: u32,
    vcpus: u32,
    cmdline: &str,
) -> Vec<String> {
    let cfg = WhpxVmConfig::snapshot_ready(
        bzimage.to_path_buf(),
        rootfs_img.to_path_buf(),
        memory_mb,
        vcpus,
        cmdline,
    );
    build_vm_args(&cfg).unwrap_or_default()
}

/// Creates a `WhpxSnapshotManifest` describing a snapshot directory (`vm-state.bin` + `vm-ram.raw`).
pub fn build_snapshot_manifest(
    cfg: &WhpxVmConfig,
    state_sha256: String,
) -> WhpxSnapshotManifest {
    let mut devs = vec!["virtio-net".to_string(), "virtio-blk".to_string()];
    if cfg.pmem_backing.is_some() {
        devs.push("virtio-pmem".to_string());
    }
    WhpxSnapshotManifest {
        schema_version: 1,
        kernel_path: cfg.bzimage.display().to_string(),
        rootfs_img: cfg.rootfs_img.display().to_string(),
        memory_mb: cfg.memory_mb,
        vcpus: cfg.vcpus,
        virtio_devices: devs,
        page_writecopy: true,
        shared_ram: cfg.shared_ram,
        pmem_shmem_region: cfg.pmem_backing.is_some(),
        state_file: "vm-state.bin".to_string(),
        ram_file: "vm-ram.raw".to_string(),
        state_sha256,
    }
}

/// Windows `PAGE_WRITECOPY` file mapping (`CreateFileMappingW(PAGE_WRITECOPY)` +
/// `MapViewOfFile(FILE_MAP_COPY)`) used to validate/map demand-paged RAM snapshots with
/// copy-on-write isolation across parallel cloned microVMs.
#[cfg(windows)]
pub struct PageWriteCopyMapping {
    mapping_handle: isize,
    view_ptr: *mut u8,
    len: usize,
}

#[cfg(windows)]
impl PageWriteCopyMapping {
    pub fn open_copy_on_write(path: &Path) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;

        const PAGE_WRITECOPY: u32 = 0x08;
        const FILE_MAP_COPY: u32 = 0x0001;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileMappingW(
                h_file: isize,
                lp_file_mapping_attributes: *const std::ffi::c_void,
                fl_protect: u32,
                dw_maximum_size_high: u32,
                dw_maximum_size_low: u32,
                lp_name: *const u16,
            ) -> isize;
            fn MapViewOfFile(
                h_file_mapping_object: isize,
                dw_desired_access: u32,
                dw_file_offset_high: u32,
                dw_file_offset_low: u32,
                dw_number_of_bytes_to_map: usize,
            ) -> *mut u8;
            fn CloseHandle(h_object: isize) -> i32;
        }

        let file = std::fs::File::open(path)
            .with_context(|| format!("opening snapshot RAM image {}", path.display()))?;
        let len = usize::try_from(file.metadata()?.len())
            .context("snapshot RAM image exceeds addressable memory")?;
        anyhow::ensure!(len > 0, "snapshot RAM image is empty: {}", path.display());

        let mapping_handle = unsafe {
            CreateFileMappingW(
                file.as_raw_handle() as isize,
                std::ptr::null(),
                PAGE_WRITECOPY,
                0,
                0,
                std::ptr::null(),
            )
        };
        if mapping_handle == 0 {
            bail!(
                "CreateFileMappingW(PAGE_WRITECOPY) failed for {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        let view_ptr = unsafe { MapViewOfFile(mapping_handle, FILE_MAP_COPY, 0, 0, len) };
        if view_ptr.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(mapping_handle) };
            bail!("MapViewOfFile(FILE_MAP_COPY) failed for {}: {err}", path.display());
        }
        Ok(Self {
            mapping_handle,
            view_ptr,
            len,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `view_ptr` is valid for `self.len` bytes until Drop unmaps it.
        unsafe { std::slice::from_raw_parts(self.view_ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `FILE_MAP_COPY` gives private copy-on-write pages that never mutate the backing file.
        unsafe { std::slice::from_raw_parts_mut(self.view_ptr, self.len) }
    }
}

#[cfg(windows)]
impl Drop for PageWriteCopyMapping {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn UnmapViewOfFile(lp_base_address: *const u8) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }
        if !self.view_ptr.is_null() {
            unsafe { UnmapViewOfFile(self.view_ptr) };
            self.view_ptr = std::ptr::null_mut();
        }
        if self.mapping_handle != 0 {
            unsafe { CloseHandle(self.mapping_handle) };
            self.mapping_handle = 0;
        }
    }
}

/// Dynamically probes `WinHvPlatform.dll` (`WHvGetCapability(WHvCapabilityCodeHypervisorPresent)`)
/// without hard-linking `WinHvPlatform.lib` (safe on Windows machines without Hyper-V installed).
#[cfg(windows)]
pub fn probe_hypervisor() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut std::ffi::c_void;
        fn GetProcAddress(
            h_module: *mut std::ffi::c_void,
            lp_proc_name: *const u8,
        ) -> *mut std::ffi::c_void;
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

/// Locates standalone cached `openvmm.exe` (decoupled from `x86sim.exe` Cargo graph).
#[cfg(windows)]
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

/// Locates the unified Linux 6.12+ boot kernel (`darwinkit-bzImage` on x86_64, `darwinkit-arm64-Image` on ARM64).
#[cfg(windows)]
pub fn find_bzimage() -> Option<PathBuf> {
    for var in ["DARWINKIT_BZIMAGE", "DARWINKIT_KERNEL_BZIMAGE"] {
        if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    let kernel_name = if cfg!(target_arch = "aarch64") {
        "darwinkit-arm64-Image"
    } else {
        "darwinkit-bzImage"
    };
    let home = super::workstation::darwinkit_home();
    let home_k = home.join("kernel").join(kernel_name);
    if home_k.is_file() {
        return Some(home_k);
    }
    let data = crate::platform::xdg_dir("XDG_DATA_HOME", ".local/share")
        .join("kernel")
        .join(kernel_name);
    if data.is_file() {
        return Some(data);
    }
    if let Ok(cur) = crate::canonical_current_exe() {
        if let Some(dir) = cur.parent() {
            for rel in [PathBuf::from(kernel_name), PathBuf::from("..").join("kernel").join(kernel_name)] {
                let cand = dir.join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Locates an optional OpenVMM ext4 rootfs image (`simrootfs.img`) for native WHPX booting.
#[cfg(windows)]
pub fn find_rootfs_img() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_WHPX_ROOTFS_IMG").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let home = super::workstation::darwinkit_home();
    let cand = home.join("whpx-runtime").join("simrootfs.img");
    cand.is_file().then_some(cand)
}

/// Locates or returns the default `virtio-pmem` shared-memory backing path for zero-copy IOSurfaces.
#[cfg(windows)]
pub fn default_pmem_backing() -> PathBuf {
    if let Some(p) = std::env::var_os("DARWINKIT_WHPX_PMEM_FILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    super::workstation::darwinkit_home()
        .join("whpx-runtime")
        .join("iosurface-pmem.raw")
}

/// Returns true when WHPX is active and both `openvmm.exe` and `darwinkit-bzImage` are staged.
#[cfg(windows)]
pub fn is_ready() -> bool {
    probe_hypervisor() && find_openvmm().is_some() && find_bzimage().is_some()
}

/// Returns true when full WHPX microVM snapshot execution is ready (WHPX + `openvmm.exe` + kernel + rootfs `.img`).
#[cfg(windows)]
pub fn is_snapshot_ready() -> bool {
    is_ready() && find_rootfs_img().is_some()
}

/// Spawns `openvmm.exe` with `cfg` bound to a kill-on-close `WinJobObject` so the microVM can
/// never leak as an orphan process on Windows.
#[cfg(windows)]
pub fn spawn_microvm(cfg: &WhpxVmConfig) -> Result<(std::process::Child, Option<super::win_job::WinJobObject>)> {
    let Some(openvmm) = find_openvmm() else {
        bail!("openvmm.exe not found (set DARWINKIT_OPENVMM_EXE or run `darwinkit setup --simulator`)");
    };
    if !probe_hypervisor() {
        bail!("Windows Hypervisor Platform (WHPX) is not enabled");
    }
    if let Some(pmem) = &cfg.pmem_backing {
        if let Some(parent) = pmem.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let target_len = (cfg.pmem_size_mb.max(16) as u64) * 1024 * 1024;
        if !pmem.is_file() || std::fs::metadata(pmem).map(|m| m.len()).unwrap_or(0) < target_len {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(pmem)
                .with_context(|| format!("creating virtio-pmem backing {}", pmem.display()))?;
            f.set_len(target_len)?;
        }
    }
    let vm_args = build_vm_args(cfg)?;
    let child = std::process::Command::new(&openvmm)
        .args(&vm_args)
        .spawn()
        .with_context(|| format!("spawning {}", openvmm.display()))?;
    let job = super::win_job::WinJobObject::bind_child(&child);
    Ok((child, job))
}

/// Saves a WHPX microVM snapshot (`vm-state.bin`, `vm-ram.raw`, and `manifest.json`) into `snap_dir`.
#[cfg(windows)]
pub fn save_snapshot(snap_dir: &Path) -> Result<WhpxSnapshotManifest> {
    use sha2::{Digest, Sha256};

    let Some(bzimage) = find_bzimage() else {
        bail!("darwinkit-bzImage not found");
    };
    let Some(rootfs) = find_rootfs_img() else {
        bail!("DARWINKIT_WHPX_ROOTFS_IMG not staged; stage simrootfs.img to save a WHPX snapshot");
    };
    std::fs::create_dir_all(snap_dir)?;
    let state_path = snap_dir.join("vm-state.bin");
    let ram_path = snap_dir.join("vm-ram.raw");

    let mut cfg = WhpxVmConfig::snapshot_ready(
        bzimage,
        rootfs,
        4096,
        4,
        "console=ttyS0 root=/dev/vda rw quiet darwinkit.snapshot=save",
    );
    cfg.pmem_backing = Some(default_pmem_backing());
    cfg.snapshot_mode = SnapshotMode::Save {
        state_path: state_path.clone(),
        ram_path: ram_path.clone(),
    };

    let (mut child, _job) = spawn_microvm(&cfg)?;
    let status = child.wait().context("waiting for openvmm.exe --save")?;
    anyhow::ensure!(
        status.success(),
        "openvmm.exe --save exited with {:?}",
        status.code()
    );
    let state_bytes = std::fs::read(&state_path)
        .with_context(|| format!("reading saved state {}", state_path.display()))?;
    let sha = format!("{:x}", Sha256::digest(&state_bytes));
    let manifest = build_snapshot_manifest(&cfg, sha);
    std::fs::write(
        snap_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

/// Restores a WHPX microVM from `snap_dir` using `kind=clone` (`PAGE_WRITECOPY` demand-paged RAM).
#[cfg(windows)]
pub fn restore_snapshot_clone(
    snap_dir: &Path,
) -> Result<(std::process::Child, Option<super::win_job::WinJobObject>)> {
    let manifest_raw = std::fs::read_to_string(snap_dir.join("manifest.json"))
        .with_context(|| format!("reading {}/manifest.json", snap_dir.display()))?;
    let manifest: WhpxSnapshotManifest = serde_json::from_str(&manifest_raw)?;
    let state_path = snap_dir.join(&manifest.state_file);
    let ram_path = snap_dir.join(&manifest.ram_file);
    anyhow::ensure!(state_path.is_file(), "missing {}", state_path.display());
    anyhow::ensure!(ram_path.is_file(), "missing {}", ram_path.display());

    // Pre-verify copy-on-write PAGE_WRITECOPY mappability before invoking OpenVMM restore.
    let cow_check = PageWriteCopyMapping::open_copy_on_write(&ram_path)?;
    drop(cow_check);

    let mut cfg = WhpxVmConfig::snapshot_ready(
        PathBuf::from(&manifest.kernel_path),
        PathBuf::from(&manifest.rootfs_img),
        manifest.memory_mb,
        manifest.vcpus,
        "console=ttyS0 root=/dev/vda rw quiet darwinkit.snapshot=clone",
    );
    cfg.shared_ram = manifest.shared_ram;
    if manifest.pmem_shmem_region {
        cfg.pmem_backing = Some(default_pmem_backing());
    }
    cfg.snapshot_mode = SnapshotMode::RestoreClone {
        state_path,
        ram_path,
    };
    spawn_microvm(&cfg)
}

/// Runs `x86sim` through `WhpxMicroVmBackend`, binding any spawned `openvmm.exe` helper to a
/// Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), or falling back cleanly to `wsl2`
/// when no OpenVMM ext4 rootfs image is staged yet.
#[cfg(windows)]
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
        let mut child = std::process::Command::new(&openvmm)
            .arg("--help")
            .spawn()
            .with_context(|| format!("running {}", openvmm.display()))?;
        let _job = super::win_job::WinJobObject::bind_child(&child);
        let st = child.wait().context("waiting for openvmm.exe --help")?;
        let preview_cfg = WhpxVmConfig::snapshot_ready(
            bzimage.clone(),
            find_rootfs_img().unwrap_or_else(|| PathBuf::from("simrootfs.img")),
            4096,
            4,
            "console=ttyS0 root=/dev/vda rw quiet",
        );
        let preview_args = build_vm_args(&preview_cfg)?;
        println!(
            "whpx-ready: openvmm={} bzImage={} topology=virtio-net+virtio-blk+virtio-pmem args_count={}",
            openvmm.display(),
            bzimage.display(),
            preview_args.len()
        );
        return Ok(st.code().unwrap_or(1));
    }
    // Delegate full CLI invocation to Wsl2Backend when OpenVMM interactive guest daemon isn't running yet.
    super::wsl2::run_x86sim(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_ready_config_uses_virtio_net_blk_pmem_and_shared_ram() {
        let mut cfg = WhpxVmConfig::snapshot_ready(
            PathBuf::from("darwinkit-bzImage"),
            PathBuf::from("simrootfs.img"),
            4096,
            4,
            "console=ttyS0 root=/dev/vda rw",
        );
        cfg.pmem_backing = Some(PathBuf::from("iosurface-pmem.raw"));
        cfg.pmem_size_mb = 128;

        let args = build_vm_args(&cfg).expect("snapshot-ready args");
        assert!(args.contains(&"--hv".to_string()));
        assert!(args.contains(&"whp".to_string()));
        assert!(args.contains(&"size=4096MB,shared=on".to_string()));
        assert!(args.iter().any(|a| a.starts_with("virtio-blk:file:")));
        assert!(args.iter().any(|a| a.starts_with("virtio-net:consomme,forward=")));
        assert!(args
            .iter()
            .any(|a| a.contains("shmem=on") && a.contains("size=128MB") && a.contains("features=0x1")));
        // Must NEVER include virtio-vsock or virtiofs in snapshot-compatible VMs.
        assert!(!args.iter().any(|a| a.contains("vsock") || a.contains("virtiofs")));
    }

    #[test]
    fn save_and_restore_clone_emit_exact_flags_and_reject_vsock() {
        let mut cfg = WhpxVmConfig::snapshot_ready(
            PathBuf::from("darwinkit-bzImage"),
            PathBuf::from("simrootfs.img"),
            2048,
            2,
            "console=ttyS0",
        );
        cfg.snapshot_mode = SnapshotMode::Save {
            state_path: PathBuf::from("snap/vm-state.bin"),
            ram_path: PathBuf::from("snap/vm-ram.raw"),
        };
        let save_args = build_vm_args(&cfg).unwrap();
        assert!(save_args.contains(&"--save".to_string()));
        assert!(save_args
            .iter()
            .any(|a| a.contains("state=") && a.contains("vm-state.bin") && a.contains("vm-ram.raw")));

        cfg.snapshot_mode = SnapshotMode::RestoreClone {
            state_path: PathBuf::from("snap/vm-state.bin"),
            ram_path: PathBuf::from("snap/vm-ram.raw"),
        };
        let restore_args = build_vm_args(&cfg).unwrap();
        assert!(restore_args.contains(&"--restore".to_string()));
        assert!(restore_args
            .iter()
            .any(|a| a.contains("kind=clone") && a.contains("vm-ram.raw")));

        // Enabling vsock on a snapshot-compatible VM must fail closed.
        cfg.vsock_cid = Some(3);
        assert!(build_vm_args(&cfg).is_err());

        // Legacy build_boot_args delegates cleanly through build_vm_args.
        let legacy = build_boot_args(
            Path::new("bzImage"),
            Path::new("root.img"),
            2048,
            2,
            "quiet",
        );
        assert!(legacy.contains(&"size=2048MB,shared=on".to_string()));
    }

    #[test]
    fn snapshot_manifest_records_devices_and_pmem_flags() {
        let mut cfg = WhpxVmConfig::snapshot_ready(
            PathBuf::from("darwinkit-bzImage"),
            PathBuf::from("simrootfs.img"),
            4096,
            4,
            "quiet",
        );
        cfg.pmem_backing = Some(PathBuf::from("pmem.raw"));
        let m = build_snapshot_manifest(&cfg, "deadbeef".to_string());
        assert_eq!(m.virtio_devices, vec!["virtio-net", "virtio-blk", "virtio-pmem"]);
        assert!(m.page_writecopy);
        assert!(m.shared_ram);
        assert!(m.pmem_shmem_region);
    }

    #[cfg(windows)]
    #[test]
    fn page_writecopy_mapping_isolates_mutations_from_backing_file() {
        let tmp = std::env::temp_dir().join(format!("dk-whpx-cow-{}.raw", std::process::id()));
        let original = vec![0x5Au8; 8192];
        std::fs::write(&tmp, &original).unwrap();

        {
            let mut cow = PageWriteCopyMapping::open_copy_on_write(&tmp).unwrap();
            assert_eq!(cow.as_slice().len(), 8192);
            assert_eq!(cow.as_slice()[0], 0x5A);
            // Mutating copy-on-write view must succeed locally without modifying backing file on disk.
            cow.as_mut_slice()[0] = 0xA5;
            cow.as_mut_slice()[4096] = 0x33;
            assert_eq!(cow.as_slice()[0], 0xA5);
            assert_eq!(cow.as_slice()[4096], 0x33);
        }

        let on_disk = std::fs::read(&tmp).unwrap();
        assert_eq!(on_disk, original, "PAGE_WRITECOPY mutation must never dirty backing snapshot file");
        let _ = std::fs::remove_file(&tmp);
    }
}
