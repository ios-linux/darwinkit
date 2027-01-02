//! DXGI Flip-Model / Direct-Present presenter (`win_dxgi.rs`) for `win_viewer.rs` (Wave Q / E10).
//!
//! Two-tier zero-dependency Win32 COM implementation (safe on `x86_64` & `aarch64` Windows):
//! 1. **Hardware Direct-Present (`DxgiDirectPresent`):** Imports a `VK_KHR_external_memory_win32`
//!    NT shared texture handle exported by `mtlvk.exe` via `ID3D11Device5::OpenSharedResource1`
//!    (`d3d11_1.h` slot 48) and blits GPU->GPU onto an `IDXGISwapChain1` (`DXGI_SWAP_EFFECT_FLIP_DISCARD`,
//!    `Present1` dirty-rect aware) with zero PCIe readback!
//! 2. **Automatic CI/Lavapipe Fallback (`DxgiSharedMemStaging`):** Backs the staging pixel surface
//!    with a Win32 `CreateFileMappingW` + `MapViewOfFile` shared section and uploads dirty rows
//!    via a D3D11 `D3D11_USAGE_DYNAMIC` / staging `ID3D11Texture2D` (automatically trying
//!    `D3D_DRIVER_TYPE_HARDWARE` then `D3D_DRIVER_TYPE_WARP`) into the DXGI flip-model swap chain.

use super::frm2::DirtyRect;
use super::socket_bridge::Guid;
use anyhow::{bail, Result};
use std::ffi::c_void;

const D3D_DRIVER_TYPE_HARDWARE: u32 = 1;
const D3D_DRIVER_TYPE_WARP: u32 = 5;
const D3D11_CREATE_DEVICE_BGRA_SUPPORT: u32 = 0x20;
const D3D11_SDK_VERSION: u32 = 7;

const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
const DXGI_USAGE_RENDER_TARGET_OUTPUT: u32 = 1 << (1 + 4);
const DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL: u32 = 3;
const DXGI_SWAP_EFFECT_FLIP_DISCARD: u32 = 4;
const DXGI_SCALING_STRETCH: u32 = 0;
const DXGI_ALPHA_MODE_IGNORE: u32 = 3;
const DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING: u32 = 0x0800;
const DXGI_PRESENT_ALLOW_TEARING: u32 = 0x0200;

const D3D11_USAGE_DYNAMIC: u32 = 2;
const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
const D3D11_CPU_ACCESS_WRITE: u32 = 0x10000;
const D3D11_MAP_WRITE_DISCARD: u32 = 4;

const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
const INVALID_HANDLE_VALUE: isize = -1;

// Verified Direct3D 11 / DXGI interface GUIDs.
const IID_ID3D11_DEVICE5: Guid = Guid {
    data1: 0x8ffd_e202,
    data2: 0xa0e7,
    data3: 0x45df,
    data4: [0x9e, 0x01, 0xe8, 0x37, 0x80, 0x1b, 0x5e, 0xa0],
};
const IID_ID3D11_DEVICE1: Guid = Guid {
    data1: 0xa04b_fb29,
    data2: 0x08ef,
    data3: 0x43d6,
    data4: [0xa4, 0x9c, 0xa9, 0xbd, 0xbd, 0xcb, 0xe6, 0x86],
};
const IID_ID3D11_TEXTURE2D: Guid = Guid {
    data1: 0x6f15_aaf2,
    data2: 0xd208,
    data3: 0x4e89,
    data4: [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c],
};
const IID_IDXGI_DEVICE: Guid = Guid {
    data1: 0x54ec_77fa,
    data2: 0x1377,
    data3: 0x44e6,
    data4: [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c],
};
const IID_IDXGI_FACTORY2: Guid = Guid {
    data1: 0x50c8_3a1c,
    data2: 0xe072,
    data3: 0x4c48,
    data4: [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0],
};

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct DxgiSwapChainDesc1 {
    width: u32,
    height: u32,
    format: u32,
    stereo: i32,
    sample_desc: DxgiSampleDesc,
    buffer_usage: u32,
    buffer_count: u32,
    scaling: u32,
    swap_effect: u32,
    alpha_mode: u32,
    flags: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct DxgiRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[allow(dead_code)]
#[repr(C)]
struct DxgiPresentParameters {
    dirty_rects_count: u32,
    p_dirty_rects: *const DxgiRect,
    p_scroll_rect: *const DxgiRect,
    p_scroll_offset: *const [i32; 2],
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d11Texture2dDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: u32,
    sample_desc: DxgiSampleDesc,
    usage: u32,
    bind_flags: u32,
    cpu_access_flags: u32,
    misc_flags: u32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct D3d11MappedSubresource {
    p_data: *mut u8,
    row_pitch: u32,
    depth_pitch: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    fn CreateFileMappingW(
        h_file: isize,
        lp_attrs: *const c_void,
        fl_protect: u32,
        dw_max_high: u32,
        dw_max_low: u32,
        lp_name: *const u16,
    ) -> isize;
    fn MapViewOfFile(
        h_mapping: isize,
        dw_access: u32,
        dw_off_high: u32,
        dw_off_low: u32,
        bytes: usize,
    ) -> *mut u8;
    fn UnmapViewOfFile(ptr: *const u8) -> i32;
    fn CloseHandle(h: isize) -> i32;
}

type D3d11CreateDeviceFn = unsafe extern "system" fn(
    p_adapter: *mut c_void,
    driver_type: u32,
    software: *mut c_void,
    flags: u32,
    p_feature_levels: *const u32,
    feature_levels: u32,
    sdk_version: u32,
    pp_device: *mut *mut c_void,
    p_feature_level: *mut u32,
    pp_immediate_context: *mut *mut c_void,
) -> i32;

#[inline]
unsafe fn vtable_fn(obj: *mut c_void, slot: usize) -> *const c_void {
    let vtbl = *(obj as *const *const *const c_void);
    *vtbl.add(slot)
}

#[inline]
unsafe fn com_query_interface(obj: *mut c_void, iid: &Guid) -> *mut c_void {
    let qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
        std::mem::transmute(vtable_fn(obj, 0));
    let mut out: *mut c_void = std::ptr::null_mut();
    if qi(obj, iid, &mut out) >= 0 {
        out
    } else {
        std::ptr::null_mut()
    }
}

#[inline]
unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let rel: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(vtable_fn(obj, 2));
        rel(obj);
    }
}

/// Active presentation backend selected by [`DxgiPresenter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DxgiPresentMode {
    /// Hardware GPU direct present (`VK_KHR_external_memory_win32` -> `ID3D11Device5::OpenSharedResource1`).
    DirectSharedHandle,
    /// `CreateFileMappingW` + D3D11 dynamic staging upload into DXGI Flip-Model swap chain (CI/Lavapipe).
    SharedMemStaging,
}

impl DxgiPresentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DxgiPresentMode::DirectSharedHandle => "dxgi-direct-present",
            DxgiPresentMode::SharedMemStaging => "dxgi-shmem-staging",
        }
    }
}

/// Host-side Win32 `CreateFileMappingW` shared-memory staging buffer used by CI/Lavapipe fallback.
pub struct SharedMemStagingBuffer {
    mapping: isize,
    ptr: *mut u8,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
}

impl SharedMemStagingBuffer {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let byte_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("staging buffer dimensions overflow"))?;
        anyhow::ensure!(byte_len > 0, "staging buffer must be non-empty");
        let high = ((byte_len as u64) >> 32) as u32;
        let low = (byte_len as u64 & 0xFFFF_FFFF) as u32;
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                high,
                low,
                std::ptr::null(),
            )
        };
        if mapping == 0 {
            bail!(
                "CreateFileMappingW failed for {}x{}: {}",
                width,
                height,
                std::io::Error::last_os_error()
            );
        }
        let ptr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, byte_len) };
        if ptr.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(mapping) };
            bail!("MapViewOfFile failed: {err}");
        }
        Ok(Self {
            mapping,
            ptr,
            width,
            height,
            byte_len,
        })
    }

    pub fn as_u32_mut(&mut self) -> &mut [u32] {
        // SAFETY: `MapViewOfFile` returns page-aligned memory of `byte_len == width * height * 4`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u32, self.byte_len / 4) }
    }

    pub fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.byte_len) }
    }
}

impl Drop for SharedMemStagingBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { UnmapViewOfFile(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
        if self.mapping != 0 {
            unsafe { CloseHandle(self.mapping) };
            self.mapping = 0;
        }
    }
}

/// DXGI 1.2 Flip-Model (`DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL` / `FLIP_DISCARD`) presenter supporting
/// both `ID3D11Device5::OpenSharedResource1` direct GPU present and `CreateFileMapping` + D3D11 staging upload.
pub struct DxgiPresenter {
    device: *mut c_void,
    device5: *mut c_void,
    context: *mut c_void,
    swap_chain: *mut c_void,
    staging_tex: *mut c_void,
    pub shared_mem: SharedMemStagingBuffer,
    pub width: u32,
    pub height: u32,
    pub is_hardware: bool,
    pub allow_tearing: bool,
    pub swap_effect: u32,
    pub first_present: bool,
    pub mode: DxgiPresentMode,
}

impl DxgiPresenter {
    /// Initializes a DXGI Flip-Model presenter attached to `hwnd` (`width x height`), trying
    /// hardware D3D11 first (enabling `ID3D11Device5::OpenSharedResource1`) and automatically
    /// falling back to D3D11 WARP + `CreateFileMappingW` staging upload on Lavapipe/headless CI.
    pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);

        let d3d11 = unsafe { LoadLibraryA(b"d3d11.dll\0".as_ptr()) };
        if d3d11.is_null() {
            bail!("d3d11.dll unavailable");
        }
        let create_ptr = unsafe { GetProcAddress(d3d11, b"D3D11CreateDevice\0".as_ptr()) };
        if create_ptr.is_null() {
            bail!("D3D11CreateDevice symbol missing");
        }
        let create_device: D3d11CreateDeviceFn = unsafe { std::mem::transmute(create_ptr) };

        let mut device: *mut c_void = std::ptr::null_mut();
        let mut context: *mut c_void = std::ptr::null_mut();
        let mut feat_level: u32 = 0;
        let mut is_hardware = true;

        let hr_hw = unsafe {
            create_device(
                std::ptr::null_mut(),
                D3D_DRIVER_TYPE_HARDWARE,
                std::ptr::null_mut(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                std::ptr::null(),
                0,
                D3D11_SDK_VERSION,
                &mut device,
                &mut feat_level,
                &mut context,
            )
        };
        if hr_hw < 0 || device.is_null() {
            is_hardware = false;
            let hr_warp = unsafe {
                create_device(
                    std::ptr::null_mut(),
                    D3D_DRIVER_TYPE_WARP,
                    std::ptr::null_mut(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    std::ptr::null(),
                    0,
                    D3D11_SDK_VERSION,
                    &mut device,
                    &mut feat_level,
                    &mut context,
                )
            };
            if hr_warp < 0 || device.is_null() {
                bail!("D3D11CreateDevice failed for both HARDWARE (0x{hr_hw:08x}) and WARP (0x{hr_warp:08x})");
            }
        }

        // Query ID3D11Device5 (fallback ID3D11Device1) for OpenSharedResource1 (vtable slot 48).
        let mut device5 = unsafe { com_query_interface(device, &IID_ID3D11_DEVICE5) };
        if device5.is_null() {
            device5 = unsafe { com_query_interface(device, &IID_ID3D11_DEVICE1) };
        }

        // Walk ID3D11Device -> IDXGIDevice -> IDXGIAdapter -> IDXGIFactory2.
        let dxgi_dev = unsafe { com_query_interface(device, &IID_IDXGI_DEVICE) };
        if dxgi_dev.is_null() {
            unsafe {
                com_release(device5);
                com_release(context);
                com_release(device);
            }
            bail!("QueryInterface(IDXGIDevice) failed");
        }
        let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(vtable_fn(dxgi_dev, 7)) };
        let mut adapter: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { get_adapter(dxgi_dev, &mut adapter) };
        unsafe { com_release(dxgi_dev) };
        if hr < 0 || adapter.is_null() {
            unsafe {
                com_release(device5);
                com_release(context);
                com_release(device);
            }
            bail!("IDXGIDevice::GetAdapter failed: hr=0x{hr:08x}");
        }
        let get_parent: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
            unsafe { std::mem::transmute(vtable_fn(adapter, 6)) };
        let mut factory2: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { get_parent(adapter, &IID_IDXGI_FACTORY2, &mut factory2) };
        unsafe { com_release(adapter) };
        if hr < 0 || factory2.is_null() {
            unsafe {
                com_release(device5);
                com_release(context);
                com_release(device);
            }
            bail!("IDXGIAdapter::GetParent(IDXGIFactory2) failed: hr=0x{hr:08x}");
        }

        // Create DXGI Flip-Model swap chain (vtable slot 15: CreateSwapChainForHwnd).
        let create_sc: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            isize,
            *const DxgiSwapChainDesc1,
            *const c_void,
            *mut c_void,
            *mut *mut c_void,
        ) -> i32 = unsafe { std::mem::transmute(vtable_fn(factory2, 15)) };

        let mut allow_tearing = is_hardware;
        let mut swap_effect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
        let mut desc = DxgiSwapChainDesc1 {
            width,
            height,
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            stereo: 0,
            sample_desc: DxgiSampleDesc {
                count: 1,
                quality: 0,
            },
            buffer_usage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            buffer_count: 2,
            scaling: DXGI_SCALING_STRETCH,
            swap_effect,
            alpha_mode: DXGI_ALPHA_MODE_IGNORE,
            flags: if allow_tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
            } else {
                0
            },
        };
        let mut swap_chain: *mut c_void = std::ptr::null_mut();
        let mut hr = unsafe {
            create_sc(
                factory2,
                device,
                hwnd,
                &desc,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut swap_chain,
            )
        };
        if hr < 0 && allow_tearing {
            allow_tearing = false;
            desc.flags = 0;
            hr = unsafe {
                create_sc(
                    factory2,
                    device,
                    hwnd,
                    &desc,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    &mut swap_chain,
                )
            };
        }
        if hr < 0 {
            swap_effect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
            desc.swap_effect = swap_effect;
            hr = unsafe {
                create_sc(
                    factory2,
                    device,
                    hwnd,
                    &desc,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    &mut swap_chain,
                )
            };
        }
        unsafe { com_release(factory2) };
        if hr < 0 || swap_chain.is_null() {
            unsafe {
                com_release(device5);
                com_release(context);
                com_release(device);
            }
            bail!("IDXGIFactory2::CreateSwapChainForHwnd(FLIP) failed: hr=0x{hr:08x}");
        }

        let staging_tex = match Self::create_dynamic_texture(device, width, height) {
            Ok(t) => t,
            Err(e) => {
                unsafe {
                    com_release(swap_chain);
                    com_release(device5);
                    com_release(context);
                    com_release(device);
                }
                return Err(e);
            }
        };
        let shared_mem = match SharedMemStagingBuffer::new(width, height) {
            Ok(m) => m,
            Err(e) => {
                unsafe {
                    com_release(staging_tex);
                    com_release(swap_chain);
                    com_release(device5);
                    com_release(context);
                    com_release(device);
                }
                return Err(e);
            }
        };

        Ok(Self {
            device,
            device5,
            context,
            swap_chain,
            staging_tex,
            shared_mem,
            width,
            height,
            is_hardware,
            allow_tearing,
            swap_effect,
            first_present: true,
            mode: DxgiPresentMode::SharedMemStaging,
        })
    }

    fn create_dynamic_texture(device: *mut c_void, width: u32, height: u32) -> Result<*mut c_void> {
        // ID3D11Device::CreateTexture2D (vtable slot 5)
        let create_tex: unsafe extern "system" fn(
            *mut c_void,
            *const D3d11Texture2dDesc,
            *const c_void,
            *mut *mut c_void,
        ) -> i32 = unsafe { std::mem::transmute(vtable_fn(device, 5)) };
        let desc = D3d11Texture2dDesc {
            width,
            height,
            mip_levels: 1,
            array_size: 1,
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            sample_desc: DxgiSampleDesc {
                count: 1,
                quality: 0,
            },
            usage: D3D11_USAGE_DYNAMIC,
            bind_flags: D3D11_BIND_SHADER_RESOURCE,
            cpu_access_flags: D3D11_CPU_ACCESS_WRITE,
            misc_flags: 0,
        };
        let mut tex: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { create_tex(device, &desc, std::ptr::null(), &mut tex) };
        if hr < 0 || tex.is_null() {
            bail!("ID3D11Device::CreateTexture2D(DYNAMIC) failed: hr=0x{hr:08x}");
        }
        Ok(tex)
    }

    /// Resizes the DXGI swap chain, dynamic staging texture, and `CreateFileMapping` backing.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return Ok(());
        }
        // IDXGISwapChain::ResizeBuffers (vtable slot 13)
        let resize_buffers: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 =
            unsafe { std::mem::transmute(vtable_fn(self.swap_chain, 13)) };
        let flags = if self.allow_tearing {
            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
        } else {
            0
        };
        let hr = unsafe {
            resize_buffers(
                self.swap_chain,
                0,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                flags,
            )
        };
        if hr < 0 {
            bail!("IDXGISwapChain::ResizeBuffers({width}x{height}) failed: hr=0x{hr:08x}");
        }
        // Swap chain buffers were resized: DXGI Flip-Model mandates dirty_rects_count == 0 on next Present1.
        self.first_present = true;
        let new_tex = Self::create_dynamic_texture(self.device, width, height)?;
        let new_shmem = match SharedMemStagingBuffer::new(width, height) {
            Ok(m) => m,
            Err(e) => {
                unsafe { com_release(new_tex) };
                return Err(e);
            }
        };
        unsafe { com_release(self.staging_tex) };
        self.staging_tex = new_tex;
        self.shared_mem = new_shmem;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Direct-Present path (`VK_KHR_external_memory_win32` NT handle -> `ID3D11Device5::OpenSharedResource1`
    /// -> `CopyResource` onto backbuffer -> `IDXGISwapChain1::Present1`). Returns `Ok(true)` on
    /// zero-copy GPU present, or `Err` so the caller cleanly falls back to `present_shared_mem`.
    pub fn present_shared_nt_handle(
        &mut self,
        nt_handle: isize,
        dirty_rects: Option<&[DirtyRect]>,
    ) -> Result<()> {
        if !self.is_hardware || self.device5.is_null() || nt_handle == 0 || nt_handle == -1 {
            bail!("hardware ID3D11Device5 Direct-Present unavailable");
        }
        // ID3D11Device1/5::OpenSharedResource1 (vtable slot 48)
        let open_shared1: unsafe extern "system" fn(
            *mut c_void,
            isize,
            *const Guid,
            *mut *mut c_void,
        ) -> i32 = unsafe { std::mem::transmute(vtable_fn(self.device5, 48)) };
        let mut shared_tex: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            open_shared1(
                self.device5,
                nt_handle,
                &IID_ID3D11_TEXTURE2D,
                &mut shared_tex,
            )
        };
        if hr < 0 || shared_tex.is_null() {
            bail!("ID3D11Device5::OpenSharedResource1 failed: hr=0x{hr:08x}");
        }

        // Verify shared texture dimensions & format via ID3D11Texture2D::GetDesc (vtable slot 10).
        // CopyResource requires identical dimensions and compatible BGRA format; when the window
        // has been resized to a different aspect/size, return an explicit error so win_viewer
        // cleanly scales through its AVX2 bilinear scaler rather than silently dropping the frame.
        let get_desc: unsafe extern "system" fn(*mut c_void, *mut D3d11Texture2dDesc) =
            unsafe { std::mem::transmute(vtable_fn(shared_tex, 10)) };
        let mut tex_desc = D3d11Texture2dDesc {
            width: 0,
            height: 0,
            mip_levels: 0,
            array_size: 0,
            format: 0,
            sample_desc: DxgiSampleDesc {
                count: 0,
                quality: 0,
            },
            usage: 0,
            bind_flags: 0,
            cpu_access_flags: 0,
            misc_flags: 0,
        };
        unsafe { get_desc(shared_tex, &mut tex_desc) };
        if tex_desc.width != self.width
            || tex_desc.height != self.height
            || tex_desc.format != DXGI_FORMAT_B8G8R8A8_UNORM
        {
            unsafe { com_release(shared_tex) };
            bail!(
                "shared NT texture {}x{} (fmt={}) does not match backbuffer {}x{}; falling back to scaled staging present",
                tex_desc.width,
                tex_desc.height,
                tex_desc.format,
                self.width,
                self.height
            );
        }

        let res = self.copy_tex_and_present(shared_tex, dirty_rects);
        unsafe { com_release(shared_tex) };
        if res.is_ok() {
            self.mode = DxgiPresentMode::DirectSharedHandle;
        }
        res
    }

    /// Uploads pixels from `self.shared_mem` (`CreateFileMappingW`) into `staging_tex`, copies to
    /// the DXGI Flip-Model backbuffer, and presents via `IDXGISwapChain1::Present1` (dirty-rect aware).
    pub fn present_shared_mem(&mut self, dirty_rects: Option<&[DirtyRect]>) -> Result<()> {
        unsafe {
            // ID3D11DeviceContext::Map (vtable slot 14) & Unmap (vtable slot 15)
            let map_fn: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                u32,
                u32,
                u32,
                *mut D3d11MappedSubresource,
            ) -> i32 = std::mem::transmute(vtable_fn(self.context, 14));
            let unmap_fn: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
                std::mem::transmute(vtable_fn(self.context, 15));

            let mut mapped = D3d11MappedSubresource::default();
            let hr = map_fn(
                self.context,
                self.staging_tex,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                &mut mapped,
            );
            if hr < 0 || mapped.p_data.is_null() {
                bail!("ID3D11DeviceContext::Map(staging_tex) failed: hr=0x{hr:08x}");
            }
            let src_bytes = self.shared_mem.as_bytes();
            let src_stride = (self.width as usize) * 4;
            let dst_stride = mapped.row_pitch as usize;
            if dst_stride == src_stride {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), mapped.p_data, src_bytes.len());
            } else {
                let copy_w = src_stride.min(dst_stride);
                for y in 0..(self.height as usize) {
                    std::ptr::copy_nonoverlapping(
                        src_bytes.as_ptr().add(y * src_stride),
                        mapped.p_data.add(y * dst_stride),
                        copy_w,
                    );
                }
            }
            unmap_fn(self.context, self.staging_tex, 0);
        }
        self.mode = DxgiPresentMode::SharedMemStaging;
        self.copy_tex_and_present(self.staging_tex, dirty_rects)
    }

    fn copy_tex_and_present(
        &mut self,
        src_tex: *mut c_void,
        dirty_rects: Option<&[DirtyRect]>,
    ) -> Result<()> {
        unsafe {
            // IDXGISwapChain::GetBuffer (vtable slot 9)
            let get_buffer: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *const Guid,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(vtable_fn(self.swap_chain, 9));
            let mut back_buf: *mut c_void = std::ptr::null_mut();
            let hr = get_buffer(self.swap_chain, 0, &IID_ID3D11_TEXTURE2D, &mut back_buf);
            if hr < 0 || back_buf.is_null() {
                bail!("IDXGISwapChain::GetBuffer(0) failed: hr=0x{hr:08x}");
            }

            // Copy full coherent texture into backbuffer (GPU VRAM blit guarantees zero stale
            // frame artifacts across rotating flip-model buffers), then supply dirty rects to
            // IDXGISwapChain1::Present1 (supported natively under DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL).
            let copy_res: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(vtable_fn(self.context, 47));
            copy_res(self.context, back_buf, src_tex);
            com_release(back_buf);

            // IDXGISwapChain1::Present1 (vtable slot 22).
            // DXGI Flip-Model requires dirty_rects_count == 0 on the very first present after
            // swap-chain creation or ResizeBuffers.
            let present1: unsafe extern "system" fn(
                *mut c_void,
                u32,
                u32,
                *const DxgiPresentParameters,
            ) -> i32 = std::mem::transmute(vtable_fn(self.swap_chain, 22));
            let dxgi_rects: Vec<DxgiRect> = if !self.first_present
                && self.swap_effect == DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL
            {
                dirty_rects
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|r| {
                        let l = r.x.min(self.width) as i32;
                        let t = r.y.min(self.height) as i32;
                        let ri = r.x.saturating_add(r.w).min(self.width) as i32;
                        let bo = r.y.saturating_add(r.h).min(self.height) as i32;
                        (ri > l && bo > t).then_some(DxgiRect {
                            left: l,
                            top: t,
                            right: ri,
                            bottom: bo,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let params = DxgiPresentParameters {
                dirty_rects_count: dxgi_rects.len() as u32,
                p_dirty_rects: if dxgi_rects.is_empty() {
                    std::ptr::null()
                } else {
                    dxgi_rects.as_ptr()
                },
                p_scroll_rect: std::ptr::null(),
                p_scroll_offset: std::ptr::null(),
            };
            let present_flags = if self.allow_tearing && dxgi_rects.is_empty() {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                0
            };
            let hr = present1(self.swap_chain, 0, present_flags, &params);
            if hr < 0 {
                // Fallback to plain IDXGISwapChain::Present (vtable slot 8) on drivers rejecting dirty rects.
                let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 =
                    std::mem::transmute(vtable_fn(self.swap_chain, 8));
                let hr2 = present(self.swap_chain, 0, 0);
                if hr2 < 0 {
                    bail!("IDXGISwapChain1::Present1 (0x{hr:08x}) & Present (0x{hr2:08x}) failed");
                }
            }
            self.first_present = false;
        }
        Ok(())
    }
}

impl Drop for DxgiPresenter {
    fn drop(&mut self) {
        unsafe {
            com_release(self.staging_tex);
            com_release(self.swap_chain);
            com_release(self.context);
            com_release(self.device5);
            com_release(self.device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_mem_staging_buffer_allocates_and_writes_bgra_pixels() {
        let mut buf = SharedMemStagingBuffer::new(64, 32).expect("CreateFileMappingW staging buffer");
        assert_eq!(buf.byte_len, 64 * 32 * 4);
        let px = u32::from_le_bytes([0x11, 0x22, 0x33, 0xFF]);
        buf.as_u32_mut().fill(px);
        assert_eq!(&buf.as_bytes()[0..4], &[0x11, 0x22, 0x33, 0xFF]);
        assert_eq!(
            &buf.as_bytes()[buf.byte_len - 4..buf.byte_len],
            &[0x11, 0x22, 0x33, 0xFF]
        );
    }

    #[test]
    fn d3d11_device1_guid_matches_windows_sdk_d3d11_1_h() {
        assert_eq!(
            IID_ID3D11_DEVICE1.to_braced_string(),
            "{a04bfb29-08ef-43d6-a49c-a9bdbdcbe686}"
        );
        assert_eq!(
            IID_ID3D11_DEVICE5.to_braced_string(),
            "{8ffde202-a0e7-45df-9e01-e837801b5ea0}"
        );
    }
}
