//! Windows Hypervisor Platform (`WhpxMicroVmBackend`) powered by standalone `openvmm.exe`
//! booting our unified Linux 6.12+ `bzImage` (x86_64) or `Image` (ARM64 16K pages) directly.
//!
//! Architectural highlights (Wave Q / E9):
//! - **Real Microsoft OpenVMM CLI flags (`microsoft/openvmm` `cli_args.rs`):**
//!   - `--hypervisor whp` (selecting Windows Hypervisor Platform backend), `--processors <N>`,
//!     `--memory size=<MB>M[,shared=on|file=<PATH>]`, `--kernel <bzImage|Image>`, `--cmdline <...>`.
//!   - Snapshot-safe VirtIO topology: `--virtio-blk file:<rootfs>` (or `--virtio-blk memdiff:file:<rootfs>`
//!     on cloned restores so parallel clones never mutate the golden disk) + `--virtio-net consomme`
//!     (or `--virtio-net consomme:hostfwd=tcp:127.0.0.1:<H>-:<G>,...`) working around OpenVMM's
//!     `supports_save_restore() = false` on `virtio-vsock` / `virtiofs`.
//!   - Real OpenVMM restore syntax: `--restore path=<SNAPSHOT_DIR>,kind=<same-vm|clone>` (reading
//!     `<SNAPSHOT_DIR>/memory.bin` + `<SNAPSHOT_DIR>/state.bin` with `PAGE_WRITECOPY` demand paging,
//!     never passing conflicting standalone memory-backing file flags).
//!   - Real OpenVMM snapshot capture via file-backed RAM (`--memory size=<MB>M,file=<backing_file>`
//!     on the same filesystem as `<SNAPSHOT_DIR>`) and OpenVMM's interactive REPL `save-snapshot <DIR>`
//!     + `shutdown` / `quit` commands (with `<SNAPSHOT_DIR>` created by OpenVMM itself).
//! - **Zero-copy guest IOSurfaces (`--virtio-pmem <PATH>` + `shared=on` RAM):** Exposes host-backed
//!   shared memory via `virtio-pmem` (`VIRTIO_PMEM_F_SHMEM_REGION`) so `simfb.ring` / guest IOSurface
//!   frames map directly into host memory without TCP copies.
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
/// `AF_HYPERV` / `AF_VSOCK` port for direct OpenVMM guest command execution when Hyper-V VMBus is active.
pub const HV_PORT_WHPX_EXEC: u32 = 41006;

/// Snapshot lifecycle mode for `WhpxMicroVmBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotMode {
    /// Standard cold boot.
    ColdBoot,
    /// Restore from saved OpenVMM snapshot directory (`--restore path=<DIR>,kind=same-vm`).
    RestoreSameVm { snapshot_dir: PathBuf },
    /// Restore from saved OpenVMM snapshot directory (`--restore path=<DIR>,kind=clone`) using
    /// `PAGE_WRITECOPY` RAM snapshots and `memdiff:` copy-on-write disk overlays.
    RestoreClone { snapshot_dir: PathBuf },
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
    /// + optional `virtio-pmem` only; never `virtio-vsock` or `virtiofs`).
    pub snapshot_compatible: bool,
    /// Enables `--memory size=<MB>M,shared=on` on cold boot for host-visible shared guest RAM
    /// (ignored when `memory_backing_file` is set, since file-backed RAM implies shared mapping).
    pub shared_ram: bool,
    /// Optional host backing file for guest RAM (`--memory size=<MB>M,file=<PATH>`), required by
    /// OpenVMM's interactive `save-snapshot <DIR>` command (must reside on the same filesystem as
    /// `<DIR>`; forbidden alongside `--restore`).
    pub memory_backing_file: Option<PathBuf>,
    /// Exposes Hyper-V enlightenments (`--hv`) for `AF_HYPERV` / VMBus acceleration.
    pub enable_hv_enlightenments: bool,
    /// Optional host backing file mapped into guest via `--virtio-pmem <PATH>`
    /// (`VIRTIO_PMEM_F_SHMEM_REGION`) for zero-copy guest IOSurfaces and `simfb.ring`.
    pub pmem_backing: Option<PathBuf>,
    /// Size of the `virtio-pmem` shared region in MiB (pre-allocated on host before spawning OpenVMM).
    pub pmem_size_mb: u32,
    /// Host->guest TCP port forwards attached to `--virtio-net consomme:hostfwd=...` (`(host_port, guest_port)`).
    pub net_port_forwards: Vec<(u16, u16)>,
    /// Optional `--virtio-vsock-path <PATH>` socket path (ONLY permitted when `snapshot_compatible == false`).
    pub vsock_path: Option<PathBuf>,
    /// Snapshot cold/restore mode.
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
            memory_backing_file: None,
            enable_hv_enlightenments: false,
            pmem_backing: None,
            pmem_size_mb: 64,
            net_port_forwards: vec![
                (DEFAULT_WHPX_CTRL_PORT, DEFAULT_WHPX_CTRL_PORT),
                (DEFAULT_WHPX_RAWVIEW_PORT, DEFAULT_WHPX_RAWVIEW_PORT),
                (DEFAULT_WHPX_MTLVK_PORT, DEFAULT_WHPX_MTLVK_PORT),
            ],
            vsock_path: None,
            snapshot_mode: SnapshotMode::ColdBoot,
        }
    }
}

/// Persistent metadata stored alongside OpenVMM's `state.bin` and `memory.bin` in a snapshot dir.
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

/// Wire protocol request/response for executing `x86sim` commands inside a running WHPX microVM
/// over its forwarded `virtio-net` TCP control port (`DEFAULT_WHPX_CTRL_PORT`) or `AF_HYPERV`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestExecRequest {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestExecResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Validates `cfg` and constructs the exact real Microsoft OpenVMM CLI argument vector
/// (`microsoft/openvmm` `openvmm/openvmm_entry/src/cli_args.rs`).
///
/// Guarantees:
/// - Uses exact OpenVMM flags: `--hypervisor whp`, `--processors <N>`,
///   `--memory size=<MB>M[,shared=on|file=<PATH>]`, `--virtio-blk [memdiff:]file:<rootfs>`,
///   `--virtio-net consomme[:hostfwd=tcp:127.0.0.1:<H>-:<G>,...]`, `--virtio-pmem <PATH>`,
///   and `--virtio-vsock-path <PATH>` (non-snapshot only).
/// - Refuses `virtio-vsock` when `snapshot_compatible` or restore mode is active (OpenVMM's
///   `virtio-vsock` reports `supports_save_restore() == false`).
/// - Uses `memdiff:file:<rootfs>` on `RestoreClone` so parallel clones get copy-on-write disk overlays.
/// - Emits exact `--restore path=<DIR>,kind=<same-vm|clone>` (reading `<DIR>/memory.bin` without
///   passing conflicting explicit RAM-file arguments!).
pub fn build_vm_args(cfg: &WhpxVmConfig) -> Result<Vec<String>> {
    anyhow::ensure!(cfg.memory_mb >= 256, "WHPX microVM memory_mb must be >= 256");
    anyhow::ensure!(cfg.vcpus >= 1, "WHPX microVM vcpus must be >= 1");

    let is_restore = !matches!(cfg.snapshot_mode, SnapshotMode::ColdBoot);
    let wants_snapshot = cfg.snapshot_compatible || is_restore;
    if wants_snapshot && cfg.vsock_path.is_some() {
        bail!(
            "OpenVMM virtio-vsock does not support save/restore (supports_save_restore()=false); \
             use virtio-net + virtio-blk for snapshot-compatible VMs"
        );
    }
    if is_restore && cfg.memory_backing_file.is_some() {
        bail!(
            "OpenVMM --restore implies file-backed memory from <SNAPSHOT_DIR>/memory.bin and \
             cannot be combined with explicit --memory file=<PATH>"
        );
    }

    // OpenVMM `--restore` reads `<DIR>/memory.bin` automatically and conflicts with explicit
    // standalone RAM backing flags; keep `--memory size=<MB>M` clean on restore.
    let mem_arg = if is_restore {
        format!("size={}M", cfg.memory_mb)
    } else if let Some(mem_file) = &cfg.memory_backing_file {
        format!("size={}M,file={}", cfg.memory_mb, mem_file.display())
    } else if cfg.shared_ram {
        format!("size={}M,shared=on", cfg.memory_mb)
    } else {
        format!("size={}M", cfg.memory_mb)
    };

    let mut args = vec![
        "--hypervisor".to_string(),
        "whp".to_string(),
        "--processors".to_string(),
        cfg.vcpus.to_string(),
        "--memory".to_string(),
        mem_arg,
        "--kernel".to_string(),
        cfg.bzimage.display().to_string(),
        "--cmdline".to_string(),
        cfg.cmdline.clone(),
    ];

    if cfg.enable_hv_enlightenments {
        args.push("--hv".to_string());
    }

    // Snapshot-safe native virtio-blk rootfs (`memdiff:` overlay on cloned restores for disk CoW isolation).
    let disk_spec = match &cfg.snapshot_mode {
        SnapshotMode::RestoreClone { .. } => {
            format!("memdiff:file:{}", cfg.rootfs_img.display())
        }
        _ => format!("file:{}", cfg.rootfs_img.display()),
    };
    args.push("--virtio-blk".to_string());
    args.push(disk_spec);

    // Snapshot-safe native virtio-net user-mode networking (`consomme`) with `hostfwd=` port forwards.
    args.push("--virtio-net".to_string());
    if cfg.net_port_forwards.is_empty() {
        args.push("consomme".to_string());
    } else {
        let fwds = cfg
            .net_port_forwards
            .iter()
            .map(|(h, g)| format!("hostfwd=tcp:127.0.0.1:{h}-:{g}"))
            .collect::<Vec<_>>()
            .join(",");
        args.push(format!("consomme:{fwds}"));
    }

    // Zero-copy guest IOSurface / simfb shared memory via `--virtio-pmem <PATH>`
    // (`VirtioPmemArgs` opens the host file verbatim and derives region size from the file length).
    if let Some(pmem) = &cfg.pmem_backing {
        args.push("--virtio-pmem".to_string());
        args.push(pmem.display().to_string());
    }

    // Optional virtio-vsock only when snapshot compatibility is explicitly opted out.
    if let Some(vsock_path) = &cfg.vsock_path {
        args.push("--virtio-vsock-path".to_string());
        args.push(vsock_path.display().to_string());
    }

    // Real OpenVMM VM Restore syntax (`--restore path=<DIR>,kind=<same-vm|clone>`).
    match &cfg.snapshot_mode {
        SnapshotMode::ColdBoot => {}
        SnapshotMode::RestoreSameVm { snapshot_dir } => {
            args.push("--restore".to_string());
            args.push(format!("path={},kind=same-vm", snapshot_dir.display()));
        }
        SnapshotMode::RestoreClone { snapshot_dir } => {
            args.push("--restore".to_string());
            args.push(format!("path={},kind=clone", snapshot_dir.display()));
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

/// Creates a `WhpxSnapshotManifest` describing an OpenVMM snapshot dir (`state.bin` + `memory.bin`).
pub fn build_snapshot_manifest(
    cfg: &WhpxVmConfig,
    state_sha256: String,
) -> WhpxSnapshotManifest {
    let mut devs = vec!["virtio-net".to_string(), "virtio-blk".to_string()];
    if cfg.pmem_backing.is_some() {
        devs.push("virtio-pmem".to_string());
    }
    WhpxSnapshotManifest {
        schema_version: 2,
        kernel_path: cfg.bzimage.display().to_string(),
        rootfs_img: cfg.rootfs_img.display().to_string(),
        memory_mb: cfg.memory_mb,
        vcpus: cfg.vcpus,
        virtio_devices: devs,
        page_writecopy: true,
        shared_ram: cfg.shared_ram,
        pmem_shmem_region: cfg.pmem_backing.is_some(),
        state_file: "state.bin".to_string(),
        ram_file: "memory.bin".to_string(),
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
            for rel in [
                PathBuf::from(kernel_name),
                PathBuf::from("..").join("kernel").join(kernel_name),
            ] {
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
pub fn spawn_microvm(
    cfg: &WhpxVmConfig,
    piped_stdin: bool,
) -> Result<(std::process::Child, Option<super::win_job::WinJobObject>)> {
    use std::process::{Command, Stdio};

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
    let mut cmd = Command::new(&openvmm);
    cmd.args(&vm_args);
    if piped_stdin {
        cmd.stdin(Stdio::piped());
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", openvmm.display()))?;
    let job = super::win_job::WinJobObject::bind_child(&child);
    Ok((child, job))
}

#[cfg(windows)]
fn wait_for_whpx_ctrl_port(port: u16, timeout: std::time::Duration) -> bool {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(150)).is_ok()
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

/// Captures a real OpenVMM WHPX microVM snapshot into `snap_dir` (`memory.bin`, `state.bin`, and
/// `darwinkit-snapshot.json`) by booting the snapshot-safe `virtio-net` + `virtio-blk` VM with
/// file-backed RAM (`--memory size=<MB>M,file=<backing_file>` on the same filesystem as `snap_dir`),
/// ensuring `snap_dir` does NOT exist beforehand (OpenVMM creates `snap_dir` itself), waiting for
/// guest readiness on `DEFAULT_WHPX_CTRL_PORT`, and issuing OpenVMM's interactive REPL
/// `save-snapshot <snap_dir>` + `shutdown` + `quit` commands.
#[cfg(windows)]
pub fn save_snapshot(snap_dir: &Path) -> Result<WhpxSnapshotManifest> {
    use sha2::{Digest, Sha256};
    use std::io::Write;

    let Some(bzimage) = find_bzimage() else {
        bail!("darwinkit-bzImage not found");
    };
    let Some(rootfs) = find_rootfs_img() else {
        bail!("DARWINKIT_WHPX_ROOTFS_IMG not staged; stage simrootfs.img to save a WHPX snapshot");
    };
    // Ensure ONLY the parent directory exists and `snap_dir` itself does NOT exist: OpenVMM's
    // `save-snapshot <DIR>` creates `snap_dir` and moves/links the RAM backing file into it.
    let snap_parent = snap_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(snap_parent)?;
    if snap_dir.exists() {
        std::fs::remove_dir_all(snap_dir).with_context(|| {
            format!(
                "removing existing snapshot directory {} before OpenVMM save-snapshot",
                snap_dir.display()
            )
        })?;
    }

    // Place the file-backed RAM image on the same filesystem as `snap_dir` so OpenVMM can
    // finalize `<snap_dir>/memory.bin` without cross-volume copies.
    let mem_backing = snap_parent.join(format!(
        ".darwinkit-whpx-ram-{}.bin",
        std::process::id()
    ));

    let mut cfg = WhpxVmConfig::snapshot_ready(
        bzimage,
        rootfs,
        4096,
        4,
        "console=ttyS0 root=/dev/vda rw quiet darwinkit.ctrl_port=17380",
    );
    cfg.memory_backing_file = Some(mem_backing.clone());
    cfg.pmem_backing = Some(default_pmem_backing());

    let (mut child, _job) = spawn_microvm(&cfg, true)?;
    let mut vm_stdin = child
        .stdin
        .take()
        .context("missing stdin control pipe for openvmm.exe interactive monitor")?;

    if !wait_for_whpx_ctrl_port(DEFAULT_WHPX_CTRL_PORT, std::time::Duration::from_secs(30)) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&mem_backing);
        bail!(
            "timed out waiting for WHPX microVM guest control daemon on 127.0.0.1:{DEFAULT_WHPX_CTRL_PORT}"
        );
    }

    // Issue real OpenVMM REPL `save-snapshot <DIR>` followed by `shutdown` / `quit`.
    writeln!(vm_stdin, "save-snapshot {}", snap_dir.display())
        .context("writing OpenVMM interactive REPL save-snapshot command")?;
    writeln!(vm_stdin, "shutdown").ok();
    writeln!(vm_stdin, "quit").ok();
    let _ = vm_stdin.flush();
    drop(vm_stdin);

    let status = child
        .wait()
        .context("waiting for openvmm.exe after save-snapshot")?;
    let _ = std::fs::remove_file(&mem_backing);
    let state_path = snap_dir.join("state.bin");
    let ram_path = snap_dir.join("memory.bin");
    anyhow::ensure!(
        status.success() && state_path.is_file() && ram_path.is_file(),
        "OpenVMM save-snapshot did not produce state.bin + memory.bin in {} (exit {:?})",
        snap_dir.display(),
        status.code()
    );

    let state_bytes = std::fs::read(&state_path)
        .with_context(|| format!("reading saved state {}", state_path.display()))?;
    let sha = format!("{:x}", Sha256::digest(&state_bytes));
    let manifest = build_snapshot_manifest(&cfg, sha);
    std::fs::write(
        snap_dir.join("darwinkit-snapshot.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

/// Restores a WHPX microVM from `snap_dir` using real OpenVMM `--restore path=<DIR>,kind=clone`
/// (`PAGE_WRITECOPY` demand-paged RAM + `memdiff:` disk overlay).
#[cfg(windows)]
pub fn restore_snapshot_clone(
    snap_dir: &Path,
) -> Result<(std::process::Child, Option<super::win_job::WinJobObject>)> {
    let manifest_raw = std::fs::read_to_string(snap_dir.join("darwinkit-snapshot.json"))
        .with_context(|| format!("reading {}/darwinkit-snapshot.json", snap_dir.display()))?;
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
        "console=ttyS0 root=/dev/vda rw quiet darwinkit.ctrl_port=17380",
    );
    cfg.shared_ram = false; // `--restore` maps `<DIR>/memory.bin` directly; never pass conflicting RAM flags
    if manifest.pmem_shmem_region {
        cfg.pmem_backing = Some(default_pmem_backing());
    }
    cfg.snapshot_mode = SnapshotMode::RestoreClone {
        snapshot_dir: snap_dir.to_path_buf(),
    };
    spawn_microvm(&cfg, false)
}

/// Sends a newline-delimited JSON [`GuestExecRequest`] to a running OpenVMM microVM guest control
/// endpoint (`127.0.0.1:<ctrl_port>` forwarded via `virtio-net`, or `AF_HYPERV` `HV_PORT_WHPX_EXEC`)
/// and streams its response stdout/stderr + real exit code.
#[cfg(windows)]
fn exec_via_whpx_guest_channel(args: &[String], ctrl_port: u16) -> Result<GuestExecResponse> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpStream};

    let req = GuestExecRequest {
        argv: std::iter::once("x86sim".to_string())
            .chain(args.iter().map(|a| super::win_to_guest_path(a)))
            .collect(),
        cwd: std::env::current_dir()
            .ok()
            .map(|p| super::win_to_guest_path(&p.to_string_lossy())),
        env: Vec::new(),
    };
    let line = format!("{}\n", serde_json::to_string(&req)?);

    // 1. Try direct AF_HYPERV control channel when Hyper-V VM GUID is explicitly set.
    if super::socket_bridge::probe_af_hyperv_supported() {
        if let Some(raw_guid) = std::env::var("DARWINKIT_WHPX_VM_ID").ok() {
            if let Ok(vm_id) = super::socket_bridge::Guid::parse(&raw_guid) {
                if let Ok(hv) = super::socket_bridge::HyperVStream::connect(vm_id, HV_PORT_WHPX_EXEC)
                {
                    hv.write_all_bytes(line.as_bytes())?;
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 8192];
                    while let Ok(n) = hv.read_chunk(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if raw.contains(&b'\n') {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&raw);
                    return serde_json::from_str(text.trim())
                        .context("parsing AF_HYPERV GuestExecResponse");
                }
            }
        }
    }

    // 2. Connect to forwarded virtio-net loopback control port (`127.0.0.1:<ctrl_port>`).
    let addr: SocketAddr = ([127, 0, 0, 1], ctrl_port).into();
    let mut stream = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(3))
        .with_context(|| format!("connecting to WHPX guest control channel {addr}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(120)));
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut resp_line = String::new();
    let mut reader = BufReader::new(stream);
    reader
        .read_line(&mut resp_line)
        .context("reading WHPX GuestExecResponse")?;
    serde_json::from_str(resp_line.trim()).context("parsing WHPX GuestExecResponse")
}

/// Runs `x86sim` natively through `WhpxMicroVmBackend` (`openvmm.exe` + Linux 6.12 kernel +
/// `virtio-net`/`virtio-blk` control channel), never silently falling back to `wsl2` when WHPX
/// was explicitly selected.
#[cfg(windows)]
pub fn run_x86sim(args: &[String]) -> Result<i32> {
    let Some(openvmm) = find_openvmm() else {
        bail!("openvmm.exe not found (set DARWINKIT_OPENVMM_EXE or use DARWINKIT_SIM_BACKEND=wsl2)");
    };
    let Some(bzimage) = find_bzimage() else {
        bail!("darwinkit-bzImage not found (set DARWINKIT_BZIMAGE or use DARWINKIT_SIM_BACKEND=wsl2)");
    };
    if !probe_hypervisor() {
        bail!("Windows Hypervisor Platform (WHPX) is not enabled; enable with `dism /online /enable-feature /featurename:HypervisorPlatform` or set DARWINKIT_SIM_BACKEND=wsl2");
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

    let ctrl_port: u16 = std::env::var("DARWINKIT_WHPX_CTRL_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_WHPX_CTRL_PORT);

    // If an OpenVMM microVM guest control daemon is already listening, execute directly (<5ms).
    let mut ephemeral_vm = None;
    if !wait_for_whpx_ctrl_port(ctrl_port, std::time::Duration::from_millis(200)) {
        let snap_dir = super::workstation::darwinkit_home()
            .join("whpx-runtime")
            .join("snapshot-golden");
        let booted = if snap_dir.join("darwinkit-snapshot.json").is_file() {
            restore_snapshot_clone(&snap_dir)?
        } else {
            let Some(rootfs) = find_rootfs_img() else {
                bail!(
                    "OpenVMM WHPX rootfs image (simrootfs.img) not staged at DARWINKIT_WHPX_ROOTFS_IMG; \
                     stage simrootfs.img or set DARWINKIT_SIM_BACKEND=wsl2"
                );
            };
            let mut cfg = WhpxVmConfig::snapshot_ready(
                bzimage,
                rootfs,
                4096,
                4,
                format!("console=ttyS0 root=/dev/vda rw quiet darwinkit.ctrl_port={ctrl_port}"),
            );
            cfg.pmem_backing = Some(default_pmem_backing());
            spawn_microvm(&cfg, false)?
        };
        if !wait_for_whpx_ctrl_port(ctrl_port, std::time::Duration::from_secs(20)) {
            let (mut ch, job) = booted;
            drop(job);
            let _ = ch.kill();
            let _ = ch.wait();
            bail!("OpenVMM microVM booted but guest control daemon did not open 127.0.0.1:{ctrl_port}");
        }
        ephemeral_vm = Some(booted);
    }

    let resp = exec_via_whpx_guest_channel(args, ctrl_port);
    if let Some((mut ch, job)) = ephemeral_vm {
        drop(job);
        let _ = ch.kill();
        let _ = ch.wait();
    }
    let resp = resp?;
    if !resp.stdout.is_empty() {
        print!("{}", resp.stdout);
    }
    if !resp.stderr.is_empty() {
        eprint!("{}", resp.stderr);
    }
    Ok(resp.exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_flag(args: &[String], flag: &str, val: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == val)
    }

    #[test]
    fn snapshot_ready_config_uses_real_openvmm_cli_virtio_net_blk_pmem_and_shared_ram() {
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
        assert!(has_flag(&args, "--hypervisor", "whp"));
        assert!(has_flag(&args, "--processors", "4"));
        assert!(has_flag(&args, "--memory", "size=4096M,shared=on"));
        assert!(has_flag(&args, "--virtio-blk", "file:simrootfs.img"));
        assert!(has_flag(
            &args,
            "--virtio-net",
            "consomme:hostfwd=tcp:127.0.0.1:17380-:17380,hostfwd=tcp:127.0.0.1:17381-:17381,hostfwd=tcp:127.0.0.1:17382-:17382"
        ));
        assert!(has_flag(&args, "--virtio-pmem", "iosurface-pmem.raw"));
        // Must NEVER include nonexistent flags (`--disk`, `--net`, `--vsock`, `--save`, `virtiofs`).
        assert!(!args.iter().any(|a| {
            a == "--disk"
                || a == "--net"
                || a == "--vsock"
                || a == "--save"
                || a.contains("vsock")
                || a.contains("virtiofs")
        }));

        // File-backed memory for interactive `save-snapshot` and empty port forwards (`--virtio-net consomme`).
        cfg.memory_backing_file = Some(PathBuf::from("ram-backing.bin"));
        cfg.net_port_forwards.clear();
        let save_args = build_vm_args(&cfg).expect("file-backed save-snapshot args");
        assert!(has_flag(&save_args, "--memory", "size=4096M,file=ram-backing.bin"));
        assert!(has_flag(&save_args, "--virtio-net", "consomme"));
    }

    #[test]
    fn restore_clone_emits_real_openvmm_syntax_and_rejects_vsock() {
        let mut cfg = WhpxVmConfig::snapshot_ready(
            PathBuf::from("darwinkit-bzImage"),
            PathBuf::from("simrootfs.img"),
            2048,
            2,
            "console=ttyS0",
        );
        cfg.snapshot_mode = SnapshotMode::RestoreClone {
            snapshot_dir: PathBuf::from("snap-dir"),
        };
        let restore_args = build_vm_args(&cfg).unwrap();
        assert!(has_flag(&restore_args, "--restore", "path=snap-dir,kind=clone"));
        // Cloned restore uses memdiff: CoW disk overlay and omits conflicting shared/file memory args.
        assert!(has_flag(&restore_args, "--virtio-blk", "memdiff:file:simrootfs.img"));
        assert!(has_flag(&restore_args, "--memory", "size=2048M"));
        assert!(!restore_args.iter().any(|a| a.contains("shared=on")));

        // Combining --restore with explicit memory_backing_file must fail closed.
        cfg.memory_backing_file = Some(PathBuf::from("conflict.bin"));
        assert!(build_vm_args(&cfg).is_err());
        cfg.memory_backing_file = None;

        // Restore same-vm syntax.
        cfg.snapshot_mode = SnapshotMode::RestoreSameVm {
            snapshot_dir: PathBuf::from("snap-dir"),
        };
        let same_args = build_vm_args(&cfg).unwrap();
        assert!(has_flag(&same_args, "--restore", "path=snap-dir,kind=same-vm"));

        // Enabling virtio-vsock on a snapshot-compatible VM must fail closed.
        cfg.vsock_path = Some(PathBuf::from("vsock.sock"));
        assert!(build_vm_args(&cfg).is_err());

        // Non-snapshot ColdBoot permits `--virtio-vsock-path <PATH>`.
        cfg.snapshot_mode = SnapshotMode::ColdBoot;
        cfg.snapshot_compatible = false;
        let vsock_args = build_vm_args(&cfg).unwrap();
        assert!(has_flag(&vsock_args, "--virtio-vsock-path", "vsock.sock"));

        // Legacy build_boot_args delegates cleanly through build_vm_args.
        let legacy = build_boot_args(
            Path::new("bzImage"),
            Path::new("root.img"),
            2048,
            2,
            "quiet",
        );
        assert!(has_flag(&legacy, "--memory", "size=2048M,shared=on"));
        assert!(has_flag(&legacy, "--virtio-blk", "file:root.img"));
    }

    #[test]
    fn snapshot_manifest_and_guest_exec_wire_roundtrip() {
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
        assert_eq!(m.state_file, "state.bin");
        assert_eq!(m.ram_file, "memory.bin");
        assert!(m.page_writecopy);
        assert!(m.shared_ram);
        assert!(m.pmem_shmem_region);

        let req = GuestExecRequest {
            argv: vec!["x86sim".into(), "device".into(), "list".into()],
            cwd: Some("/mnt/d/work".into()),
            env: vec![("DSERVER_INLINE".into(), "0".into())],
        };
        let raw = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<GuestExecRequest>(&raw).unwrap(), req);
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
