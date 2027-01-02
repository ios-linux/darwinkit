//! Wave S Linux `DMA-BUF` zero-copy display export (`#[cfg(target_os = "linux")]`, `#135`).
//!
//! Probes `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`,
//! `VK_EXT_image_drm_format_modifier`, and `VK_EXT_queue_family_foreign`, negotiates the
//! optimal DRM format modifier with the display consumer (Wayland `zwp_linux_dmabuf_v1` or
//! X11 `DRI3`), and exports images via `metal2vulkan_runtime::Device::new_exported_surface`
//! (`ExportHandle::DmaBuf`) or `vkGetMemoryFdKHR`.
//!
//! When running on a software Vulkan ICD without DMA-BUF support (e.g. Mesa Lavapipe on CI),
//! falls back cleanly to a shrink-sealed Linux `memfd` (`MFD_CLOEXEC | MFD_ALLOW_SEALING`)
//! suitable for `wl_shm` / `MIT-SHM` zero-socket-copy presentation.

use ash::vk;
use metal2vulkan_runtime::{
    Device, ExportHandle, PlaneSpec, Surface, SurfaceForm, SurfaceSpec, TextureDescriptor,
};
use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR = 0`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Invalid / sentinel DRM format modifier (`DRM_FORMAT_MOD_INVALID`).
#[allow(dead_code)]
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// One DRM format modifier advertised by the Vulkan physical device for a given `VkFormat`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub struct DrmModifierInfo {
    pub modifier: u64,
    pub plane_count: u32,
    pub tiling_features: vk::FormatFeatureFlags,
}

impl std::fmt::Debug for DrmModifierInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmModifierInfo")
            .field("modifier", &format_args!("{:#x}", self.modifier))
            .field("plane_count", &self.plane_count)
            .field("tiling_features", &format_args!("{:#x}", self.tiling_features.as_raw()))
            .finish()
    }
}

/// Probed Linux DMA-BUF export capabilities on the active Vulkan physical device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmaBufCapabilities {
    pub has_external_memory_fd: bool,
    pub has_external_memory_dma_buf: bool,
    pub has_drm_format_modifier: bool,
    pub has_queue_family_foreign: bool,
    pub bgra8_modifiers: Vec<DrmModifierInfo>,
}

impl DmaBufCapabilities {
    /// True when the device can export DMA-BUF image memory fds.
    pub fn can_export_dmabuf(&self) -> bool {
        self.has_external_memory_fd && self.has_external_memory_dma_buf && self.has_queue_family_foreign
    }

    /// True when full modifier-negotiated zero-copy DMA-BUF image export is supported.
    #[allow(dead_code)]
    pub fn supports_modifiers(&self) -> bool {
        self.can_export_dmabuf() && self.has_drm_format_modifier && !self.bgra8_modifiers.is_empty()
    }

    /// Probes DMA-BUF extensions and supported DRM format modifiers for `B8G8R8A8_UNORM`.
    pub fn probe(instance: &ash::Instance, physical: vk::PhysicalDevice) -> Self {
        // SAFETY: `physical` belongs to `instance`.
        let exts = unsafe { instance.enumerate_device_extension_properties(physical) }
            .unwrap_or_default();
        let has_ext = |want: &CStr| {
            exts.iter()
                .any(|p| p.extension_name_as_c_str().is_ok_and(|n| n == want))
        };
        let has_external_memory_fd = has_ext(vk::KHR_EXTERNAL_MEMORY_FD_NAME);
        let has_external_memory_dma_buf = has_ext(vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME);
        let has_drm_format_modifier = has_ext(vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME);
        let has_queue_family_foreign = has_ext(vk::EXT_QUEUE_FAMILY_FOREIGN_NAME);

        let bgra8_modifiers = if has_drm_format_modifier {
            query_drm_modifiers(instance, physical, vk::Format::B8G8R8A8_UNORM)
        } else {
            Vec::new()
        };

        Self {
            has_external_memory_fd,
            has_external_memory_dma_buf,
            has_drm_format_modifier,
            has_queue_family_foreign,
            bgra8_modifiers,
        }
    }
}

/// Queries all `VkDrmFormatModifierPropertiesEXT` supported by `physical` for `format`.
pub fn query_drm_modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<DrmModifierInfo> {
    let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props2 = vk::FormatProperties2::default().push_next(&mut mod_list);
    // SAFETY: first call with null pointer reads `drm_format_modifier_count`.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut props2) };
    let count = mod_list.drm_format_modifier_count as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut raw_mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut mod_list =
        vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut raw_mods);
    let mut props2 = vk::FormatProperties2::default().push_next(&mut mod_list);
    // SAFETY: `raw_mods` stays alive and pinned for the duration of the Vulkan query.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut props2) };
    let actual = mod_list.drm_format_modifier_count as usize;
    let actual = actual.min(raw_mods.len());
    raw_mods[..actual]
        .iter()
        .map(|m| DrmModifierInfo {
            modifier: m.drm_format_modifier,
            plane_count: m.drm_format_modifier_plane_count,
            tiling_features: m.drm_format_modifier_tiling_features,
        })
        .collect()
}

/// Negotiates the highest-priority DRM format modifier supported by both the Vulkan driver
/// (`driver_mods`) and the display compositor (`consumer_prefs`, ordered most-preferred first),
/// requiring all `required_features` to be present on the chosen modifier.
/// Falls back to `DRM_FORMAT_MOD_LINEAR` if present and compatible, else `None`.
#[allow(dead_code)]
pub fn negotiate_modifier(
    driver_mods: &[DrmModifierInfo],
    consumer_prefs: &[u64],
    required_features: vk::FormatFeatureFlags,
) -> Option<DrmModifierInfo> {
    for &pref in consumer_prefs {
        if pref == DRM_FORMAT_MOD_INVALID {
            continue;
        }
        if let Some(&found) = driver_mods
            .iter()
            .find(|m| m.modifier == pref && m.tiling_features.contains(required_features))
        {
            return Some(found);
        }
    }
    driver_mods
        .iter()
        .copied()
        .find(|m| m.modifier == DRM_FORMAT_MOD_LINEAR && m.tiling_features.contains(required_features))
}

/// Plane layout metadata for an exported DMA-BUF or shm/memfd frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ExportedPlane {
    pub offset: u64,
    pub row_pitch: u64,
}

/// Wire descriptor sent alongside an `SCM_RIGHTS` fd (DMA-BUF or memfd fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ExportedFrameDescriptor {
    pub is_dmabuf: bool,
    pub in_place: bool,
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
    pub size: u64,
    pub planes: Vec<ExportedPlane>,
}

/// FourCC `XR24` (`DRM_FORMAT_XRGB8888`) / `AR24` (`DRM_FORMAT_ARGB8888`, BGRA8 in LE memory).
#[allow(dead_code)]
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

impl ExportedFrameDescriptor {
    /// Little-endian wire encoding for IPC transfer alongside an `SCM_RIGHTS` fd.
    #[allow(dead_code)]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(44 + self.planes.len() * 16);
        out.extend_from_slice(b"DKDB");
        out.extend_from_slice(&1u32.to_le_bytes());
        let flags = (u32::from(self.is_dmabuf)) | (u32::from(self.in_place) << 1);
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.drm_fourcc.to_le_bytes());
        out.extend_from_slice(&self.modifier.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&(self.planes.len() as u32).to_le_bytes());
        for p in &self.planes {
            out.extend_from_slice(&p.offset.to_le_bytes());
            out.extend_from_slice(&p.row_pitch.to_le_bytes());
        }
        out
    }

    #[allow(dead_code)]
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 44 || &bytes[0..4] != b"DKDB" {
            return Err("invalid DKDB frame descriptor".into());
        }
        let ver = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if ver != 1 {
            return Err(format!("unsupported DKDB version {ver}"));
        }
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let width = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let height = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let drm_fourcc = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let modifier = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let size = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let plane_count = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        if plane_count == 0 || plane_count > 4 || bytes.len() != 44 + plane_count * 16 {
            return Err(format!("invalid DKDB plane_count {plane_count}"));
        }
        let mut planes = Vec::with_capacity(plane_count);
        for i in 0..plane_count {
            let base = 44 + i * 16;
            let offset = u64::from_le_bytes(bytes[base..base + 8].try_into().unwrap());
            let row_pitch = u64::from_le_bytes(bytes[base + 8..base + 16].try_into().unwrap());
            planes.push(ExportedPlane { offset, row_pitch });
        }
        Ok(Self {
            is_dmabuf: (flags & 1) != 0,
            in_place: (flags & 2) != 0,
            width,
            height,
            drm_fourcc,
            modifier,
            size,
            planes,
        })
    }
}

/// Result of exporting a display surface: either a zero-copy GPU DMA-BUF or a clean Linux `memfd`
/// shm fallback (e.g. on Mesa Lavapipe).
#[allow(dead_code)]
pub enum DmaBufExportResult {
    DmaBuf {
        surface: Surface,
        fd: OwnedFd,
        descriptor: ExportedFrameDescriptor,
    },
    ShmFallback {
        fd: OwnedFd,
        descriptor: ExportedFrameDescriptor,
        reason: String,
    },
}

/// Allocates a shrink-sealed Linux `memfd` shm backing for `width x height` BGRA8 frames
/// (64-byte aligned stride, 4 KiB page-aligned size) when DMA-BUF export is unavailable.
#[allow(dead_code)]
pub fn allocate_shm_fallback(
    width: u32,
    height: u32,
    reason: impl Into<String>,
) -> Result<DmaBufExportResult, String> {
    if width == 0 || height == 0 {
        return Err("cannot allocate 0-sized shm fallback".into());
    }
    let min_stride = u64::from(width)
        .checked_mul(4)
        .ok_or_else(|| "shm stride overflow".to_string())?;
    let stride = min_stride
        .checked_add(63)
        .ok_or_else(|| "shm stride alignment overflow".to_string())?
        & !63;
    let raw_size = stride
        .checked_mul(u64::from(height))
        .ok_or_else(|| "shm size overflow".to_string())?;
    let page_size = raw_size
        .checked_add(4095)
        .ok_or_else(|| "shm page alignment overflow".to_string())?
        & !4095;
    let off_len = libc::off_t::try_from(page_size)
        .map_err(|_| format!("shm size {page_size} exceeds off_t"))?;

    // SAFETY: `memfd_create` with valid static NUL-terminated name and CLOEXEC|ALLOW_SEALING flags.
    let raw_fd = unsafe {
        libc::memfd_create(
            c"mtlvk-dmabuf-shm".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw_fd < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: we own `raw_fd`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: valid owned fd and positive size verified to fit in `off_t`.
    if unsafe { libc::ftruncate(fd.as_raw_fd(), off_len) } != 0 {
        return Err(format!("memfd ftruncate({page_size}): {}", std::io::Error::last_os_error()));
    }
    // Seal against shrinking so consumers mapping `page_size` bytes can never take SIGBUS.
    // SAFETY: valid sealable memfd.
    let _ = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) };

    let descriptor = ExportedFrameDescriptor {
        is_dmabuf: false,
        in_place: false,
        width,
        height,
        drm_fourcc: DRM_FORMAT_ARGB8888,
        modifier: DRM_FORMAT_MOD_LINEAR,
        size: page_size,
        planes: vec![ExportedPlane {
            offset: 0,
            row_pitch: stride,
        }],
    };
    Ok(DmaBufExportResult::ShmFallback {
        fd,
        descriptor,
        reason: reason.into(),
    })
}

/// Directly exports a `VkDeviceMemory` allocation as a `DMA_BUF_EXT` fd via `vkGetMemoryFdKHR`.
#[allow(dead_code)]
pub fn export_dmabuf_fd_via_vk(
    instance: &ash::Instance,
    device: &ash::Device,
    memory: vk::DeviceMemory,
) -> Result<OwnedFd, String> {
    let ext = ash::khr::external_memory_fd::Device::new(instance, device);
    let info = vk::MemoryGetFdInfoKHR::default()
        .memory(memory)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    // SAFETY: `memory` is a valid exportable `VkDeviceMemory` owned by `device`.
    let raw_fd = unsafe { ext.get_memory_fd(&info) }
        .map_err(|e| format!("vkGetMemoryFdKHR(DMA_BUF_EXT): {e:?}"))?;
    if raw_fd < 0 {
        return Err("vkGetMemoryFdKHR returned negative fd".into());
    }
    // SAFETY: Vulkan transferred ownership of `raw_fd` to us.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

/// Attempts zero-copy Linux `DMA-BUF` image export via `Device::new_exported_surface` with
/// DRM format modifier negotiation, falling back cleanly to a sealed `memfd` shm buffer
/// whenever the device lacks DMA-BUF extensions (such as Mesa Lavapipe).
#[allow(dead_code)]
pub fn export_surface_or_fallback(
    device: &Device,
    desc: TextureDescriptor,
    preferred_modifiers: &[u64],
) -> Result<DmaBufExportResult, String> {
    let raw = device.raw();
    let caps = DmaBufCapabilities::probe(raw.instance, raw.physical_device);
    if !caps.can_export_dmabuf() {
        return allocate_shm_fallback(
            desc.width,
            desc.height,
            "Vulkan device does not expose VK_KHR_external_memory_fd + VK_EXT_external_memory_dma_buf + VK_EXT_queue_family_foreign",
        );
    }

    let required = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;
    let negotiated_mods: Vec<u64> = if caps.supports_modifiers() {
        match negotiate_modifier(&caps.bgra8_modifiers, preferred_modifiers, required) {
            Some(chosen) => vec![chosen.modifier],
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let planes = [PlaneSpec {
        descriptor: desc,
        index: None,
        rows_below: 0,
    }];
    let mut spec = SurfaceSpec::new(ExportHandle::DmaBuf, &planes);
    spec.pitch_multiple = 64;
    spec.modifiers = &negotiated_mods;

    match device.new_exported_surface(&spec) {
        Ok((surface, exported)) => {
            let descriptor = ExportedFrameDescriptor {
                is_dmabuf: true,
                in_place: matches!(exported.form, SurfaceForm::InPlace),
                width: desc.width,
                height: desc.height,
                drm_fourcc: DRM_FORMAT_ARGB8888,
                modifier: exported.modifier.unwrap_or(DRM_FORMAT_MOD_LINEAR),
                size: exported.export.size,
                planes: exported
                    .planes
                    .iter()
                    .map(|p| ExportedPlane {
                        offset: p.offset,
                        row_pitch: p.row_pitch,
                    })
                    .collect(),
            };
            Ok(DmaBufExportResult::DmaBuf {
                surface,
                fd: exported.export.handle,
                descriptor,
            })
        }
        Err(e) => allocate_shm_fallback(
            desc.width,
            desc.height,
            format!("new_exported_surface(DmaBuf) refused ({e}); using memfd shm fallback"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_negotiation_prefers_consumer_order_and_falls_back_to_linear() {
        let req = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_SRC;
        let mods = vec![
            DrmModifierInfo {
                modifier: DRM_FORMAT_MOD_LINEAR,
                plane_count: 1,
                tiling_features: req | vk::FormatFeatureFlags::COLOR_ATTACHMENT,
            },
            DrmModifierInfo {
                modifier: 0x0100_0000_0000_0001, // Intel X-tiled
                plane_count: 1,
                tiling_features: vk::FormatFeatureFlags::SAMPLED_IMAGE, // missing TRANSFER_SRC
            },
            DrmModifierInfo {
                modifier: 0x0100_0000_0000_0002, // Intel Y-tiled CCS
                plane_count: 2,
                tiling_features: req,
            },
        ];

        // Prefers first consumer modifier that meets required features (skips X-tiled lacking TRANSFER_SRC).
        let picked = negotiate_modifier(
            &mods,
            &[DRM_FORMAT_MOD_INVALID, 0x0100_0000_0000_0001, 0x0100_0000_0000_0002],
            req,
        )
        .unwrap();
        assert_eq!(picked.modifier, 0x0100_0000_0000_0002);
        assert_eq!(picked.plane_count, 2);

        // Unknown consumer modifiers fall back cleanly to DRM_FORMAT_MOD_LINEAR.
        let linear = negotiate_modifier(&mods, &[0x0200_0000_0000_9999], req).unwrap();
        assert_eq!(linear.modifier, DRM_FORMAT_MOD_LINEAR);

        // Empty driver modifier list yields None -> triggers memfd shm fallback.
        assert_eq!(negotiate_modifier(&[], &[DRM_FORMAT_MOD_LINEAR], req), None);
    }

    #[test]
    fn shm_fallback_creates_sealed_memfd_and_wire_descriptor_roundtrips() {
        let res = allocate_shm_fallback(393, 852, "lavapipe software ICD").unwrap();
        let DmaBufExportResult::ShmFallback {
            fd,
            descriptor,
            reason,
        } = res
        else {
            panic!("expected ShmFallback");
        };
        assert_eq!(reason, "lavapipe software ICD");
        assert!(!descriptor.is_dmabuf);
        assert_eq!(descriptor.width, 393);
        assert_eq!(descriptor.height, 852);
        assert_eq!(descriptor.planes.len(), 1);
        assert_eq!(descriptor.planes[0].row_pitch % 64, 0);
        assert!(descriptor.planes[0].row_pitch >= 393 * 4);
        assert_eq!(descriptor.size % 4096, 0);

        // Verify the OS memfd actually has the expected size and F_SEAL_SHRINK seal.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, 0);
        assert_eq!(st.st_size as u64, descriptor.size);
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        assert_ne!(seals & libc::F_SEAL_SHRINK, 0, "shm fallback memfd must be F_SEAL_SHRINK");

        // Verify DKDB wire metadata roundtrip.
        let wire = descriptor.encode();
        let decoded = ExportedFrameDescriptor::decode(&wire).unwrap();
        assert_eq!(decoded, descriptor);
    }
}
