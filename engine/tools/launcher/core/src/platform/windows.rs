//! Windows NT platform helpers (x86_64 and aarch64).
//!
//! Includes Win32 file locking, PE64 executable lookup, symlink/junction/copy
//! materialization for non-Developer-Mode workstations, and the Fix #3 MSYS2
//! shadow `posix-root` manager for unmodified Xcode `/bin/sh` Run Script phases.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXE_SUFFIX: &str = ".exe";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

pub fn ignore_sigpipe() {}

pub fn name_process(_name: &str) {}

pub fn current_tid() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    // SAFETY: plain Win32 thread ID query.
    unsafe { GetCurrentThreadId() as u64 }
}

/// Spawns `cmd` synchronously and returns its exit code (Windows equivalent of `exec`).
pub fn exec_replace(cmd: &mut Command) -> Result<i32> {
    let status = cmd
        .status()
        .with_context(|| format!("{}", cmd.get_program().to_string_lossy()))?;
    Ok(status.code().unwrap_or(1))
}

pub fn is_executable(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    if path.extension().is_none() {
        for ext in ["exe", "cmd", "bat", "com"] {
            if path.with_extension(ext).is_file() {
                return true;
            }
        }
    }
    false
}

pub fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Creates a symlink on Windows (directory or file), falling back to a **copy** (never a
/// hard link) if unprivileged symlink creation fails (non-Developer-Mode Windows 10/11 PCs).
/// Hard-linking is never used because a subsequent write/truncate on `dst` would mutate `src`.
pub fn symlink_auto(src: &Path, dst: &Path) -> std::io::Result<()> {
    let is_dir = if src.is_absolute() {
        src.is_dir()
    } else {
        dst.parent().map(|p| p.join(src).is_dir()).unwrap_or(false)
    };
    let res = if is_dir {
        std::os::windows::fs::symlink_dir(src, dst)
    } else {
        std::os::windows::fs::symlink_file(src, dst)
    };
    if res.is_ok() {
        return Ok(());
    }
    let resolved = if src.is_absolute() {
        src.to_path_buf()
    } else {
        dst.parent().unwrap_or_else(|| Path::new(".")).join(src)
    };
    if is_dir {
        if let (Ok(canon_src), Ok(canon_parent)) = (
            std::fs::canonicalize(&resolved),
            std::fs::canonicalize(dst.parent().unwrap_or_else(|| Path::new("."))),
        ) {
            if canon_parent.starts_with(&canon_src) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "refusing self-ancestor directory symlink copy loop: {} -> {}",
                        dst.display(),
                        canon_src.display()
                    ),
                ));
            }
        }
        copy_dir_recursive(&resolved, dst)
    } else {
        clone_file_cow(&resolved, dst).map(|_| ())
    }
}

/// Archive-safe symlink creation on Windows: `target` must already be validated to resolve strictly
/// inside `root` (`safepath::validate_symlink_target`). Canonicalizes both `dst.parent()` AND
/// `dst.parent().join(target)` against `root.canonicalize()` BEFORE creating a symlink OR falling
/// back to a copy (when Developer Mode is OFF) — never hard-linking, never escaping `root`, and
/// rejecting self-ancestor directory symlink copy loops (`canon_parent.starts_with(&canon_src)`).
pub fn symlink_archive_confined(root: &Path, target: &Path, dst: &Path) -> std::io::Result<()> {
    let canon_root = std::fs::canonicalize(root)?;
    let dst_parent = dst.parent().unwrap_or(root);
    let canon_parent = std::fs::canonicalize(dst_parent)?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing archive symlink with parent outside root: {}", canon_parent.display()),
        ));
    }
    let joined_target = dst_parent.join(target);
    let canon_src = std::fs::canonicalize(&joined_target)?;
    if !canon_src.starts_with(&canon_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing archive symlink outside root: {}", canon_src.display()),
        ));
    }
    let meta = std::fs::symlink_metadata(&canon_src)?;
    if is_reparse_or_symlink(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing archive symlink through reparse point: {}", canon_src.display()),
        ));
    }
    let is_dir = meta.is_dir();
    if is_dir && canon_parent.starts_with(&canon_src) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing self-ancestor directory symlink copy loop: {} -> {}",
                dst.display(),
                canon_src.display()
            ),
        ));
    }
    let res = if is_dir {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    };
    if res.is_ok() {
        return Ok(());
    }
    if is_dir {
        copy_dir_recursive(&canon_src, dst)
    } else if meta.is_file() {
        clone_file_cow(&canon_src, dst).map(|_| ())
    } else {
        Ok(())
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let s = entry.path();
        let meta = std::fs::symlink_metadata(&s)?;
        if is_reparse_or_symlink(&meta) {
            continue;
        }
        let d = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else if meta.is_file() {
            clone_file_cow(&s, &d)?;
        }
    }
    Ok(())
}

/// Filesystem capability report for a Windows volume (detecting ReFS Dev Drive block cloning).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeFsInfo {
    pub fs_name: String,
    pub is_refs: bool,
    pub supports_block_refcounting: bool,
    pub cluster_bytes: u64,
}

/// Method used by [`clone_file_cow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMethod {
    /// Zero-copy ReFS block clone via `DeviceIoControl(FSCTL_DUPLICATE_EXTENTS_TO_FILE)`.
    RefsCow,
    /// Native Win32 `CopyFileExW` fallback (NTFS, cross-volume, or non-ReFS volumes).
    CopyFileExFallback,
}

fn encode_wide_nul(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Queries the Windows volume filesystem name, block-refcounting support (`FILE_SUPPORTS_BLOCK_REFCOUNTING`),
/// and allocation cluster size for `path`.
pub fn detect_volume_fs(path: &Path) -> VolumeFsInfo {
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn GetVolumeInformationByHandleW(
            h_file: isize,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
        fn GetDiskFreeSpaceW(
            lp_root_path_name: *const u16,
            lp_sectors_per_cluster: *mut u32,
            lp_bytes_per_sector: *mut u32,
            lp_number_of_free_clusters: *mut u32,
            lp_total_number_of_clusters: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    let probe_path = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|p| p.exists())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let wide = encode_wide_nul(&probe_path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    let mut fs_name = String::new();
    let mut supports_block_refcounting = false;
    if handle != INVALID_HANDLE_VALUE && handle != 0 {
        let mut fs_buf = [0u16; 64];
        let mut fs_flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut fs_flags,
                fs_buf.as_mut_ptr(),
                fs_buf.len() as u32,
            )
        };
        unsafe { CloseHandle(handle) };
        if ok != 0 {
            let len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
            fs_name = String::from_utf16_lossy(&fs_buf[..len]);
            supports_block_refcounting = (fs_flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0;
        }
    }

    let mut cluster_bytes: u64 = 4096;
    if let Ok(canon) = std::fs::canonicalize(&probe_path) {
        let stripped = crate::strip_win_verbatim_prefix(&canon);
        let s = stripped.to_string_lossy();
        let b = s.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            let root_str = format!("{}:\\", b[0] as char);
            let root_w = encode_wide_nul(Path::new(&root_str));
            let (mut spc, mut bps, mut fc, mut tc) = (0u32, 0u32, 0u32, 0u32);
            if unsafe {
                GetDiskFreeSpaceW(root_w.as_ptr(), &mut spc, &mut bps, &mut fc, &mut tc)
            } != 0
            {
                let cb = (spc as u64).saturating_mul(bps as u64);
                if cb >= 512 {
                    cluster_bytes = cb;
                }
            }
        }
    }

    let is_refs = fs_name.eq_ignore_ascii_case("ReFS");
    VolumeFsInfo {
        fs_name,
        is_refs,
        supports_block_refcounting,
        cluster_bytes,
    }
}

fn copy_file_ex_win(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[link(name = "kernel32")]
    extern "system" {
        fn CopyFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            lp_progress_routine: *const std::ffi::c_void,
            lp_data: *const std::ffi::c_void,
            pb_cancel: *mut i32,
            dw_copy_flags: u32,
        ) -> i32;
    }
    let src_w = encode_wide_nul(src);
    let dst_w = encode_wide_nul(dst);
    let ok = unsafe {
        CopyFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn try_duplicate_extents_cow(src: &Path, dst: &Path, cluster_bytes: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::io::AsRawHandle;

    // CTL_CODE(FILE_DEVICE_FILE_SYSTEM=9, 209, METHOD_BUFFERED=0, FILE_WRITE_DATA=2)
    const FSCTL_DUPLICATE_EXTENTS_TO_FILE: u32 = 0x0009_8344;
    // Maximum single ReFS extent clone chunk (< 4 GiB, cluster aligned).
    const MAX_EXTENT_CHUNK: u64 = 0xC000_0000;

    #[allow(dead_code)]
    #[repr(C)]
    struct DuplicateExtentsData {
        file_handle: isize,
        source_file_offset: i64,
        target_file_offset: i64,
        byte_count: i64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            h_device: isize,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    if dst.exists() {
        if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
            if cs == cd {
                return Ok(());
            }
        }
    }

    let mut src_file = File::open(src)?;
    let src_len = src_file.metadata()?.len();
    let mut dst_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(dst)?;
    if src_len == 0 {
        return Ok(());
    }
    dst_file.set_len(src_len)?;

    let cluster = cluster_bytes.max(4096);
    let rounded_len = ((src_len + cluster - 1) / cluster) * cluster;
    let src_handle = src_file.as_raw_handle() as isize;
    let dst_handle = dst_file.as_raw_handle() as isize;

    let mut offset: u64 = 0;
    let mut rounded_ok = true;
    while offset < rounded_len {
        let remain = rounded_len - offset;
        let chunk = remain.min(MAX_EXTENT_CHUNK);
        let data = DuplicateExtentsData {
            file_handle: src_handle,
            source_file_offset: offset as i64,
            target_file_offset: offset as i64,
            byte_count: chunk as i64,
        };
        let mut returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                dst_handle,
                FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                (&data as *const DuplicateExtentsData).cast(),
                std::mem::size_of::<DuplicateExtentsData>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            rounded_ok = false;
            break;
        }
        offset += chunk;
    }

    if !rounded_ok {
        // Retry with strictly cluster-aligned prefix + explicit sub-cluster tail byte copy.
        let aligned_prefix = (src_len / cluster) * cluster;
        let mut off2: u64 = 0;
        while off2 < aligned_prefix {
            let chunk = (aligned_prefix - off2).min(MAX_EXTENT_CHUNK);
            let data = DuplicateExtentsData {
                file_handle: src_handle,
                source_file_offset: off2 as i64,
                target_file_offset: off2 as i64,
                byte_count: chunk as i64,
            };
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    dst_handle,
                    FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    (&data as *const DuplicateExtentsData).cast(),
                    std::mem::size_of::<DuplicateExtentsData>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            off2 += chunk;
        }
        if aligned_prefix < src_len {
            src_file.seek(SeekFrom::Start(aligned_prefix))?;
            dst_file.seek(SeekFrom::Start(aligned_prefix))?;
            let tail_len = (src_len - aligned_prefix) as usize;
            let mut tail = vec![0u8; tail_len];
            src_file.read_exact(&mut tail)?;
            dst_file.write_all(&tail)?;
        }
    }
    dst_file.set_len(src_len)?;
    Ok(())
}

/// Clones `src` -> `dst` using zero-copy ReFS block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`)
/// on Windows Dev Drives, falling back transparently to `CopyFileExW` on NTFS or cross-volume copies.
pub fn clone_file_cow(src: &Path, dst: &Path) -> std::io::Result<CloneMethod> {
    if dst.exists() {
        if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
            if cs == cd {
                let src_fs = detect_volume_fs(src);
                return Ok(if src_fs.supports_block_refcounting {
                    CloneMethod::RefsCow
                } else {
                    CloneMethod::CopyFileExFallback
                });
            }
        }
    }
    let src_fs = detect_volume_fs(src);
    let dst_parent = dst.parent().unwrap_or_else(|| Path::new("."));
    if !dst_parent.as_os_str().is_empty() && !dst_parent.exists() {
        std::fs::create_dir_all(dst_parent)?;
    }
    if src_fs.supports_block_refcounting {
        let dst_fs = detect_volume_fs(dst_parent);
        if dst_fs.supports_block_refcounting {
            if try_duplicate_extents_cow(src, dst, src_fs.cluster_bytes).is_ok() {
                return Ok(CloneMethod::RefsCow);
            }
            let _ = std::fs::remove_file(dst);
        }
    }
    copy_file_ex_win(src, dst)?;
    Ok(CloneMethod::CopyFileExFallback)
}

#[allow(dead_code)]
#[repr(C)]
struct IoStatusBlock {
    status: i32,
    _pad: u32,
    information: usize,
}

#[repr(C)]
struct FileCaseSensitiveInformation {
    flags: u32,
}

/// Enables unprivileged per-directory case sensitivity on NTFS via
/// `ntdll!NtSetInformationFile(FileCaseSensitiveInformation = 71, FILE_CS_FLAG_CASE_SENSITIVE_DIR = 1)`.
///
/// Returns `Ok(true)` if enabled, `Ok(false)` if unsupported by the host filesystem/OS, or `Err`
/// if `dir` cannot be opened/updated (e.g. non-empty directory with existing conflicting entries).
pub fn enable_dir_case_sensitivity(dir: &Path) -> std::io::Result<bool> {
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    const DELETE: u32 = 0x0001_0000;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_CASE_SENSITIVE_INFORMATION_CLASS: u32 = 71;
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 0x0000_0001;
    const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BBu32 as i32;
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003u32 as i32;
    const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(name: *const u8) -> *mut std::ffi::c_void;
        fn GetProcAddress(
            module: *mut std::ffi::c_void,
            proc_name: *const u8,
        ) -> *mut std::ffi::c_void;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn CloseHandle(h_object: isize) -> i32;
    }

    type NtSetInformationFileFn = unsafe extern "system" fn(
        file_handle: isize,
        io_status_block: *mut IoStatusBlock,
        file_information: *const std::ffi::c_void,
        length: u32,
        file_information_class: u32,
    ) -> i32;

    std::fs::create_dir_all(dir)?;
    let ntdll = unsafe { GetModuleHandleA(b"ntdll.dll\0".as_ptr()) };
    if ntdll.is_null() {
        return Ok(false);
    }
    let sym = unsafe { GetProcAddress(ntdll, b"NtSetInformationFile\0".as_ptr()) };
    if sym.is_null() {
        return Ok(false);
    }
    let nt_set: NtSetInformationFileFn = unsafe { std::mem::transmute(sym) };

    let wide = encode_wide_nul(dir);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | DELETE,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut iosb = IoStatusBlock {
        status: 0,
        _pad: 0,
        information: 0,
    };
    let info = FileCaseSensitiveInformation {
        flags: FILE_CS_FLAG_CASE_SENSITIVE_DIR,
    };
    let status = unsafe {
        nt_set(
            handle,
            &mut iosb,
            (&info as *const FileCaseSensitiveInformation).cast(),
            std::mem::size_of::<FileCaseSensitiveInformation>() as u32,
            FILE_CASE_SENSITIVE_INFORMATION_CLASS,
        )
    };
    unsafe { CloseHandle(handle) };

    if status >= 0 {
        Ok(true)
    } else if matches!(
        status,
        STATUS_NOT_SUPPORTED | STATUS_INVALID_INFO_CLASS | STATUS_INVALID_PARAMETER
    ) {
        Ok(false)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("NtSetInformationFile(FileCaseSensitiveInformation) failed: NTSTATUS 0x{:08x}", status as u32),
        ))
    }
}

/// Queries per-directory case sensitivity via `ntdll!NtQueryInformationFile(FileCaseSensitiveInformation = 71)`.
pub fn query_dir_case_sensitivity(dir: &Path) -> std::io::Result<bool> {
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const INVALID_HANDLE_VALUE: isize = -1;
    const FILE_CASE_SENSITIVE_INFORMATION_CLASS: u32 = 71;
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleA(name: *const u8) -> *mut std::ffi::c_void;
        fn GetProcAddress(
            module: *mut std::ffi::c_void,
            proc_name: *const u8,
        ) -> *mut std::ffi::c_void;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn CloseHandle(h_object: isize) -> i32;
    }

    type NtQueryInformationFileFn = unsafe extern "system" fn(
        file_handle: isize,
        io_status_block: *mut IoStatusBlock,
        file_information: *mut std::ffi::c_void,
        length: u32,
        file_information_class: u32,
    ) -> i32;

    let ntdll = unsafe { GetModuleHandleA(b"ntdll.dll\0".as_ptr()) };
    if ntdll.is_null() {
        return Ok(false);
    }
    let sym = unsafe { GetProcAddress(ntdll, b"NtQueryInformationFile\0".as_ptr()) };
    if sym.is_null() {
        return Ok(false);
    }
    let nt_query: NtQueryInformationFileFn = unsafe { std::mem::transmute(sym) };

    let wide = encode_wide_nul(dir);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut iosb = IoStatusBlock {
        status: 0,
        _pad: 0,
        information: 0,
    };
    let mut info = FileCaseSensitiveInformation { flags: 0 };
    let status = unsafe {
        nt_query(
            handle,
            &mut iosb,
            (&mut info as *mut FileCaseSensitiveInformation).cast(),
            std::mem::size_of::<FileCaseSensitiveInformation>() as u32,
            FILE_CASE_SENSITIVE_INFORMATION_CLASS,
        )
    };
    unsafe { CloseHandle(handle) };
    if status >= 0 {
        Ok((info.flags & FILE_CS_FLAG_CASE_SENSITIVE_DIR) != 0)
    } else {
        Ok(false)
    }
}

pub fn home_dir() -> PathBuf {
    for var in ["USERPROFILE", "HOME"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            return PathBuf::from(v);
        }
    }
    PathBuf::from("C:\\")
}

pub fn xdg_dir(var: &str, fallback_rel: &str) -> PathBuf {
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(local).join("darwinkit");
        match var {
            "XDG_DATA_HOME" => return base.join("data"),
            "XDG_CACHE_HOME" => return base.join("cache"),
            "XDG_CONFIG_HOME" => {
                // Match SwiftPM's default ~/.config/swiftpm when already populated.
                let legacy = home_dir().join(".config");
                if legacy.join("swiftpm/swift-sdks").is_dir() {
                    return legacy;
                }
                return base.join("config");
            }
            _ => {}
        }
    }
    home_dir().join(fallback_rel)
}

pub fn lock_file_exclusive(file: &File, nonblocking: bool) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_bytes_low: u32,
            n_bytes_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    let flags = if nonblocking {
        LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
    } else {
        LOCKFILE_EXCLUSIVE_LOCK
    };
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
    if ok != 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if nonblocking && err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        return Ok(false);
    }
    Err(err)
}

pub fn unlock_file(file: &File) {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn UnlockFileEx(
            h_file: *mut std::ffi::c_void,
            dw_reserved: u32,
            n_bytes_low: u32,
            n_bytes_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    unsafe {
        UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
    }
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let probe = |candidate: PathBuf| -> Option<PathBuf> {
        if candidate.is_file() {
            return Some(candidate);
        }
        if candidate.extension().is_none() {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = candidate.with_extension(ext);
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
        None
    };
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return probe(PathBuf::from(name));
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if let Some(found) = probe(dir.join(name)) {
            return Some(found);
        }
    }
    None
}

pub fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

/// Locates `darwinkit-shim.exe` next to the current `x86sim.exe` or via `DARWINKIT_SHIM_EXE`.
pub fn find_shim_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DARWINKIT_SHIM_EXE").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(cur) = crate::canonical_current_exe() {
        let sib = cur.with_file_name("darwinkit-shim.exe");
        if sib.is_file() {
            return Some(sib);
        }
    }
    find_on_path("darwinkit-shim.exe")
}

/// Writes a PE64 tool shim `<dir>\<file>.exe` + `<dir>\<file>.shim` invoking `<x86sim> tool <tool_name>`.
/// Falls back to a `.cmd` wrapper only when `darwinkit-shim.exe` is unavailable (e.g., unit tests).
pub fn write_pe_tool_shim(dir: &Path, file: &str, x86sim_exe: &Path, tool_name: &str) -> Result<bool> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let stem = file.strip_suffix(".exe").unwrap_or(file);
    let sidecar = dir.join(format!("{stem}.shim"));
    let body = format!(
        "mode=passthrough\ntarget={}\narg=tool\narg={tool_name}\n",
        x86sim_exe.display()
    );
    if let Some(shim_src) = find_shim_exe() {
        let exe_dst = dir.join(format!("{stem}.exe"));
        let sidecar_same = std::fs::read_to_string(&sidecar).is_ok_and(|s| s == body);
        let exe_same = match (std::fs::metadata(&shim_src), std::fs::metadata(&exe_dst)) {
            (Ok(sm), Ok(dm)) => {
                sm.len() == dm.len() && sm.modified().ok() == dm.modified().ok()
            }
            _ => false,
        };
        if sidecar_same && exe_same {
            return Ok(false);
        }
        std::fs::write(&sidecar, &body).with_context(|| format!("writing {}", sidecar.display()))?;
        std::fs::copy(&shim_src, &exe_dst)
            .with_context(|| format!("copying {} -> {}", shim_src.display(), exe_dst.display()))?;
        return Ok(true);
    }
    // Unit-test / dev fallback when darwinkit-shim.exe isn't staged next to the test binary.
    let cmd_dst = dir.join(format!("{stem}.cmd"));
    let cmd_body = format!("@echo off\r\n\"{}\" tool {tool_name} %*\r\n", x86sim_exe.display());
    if std::fs::read_to_string(&cmd_dst).is_ok_and(|s| s == cmd_body) {
        return Ok(false);
    }
    std::fs::write(&cmd_dst, &cmd_body).with_context(|| format!("writing {}", cmd_dst.display()))?;
    Ok(true)
}

/// Fix #3: Per-user shadow MSYS2 `posix-root` providing real `/bin/sh`, `/usr/bin/plutil`,
/// and `/usr/libexec/PlistBuddy` without ever modifying `C:\Program Files\Git`.
#[derive(Debug, Clone)]
pub struct PosixRoot {
    pub root: PathBuf,
    pub bash_exe: PathBuf,
    pub usr_bin: PathBuf,
    pub libexec_dir: PathBuf,
}

fn find_git_usr_bin() -> Option<PathBuf> {
    if let Some(env_dir) = std::env::var_os("DARWINKIT_GIT_USR_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_dir);
        if p.join("msys-2.0.dll").is_file() && p.join("bash.exe").is_file() {
            return Some(p);
        }
    }
    let candidates = [
        PathBuf::from(r"C:\Program Files\Git\usr\bin"),
        PathBuf::from(r"C:\Program Files (x86)\Git\usr\bin"),
        xdg_dir("XDG_DATA_HOME", ".local/share").join("toolchains/git/usr/bin"),
    ];
    for c in candidates {
        if c.join("msys-2.0.dll").is_file() && c.join("bash.exe").is_file() {
            return Some(c);
        }
    }
    if let Some(git) = find_on_path("git.exe") {
        // Usually <GitRoot>\cmd\git.exe or <GitRoot>\mingw64\bin\git.exe -> <GitRoot>\usr\bin
        for anc in git.ancestors().skip(1).take(3) {
            let ub = anc.join("usr/bin");
            if ub.join("msys-2.0.dll").is_file() && ub.join("bash.exe").is_file() {
                return Some(ub);
            }
        }
    }
    None
}

fn escape_fstab_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "\\040")
}

/// Canonical path for the per-user MSYS2 shadow `posix-root` (`<DARWINKIT_HOME>\posix-root`).
pub fn posix_root_dir() -> PathBuf {
    crate::sim_backend::workstation::darwinkit_home().join("posix-root")
}

/// Returns true only when `posix-root` is genuinely populated with bash, msys-2.0.dll,
/// plutil, PlistBuddy, and etc/fstab.
pub fn posix_root_is_populated() -> bool {
    let root = posix_root_dir();
    let usr_bin = root.join("usr").join("bin");
    let libexec = root.join("shims-libexec");
    usr_bin.join("bash.exe").is_file()
        && usr_bin.join("msys-2.0.dll").is_file()
        && (usr_bin.join("plutil.exe").is_file() || usr_bin.join("plutil.cmd").is_file())
        && (libexec.join("PlistBuddy.exe").is_file() || libexec.join("PlistBuddy.cmd").is_file())
        && root.join("etc").join("fstab").is_file()
}

/// Ensures the user-local MSYS2 shadow root exists and exposes real `/usr/bin/plutil`
/// and `/usr/libexec/PlistBuddy` (mounted via `etc/fstab`).
pub fn ensure_posix_root(x86sim_exe: &Path) -> Result<PosixRoot> {
    let Some(git_usr_bin) = find_git_usr_bin() else {
        bail!("Git for Windows (msys-2.0.dll + bash.exe) was not found; install Git for Windows or run `darwinkit setup --ios`");
    };
    let root = posix_root_dir();
    let usr_bin = root.join("usr").join("bin");
    let usr_libexec_mnt = root.join("usr").join("libexec");
    let etc_dir = root.join("etc");
    let tmp_dir = root.join("tmp");
    let libexec_dir = root.join("shims-libexec");
    std::fs::create_dir_all(&usr_bin)?;
    std::fs::create_dir_all(&usr_libexec_mnt)?;
    std::fs::create_dir_all(&etc_dir)?;
    std::fs::create_dir_all(&tmp_dir)?;
    std::fs::create_dir_all(&libexec_dir)?;

    // Copy msys-2.0.dll, immediate MSYS runtime DLLs, bash.exe, and sh.exe physically
    // into posix-root\usr\bin so Windows never resolves a symlink back to C:\Program Files\Git\usr\bin
    // (which would load Git's msys-2.0.dll instead of ours and trigger cygheap mismatch / exit 127).
    let copy_if_stale = |src: &Path, dst: &Path| -> Result<()> {
        let need = match (std::fs::metadata(src), std::fs::symlink_metadata(dst)) {
            (Ok(sm), Ok(dm)) => dm.file_type().is_symlink() || sm.len() != dm.len(),
            _ => true,
        };
        if need {
            let _ = std::fs::remove_file(dst);
            std::fs::copy(src, dst)
                .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
        }
        Ok(())
    };
    copy_if_stale(&git_usr_bin.join("msys-2.0.dll"), &usr_bin.join("msys-2.0.dll"))?;
    for core_name in ["bash.exe", "sh.exe"] {
        let src = git_usr_bin.join(core_name);
        if src.is_file() {
            copy_if_stale(&src, &usr_bin.join(core_name))?;
        }
    }

    // Populate Git's usr/bin utilities (sed, awk, grep, coreutils, DLLs) via
    // local copy for msys-*.dll and symlink (with hardlink/copy fallback) for utilities.
    let marker = root.join(".git-usr-bin-source-v2");
    let msys_stamp = std::fs::metadata(git_usr_bin.join("msys-2.0.dll"))
        .ok()
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{mt}", m.len())
        })
        .unwrap_or_default();
    let src_tag = format!("{}|{}", git_usr_bin.to_string_lossy(), msys_stamp);
    let need_populate = std::fs::read_to_string(&marker).ok().as_deref() != Some(src_tag.as_str())
        || !usr_bin.join("sed.exe").exists();
    if need_populate {
        for entry in std::fs::read_dir(&git_usr_bin)?.flatten() {
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "msys-2.0.dll" | "bash.exe" | "sh.exe" | "plutil.exe" | "plutil"
            ) {
                continue;
            }
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let dst = usr_bin.join(&name);
            if lower.ends_with(".dll") {
                let _ = copy_if_stale(&src, &dst);
                continue;
            }
            if dst.symlink_metadata().is_ok() {
                continue;
            }
            let _ = symlink_auto(&src, &dst);
        }
        let _ = std::fs::write(&marker, src_tag.as_bytes());
    }

    // Write native PE64 shims for /usr/bin/{plutil,xcrun,xcodebuild,xcode-select} and /usr/libexec/PlistBuddy.
    for tool in ["plutil", "xcrun", "xcodebuild", "xcode-select", "ditto"] {
        write_pe_tool_shim(&usr_bin, tool, x86sim_exe, tool)?;
    }
    write_pe_tool_shim(&libexec_dir, "PlistBuddy", x86sim_exe, "PlistBuddy")?;

    let fstab_path = etc_dir.join("fstab");
    let fstab = format!(
        "none / cygdrive binary,posix=0,noacl,user 0 0\n\
         {} /usr/libexec ntfs binary,noacl 0 0\n",
        escape_fstab_path(&libexec_dir)
    );
    if std::fs::read_to_string(&fstab_path).ok().as_deref() != Some(fstab.as_str()) {
        std::fs::write(&fstab_path, fstab.as_bytes())?;
    }

    Ok(PosixRoot {
        root,
        bash_exe: usr_bin.join("bash.exe"),
        usr_bin,
        libexec_dir,
    })
}

/// Converts a Windows path (`D:\foo\bar`, `\\?\C:\foo\bar`, or `\\?\UNC\server\share\dir`)
/// to an MSYS2 POSIX path (`/d/foo/bar`, `/c/foo/bar`, or `//server/share/dir`) for sourcing
/// inside MSYS2 bash.
pub fn to_msys_path(p: &str) -> String {
    let stripped = crate::strip_win_verbatim_str(p);
    let s = stripped.replace('\\', "/");
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = s[2..].trim_start_matches('/');
        if rest.is_empty() {
            format!("/{drive}")
        } else {
            format!("/{drive}/{rest}")
        }
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlink_archive_confined_never_hardlinks_or_escapes_root() {
        let base = std::env::temp_dir().join(format!("x86sim-win-sec8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let victim = outside.join("victim.txt");
        std::fs::write(&victim, b"secret-outside").unwrap();
        let inside_src = root.join("src.txt");
        std::fs::write(&inside_src, b"inside-data").unwrap();

        // Confined fallback on an inside file succeeds; overwriting dst via safepath::create_file
        // must never mutate inside_src (no hard link sharing the same file identity).
        let dst = root.join("alias.txt");
        symlink_archive_confined(&root, Path::new("src.txt"), &dst).unwrap();
        std::io::Write::write_all(&mut crate::safepath::create_file(&dst).unwrap(), b"overwritten").unwrap();
        assert_eq!(std::fs::read(&inside_src).unwrap(), b"inside-data");

        // Attempting to materialize a symlink whose canonical target lies outside root is always rejected
        // (both with Developer Mode ON and OFF).
        let esc_dst = root.join("escape.txt");
        assert!(symlink_archive_confined(&root, Path::new("../outside/victim.txt"), &esc_dst).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"secret-outside");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn to_msys_path_strips_verbatim_drive_and_unc_prefixes() {
        assert_eq!(to_msys_path(r"D:\foo\bar"), "/d/foo/bar");
        assert_eq!(to_msys_path(r"\\?\C:\Users\dev\app"), "/c/Users/dev/app");
        assert_eq!(to_msys_path(r"\\?\D:\"), "/d");
        assert_eq!(to_msys_path(r"\\?\UNC\server\share\dir"), "//server/share/dir");
        assert_eq!(to_msys_path(r"\\?\unc\server\share\dir"), "//server/share/dir");
        assert_eq!(to_msys_path("//?/C:/dk/bin"), "/c/dk/bin");
        assert_eq!(to_msys_path("/already/posix"), "/already/posix");
    }

    #[test]
    fn clone_file_cow_detects_fs_and_clones_with_copyfileex_fallback() {
        let base = std::env::temp_dir().join(format!("x86sim-win-cow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let fs_info = detect_volume_fs(&base);
        assert!(!fs_info.fs_name.is_empty(), "volume filesystem name should resolve");
        assert!(fs_info.cluster_bytes >= 512);

        // Test 0-byte, small sub-cluster, and multi-cluster files (both ReFS CoW & NTFS CopyFileExW).
        for (name, len) in [("empty.bin", 0usize), ("small.bin", 137), ("multi.bin", 131_072 + 55)] {
            let src = base.join(format!("src-{name}"));
            let dst = base.join(format!("dst-{name}"));
            let payload: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
            std::fs::write(&src, &payload).unwrap();

            let method = clone_file_cow(&src, &dst).expect("clone_file_cow should succeed");
            if fs_info.supports_block_refcounting {
                assert_eq!(method, CloneMethod::RefsCow);
            } else {
                assert_eq!(method, CloneMethod::CopyFileExFallback);
            }
            assert_eq!(std::fs::read(&dst).unwrap(), payload);

            // Self-copy must be a safe no-op and never truncate the source file.
            clone_file_cow(&src, &src).expect("self-copy clone_file_cow must not truncate");
            assert_eq!(std::fs::read(&src).unwrap(), payload);

            // Mutating the clone must never mutate the source (true CoW / independent copy).
            if len > 0 {
                let mut mutated = payload.clone();
                mutated[0] ^= 0xFF;
                std::fs::write(&dst, &mutated).unwrap();
                assert_eq!(std::fs::read(&src).unwrap(), payload);
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn case_sensitive_dir_helper_enables_and_queries_via_ntsetinformationfile() {
        let dir = std::env::temp_dir().join(format!("x86sim-win-cs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        match enable_dir_case_sensitivity(&dir) {
            Ok(true) => {
                assert!(query_dir_case_sensitivity(&dir).unwrap());
                // Apple SDK case-collision check: `Signal.h` and `signal.h` coexist distinctly.
                std::fs::write(dir.join("Signal.h"), b"UPPER").unwrap();
                std::fs::write(dir.join("signal.h"), b"lower").unwrap();
                assert_eq!(std::fs::read(dir.join("Signal.h")).unwrap(), b"UPPER");
                assert_eq!(std::fs::read(dir.join("signal.h")).unwrap(), b"lower");
            }
            Ok(false) => {
                // Non-NTFS or unsupported policy (e.g. FAT32/older build): query stays safe.
                let _ = query_dir_case_sensitivity(&dir);
            }
            Err(_) => {
                // Some restricted Windows runner images disable NTFS case sensitivity when WSL optional feature isn't enabled;
                // helper must still return a clean std::io::Error rather than panicking.
                let _ = query_dir_case_sensitivity(&dir);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_archive_confined_rejects_self_ancestor_directory_loop() {
        let base = std::env::temp_dir().join(format!("x86sim-win-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        // `root/a/b/self_loop -> ..` targets ancestor `root/a` (canon_parent.starts_with(&canon_src)).
        let err1 = symlink_archive_confined(&root, Path::new(".."), &nested.join("self_loop"))
            .expect_err("must reject ancestor directory symlink loop");
        assert_eq!(err1.kind(), std::io::ErrorKind::InvalidInput);

        // `root/a/b/dot_loop -> .` targets `root/a/b` itself.
        let err2 = symlink_archive_confined(&root, Path::new("."), &nested.join("dot_loop"))
            .expect_err("must reject self directory symlink loop");
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&base);
    }
}
