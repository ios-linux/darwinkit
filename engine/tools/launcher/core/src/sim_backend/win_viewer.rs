//! Native Windows 60/120 FPS Desktop Viewer (`darwinkit view` / `x86sim view`, Wave Q / E10).
//!
//! Capabilities:
//! - **`FRM2` dirty-rect & `FRM1` full-frame receiver + partial-rect blitter** (`frm2.rs`):
//!   backward compatible with `FRM1`, saving >85% wire bandwidth on 10% screen damage.
//! - **Runtime-detected AVX2 BGRA bilinear scaler** (`frm2.rs`): 8-pixel SIMD on x86_64 with
//!   bit-exact scalar fallback on ARM64 (`aarch64-pc-windows-msvc`) and non-AVX2 CPUs.
//! - **DXGI Flip-Model / Direct-Present (`win_dxgi.rs`):** `VK_KHR_external_memory_win32` +
//!   `ID3D11Device5::OpenSharedResource1` on HW GPUs, automatic `CreateFileMapping` + D3D11
//!   staging upload fallback on Lavapipe/CI, and GDI `CreateDIBSection` safety fallback.
//! - **WASAPI audio bridge (`win_audio.rs`), bidirectional Win32 Clipboard (`WM_CLIPBOARDUPDATE`),
//!   `WM_DROPFILES` drag-and-drop (`.ipa`/`.app`/media/`.gpx`), `WM_POINTER*` multi-touch/pen,
//!   Per-Monitor V2 DPI (`SetProcessDpiAwarenessContext` + `WM_DPICHANGED`), dark titlebar,
//!   and Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) lifecycle binding.**

use super::frm2::{self, dirty_dest_row_ranges, render_frame_to_dib_ex, DirtyRect};
use super::win_audio;
use super::win_dxgi::DxgiPresenter;
use super::win_job::WinJobObject;
use super::wsl2;
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// Win32 constants
const CS_HREDRAW: u32 = 0x0002;
const CS_VREDRAW: u32 = 0x0001;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const SW_SHOW: i32 = 5;
const GWLP_USERDATA: i32 = -21;
const SPI_GETWORKAREA: u32 = 0x0030;
const IDC_ARROW: usize = 32512;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

const WM_DESTROY: u32 = 0x0002;
const WM_SIZE: u32 = 0x0005;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_NCDESTROY: u32 = 0x0082;
const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_TIMER: u32 = 0x0113;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_CAPTURECHANGED: u32 = 0x0215;
const WM_DROPFILES: u32 = 0x0233;
const WM_POINTERUPDATE: u32 = 0x0245;
const WM_POINTERDOWN: u32 = 0x0246;
const WM_POINTERUP: u32 = 0x0247;
const WM_DPICHANGED: u32 = 0x02E0;
const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const WM_APP_STREAM_EOF: u32 = 0x8001;

const PT_TOUCH: u32 = 2;
const PT_PEN: u32 = 3;

const TIMER_FPS_ID: usize = 1;
const TIMER_BENCH_ID: usize = 2;

const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const SRCCOPY: u32 = 0x00CC_0020;
const COLORONCOLOR: i32 = 3;
const HGDI_ERROR: isize = -1;

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PointerInfo {
    pointer_type: u32,
    pointer_id: u32,
    frame_id: u32,
    pointer_flags: u32,
    source_device: isize,
    hwnd_target: isize,
    pt_pixel_location: Point,
    pt_himetric_location: Point,
    pt_pixel_location_raw: Point,
    pt_himetric_location_raw: Point,
    dw_time: u32,
    history_count: u32,
    input_data: i32,
    dw_key_states: u32,
    performance_count: u64,
    button_change_type: i32,
}

#[allow(dead_code)]
#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: isize,
}

#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
}

#[allow(dead_code)]
#[repr(C)]
struct PaintStruct {
    hdc: isize,
    f_erase: i32,
    rc_paint: Rect,
    f_restore: i32,
    f_inc_update: i32,
    rgb_reserved: [u8; 32],
}

#[allow(dead_code)]
#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 1],
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> isize;
    fn LoadLibraryA(name: *const u8) -> *mut std::ffi::c_void;
    fn GetProcAddress(module: *mut std::ffi::c_void, proc_name: *const u8) -> *mut std::ffi::c_void;
}

#[link(name = "user32")]
extern "system" {
    fn SetProcessDPIAware() -> i32;
    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *mut std::ffi::c_void,
    ) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
    fn UpdateWindow(hwnd: isize) -> i32;
    fn SetWindowTextW(hwnd: isize, text: *const u16) -> i32;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(exit_code: i32);
    fn BeginPaint(hwnd: isize, paint: *mut PaintStruct) -> isize;
    fn EndPaint(hwnd: isize, paint: *const PaintStruct) -> i32;
    fn InvalidateRect(hwnd: isize, rect: *const Rect, erase: i32) -> i32;
    fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;
    fn AdjustWindowRectEx(rect: *mut Rect, style: u32, menu: i32, ex_style: u32) -> i32;
    fn SystemParametersInfoW(
        action: u32,
        ui_param: u32,
        pv_param: *mut Rect,
        win_ini: u32,
    ) -> i32;
    fn LoadCursorW(instance: isize, cursor_name: *const u16) -> isize;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    fn SetTimer(hwnd: isize, id: usize, elapse_ms: u32, proc: isize) -> usize;
    fn KillTimer(hwnd: isize, id: usize) -> i32;
    fn FillRect(hdc: isize, rect: *const Rect, brush: isize) -> i32;
    fn ScreenToClient(hwnd: isize, pt: *mut Point) -> i32;
    fn GetKeyState(vkey: i32) -> i16;
    fn AddClipboardFormatListener(hwnd: isize) -> i32;
    fn RemoveClipboardFormatListener(hwnd: isize) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn DragAcceptFiles(hwnd: isize, f_accept: i32);
    fn DragQueryFileW(hdrop: usize, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
    fn DragFinish(hdrop: usize);
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateSolidBrush(color: u32) -> isize;
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn DeleteDC(hdc: isize) -> i32;
    fn CreateDIBSection(
        hdc: isize,
        pbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut u8,
        h_section: isize,
        offset: u32,
    ) -> isize;
    fn SelectObject(hdc: isize, h: isize) -> isize;
    fn DeleteObject(obj: isize) -> i32;
    fn SetStretchBltMode(hdc: isize, mode: i32) -> i32;
    fn BitBlt(
        hdc: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdc_src: isize,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> i32;
    fn StretchDIBits(
        hdc: isize,
        x_dest: i32,
        y_dest: i32,
        dest_width: i32,
        dest_height: i32,
        x_src: i32,
        y_src: i32,
        src_width: i32,
        src_height: i32,
        bits: *const u8,
        bmi: *const BitmapInfo,
        usage: u32,
        rop: u32,
    ) -> i32;
}

/// Enables Per-Monitor V2 DPI awareness on Windows 10 1703+ (falling back to `SetProcessDPIAware`).
unsafe fn enable_per_monitor_v2_dpi() -> bool {
    let user32 = LoadLibraryA(b"user32.dll\0".as_ptr());
    if !user32.is_null() {
        let sym = GetProcAddress(user32, b"SetProcessDpiAwarenessContext\0".as_ptr());
        if !sym.is_null() {
            let f: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(sym);
            if f(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
                return true;
            }
        }
    }
    SetProcessDPIAware() != 0
}

/// Requests Windows 11/10 immersive dark titlebar via `dwmapi!DwmSetWindowAttribute`.
unsafe fn enable_dark_titlebar(hwnd: isize) {
    let dwm = LoadLibraryA(b"dwmapi.dll\0".as_ptr());
    if dwm.is_null() {
        return;
    }
    let sym = GetProcAddress(dwm, b"DwmSetWindowAttribute\0".as_ptr());
    if !sym.is_null() {
        let f: unsafe extern "system" fn(isize, u32, *const i32, u32) -> i32 =
            std::mem::transmute(sym);
        let dark: i32 = 1;
        let _ = f(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark, 4);
    }
}

/// Dynamically calls `user32!GetPointerInfo` for `WM_POINTER*` multi-touch & pen messages.
unsafe fn get_pointer_info(pointer_id: u32) -> Option<PointerInfo> {
    static FN: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let ptr = *FN.get_or_init(|| {
        let user32 = LoadLibraryA(b"user32.dll\0".as_ptr());
        if user32.is_null() {
            return None;
        }
        let sym = GetProcAddress(user32, b"GetPointerInfo\0".as_ptr());
        (!sym.is_null()).then_some(sym as usize)
    });
    let sym = ptr?;
    let f: unsafe extern "system" fn(u32, *mut PointerInfo) -> i32 = std::mem::transmute(sym);
    let mut info = PointerInfo::default();
    (f(pointer_id, &mut info) != 0).then_some(info)
}

fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Action mapped from a file dropped onto the simulator window via `WM_DROPFILES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropAction {
    InstallApp(PathBuf),
    AddMedia(PathBuf),
    SetLocationGpx(PathBuf),
    AddDocument(PathBuf),
}

/// Classifies a host file dropped onto the viewer window into the corresponding simulator action.
pub fn classify_drop_path(path: &Path) -> DropAction {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "ipa" | "app" => DropAction::InstallApp(path.to_path_buf()),
        "png" | "jpg" | "jpeg" | "gif" | "heic" | "webp" | "mp4" | "mov" => {
            DropAction::AddMedia(path.to_path_buf())
        }
        "gpx" => DropAction::SetLocationGpx(path.to_path_buf()),
        _ => DropAction::AddDocument(path.to_path_buf()),
    }
}

/// Multi-touch / pen gesture tracker translating concurrent `WM_POINTER*` contacts strictly into
/// HID commands accepted by `rawview.rs::apply_hid_command` (`touch down/move/up` and `wheel notch`),
/// guaranteeing finger 1 is cleanly released (`touch up`) before entering two-finger gestures so
/// primary touch state can never stick down.
#[derive(Default)]
pub struct MultiTouchTracker {
    contacts: HashMap<u32, (f32, f32)>,
    primary_id: Option<u32>,
    last_pinch_dist: Option<f32>,
    last_centroid: Option<(f32, f32)>,
}

impl MultiTouchTracker {
    pub fn on_down(&mut self, id: u32, nx: f32, ny: f32) -> Vec<String> {
        let mut cmds = Vec::new();
        self.contacts.insert(id, (nx, ny));
        if self.contacts.len() == 1 {
            self.primary_id = Some(id);
            self.last_pinch_dist = None;
            self.last_centroid = None;
            cmds.push(format!("touch down {nx:.5} {ny:.5}"));
        } else if self.contacts.len() == 2 {
            // Release any active single-finger touch so finger 1 never stays stuck down on iOS.
            if let Some(pid) = self.primary_id.take() {
                let (px, py) = self.contacts.get(&pid).copied().unwrap_or((nx, ny));
                cmds.push(format!("touch up {px:.5} {py:.5}"));
            }
            let pts: Vec<(f32, f32)> = self.contacts.values().copied().collect();
            let dist = ((pts[0].0 - pts[1].0).hypot(pts[0].1 - pts[1].1)).max(0.01);
            let cx = (pts[0].0 + pts[1].0) * 0.5;
            let cy = (pts[0].1 + pts[1].1) * 0.5;
            self.last_pinch_dist = Some(dist);
            self.last_centroid = Some((cx, cy));
        }
        cmds
    }

    pub fn on_update(&mut self, id: u32, nx: f32, ny: f32) -> Vec<String> {
        if !self.contacts.contains_key(&id) {
            return Vec::new();
        }
        self.contacts.insert(id, (nx, ny));
        if self.contacts.len() == 1 && self.primary_id == Some(id) {
            return vec![format!("touch move {nx:.5} {ny:.5}")];
        }
        if self.contacts.len() == 2 {
            let pts: Vec<(f32, f32)> = self.contacts.values().copied().collect();
            let cx = (pts[0].0 + pts[1].0) * 0.5;
            let cy = (pts[0].1 + pts[1].1) * 0.5;
            let dist = ((pts[0].0 - pts[1].0).hypot(pts[0].1 - pts[1].1)).max(0.01);
            let mut cmds = Vec::new();
            if let Some((pcx, pcy)) = self.last_centroid {
                let dx = (cx - pcx) * 18.0;
                let dy = (cy - pcy) * 18.0;
                if dx.abs() >= 0.08 || dy.abs() >= 0.08 {
                    self.last_centroid = Some((cx, cy));
                    cmds.push(format!("wheel notch {dx:.3} {dy:.3} {cx:.5} {cy:.5}"));
                }
            } else {
                self.last_centroid = Some((cx, cy));
            }
            if let Some(prev) = self.last_pinch_dist {
                let ratio = dist / prev;
                if (ratio - 1.0).abs() >= 0.03 {
                    self.last_pinch_dist = Some(dist);
                    if cmds.is_empty() {
                        let zoom_notches = ((ratio - 1.0) * 6.0).clamp(-3.0, 3.0);
                        cmds.push(format!(
                            "wheel notch 0.000 {zoom_notches:.3} {cx:.5} {cy:.5}"
                        ));
                    }
                }
            } else {
                self.last_pinch_dist = Some(dist);
            }
            return cmds;
        }
        Vec::new()
    }

    pub fn on_up(&mut self, id: u32, nx: f32, ny: f32) -> Vec<String> {
        let was_multi = self.contacts.len() >= 2;
        self.contacts.remove(&id);
        self.last_pinch_dist = None;
        self.last_centroid = None;
        if self.contacts.is_empty() {
            if self.primary_id.take().is_some() {
                return vec![format!("touch up {nx:.5} {ny:.5}")];
            }
            if was_multi {
                return vec!["wheel_end".to_string()];
            }
        } else if was_multi {
            return vec!["wheel_end".to_string()];
        }
        Vec::new()
    }
}

/// Computes the aspect-ratio-preserving destination rect `(dx, dy, dw, dh)` for a source frame
/// `(fw, fh)` inside client area `(cw, ch)`.
pub fn aspect_fit_rect(cw: i32, ch: i32, fw: u32, fh: u32) -> (i32, i32, i32, i32) {
    let cw = cw.max(1);
    let ch = ch.max(1);
    if fw == 0 || fh == 0 {
        return (0, 0, cw, ch);
    }
    let scale = (cw as f64 / fw as f64).min(ch as f64 / fh as f64);
    let dw = ((fw as f64 * scale).round() as i32).clamp(1, cw);
    let dh = ((fh as f64 * scale).round() as i32).clamp(1, ch);
    let dx = (cw - dw) / 2;
    let dy = (ch - dh) / 2;
    (dx, dy, dw, dh)
}

/// Maps client pixel `(mx, my)` into normalized `[0.0, 1.0]` screen coordinates inside the
/// aspect-fitted frame rect.
pub fn client_to_norm(mx: i32, my: i32, cw: i32, ch: i32, fw: u32, fh: u32) -> (f32, f32) {
    let (dx, dy, dw, dh) = aspect_fit_rect(cw, ch, fw, fh);
    let nx = ((mx - dx) as f32 / dw.max(1) as f32).clamp(0.0, 1.0);
    let ny = ((my - dy) as f32 / dh.max(1) as f32).clamp(0.0, 1.0);
    (nx, ny)
}

/// Maps a Win32 Virtual-Key code (`VK_*`) to its USB HID Keyboard page (0x07) usage ID.
pub fn vk_to_hid_usage(vk: u32) -> Option<u32> {
    match vk {
        0x41..=0x5A => Some(0x04 + (vk - 0x41)),
        0x31..=0x39 => Some(0x1E + (vk - 0x31)),
        0x30 => Some(0x27),
        0x0D => Some(0x28),
        0x1B => Some(0x29),
        0x08 => Some(0x2A),
        0x09 => Some(0x2B),
        0x20 => Some(0x2C),
        0xBD => Some(0x2D),
        0xBB => Some(0x2E),
        0xDB => Some(0x2F),
        0xDD => Some(0x30),
        0xDC => Some(0x31),
        0xBA => Some(0x33),
        0xDE => Some(0x34),
        0xC0 => Some(0x35),
        0xBC => Some(0x36),
        0xBE => Some(0x37),
        0xBF => Some(0x38),
        0x14 => Some(0x39),
        0x2E => Some(0x4C),
        0x27 => Some(0x4F),
        0x25 => Some(0x50),
        0x28 => Some(0x51),
        0x26 => Some(0x52),
        0x10 | 0xA0 => Some(0xE1),
        0xA1 => Some(0xE5),
        0x11 | 0xA2 => Some(0xE0),
        0xA3 => Some(0xE4),
        0x12 | 0xA4 => Some(0xE2),
        0xA5 => Some(0xE6),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct RawStreamOffer {
    proto: String,
    port: u16,
    addrs: Vec<String>,
    token: String,
    device: String,
    #[serde(default)]
    device_id: Option<String>,
    model: String,
    width: u32,
    height: u32,
    #[serde(default)]
    audio_tap_sock: Option<String>,
    #[serde(default)]
    shared_nt_handle: Option<u64>,
}

/// Resolves the guest `simaudio-tap.sock` path matching `instance.rs:212` (`state_dir = var/run-a64{sfx}`)
/// and `share/audio.rs:70` (`state_dir.join("simaudio-tap.sock")`).
pub fn resolve_audio_tap_sock(offer_sock: Option<&str>, device_id: Option<&str>) -> String {
    if let Some(explicit) = offer_sock.map(str::trim).filter(|s| !s.is_empty()) {
        return explicit.to_string();
    }
    let sfx = device_id
        .and_then(|id| id.strip_prefix("device-a64"))
        .unwrap_or("");
    format!("/var/lib/darwinkit/data/var/run-a64{sfx}/simaudio-tap.sock")
}

struct FrameSlot {
    w: u32,
    h: u32,
    seq: u64,
    bgra: Vec<u8>,
    /// `true` whenever a full frame or resize arrived and has NOT yet been consumed by `WM_PAINT`.
    /// While `true`, incoming incremental `FRM2` partial rects update `bgra` in place but NEVER
    /// downgrade the pending repaint from full-frame to partial-only.
    full_dirty: bool,
    /// Accumulated incremental `FRM2` dirty rects since the last `WM_PAINT` consumption
    /// (used only when `full_dirty == false`).
    dirty_rects: Vec<DirtyRect>,
    /// Optional `VK_KHR_external_memory_win32` NT handle for zero-copy Direct-Present on HW GPUs.
    shared_nt_handle: Option<isize>,
}

impl FrameSlot {
    /// Applies a newly received frame from `rx_thread` into the shared slot without ever
    /// downgrading an unconsumed full frame (`full_dirty == true`) to partial-rect-only state.
    fn push_frame(
        &mut self,
        width: u32,
        height: u32,
        canvas: &[u8],
        incoming_dirty: Option<&[DirtyRect]>,
    ) {
        let resized = self.w != width || self.h != height || self.bgra.len() != canvas.len();
        self.w = width;
        self.h = height;
        self.seq = self.seq.wrapping_add(1);
        match (incoming_dirty, resized) {
            (Some(rects), false) => {
                let stride = (width as usize) * 4;
                for r in rects {
                    let rx = (r.x as usize) * 4;
                    let rb = (r.w as usize) * 4;
                    for row in 0..(r.h as usize) {
                        let off = (r.y as usize + row) * stride + rx;
                        if off + rb <= canvas.len() {
                            self.bgra[off..off + rb].copy_from_slice(&canvas[off..off + rb]);
                        }
                    }
                }
                if !self.full_dirty {
                    if self.dirty_rects.len() + rects.len() <= frm2::MAX_FRM2_RECTS {
                        self.dirty_rects.extend_from_slice(rects);
                    } else {
                        self.full_dirty = true;
                        self.dirty_rects.clear();
                    }
                }
            }
            _ => {
                self.bgra.resize(canvas.len(), 0);
                self.bgra.copy_from_slice(canvas);
                self.full_dirty = true;
                self.dirty_rects.clear();
            }
        }
    }

    /// Consumes pending frame updates into the `WM_PAINT` double-buffer, returning `true` if a new
    /// sequence was handed off.
    fn consume_into_paint(
        &mut self,
        paint_bgra: &mut Vec<u8>,
        paint_w: &mut u32,
        paint_h: &mut u32,
        paint_seq: &mut u64,
        paint_dirty: &mut Option<Vec<DirtyRect>>,
        paint_shared_nt_handle: &mut Option<isize>,
    ) -> bool {
        if self.seq == *paint_seq
            || self.w == 0
            || self.h == 0
            || self.bgra.len() < (self.w as usize) * (self.h as usize) * 4
        {
            return false;
        }
        let size_changed = self.w != *paint_w || self.h != *paint_h;
        if !size_changed && !self.full_dirty && paint_bgra.len() == self.bgra.len() {
            let rects = std::mem::take(&mut self.dirty_rects);
            let stride = (self.w as usize) * 4;
            for r in &rects {
                let rx = (r.x as usize) * 4;
                let rb = (r.w as usize) * 4;
                for row in 0..(r.h as usize) {
                    let off = (r.y as usize + row) * stride + rx;
                    if off + rb <= self.bgra.len() {
                        paint_bgra[off..off + rb].copy_from_slice(&self.bgra[off..off + rb]);
                    }
                }
            }
            *paint_dirty = Some(rects);
        } else {
            paint_bgra.resize(self.bgra.len(), 0);
            paint_bgra.copy_from_slice(&self.bgra);
            *paint_dirty = None;
            self.full_dirty = false;
            self.dirty_rects.clear();
        }
        *paint_w = self.w;
        *paint_h = self.h;
        *paint_seq = self.seq;
        *paint_shared_nt_handle = self.shared_nt_handle;
        true
    }
}

struct BenchMetrics {
    gaps_ms: Vec<f64>,
    prev_t: Option<Instant>,
    total_bytes: u64,
    frm2_frames: u64,
}

const HID_QUEUE_CAP: usize = 256;
const HID_MOVE_MIN_INTERVAL: Duration = Duration::from_millis(8);

#[derive(Default)]
struct HidQueueState {
    events: VecDeque<String>,
    pending_move: Option<(f32, f32)>,
    closed: bool,
}

struct HidQueue {
    state: Mutex<HidQueueState>,
    cv: Condvar,
}

impl HidQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(HidQueueState::default()),
            cv: Condvar::new(),
        }
    }

    fn push_event(&self, line: String) {
        if let Ok(mut st) = self.state.lock() {
            if st.closed {
                return;
            }
            if line.starts_with("touch up") || line.starts_with("touch down") {
                st.pending_move = None;
            }
            if st.events.len() >= HID_QUEUE_CAP {
                st.events.pop_front();
            }
            st.events.push_back(line);
            self.cv.notify_one();
        }
    }

    fn push_move(&self, nx: f32, ny: f32) {
        if let Ok(mut st) = self.state.lock() {
            if st.closed {
                return;
            }
            st.pending_move = Some((nx, ny));
            self.cv.notify_one();
        }
    }

    fn close(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.closed = true;
            self.cv.notify_all();
        }
    }

    fn pop_next(&self, last_move: &mut Option<Instant>, min_move_interval: Duration) -> Option<String> {
        let mut st = self.state.lock().ok()?;
        loop {
            if let Some(ev) = st.events.pop_front() {
                return Some(ev);
            }
            if let Some((nx, ny)) = st.pending_move {
                let elapsed = last_move.map_or(min_move_interval, |t| t.elapsed());
                if elapsed >= min_move_interval || st.closed {
                    st.pending_move = None;
                    *last_move = Some(Instant::now());
                    return Some(format!("touch move {nx:.5} {ny:.5}"));
                }
                let wait = min_move_interval.saturating_sub(elapsed);
                let (guard, _) = self.cv.wait_timeout(st, wait).ok()?;
                st = guard;
                continue;
            }
            if st.closed {
                return None;
            }
            st = self.cv.wait(st).ok()?;
        }
    }
}

struct SharedViewer {
    frame: Mutex<FrameSlot>,
    metrics: Mutex<BenchMetrics>,
    bench_enabled: bool,
    frames_rx: AtomicU64,
    frames_painted: AtomicU64,
    hwnd: AtomicIsize,
    stop: AtomicBool,
    hid_queue: Arc<HidQueue>,
    hid_shutdown: Mutex<Option<TcpStream>>,
    device_name: String,
    title_prefix: String,
    transport_label: String,
    present_label: Mutex<String>,
    last_clipboard: Mutex<String>,
    fps_last_count: AtomicU64,
    fps_last_tick: Mutex<Instant>,
}

impl SharedViewer {
    fn send_hid(&self, line: &str) {
        self.hid_queue.push_event(line.to_string());
    }

    fn send_touch_move(&self, nx: f32, ny: f32) {
        self.hid_queue.push_move(nx, ny);
    }

    /// Asynchronously pushes host Windows clipboard text to guest simulator `pbcopy`.
    fn sync_host_clipboard_to_guest(self: &Arc<Self>, text: String) {
        if text.is_empty() || text.len() > 256 * 1024 {
            return;
        }
        if let Ok(mut last) = self.last_clipboard.lock() {
            if *last == text {
                return;
            }
            *last = text.clone();
        }
        let dev = self.device_name.clone();
        std::thread::spawn(move || {
            let Ok(wsl) = wsl2::find_wsl_exe() else {
                return;
            };
            let distro = wsl2::distro_name();
            if let Ok(mut child) = Command::new(&wsl)
                .args([
                    "-d",
                    &distro,
                    "-u",
                    "darwinkit",
                    "--",
                    "/usr/local/bin/x86sim",
                    "--phone",
                    &dev,
                    "pbcopy",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _job = WinJobObject::bind_child(&child);
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let _ = child.wait();
            }
        });
    }

    /// Asynchronously pulls guest simulator pasteboard into Windows `CF_UNICODETEXT` clipboard.
    fn sync_guest_clipboard_to_host(self: &Arc<Self>) {
        let shared = Arc::clone(self);
        std::thread::spawn(move || {
            let distro = wsl2::distro_name();
            if let Ok((0, out, _)) = wsl2::run_wsl_capture(
                &[
                    "-d",
                    &distro,
                    "-u",
                    "darwinkit",
                    "--",
                    "/usr/local/bin/x86sim",
                    "--phone",
                    &shared.device_name,
                    "pbpaste",
                ],
                Duration::from_secs(4),
            ) {
                if !out.is_empty() {
                    if let Ok(mut last) = shared.last_clipboard.lock() {
                        *last = out.clone();
                    }
                    let _ = crate::platform::win_desktop::clipboard_set(&out);
                }
            }
        });
    }

    /// Executes a classified `WM_DROPFILES` drop action off the UI thread.
    fn dispatch_dropped_files(self: &Arc<Self>, paths: Vec<PathBuf>) {
        let dev = self.device_name.clone();
        std::thread::spawn(move || {
            for p in paths {
                let guest_p = super::win_to_guest_path(&p.to_string_lossy());
                let args: Vec<String> = match classify_drop_path(&p) {
                    DropAction::InstallApp(_) => {
                        vec!["--phone".into(), dev.clone(), "install".into(), guest_p]
                    }
                    DropAction::AddMedia(_) => {
                        vec!["--phone".into(), dev.clone(), "addmedia".into(), guest_p]
                    }
                    DropAction::SetLocationGpx(_) => vec![
                        "--phone".into(),
                        dev.clone(),
                        "location".into(),
                        "gpx".into(),
                        guest_p,
                    ],
                    DropAction::AddDocument(_) => vec![
                        "--phone".into(),
                        dev.clone(),
                        "documents".into(),
                        "add".into(),
                        guest_p,
                    ],
                };
                let _ = wsl2::run_x86sim(&args);
            }
        });
    }
}

struct WndData {
    shared: Arc<SharedViewer>,
    bg_brush: isize,
    dxgi: Option<DxgiPresenter>,
    mem_dc: isize,
    mem_bmp: isize,
    mem_old_bmp: isize,
    mem_bits: *mut u8,
    mem_w: i32,
    mem_h: i32,
    paint_w: u32,
    paint_h: u32,
    paint_seq: u64,
    paint_bgra: Vec<u8>,
    paint_dirty: Option<Vec<DirtyRect>>,
    paint_shared_nt_handle: Option<isize>,
    rendered_seq: u64,
    rendered_w: i32,
    rendered_h: i32,
    dragging: bool,
    last_nx: f32,
    last_ny: f32,
    multitouch: MultiTouchTracker,
    pressed_keys: Vec<u32>,
    suppress_k_keyup: bool,
    clipboard_listening: bool,
    bench_active: bool,
}

impl WndData {
    unsafe fn ensure_backbuffer(&mut self, hdc: isize, cw: i32, ch: i32) -> isize {
        if self.mem_dc != 0
            && self.mem_bmp != 0
            && !self.mem_bits.is_null()
            && self.mem_w == cw
            && self.mem_h == ch
        {
            return self.mem_dc;
        }
        self.free_backbuffer();
        let dc = CreateCompatibleDC(hdc);
        if dc == 0 {
            return 0;
        }
        let bmi = BitmapInfo {
            bmi_header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: cw,
                bi_height: -ch,
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: BI_RGB,
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            bmi_colors: [0],
        };
        let mut bits: *mut u8 = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if bmp == 0 || bits.is_null() {
            if bmp != 0 {
                DeleteObject(bmp);
            }
            DeleteDC(dc);
            return 0;
        }
        let old = SelectObject(dc, bmp);
        if old == 0 || old == HGDI_ERROR {
            DeleteObject(bmp);
            DeleteDC(dc);
            return 0;
        }
        self.mem_dc = dc;
        self.mem_bmp = bmp;
        self.mem_old_bmp = old;
        self.mem_bits = bits;
        self.mem_w = cw;
        self.mem_h = ch;
        self.rendered_seq = 0;
        self.rendered_w = 0;
        self.rendered_h = 0;
        dc
    }

    unsafe fn free_backbuffer(&mut self) {
        if self.mem_dc != 0 {
            if self.mem_old_bmp != 0 {
                SelectObject(self.mem_dc, self.mem_old_bmp);
                self.mem_old_bmp = 0;
            }
            if self.mem_bmp != 0 {
                DeleteObject(self.mem_bmp);
                self.mem_bmp = 0;
            }
            DeleteDC(self.mem_dc);
            self.mem_dc = 0;
        }
        self.mem_bits = std::ptr::null_mut();
        self.mem_w = 0;
        self.mem_h = 0;
        self.rendered_seq = 0;
        self.rendered_w = 0;
        self.rendered_h = 0;
    }

    fn current_frame_dims(&self) -> (u32, u32) {
        if self.paint_w > 0 && self.paint_h > 0 {
            (self.paint_w, self.paint_h)
        } else {
            self.shared
                .frame
                .lock()
                .map(|s| (s.w, s.h))
                .unwrap_or((393, 852))
        }
    }
}

/// Converts source-space `FRM2` dirty rects into destination client-space `DirtyRect`s for DXGI `Present1`.
fn source_dirty_to_client_rects(
    cw: usize,
    fh: usize,
    dy: usize,
    dh: usize,
    dirty: &[DirtyRect],
) -> Vec<DirtyRect> {
    dirty_dest_row_ranges(fh, dh, dirty)
        .into_iter()
        .map(|(y0, y1)| DirtyRect {
            x: 0,
            y: (dy + y0) as u32,
            w: cw as u32,
            h: (y1 - y0) as u32,
        })
        .collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndData;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let data = &mut *ptr;

    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PaintStruct = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if hdc != 0 {
                let mut rc = Rect::default();
                GetClientRect(hwnd, &mut rc);
                let cw = (rc.right - rc.left).max(1);
                let ch = (rc.bottom - rc.top).max(1);

                // O(1) handoff from rx_thread -> paint buffer without holding mutex during scaling/present.
                if let Ok(mut slot) = data.shared.frame.lock() {
                    slot.consume_into_paint(
                        &mut data.paint_bgra,
                        &mut data.paint_w,
                        &mut data.paint_h,
                        &mut data.paint_seq,
                        &mut data.paint_dirty,
                        &mut data.paint_shared_nt_handle,
                    );
                }

                let has_frame = data.paint_w > 0
                    && data.paint_h > 0
                    && data.paint_bgra.len() >= (data.paint_w as usize) * (data.paint_h as usize) * 4;

                let mut presented_via_dxgi = false;
                if has_frame {
                    let (dx, dy, dw, dh) = aspect_fit_rect(cw, ch, data.paint_w, data.paint_h);
                    let need_full_render = data.rendered_seq == 0
                        || data.rendered_w != cw
                        || data.rendered_h != ch
                        || data.paint_dirty.is_none();

                    if let Some(dxgi) = data.dxgi.as_mut() {
                        if dxgi.resize(cw as u32, ch as u32).is_ok() {
                            // Tier 1: Hardware Direct-Present (`VK_KHR_external_memory_win32` -> `ID3D11Device5::OpenSharedResource1`)
                            if let Some(nt_handle) = data.paint_shared_nt_handle {
                                if dxgi.present_shared_nt_handle(nt_handle, None).is_ok() {
                                    presented_via_dxgi = true;
                                }
                            }
                            // Tier 2: `CreateFileMappingW` + D3D11 dynamic staging upload (CI/Lavapipe + HW fallback)
                            if !presented_via_dxgi {
                                let dirty_opt = if need_full_render {
                                    None
                                } else {
                                    data.paint_dirty.as_deref()
                                };
                                if data.rendered_seq != data.paint_seq
                                    || data.rendered_w != cw
                                    || data.rendered_h != ch
                                {
                                    render_frame_to_dib_ex(
                                        dxgi.shared_mem.as_u32_mut(),
                                        cw as usize,
                                        ch as usize,
                                        &data.paint_bgra,
                                        data.paint_w as usize,
                                        data.paint_h as usize,
                                        dx.max(0) as usize,
                                        dy.max(0) as usize,
                                        dw.max(0) as usize,
                                        dh.max(0) as usize,
                                        dirty_opt,
                                        false,
                                    );
                                    data.rendered_seq = data.paint_seq;
                                    data.rendered_w = cw;
                                    data.rendered_h = ch;
                                }
                                let client_dirty = dirty_opt.map(|r| {
                                    source_dirty_to_client_rects(
                                        cw as usize,
                                        data.paint_h as usize,
                                        dy.max(0) as usize,
                                        dh.max(0) as usize,
                                        r,
                                    )
                                });
                                if dxgi.present_shared_mem(client_dirty.as_deref()).is_ok() {
                                    presented_via_dxgi = true;
                                } else {
                                    data.rendered_seq = 0;
                                }
                            }
                            if presented_via_dxgi {
                                if let Ok(mut lbl) = data.shared.present_label.lock() {
                                    *lbl = dxgi.mode.as_str().to_string();
                                }
                            }
                        }
                    }

                    // Tier 3: GDI `CreateDIBSection` + AVX2 partial-rect blitter safety fallback.
                    // Recompute `gdi_need_full` AFTER DXGI fallback may have reset `rendered_seq = 0`
                    // so a fresh DIBSection always receives a complete full-frame render.
                    if !presented_via_dxgi {
                        let target_dc = {
                            let off = data.ensure_backbuffer(hdc, cw, ch);
                            if off != 0 { off } else { hdc }
                        };
                        if target_dc != hdc && !data.mem_bits.is_null() {
                            if data.rendered_seq != data.paint_seq
                                || data.rendered_w != cw
                                || data.rendered_h != ch
                            {
                                let gdi_need_full = data.rendered_seq == 0
                                    || data.rendered_w != cw
                                    || data.rendered_h != ch
                                    || data.paint_dirty.is_none();
                                let dirty_opt = if gdi_need_full {
                                    None
                                } else {
                                    data.paint_dirty.as_deref()
                                };
                                let dst = std::slice::from_raw_parts_mut(
                                    data.mem_bits as *mut u32,
                                    (cw as usize) * (ch as usize),
                                );
                                render_frame_to_dib_ex(
                                    dst,
                                    cw as usize,
                                    ch as usize,
                                    &data.paint_bgra,
                                    data.paint_w as usize,
                                    data.paint_h as usize,
                                    dx.max(0) as usize,
                                    dy.max(0) as usize,
                                    dw.max(0) as usize,
                                    dh.max(0) as usize,
                                    dirty_opt,
                                    false,
                                );
                                data.rendered_seq = data.paint_seq;
                                data.rendered_w = cw;
                                data.rendered_h = ch;
                            }
                            BitBlt(hdc, 0, 0, cw, ch, target_dc, 0, 0, SRCCOPY);
                        } else {
                            let bmi = BitmapInfo {
                                bmi_header: BitmapInfoHeader {
                                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                                    bi_width: data.paint_w as i32,
                                    bi_height: -(data.paint_h as i32),
                                    bi_planes: 1,
                                    bi_bit_count: 32,
                                    bi_compression: BI_RGB,
                                    bi_size_image: 0,
                                    bi_x_pels_per_meter: 0,
                                    bi_y_pels_per_meter: 0,
                                    bi_clr_used: 0,
                                    bi_clr_important: 0,
                                },
                                bmi_colors: [0],
                            };
                            SetStretchBltMode(hdc, COLORONCOLOR);
                            StretchDIBits(
                                hdc,
                                dx,
                                dy,
                                dw,
                                dh,
                                0,
                                0,
                                data.paint_w as i32,
                                data.paint_h as i32,
                                data.paint_bgra.as_ptr(),
                                &bmi,
                                DIB_RGB_COLORS,
                                SRCCOPY,
                            );
                        }
                    }
                    data.shared.frames_painted.fetch_add(1, Ordering::Relaxed);
                } else {
                    FillRect(hdc, &rc, data.bg_brush);
                }
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_SIZE => {
            data.rendered_w = 0;
            data.rendered_h = 0;
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_DPICHANGED => {
            if lparam != 0 {
                let suggested = *(lparam as *const Rect);
                SetWindowPos(
                    hwnd,
                    0,
                    suggested.left,
                    suggested.top,
                    (suggested.right - suggested.left).max(200),
                    (suggested.bottom - suggested.top).max(320),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            data.rendered_w = 0;
            data.rendered_h = 0;
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_CLIPBOARDUPDATE => {
            if let Ok(text) = crate::platform::win_desktop::clipboard_get() {
                data.shared.sync_host_clipboard_to_guest(text);
            }
            0
        }
        WM_DROPFILES => {
            let hdrop = wparam;
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, std::ptr::null_mut(), 0);
            let mut paths = Vec::with_capacity(count as usize);
            for idx in 0..count {
                let len = DragQueryFileW(hdrop, idx, std::ptr::null_mut(), 0);
                if len > 0 && len < 32768 {
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let got = DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32);
                    if got > 0 {
                        buf.truncate(got as usize);
                        use std::os::windows::ffi::OsStringExt;
                        paths.push(PathBuf::from(std::ffi::OsString::from_wide(&buf)));
                    }
                }
            }
            DragFinish(hdrop);
            if !paths.is_empty() {
                data.shared.dispatch_dropped_files(paths);
            }
            0
        }
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
            let pointer_id = (wparam & 0xFFFF) as u32;
            if let Some(info) = get_pointer_info(pointer_id) {
                // Only handle touch & pen here; leave PT_MOUSE to WM_LBUTTON*/WM_MOUSEMOVE.
                if info.pointer_type == PT_TOUCH || info.pointer_type == PT_PEN {
                    let mut pt = info.pt_pixel_location;
                    ScreenToClient(hwnd, &mut pt);
                    let mut rc = Rect::default();
                    GetClientRect(hwnd, &mut rc);
                    let (fw, fh) = data.current_frame_dims();
                    let (nx, ny) =
                        client_to_norm(pt.x, pt.y, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
                    let cmds = match msg {
                        WM_POINTERDOWN => data.multitouch.on_down(pointer_id, nx, ny),
                        WM_POINTERUPDATE => data.multitouch.on_update(pointer_id, nx, ny),
                        _ => data.multitouch.on_up(pointer_id, nx, ny),
                    };
                    for cmd in cmds {
                        if let Some(rest) = cmd.strip_prefix("touch move ") {
                            let mut parts = rest.split_whitespace();
                            if let (Some(x), Some(y)) = (
                                parts.next().and_then(|s| s.parse::<f32>().ok()),
                                parts.next().and_then(|s| s.parse::<f32>().ok()),
                            ) {
                                data.shared.send_touch_move(x, y);
                                continue;
                            }
                        }
                        data.shared.send_hid(&cmd);
                    }
                    return 0;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let mx = (lparam & 0xFFFF) as i16 as i32;
            let my = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = Rect::default();
            GetClientRect(hwnd, &mut rc);
            let (fw, fh) = data.current_frame_dims();
            let (nx, ny) = client_to_norm(mx, my, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
            data.dragging = true;
            data.last_nx = nx;
            data.last_ny = ny;
            SetCapture(hwnd);
            data.shared.send_hid(&format!("touch down {nx:.5} {ny:.5}"));
            0
        }
        WM_MOUSEMOVE => {
            if data.dragging {
                let mx = (lparam & 0xFFFF) as i16 as i32;
                let my = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let mut rc = Rect::default();
                GetClientRect(hwnd, &mut rc);
                let (fw, fh) = data.current_frame_dims();
                let (nx, ny) =
                    client_to_norm(mx, my, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
                data.last_nx = nx;
                data.last_ny = ny;
                data.shared.send_touch_move(nx, ny);
            }
            0
        }
        WM_LBUTTONUP => {
            if data.dragging {
                let mx = (lparam & 0xFFFF) as i16 as i32;
                let my = ((lparam >> 16) & 0xFFFF) as i16 as i32;
                let mut rc = Rect::default();
                GetClientRect(hwnd, &mut rc);
                let (fw, fh) = data.current_frame_dims();
                let (nx, ny) =
                    client_to_norm(mx, my, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
                data.dragging = false;
                data.last_nx = nx;
                data.last_ny = ny;
                ReleaseCapture();
                data.shared.send_hid(&format!("touch up {nx:.5} {ny:.5}"));
            }
            0
        }
        WM_CAPTURECHANGED => {
            if data.dragging {
                data.dragging = false;
                data.shared
                    .send_hid(&format!("touch up {:.5} {:.5}", data.last_nx, data.last_ny));
            }
            0
        }
        WM_KILLFOCUS => {
            if data.dragging {
                data.dragging = false;
                ReleaseCapture();
                data.shared
                    .send_hid(&format!("touch up {:.5} {:.5}", data.last_nx, data.last_ny));
            }
            for usage in data.pressed_keys.drain(..) {
                data.shared.send_hid(&format!("key up {usage}"));
            }
            data.suppress_k_keyup = false;
            0
        }
        WM_RBUTTONDOWN => {
            data.shared.send_hid("press home");
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16 as f32 / 120.0;
            let mut pt = Point {
                x: (lparam & 0xFFFF) as i16 as i32,
                y: ((lparam >> 16) & 0xFFFF) as i16 as i32,
            };
            ScreenToClient(hwnd, &mut pt);
            let mut rc = Rect::default();
            GetClientRect(hwnd, &mut rc);
            let (fw, fh) = data.current_frame_dims();
            let (nx, ny) =
                client_to_norm(pt.x, pt.y, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
            let notches = -delta * 3.0;
            data.shared
                .send_hid(&format!("wheel notch 0.000 {notches:.3} {nx:.5} {ny:.5}"));
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u32;
            let alt_down = (GetKeyState(0x12) < 0) || ((lparam & (1isize << 29)) != 0);
            // Forward Alt+F4 directly to DefWindowProcW before hotkey dispatch so Alt+F4 closes
            // the window cleanly without sending "rotate right" to the simulator.
            if vk == 0x73 && alt_down {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let is_repeat = (lparam & (1isize << 30)) != 0;
            let ctrl_down = GetKeyState(0x11) < 0;
            let shift_down = GetKeyState(0x10) < 0;
            match vk {
                0x70 if !is_repeat => data.shared.send_hid("press home"),
                0x71 if !is_repeat => data.shared.send_hid("press lock"),
                0x72 if !is_repeat => data.shared.send_hid("rotate left"),
                0x73 if !is_repeat => data.shared.send_hid("rotate right"),
                0x74 if !is_repeat => data.shared.send_hid("shake"),
                0x75 if !is_repeat => data.shared.send_hid("softkb"),
                0x76 if !is_repeat => data.shared.sync_guest_clipboard_to_host(), // F7: pull guest pasteboard
                0x70..=0x76 => {}
                0x4B if ctrl_down => {
                    data.suppress_k_keyup = true;
                    if !is_repeat {
                        if shift_down {
                            data.shared.send_hid("hwkb toggle");
                        } else {
                            data.shared.send_hid("softkb");
                        }
                    }
                }
                0x43 if ctrl_down && shift_down && !is_repeat => {
                    // Ctrl+Shift+C: explicitly pull simulator pasteboard -> Windows clipboard
                    data.shared.sync_guest_clipboard_to_host();
                }
                _ => {
                    if !is_repeat {
                        if let Some(usage) = vk_to_hid_usage(vk) {
                            if !data.pressed_keys.contains(&usage) {
                                data.pressed_keys.push(usage);
                            }
                            data.shared.send_hid(&format!("key down {usage}"));
                        }
                    }
                }
            }
            0
        }
        WM_KEYUP | WM_SYSKEYUP => {
            let vk = wparam as u32;
            if vk == 0x4B && data.suppress_k_keyup {
                data.suppress_k_keyup = false;
                return 0;
            }
            if let Some(usage) = vk_to_hid_usage(vk) {
                data.pressed_keys.retain(|&u| u != usage);
                data.shared.send_hid(&format!("key up {usage}"));
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_FPS_ID {
                let now = Instant::now();
                let cur = data.shared.frames_painted.load(Ordering::Relaxed);
                let prev = data.shared.fps_last_count.swap(cur, Ordering::Relaxed);
                let dt = data
                    .shared
                    .fps_last_tick
                    .lock()
                    .map(|mut t| {
                        let d = now.duration_since(*t).as_secs_f64();
                        *t = now;
                        d
                    })
                    .unwrap_or(0.5)
                    .max(0.05);
                let fps = (cur.saturating_sub(prev) as f64) / dt;
                let (fw, fh) = data.current_frame_dims();
                let present = data
                    .shared
                    .present_label
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_else(|_| "gdi-dib".to_string());
                let simd_tag = if frm2::cpu_has_avx2() { "AVX2" } else { "scalar" };
                let title = if fw > 0 && fh > 0 {
                    format!(
                        "{} · {}x{} · {:.1} FPS · {} ({}/{})",
                        data.shared.title_prefix,
                        fw,
                        fh,
                        fps,
                        data.shared.transport_label,
                        present,
                        simd_tag
                    )
                } else {
                    format!("{} · waiting for frames…", data.shared.title_prefix)
                };
                let wtitle = to_wide(&title);
                SetWindowTextW(hwnd, wtitle.as_ptr());
            } else if wparam == TIMER_BENCH_ID && data.bench_active {
                KillTimer(hwnd, TIMER_BENCH_ID);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_APP_STREAM_EOF => {
            DestroyWindow(hwnd);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_FPS_ID);
            if data.bench_active {
                KillTimer(hwnd, TIMER_BENCH_ID);
            }
            if data.clipboard_listening {
                RemoveClipboardFormatListener(hwnd);
                data.clipboard_listening = false;
            }
            data.shared.hwnd.store(0, Ordering::SeqCst);
            data.shared.stop.store(true, Ordering::SeqCst);
            PostQuitMessage(0);
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn is_allowed_bridge_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(_) => false,
    }
}

fn connect_raw_stream(offer: &RawStreamOffer) -> Result<(TcpStream, SocketAddr)> {
    let candidates: Vec<IpAddr> = offer
        .addrs
        .iter()
        .filter_map(|raw| raw.parse::<IpAddr>().ok())
        .filter(|ip| is_allowed_bridge_ip(*ip))
        .take(8)
        .collect();
    if candidates.is_empty() {
        bail!("raw-stream offer contained no allowed private/loopback IPv4 addresses");
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        for &ip in &candidates {
            let addr = SocketAddr::new(ip, offer.port);
            match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
                Ok(mut s) => {
                    let _ = s.set_nodelay(true);
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                    if let Err(e) = s.write_all(offer.token.as_bytes()).and_then(|_| s.flush()) {
                        last_err = format!("{addr}: token write failed: {e}");
                        continue;
                    }
                    let mut ack = [0u8; 3];
                    if let Err(e) = s.read_exact(&mut ack) {
                        last_err = format!("{addr}: ack read failed: {e}");
                        continue;
                    }
                    if &ack != b"OK\n" {
                        last_err = format!("{addr}: unexpected ack {ack:?}");
                        continue;
                    }
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    return Ok((s, addr));
                }
                Err(e) => {
                    last_err = format!("{addr}: {e}");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "could not connect to guest raw-stream on port {} ({last_err})",
        offer.port
    )
}

/// Runs `darwinkit view [DEVICE] [--scale F] [--start] [--no-audio] [--bench-secs N] [--title TEXT]`.
pub fn run_view(args: &[String]) -> Result<i32> {
    let mut device: Option<String> = None;
    let mut scale: f64 = 1.0;
    let mut auto_start = false;
    let mut enable_audio = std::env::var("X86SIM_AUDIO_PLAYBACK").as_deref() != Ok("0");
    let mut bench_secs: Option<u64> = None;
    let mut custom_title: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit view [DEVICE] [--scale F] [--start] [--no-audio] [--bench-secs N] [--title TEXT]");
                println!();
                println!("Opens a native 60/120 FPS Win32/DXGI desktop simulator window (FRM2 dirty-rect + AVX2 scaler +");
                println!("DXGI Flip-Model Direct-Present / CreateFileMapping staging + WASAPI audio + clipboard + drag-and-drop).");
                println!();
                println!("Controls:");
                println!("  Left Drag / Touch   Single/Multi-touch (WM_POINTER* pinch & pan) / Swipe / Edge gestures");
                println!("  Drag & Drop Files   Drop .ipa/.app to install, PNG/JPG/MP4 to Photos, .gpx for GPS");
                println!("  Clipboard           Automatic host->guest sync (WM_CLIPBOARDUPDATE); F7 / Ctrl+Shift+C to pull");
                println!("  Mouse Wheel         Scroll");
                println!("  Right Click / F1    Home button");
                println!("  F2 / F3 / F4 / F5   Lock / Rotate Left / Rotate Right / Shake");
                println!("  F6 / Ctrl+K         Toggle iOS on-screen software keyboard");
                println!("  Ctrl+Shift+K        Toggle hardware keyboard attachment");
                return Ok(0);
            }
            "--start" => {
                auto_start = true;
                i += 1;
            }
            "--no-audio" => {
                enable_audio = false;
                i += 1;
            }
            "--scale" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--scale requires a positive number (e.g. 1.0 or 1.25)");
                };
                scale = v.parse::<f64>().context("parsing --scale")?;
                if !scale.is_finite() || scale <= 0.1 || scale > 4.0 {
                    bail!("--scale must be between 0.1 and 4.0");
                }
                i += 2;
            }
            "--bench-secs" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--bench-secs requires seconds");
                };
                bench_secs = Some(v.parse::<u64>().context("parsing --bench-secs")?);
                i += 2;
            }
            "--title" => {
                let Some(v) = args.get(i + 1) else {
                    bail!("--title requires a string");
                };
                custom_title = Some(v.clone());
                i += 2;
            }
            other if other.starts_with('-') => {
                eprintln!("darwinkit view: unknown option '{other}' (try `darwinkit view --help`)");
                return Ok(2);
            }
            other => {
                if device.is_none() {
                    device = Some(other.to_string());
                } else {
                    eprintln!("darwinkit view: unexpected argument '{other}'");
                    return Ok(2);
                }
                i += 1;
            }
        }
    }

    if !wsl2::is_distro_installed()? {
        bail!(
            "WSL2 simulator runtime '{}' is not installed. Run `darwinkit setup --simulator` first.",
            wsl2::distro_name()
        );
    }

    if auto_start {
        let mut start_args = vec!["start".to_string()];
        if let Some(dev) = &device {
            start_args.push(dev.clone());
        }
        let rc = wsl2::run_x86sim(&start_args)?;
        if rc != 0 {
            bail!("failed to start simulator (exit {rc})");
        }
    }

    let wsl = wsl2::find_wsl_exe()?;
    let distro = wsl2::distro_name();

    // Request FRM2 dirty-rect streaming first (`--frm2` + `X86SIM_RAW_STREAM_FRM2=1`);
    // fall back cleanly once to legacy FRM1 if running against an older simrootfs binary.
    let spawn_raw_stream = |request_frm2: bool| -> Result<(Child, Option<WinJobObject>, Option<std::process::ChildStdin>, String)> {
        let mut cmd = Command::new(&wsl);
        cmd.args([
            "-d",
            &distro,
            "-u",
            "darwinkit",
            "--",
            "/usr/bin/env",
            if request_frm2 {
                "X86SIM_RAW_STREAM_FRM2=1"
            } else {
                "X86SIM_RAW_STREAM_FRM2=0"
            },
            "/usr/local/bin/x86sim",
            "raw-stream",
        ]);
        if request_frm2 {
            cmd.arg("--frm2");
        }
        if let Some(dev) = &device {
            cmd.arg(dev);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn().context("spawning guest x86sim raw-stream")?;
        let job = WinJobObject::bind_child(&child);
        let child_stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdout pipe from x86sim raw-stream"))?;
        let mut offer_line = String::new();
        let mut out_reader = BufReader::new(stdout);
        let n = out_reader
            .read_line(&mut offer_line)
            .context("reading raw-stream handshake offer")?;
        if n == 0 {
            let st = child.wait().ok();
            bail!("guest x86sim raw-stream exited before offering a stream ({st:?})");
        }
        Ok((child, job, child_stdin, offer_line))
    };

    let prefer_frm2 = std::env::var("X86SIM_RAW_STREAM_FRM2").as_deref() != Ok("0");
    let (mut child, _child_job, _child_stdin, offer_line) = if prefer_frm2 {
        match spawn_raw_stream(true) {
            Ok(ok) => ok,
            Err(_) => spawn_raw_stream(false)?,
        }
    } else {
        spawn_raw_stream(false)?
    };
    let offer: RawStreamOffer = serde_json::from_str(offer_line.trim())
        .with_context(|| format!("invalid raw-stream offer: {}", offer_line.trim()))?;
    if offer.proto != "frm1" && offer.proto != "frm2" {
        let _ = child.kill();
        let _ = child.wait();
        bail!("unsupported raw-stream protocol '{}'", offer.proto);
    }

    let (mut rx_stream, connected_addr) = match connect_raw_stream(&offer) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    let mut tx_stream = rx_stream
        .try_clone()
        .context("cloning raw-stream TCP socket for HID")?;
    let shutdown_stream = rx_stream
        .try_clone()
        .context("cloning raw-stream TCP socket for shutdown")?;

    let transport_label = if connected_addr.ip().is_loopback() {
        format!("loopback TCP/{}", offer.proto.to_uppercase())
    } else {
        format!("hv_netvsc TCP/{}", offer.proto.to_uppercase())
    };
    let title_prefix =
        custom_title.unwrap_or_else(|| format!("DarwinKit — {} ({})", offer.device, offer.model));

    let shared_nt_handle = offer
        .shared_nt_handle
        .filter(|&h| h != 0)
        .map(|h| h as isize);

    let hid_queue = Arc::new(HidQueue::new());
    let shared = Arc::new(SharedViewer {
        frame: Mutex::new(FrameSlot {
            w: offer.width,
            h: offer.height,
            seq: 0,
            bgra: Vec::new(),
            full_dirty: true,
            dirty_rects: Vec::new(),
            shared_nt_handle,
        }),
        metrics: Mutex::new(BenchMetrics {
            gaps_ms: Vec::new(),
            prev_t: None,
            total_bytes: 0,
            frm2_frames: 0,
        }),
        bench_enabled: bench_secs.is_some(),
        frames_rx: AtomicU64::new(0),
        frames_painted: AtomicU64::new(0),
        hwnd: AtomicIsize::new(0),
        stop: AtomicBool::new(false),
        hid_queue: Arc::clone(&hid_queue),
        hid_shutdown: Mutex::new(Some(shutdown_stream)),
        device_name: offer.device.clone(),
        title_prefix: title_prefix.clone(),
        transport_label: transport_label.clone(),
        present_label: Mutex::new("gdi-dib".to_string()),
        last_clipboard: Mutex::new(String::new()),
        fps_last_count: AtomicU64::new(0),
        fps_last_tick: Mutex::new(Instant::now()),
    });

    // Optional WASAPI audio playback bridge (disabled automatically on headless CI or --no-audio).
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_handle = if enable_audio && bench_secs.is_none() {
        let tap_sock = resolve_audio_tap_sock(
            offer.audio_tap_sock.as_deref(),
            offer.device_id.as_deref(),
        );
        Some(win_audio::spawn_wasapi_tap_bridge(
            tap_sock,
            Arc::clone(&audio_stop),
        ))
    } else {
        None
    };

    // Dedicated off-UI-thread HID sender.
    let tx_queue = Arc::clone(&hid_queue);
    let tx_thread = std::thread::spawn(move || {
        let mut last_move: Option<Instant> = None;
        let mut line_buf = String::with_capacity(96);
        while let Some(cmd) = tx_queue.pop_next(&mut last_move, HID_MOVE_MIN_INTERVAL) {
            line_buf.clear();
            line_buf.push_str(&cmd);
            line_buf.push('\n');
            if tx_stream.write_all(line_buf.as_bytes()).is_err() {
                break;
            }
        }
    });

    // Dedicated TCP receiver thread supporting BOTH FRM1 full frames and FRM2 dirty-rect deltas.
    let rx_shared = Arc::clone(&shared);
    let rx_thread = std::thread::spawn(move || {
        let mut canvas_w: u32 = 0;
        let mut canvas_h: u32 = 0;
        let mut canvas: Vec<u8> = Vec::new();
        let mut scratch: Vec<u8> = Vec::new();

        while !rx_shared.stop.load(Ordering::SeqCst) {
            let Some(info) = frm2::read_next_frame_into_canvas(
                &mut rx_stream,
                &mut canvas_w,
                &mut canvas_h,
                &mut canvas,
                &mut scratch,
                &rx_shared.stop,
            ) else {
                break;
            };

            if let Ok(mut slot) = rx_shared.frame.lock() {
                slot.push_frame(
                    info.width,
                    info.height,
                    &canvas,
                    info.dirty_rects.as_deref(),
                );
            }

            rx_shared.frames_rx.fetch_add(1, Ordering::Relaxed);
            if rx_shared.bench_enabled {
                let now = Instant::now();
                if let Ok(mut m) = rx_shared.metrics.lock() {
                    if let Some(prev) = m.prev_t {
                        m.gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1000.0);
                    }
                    m.prev_t = Some(now);
                    m.total_bytes = m.total_bytes.saturating_add(info.wire_bytes as u64);
                    if info.is_frm2 {
                        m.frm2_frames += 1;
                    }
                }
            }

            let h_val = rx_shared.hwnd.load(Ordering::SeqCst);
            if h_val != 0 {
                unsafe {
                    InvalidateRect(h_val, std::ptr::null(), 0);
                }
            }
        }
        rx_shared.stop.store(true, Ordering::SeqCst);
        let h_val = rx_shared.hwnd.load(Ordering::SeqCst);
        if h_val != 0 {
            unsafe {
                PostMessageW(h_val, WM_APP_STREAM_EOF, 0, 0);
            }
        }
    });

    let bench_start = Instant::now();
    let win_res = run_win32_window(
        Arc::clone(&shared),
        offer.width,
        offer.height,
        scale,
        bench_secs,
    );

    // Tear down TCP + audio + HID sender + WSL child cleanly so zero orphan processes remain.
    shared.stop.store(true, Ordering::Release);
    audio_stop.store(true, Ordering::Release);
    shared.hid_queue.close();
    if let Ok(mut g) = shared.hid_shutdown.lock() {
        if let Some(s) = g.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
    drop(_child_stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = tx_thread.join();
    let _ = rx_thread.join();
    if let Some(ah) = audio_handle {
        ah.stop_and_join();
    }

    win_res?;

    if bench_secs.is_some() {
        let elapsed = bench_start.elapsed().as_secs_f64().max(0.001);
        let rx_n = shared.frames_rx.load(Ordering::Relaxed);
        let paint_n = shared.frames_painted.load(Ordering::Relaxed);
        let (fw, fh) = shared.frame.lock().map(|s| (s.w, s.h)).unwrap_or((0, 0));
        let present = shared
            .present_label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "gdi-dib".to_string());
        let (p50, p95, p99, max_gap, avg_mb, frm2_n) = shared
            .metrics
            .lock()
            .map(|mut m| {
                m.gaps_ms.sort_by(|a, b| a.total_cmp(b));
                let pct = |p: f64| -> f64 {
                    if m.gaps_ms.is_empty() {
                        0.0
                    } else {
                        let idx = ((m.gaps_ms.len() - 1) as f64 * p).round() as usize;
                        m.gaps_ms[idx]
                    }
                };
                let avg = if rx_n > 0 {
                    (m.total_bytes as f64 / rx_n as f64) / (1024.0 * 1024.0)
                } else {
                    0.0
                };
                (
                    pct(0.50),
                    pct(0.95),
                    pct(0.99),
                    m.gaps_ms.last().copied().unwrap_or(0.0),
                    avg,
                    m.frm2_frames,
                )
            })
            .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0, 0));
        let report = serde_json::json!({
            "viewer": "windows-win32-dxgi-native",
            "present_mode": present,
            "avx2_enabled": frm2::cpu_has_avx2(),
            "transport": transport_label,
            "addr": connected_addr.to_string(),
            "device": offer.device,
            "width": fw,
            "height": fh,
            "elapsed_s": (elapsed * 100.0).round() / 100.0,
            "frames_rx": rx_n,
            "frames_frm2": frm2_n,
            "frames_painted": paint_n,
            "fps_rx": ((rx_n as f64 / elapsed) * 100.0).round() / 100.0,
            "fps_painted": ((paint_n as f64 / elapsed) * 100.0).round() / 100.0,
            "p50_ms": (p50 * 100.0).round() / 100.0,
            "p95_ms": (p95 * 100.0).round() / 100.0,
            "p99_ms": (p99 * 100.0).round() / 100.0,
            "max_gap_ms": (max_gap * 100.0).round() / 100.0,
            "avg_mb_per_frame": (avg_mb * 100.0).round() / 100.0,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
    }

    Ok(0)
}

fn run_win32_window(
    shared: Arc<SharedViewer>,
    init_fw: u32,
    init_fh: u32,
    scale: f64,
    bench_secs: Option<u64>,
) -> Result<()> {
    unsafe {
        let _ = enable_per_monitor_v2_dpi();
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("DarwinKitNativeSimViewer");
        let bg_brush = CreateSolidBrush(0x0014_1212);

        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: 0,
            h_cursor: LoadCursorW(0, IDC_ARROW as *const u16),
            hbr_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: 0,
        };
        RegisterClassExW(&wc);

        let mut work = Rect {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 800,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work, 0);
        let work_w = (work.right - work.left).max(400);
        let work_h = (work.bottom - work.top).max(400);

        let fw = init_fw.max(1) as f64;
        let fh = init_fh.max(1) as f64;
        let max_client_h = ((work_h as f64) * 0.84).max(320.0);
        let target_h = (fh.min(max_client_h) * scale).clamp(320.0, max_client_h);
        let target_w = (target_h * (fw / fh)).clamp(200.0, (work_w as f64) * 0.90);

        let mut adj = Rect {
            left: 0,
            top: 0,
            right: target_w.round() as i32,
            bottom: target_h.round() as i32,
        };
        AdjustWindowRectEx(&mut adj, WS_OVERLAPPEDWINDOW, 0, 0);
        let win_w = (adj.right - adj.left).max(240);
        let win_h = (adj.bottom - adj.top).max(360);
        let pos_x = work.left + ((work_w - win_w) / 2).max(0);
        let pos_y = work.top + ((work_h - win_h) / 2).max(0);

        let title = to_wide(&shared.title_prefix);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            pos_x,
            pos_y,
            win_w,
            win_h,
            0,
            0,
            hinst,
            std::ptr::null_mut(),
        );
        if hwnd == 0 {
            DeleteObject(bg_brush);
            bail!("CreateWindowExW failed");
        }

        enable_dark_titlebar(hwnd);
        DragAcceptFiles(hwnd, 1);
        let clipboard_listening = AddClipboardFormatListener(hwnd) != 0;

        let mut init_rc = Rect::default();
        GetClientRect(hwnd, &mut init_rc);
        let init_cw = (init_rc.right - init_rc.left).max(1) as u32;
        let init_ch = (init_rc.bottom - init_rc.top).max(1) as u32;
        let dxgi = if std::env::var("DARWINKIT_VIEWER_FORCE_GDI").as_deref() == Ok("1") {
            None
        } else {
            DxgiPresenter::new(hwnd, init_cw, init_ch).ok()
        };
        if let Some(d) = &dxgi {
            if let Ok(mut lbl) = shared.present_label.lock() {
                *lbl = d.mode.as_str().to_string();
            }
        }

        let wnd_data = Box::into_raw(Box::new(WndData {
            shared: Arc::clone(&shared),
            bg_brush,
            dxgi,
            mem_dc: 0,
            mem_bmp: 0,
            mem_old_bmp: 0,
            mem_bits: std::ptr::null_mut(),
            mem_w: 0,
            mem_h: 0,
            paint_w: 0,
            paint_h: 0,
            paint_seq: 0,
            paint_bgra: Vec::new(),
            paint_dirty: None,
            paint_shared_nt_handle: None,
            rendered_seq: 0,
            rendered_w: 0,
            rendered_h: 0,
            dragging: false,
            last_nx: 0.5,
            last_ny: 0.5,
            multitouch: MultiTouchTracker::default(),
            pressed_keys: Vec::new(),
            suppress_k_keyup: false,
            clipboard_listening,
            bench_active: bench_secs.is_some(),
        }));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, wnd_data as isize);
        shared.hwnd.store(hwnd, Ordering::SeqCst);
        if shared.stop.load(Ordering::SeqCst) {
            PostMessageW(hwnd, WM_APP_STREAM_EOF, 0, 0);
        }

        SetTimer(hwnd, TIMER_FPS_ID, 500, 0);
        if let Some(secs) = bench_secs {
            SetTimer(hwnd, TIMER_BENCH_ID, (secs.max(1).min(3600) as u32) * 1000, 0);
        }

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        InvalidateRect(hwnd, std::ptr::null(), 0);

        let mut msg = Msg::default();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        shared.hwnd.store(0, Ordering::SeqCst);
        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
        }
        let mut boxed = Box::from_raw(wnd_data);
        boxed.dxgi = None;
        boxed.free_backbuffer();
        DeleteObject(boxed.bg_brush);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim_backend::frm2::{decode_frm1_header, BG_BGRA, FRM1_HDR_LEN};

    #[test]
    fn frm1_header_decodes_packed_frames_and_rejects_invalid() {
        let mut hdr = [0u8; FRM1_HDR_LEN];
        hdr[0..4].copy_from_slice(b"FRM1");
        hdr[4..8].copy_from_slice(&393u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&852u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(393u32 * 4).to_le_bytes());
        hdr[16..24].copy_from_slice(&77u64.to_le_bytes());
        hdr[24..32].copy_from_slice(&999u64.to_le_bytes());
        assert_eq!(decode_frm1_header(&hdr), Some((393, 852, 1572, 77, 999)));

        hdr[12..16].copy_from_slice(&(393u32 * 4 + 4).to_le_bytes());
        assert_eq!(decode_frm1_header(&hdr), None);
    }

    #[test]
    fn aspect_fit_and_client_to_norm_map_accurately() {
        assert_eq!(aspect_fit_rect(800, 852, 393, 852), (203, 0, 393, 852));
        let (x0, y0) = client_to_norm(203, 0, 800, 852, 393, 852);
        assert!((x0 - 0.0).abs() < 1e-6 && (y0 - 0.0).abs() < 1e-6);
        let (x1, y1) = client_to_norm(203 + 393, 852, 800, 852, 393, 852);
        assert!((x1 - 1.0).abs() < 1e-6 && (y1 - 1.0).abs() < 1e-6);
        let (xc, _) = client_to_norm(-50, 426, 800, 852, 393, 852);
        assert_eq!(xc, 0.0);
    }

    #[test]
    fn vk_to_hid_maps_common_keys() {
        assert_eq!(vk_to_hid_usage(0x41), Some(0x04));
        assert_eq!(vk_to_hid_usage(0x5A), Some(0x1D));
        assert_eq!(vk_to_hid_usage(0x0D), Some(0x28));
        assert_eq!(vk_to_hid_usage(0x08), Some(0x2A));
        assert_eq!(vk_to_hid_usage(0x20), Some(0x2C));
        assert_eq!(vk_to_hid_usage(0x25), Some(0x50));
    }

    #[test]
    fn hid_queue_coalesces_moves_and_preserves_down_up_boundaries() {
        let q = HidQueue::new();
        q.push_event("touch down 0.10000 0.20000".to_string());
        for i in 0..50 {
            q.push_move(0.1 + (i as f32) * 0.01, 0.2 + (i as f32) * 0.01);
        }
        let mut last_move: Option<Instant> = None;
        assert_eq!(
            q.pop_next(&mut last_move, Duration::from_millis(8)).as_deref(),
            Some("touch down 0.10000 0.20000")
        );
        assert_eq!(
            q.pop_next(&mut last_move, Duration::from_millis(8)).as_deref(),
            Some("touch move 0.59000 0.69000")
        );
        q.push_move(0.70, 0.80);
        q.push_event("touch up 0.75000 0.85000".to_string());
        q.close();
        assert_eq!(
            q.pop_next(&mut last_move, Duration::from_millis(8)).as_deref(),
            Some("touch up 0.75000 0.85000")
        );
        assert_eq!(q.pop_next(&mut last_move, Duration::from_millis(8)), None);
    }

    #[test]
    fn render_frame_to_dib_fills_odd_letterbox_and_scales_cleanly() {
        let red_px = [0u8, 0, 255, 255];
        let src: Vec<u8> = (0..4).flat_map(|_| red_px).collect();
        let mut dst = vec![0xDEAD_BEEFu32; 25];
        frm2::render_frame_to_dib(&mut dst, 5, 5, &src, 2, 2, 0, 0, 4, 4);
        let red_u32 = u32::from_le_bytes([0, 0, 255, 255]);
        for y in 0..5 {
            for x in 0..5 {
                let want = if x < 4 && y < 4 { red_u32 } else { BG_BGRA };
                assert_eq!(dst[y * 5 + x], want, "pixel ({x},{y})");
            }
        }
    }

    #[test]
    fn drop_classifier_and_multitouch_tracker_work_accurately() {
        assert_eq!(
            classify_drop_path(Path::new(r"C:\builds\Demo.ipa")),
            DropAction::InstallApp(PathBuf::from(r"C:\builds\Demo.ipa"))
        );
        assert_eq!(
            classify_drop_path(Path::new(r"D:\photos\img.PNG")),
            DropAction::AddMedia(PathBuf::from(r"D:\photos\img.PNG"))
        );
        assert_eq!(
            classify_drop_path(Path::new(r"D:\route.gpx")),
            DropAction::SetLocationGpx(PathBuf::from(r"D:\route.gpx"))
        );
        assert_eq!(
            classify_drop_path(Path::new(r"D:\notes.pdf")),
            DropAction::AddDocument(PathBuf::from(r"D:\notes.pdf"))
        );

        let mut mt = MultiTouchTracker::default();
        assert_eq!(mt.on_down(1, 0.3, 0.5), vec!["touch down 0.30000 0.50000"]);
        assert_eq!(mt.on_update(1, 0.4, 0.5), vec!["touch move 0.40000 0.50000"]);
        // Second finger cleanly releases finger 1 so iOS touch never sticks down.
        assert_eq!(mt.on_down(2, 0.6, 0.5), vec!["touch up 0.40000 0.50000"]);
        // Two-finger spread/pan emits valid `wheel notch` HID commands (never unsupported `pinch`).
        let gest = mt.on_update(2, 0.9, 0.5);
        assert_eq!(gest.len(), 1);
        assert!(gest[0].starts_with("wheel notch "));
        assert_eq!(mt.on_up(2, 0.9, 0.5), vec!["wheel_end"]);
        assert!(mt.on_up(1, 0.4, 0.5).is_empty());

        // Verify exact simaudio-tap.sock path resolution matching instance.rs & share/audio.rs.
        assert_eq!(
            resolve_audio_tap_sock(None, Some("device-a64")),
            "/var/lib/darwinkit/data/var/run-a64/simaudio-tap.sock"
        );
        assert_eq!(
            resolve_audio_tap_sock(None, Some("device-a64-qa")),
            "/var/lib/darwinkit/data/var/run-a64-qa/simaudio-tap.sock"
        );
        assert_eq!(
            resolve_audio_tap_sock(Some("/custom/simaudio-tap.sock"), Some("device-a64-qa")),
            "/custom/simaudio-tap.sock"
        );
    }

    #[test]
    fn frame_slot_preserves_full_dirty_when_partial_frm2_arrives_before_paint() {
        let mut slot = FrameSlot {
            w: 4,
            h: 4,
            seq: 0,
            bgra: Vec::new(),
            full_dirty: true,
            dirty_rects: Vec::new(),
            shared_nt_handle: None,
        };
        let mut paint_bgra = Vec::new();
        let mut paint_w = 0u32;
        let mut paint_h = 0u32;
        let mut paint_seq = 0u64;
        let mut paint_dirty: Option<Vec<DirtyRect>> = Some(Vec::new());
        let mut paint_nt: Option<isize> = None;

        // 1. First full frame arrives and is painted (baseline synchronized).
        let canvas0 = vec![0x11u8; 4 * 4 * 4];
        slot.push_frame(4, 4, &canvas0, None);
        assert!(slot.full_dirty);
        assert!(slot.consume_into_paint(
            &mut paint_bgra,
            &mut paint_w,
            &mut paint_h,
            &mut paint_seq,
            &mut paint_dirty,
            &mut paint_nt,
        ));
        assert!(paint_dirty.is_none());
        assert!(!slot.full_dirty);

        // 2. A second full frame arrives, then a partial FRM2 frame arrives BEFORE WM_PAINT runs.
        let mut canvas1 = vec![0x22u8; 4 * 4 * 4];
        slot.push_frame(4, 4, &canvas1, None);
        assert!(slot.full_dirty);

        let r1 = DirtyRect { x: 1, y: 1, w: 2, h: 2 };
        for row in 1..3usize {
            for col in 1..3usize {
                let off = (row * 4 + col) * 4;
                canvas1[off..off + 4].copy_from_slice(&[0x99, 0x88, 0x77, 0xFF]);
            }
        }
        slot.push_frame(4, 4, &canvas1, Some(&[r1]));
        // Critical invariant: partial FRM2 must NEVER downgrade an unconsumed full frame!
        assert!(slot.full_dirty);

        assert!(slot.consume_into_paint(
            &mut paint_bgra,
            &mut paint_w,
            &mut paint_h,
            &mut paint_seq,
            &mut paint_dirty,
            &mut paint_nt,
        ));
        assert!(paint_dirty.is_none(), "WM_PAINT must receive full repaint");
        assert_eq!(paint_bgra, canvas1);
        assert!(!slot.full_dirty);

        // 3. Now that full frame is consumed, a subsequent partial FRM2 frame stays incremental.
        let r2 = DirtyRect { x: 0, y: 0, w: 1, h: 1 };
        canvas1[0..4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF]);
        slot.push_frame(4, 4, &canvas1, Some(&[r2]));
        assert!(!slot.full_dirty);
        assert!(slot.consume_into_paint(
            &mut paint_bgra,
            &mut paint_w,
            &mut paint_h,
            &mut paint_seq,
            &mut paint_dirty,
            &mut paint_nt,
        ));
        assert_eq!(paint_dirty, Some(vec![r2]));
        assert_eq!(&paint_bgra[0..4], &[0xAA, 0xBB, 0xCC, 0xFF]);
    }

    #[test]
    fn pointer_info_and_per_monitor_dpi_probe_are_safe() {
        // Verify PointerInfo ABI size on 64-bit Windows (96 bytes).
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<PointerInfo>(), 96);
        let _ = unsafe { enable_per_monitor_v2_dpi() };
    }
}
