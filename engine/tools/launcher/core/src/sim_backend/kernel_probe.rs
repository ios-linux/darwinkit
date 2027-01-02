//! Linux 6.12+ kernel capability probe (`PROCMAP_QUERY` + `PAGEMAP_SCAN`) for `sim_backend`.
//!
//! - On Linux (`#[cfg(target_os = "linux")]`), directly probes `/proc/self/maps` via
//!   `PROCMAP_QUERY` (`0xc068_6611`, Linux 6.11+) and `/proc/self/pagemap` via `PAGEMAP_SCAN`
//!   (`0xc060_6610`, Linux 6.7+), plus `/proc/filesystems` (`overlay`, `erofs`), THP, and page size
//!   (detecting `CONFIG_ARM64_16K_PAGES=y`).
//! - On Windows (`#[cfg(windows)]`), parses the guest kernel probe JSON emitted by
//!   `/usr/local/bin/darwinkit-kernel-probe` inside WSL2 or OpenVMM WHPX and enriches it with
//!   parsed semver (`is_6_12_plus`) and fast-path readiness flags.

use serde::{Deserialize, Serialize};

/// Linux 6.11+ `PROCMAP_QUERY` ioctl number: `_IOWR('f', 17, struct procmap_query)` (104 bytes).
pub const IOCTL_PROCMAP_QUERY: u64 = 0xc068_6611;
/// Linux 6.7+ `PAGEMAP_SCAN` ioctl number: `_IOWR('f', 16, struct pm_scan_arg)` (96 bytes).
pub const IOCTL_PAGEMAP_SCAN: u64 = 0xc060_6610;

/// Structured capabilities reported for the guest/host Linux kernel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelCapabilities {
    pub kernel: String,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub is_6_12_plus: bool,
    pub procmap_query: bool,
    pub pagemap_scan: bool,
    pub overlayfs: bool,
    pub erofs: bool,
    pub page_size_bytes: u32,
    pub arm64_16k_pages: bool,
    pub thp: String,
    pub fallback_ok: bool,
    pub note: String,
}

/// Parses the leading `MAJOR.MINOR[.PATCH]` numbers from a Linux kernel release string
/// (e.g. `"6.12.28-darwinkit"` -> `Some((6, 12, 28))`, `"6.6.87.2-microsoft-standard-WSL2"` -> `Some((6, 6, 87))`).
pub fn parse_kernel_release(release: &str) -> Option<(u32, u32, u32)> {
    let trimmed = release.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefix = trimmed.split(['-', '+', ' ']).next()?;
    let mut parts = prefix.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// Returns `true` when `release` is Linux `6.12.0` or newer.
pub fn is_at_least_6_12(release: &str) -> bool {
    parse_kernel_release(release)
        .is_some_and(|(maj, min, _)| maj > 6 || (maj == 6 && min >= 12))
}

/// Parses guest JSON emitted by `/usr/local/bin/darwinkit-kernel-probe` (WSL2 or OpenVMM)
/// into a normalized `KernelCapabilities` structure.
pub fn parse_probe_json(raw: &str) -> anyhow::Result<KernelCapabilities> {
    let v: serde_json::Value = serde_json::from_str(raw.trim())
        .map_err(|e| anyhow::anyhow!("invalid kernel-probe JSON: {e}"))?;
    let kernel = v
        .get("kernel")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let (major, minor, patch) = parse_kernel_release(&kernel).unwrap_or((0, 0, 0));
    let is_6_12_plus = major > 6 || (major == 6 && minor >= 12);
    let procmap_query = v
        .get("procmap_query")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let pagemap_scan = v
        .get("pagemap_scan")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let overlayfs = v
        .get("overlayfs")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let erofs = v.get("erofs").and_then(|x| x.as_bool()).unwrap_or(false);
    let page_size_bytes = v
        .get("page_size_bytes")
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .unwrap_or(4096);
    let arm64_16k_pages = v
        .get("arm64_16k_pages")
        .and_then(|x| x.as_bool())
        .unwrap_or(page_size_bytes == 16384);
    let thp = v
        .get("thp")
        .and_then(|x| x.as_str())
        .unwrap_or("unknown")
        .to_string();
    let fallback_ok = v
        .get("fallback_ok")
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    let note = v
        .get("note")
        .and_then(|x| x.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            if procmap_query && pagemap_scan {
                "Full 6.12+ kernel fast-path ioctls (PROCMAP_QUERY + PAGEMAP_SCAN) available."
                    .to_string()
            } else {
                "Stock kernel lacks optional 6.7+/6.11+ ioctls; built-in fallback path active."
                    .to_string()
            }
        });
    Ok(KernelCapabilities {
        kernel,
        major,
        minor,
        patch,
        is_6_12_plus,
        procmap_query,
        pagemap_scan,
        overlayfs,
        erofs,
        page_size_bytes,
        arm64_16k_pages,
        thp,
        fallback_ok,
        note,
    })
}

/// Computes page-aligned `(start, end)` virtual address bounds for `PAGEMAP_SCAN` probing,
/// safe on 4K x86_64, 16K ARM64 (`CONFIG_ARM64_16K_PAGES=y`), and 64K Linux kernels.
pub fn pagemap_scan_probe_range(page_size_bytes: u32) -> (u64, u64) {
    let ps = if page_size_bytes >= 4096 && page_size_bytes.is_power_of_two() {
        page_size_bytes as u64
    } else {
        65536
    };
    (ps, ps.saturating_mul(2))
}

/// Native Linux kernel capability probe directly invoking `PROCMAP_QUERY` and `PAGEMAP_SCAN`.
#[cfg(target_os = "linux")]
pub fn probe_local_kernel() -> KernelCapabilities {
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .unwrap_or_default()
        .trim()
        .to_string();
    let (major, minor, patch) = parse_kernel_release(&kernel).unwrap_or((0, 0, 0));
    let is_6_12_plus = major > 6 || (major == 6 && minor >= 12);

    let filesystems = std::fs::read_to_string("/proc/filesystems").unwrap_or_default();
    let overlayfs = filesystems.lines().any(|l| l.trim_end().ends_with("\toverlay") || l.trim() == "overlay");
    let erofs = filesystems.lines().any(|l| l.trim_end().ends_with("\terofs") || l.trim() == "erofs");
    let thp = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let raw_ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size_bytes = if raw_ps >= 4096 { raw_ps as u32 } else { 4096 };
    let arm64_16k_pages = cfg!(target_arch = "aarch64") && page_size_bytes == 16384;

    let procmap_query = probe_procmap_query_ioctl();
    let pagemap_scan = probe_pagemap_scan_ioctl(if raw_ps >= 4096 { page_size_bytes } else { 65536 });

    let note = if procmap_query && pagemap_scan {
        "Full 6.11+/6.12+ kernel fast-path ioctls (PROCMAP_QUERY + PAGEMAP_SCAN) available."
            .to_string()
    } else {
        "Kernel lacks optional 6.7+/6.11+ ioctls; x86sim uses its built-in fallback path cleanly."
            .to_string()
    };

    KernelCapabilities {
        kernel,
        major,
        minor,
        patch,
        is_6_12_plus,
        procmap_query,
        pagemap_scan,
        overlayfs,
        erofs,
        page_size_bytes,
        arm64_16k_pages,
        thp,
        fallback_ok: true,
        note,
    }
}

#[cfg(target_os = "linux")]
fn probe_procmap_query_ioctl() -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open("/proc/self/maps") else {
        return false;
    };
    // struct procmap_query is 104 bytes: size=104 (u64), query_flags=0x10 (COVERING_OR_NEXT_VMA), query_addr=0.
    let mut buf = [0u8; 104];
    buf[0..8].copy_from_slice(&104u64.to_le_bytes());
    buf[8..16].copy_from_slice(&0x10u64.to_le_bytes());
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), IOCTL_PROCMAP_QUERY as libc::Ioctl, buf.as_mut_ptr()) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    err == libc::ENOENT
}

#[cfg(target_os = "linux")]
fn probe_pagemap_scan_ioctl(page_size_bytes: u32) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::File::open("/proc/self/pagemap") else {
        return false;
    };
    let (start_addr, end_addr) = pagemap_scan_probe_range(page_size_bytes);
    let mut vec_out = [0u64; 6];
    let mut buf = [0u8; 96];
    let fields: [u64; 12] = [
        96,
        0,
        start_addr,
        end_addr,
        0,
        vec_out.as_mut_ptr() as u64,
        2,
        0,
        0,
        0x0c,
        0,
        0x0c,
    ];
    for (idx, val) in fields.iter().enumerate() {
        buf[idx * 8..(idx + 1) * 8].copy_from_slice(&val.to_le_bytes());
    }
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), IOCTL_PAGEMAP_SCAN as libc::Ioctl, buf.as_mut_ptr()) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    !matches!(err, libc::ENOTTY | libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_releases_and_6_12_threshold() {
        assert_eq!(parse_kernel_release("6.12.28-darwinkit"), Some((6, 12, 28)));
        assert_eq!(parse_kernel_release("6.6.87.2-microsoft-standard-WSL2"), Some((6, 6, 87)));
        assert_eq!(parse_kernel_release("6.11.0"), Some((6, 11, 0)));
        assert_eq!(parse_kernel_release("7.0-rc1"), Some((7, 0, 0)));
        assert_eq!(parse_kernel_release(""), None);

        assert!(is_at_least_6_12("6.12.0"));
        assert!(is_at_least_6_12("6.12.28-darwinkit"));
        assert!(is_at_least_6_12("6.18.1-wsl"));
        assert!(is_at_least_6_12("7.0.0"));
        assert!(!is_at_least_6_12("6.11.9"));
        assert!(!is_at_least_6_12("6.6.87.2-microsoft-standard-WSL2"));

        // Verify page-aligned PAGEMAP_SCAN ranges for 4K x86_64, 16K ARM64, and fallback 64K.
        assert_eq!(pagemap_scan_probe_range(4096), (0x1000, 0x2000));
        assert_eq!(pagemap_scan_probe_range(16384), (0x4000, 0x8000));
        assert_eq!(pagemap_scan_probe_range(0), (0x10000, 0x20000));
    }

    #[test]
    fn parses_guest_kernel_probe_json_for_6_12_and_stock_wsl2() {
        let raw_612 = r#"{"kernel":"6.12.28-darwinkit","overlayfs":true,"erofs":true,"pagemap_scan":true,"procmap_query":true,"page_size_bytes":16384,"thp":"[madvise]","fallback_ok":true}"#;
        let caps = parse_probe_json(raw_612).unwrap();
        assert!(caps.is_6_12_plus);
        assert_eq!((caps.major, caps.minor, caps.patch), (6, 12, 28));
        assert!(caps.procmap_query);
        assert!(caps.pagemap_scan);
        assert!(caps.overlayfs);
        assert!(caps.erofs);
        assert!(caps.arm64_16k_pages);

        let raw_66 = r#"{"kernel":"6.6.87.2-microsoft-standard-WSL2","overlayfs":true,"pagemap_scan":false,"procmap_query":false,"thp":"[madvise]","fallback_ok":true}"#;
        let caps66 = parse_probe_json(raw_66).unwrap();
        assert!(!caps66.is_6_12_plus);
        assert!(!caps66.procmap_query);
        assert!(!caps66.pagemap_scan);
        assert!(caps66.fallback_ok);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_linux_kernel_probe_returns_consistent_capabilities() {
        let caps = probe_local_kernel();
        assert!(!caps.kernel.is_empty());
        assert!(caps.major >= 5);
        assert!(caps.page_size_bytes >= 4096);
        assert!(caps.fallback_ok);
        if caps.is_6_12_plus {
            assert!(caps.procmap_query, "Linux 6.12+ should expose PROCMAP_QUERY");
            assert!(caps.pagemap_scan, "Linux 6.12+ should expose PAGEMAP_SCAN");
        }
    }
}
