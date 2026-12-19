//! Native Windows 60 FPS Desktop Viewer (`darwinkit view` / `x86sim view`).
//!
//! Renders the iOS Simulator framebuffer directly via Win32 `StretchDIBits` (32-bit top-down
//! BGRA, zero pixel swizzle, zero browser, zero H.264/WebCodecs) over a token-authenticated
//! direct `hv_netvsc` TCP connection to `x86sim raw-stream` inside `darwinkit-runtime`, and
//! sends full-duplex mouse/touch/edge/wheel/keyboard HID events back on the same socket.

use super::wsl2;
use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const FRM1_MAGIC: [u8; 4] = *b"FRM1";
const FRM1_HDR_LEN: usize = 32;
const MAX_FRAME_DIM: u32 = 8192;

// Win32 constants
const CS_HREDRAW: u32 = 0x0002;
const CS_VREDRAW: u32 = 0x0001;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const SW_SHOW: i32 = 5;
const GWLP_USERDATA: i32 = -21;
const SPI_GETWORKAREA: u32 = 0x0030;
const IDC_ARROW: usize = 32512;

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
const WM_APP_STREAM_EOF: u32 = 0x8001;

const TIMER_FPS_ID: usize = 1;
const TIMER_BENCH_ID: usize = 2;

const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const SRCCOPY: u32 = 0x00CC_0020;
const COLORONCOLOR: i32 = 3;
const HALFTONE: i32 = 4;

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
    fn SystemParametersInfoW(action: u32, ui_param: u32, pv_param: *mut Rect, win_ini: u32) -> i32;
    fn LoadCursorW(instance: isize, cursor_name: *const u16) -> isize;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    fn SetTimer(hwnd: isize, id: usize, elapse_ms: u32, proc: isize) -> usize;
    fn KillTimer(hwnd: isize, id: usize) -> i32;
    fn FillRect(hdc: isize, rect: *const Rect, brush: isize) -> i32;
    fn ScreenToClient(hwnd: isize, pt: *mut Point) -> i32;
    fn GetKeyState(vkey: i32) -> i16;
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

fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Decodes a 32-byte little-endian `FRM1` frame header.
pub fn decode_frm1_header(hdr: &[u8; FRM1_HDR_LEN]) -> Option<(u32, u32, u32, u64, u64)> {
    if hdr[0..4] != FRM1_MAGIC {
        return None;
    }
    let w = u32::from_le_bytes(hdr[4..8].try_into().ok()?);
    let h = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let stride = u32::from_le_bytes(hdr[12..16].try_into().ok()?);
    let seq = u64::from_le_bytes(hdr[16..24].try_into().ok()?);
    let t_ns = u64::from_le_bytes(hdr[24..32].try_into().ok()?);
    if w == 0 || h == 0 || w > MAX_FRAME_DIM || h > MAX_FRAME_DIM {
        return None;
    }
    if stride != w.saturating_mul(4) {
        return None;
    }
    Some((w, h, stride, seq, t_ns))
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
        0x41..=0x5A => Some(0x04 + (vk - 0x41)), // A..Z
        0x31..=0x39 => Some(0x1E + (vk - 0x31)), // 1..9
        0x30 => Some(0x27),                      // 0
        0x0D => Some(0x28),                      // Return
        0x1B => Some(0x29),                      // Escape
        0x08 => Some(0x2A),                      // Backspace
        0x09 => Some(0x2B),                      // Tab
        0x20 => Some(0x2C),                      // Space
        0xBD => Some(0x2D),                      // OEM_MINUS
        0xBB => Some(0x2E),                      // OEM_PLUS (=)
        0xDB => Some(0x2F),                      // OEM_4 ([)
        0xDD => Some(0x30),                      // OEM_6 (])
        0xDC => Some(0x31),                      // OEM_5 (\)
        0xBA => Some(0x33),                      // OEM_1 (;)
        0xDE => Some(0x34),                      // OEM_7 (')
        0xC0 => Some(0x35),                      // OEM_3 (`)
        0xBC => Some(0x36),                      // OEM_COMMA
        0xBE => Some(0x37),                      // OEM_PERIOD
        0xBF => Some(0x38),                      // OEM_2 (/)
        0x14 => Some(0x39),                      // CapsLock
        0x2E => Some(0x4C),                      // Delete
        0x27 => Some(0x4F),                      // Right Arrow
        0x25 => Some(0x50),                      // Left Arrow
        0x28 => Some(0x51),                      // Down Arrow
        0x26 => Some(0x52),                      // Up Arrow
        0x10 | 0xA0 => Some(0xE1),               // Left Shift
        0xA1 => Some(0xE5),                      // Right Shift
        0x11 | 0xA2 => Some(0xE0),               // Left Ctrl
        0xA3 => Some(0xE4),                      // Right Ctrl
        0x12 | 0xA4 => Some(0xE2),               // Left Alt
        0xA5 => Some(0xE6),                      // Right Alt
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
    model: String,
    width: u32,
    height: u32,
}

struct FrameSlot {
    w: u32,
    h: u32,
    seq: u64,
    bgra: Vec<u8>,
}

struct BenchMetrics {
    gaps_ms: Vec<f64>,
    prev_t: Option<Instant>,
    total_bytes: u64,
}

const HID_QUEUE_CAP: usize = 256;
const HID_MOVE_MIN_INTERVAL: Duration = Duration::from_millis(8);

#[derive(Default)]
struct HidQueueState {
    events: VecDeque<String>,
    pending_move: Option<(f32, f32)>,
    closed: bool,
}

/// Non-blocking off-UI-thread HID command queue with display-paced (~120 Hz) latest-position-wins
/// `touch move` coalescing so 500–1000 Hz mouse polling never stalls `WndProc` or floods `indigohid`.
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
                // `touch down` / `touch up` carry exact coordinates; drop any superseded intermediate move.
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

    /// Pops the next outbound HID command, prioritizing discrete events immediately and pacing
    /// coalesced `touch move` events to `min_move_interval` (`<= 120 Hz`).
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
    title_prefix: String,
    transport_label: String,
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
}

const BG_BGRA: u32 = u32::from_le_bytes([0x14, 0x12, 0x12, 0xFF]); // #121214
const HGDI_ERROR: isize = -1;

/// Scales/copies top-down BGRA `src (fw x fh)` into top-down 32-bit BGRA `dst (cw x ch)` at
/// `(dx, dy, dw, dh)` using fast fixed-point bilinear interpolation and fills all letterbox margins
/// (including odd 1px right/bottom margins) with `BG_BGRA`. Eliminates slow GDI `HALFTONE` stalls.
fn render_frame_to_dib(
    dst: &mut [u32],
    cw: usize,
    ch: usize,
    src: &[u8],
    fw: usize,
    fh: usize,
    dx: usize,
    dy: usize,
    dw: usize,
    dh: usize,
) {
    if cw == 0 || ch == 0 || dst.len() < cw * ch {
        return;
    }
    let dx = dx.min(cw);
    let dy = dy.min(ch);
    // Fill top and bottom letterbox bands (handles odd-pixel margins where dy + dh < ch).
    if dy > 0 {
        dst[..dy * cw].fill(BG_BGRA);
    }
    let bot_start = dy.saturating_add(dh).min(ch);
    if bot_start < ch {
        dst[bot_start * cw..ch * cw].fill(BG_BGRA);
    }
    if fw == 0 || fh == 0 || dw == 0 || dh == 0 || src.len() < fw * fh * 4 {
        dst[..cw * ch].fill(BG_BGRA);
        return;
    }
    let right_start = dx.saturating_add(dw).min(cw);
    let draw_w = right_start.saturating_sub(dx);
    let draw_h = bot_start.saturating_sub(dy);

    if draw_w == fw && draw_h == fh {
        let row_bytes = fw * 4;
        for y in 0..draw_h {
            let row = &mut dst[(dy + y) * cw..(dy + y + 1) * cw];
            if dx > 0 {
                row[..dx].fill(BG_BGRA);
            }
            if right_start < cw {
                row[right_start..].fill(BG_BGRA);
            }
            let srow = &src[y * row_bytes..(y + 1) * row_bytes];
            // SAFETY: `BI_RGB` 32bpp DIBs ignore alpha in `BitBlt(..., SRCCOPY)`; `row[dx..right_start]`
            // has `draw_w == fw` `u32` elements (`row_bytes` bytes) and does not overlap `srow`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    srow.as_ptr(),
                    row[dx..right_start].as_mut_ptr() as *mut u8,
                    row_bytes,
                );
            }
        }
        return;
    }

    // Reuse cached horizontal 16.16 fixed-point sample table across frames of identical (fw, draw_w).
    thread_local! {
        static X_COORDS_CACHE: std::cell::RefCell<(usize, usize, Vec<(usize, usize, u32)>)> =
            const { std::cell::RefCell::new((0, 0, Vec::new())) };
    }
    X_COORDS_CACHE.with(|cache| {
        let mut guard = cache.borrow_mut();
        if guard.0 != fw || guard.1 != draw_w || guard.2.len() != draw_w {
            guard.2.clear();
            guard.2.reserve(draw_w);
            let max_x = fw - 1;
            let x_step = if draw_w > 1 {
                (((fw as u64) << 16) / draw_w as u64) as u32
            } else {
                0
            };
            let mut x_acc = x_step / 2;
            for _ in 0..draw_w {
                let x0 = ((x_acc >> 16) as usize).min(max_x);
                let x1 = (x0 + 1).min(max_x);
                let fx = (x_acc & 0xFFFF) >> 8; // 0..=255
                guard.2.push((x0 * 4, x1 * 4, fx));
                x_acc = x_acc.saturating_add(x_step);
            }
            guard.0 = fw;
            guard.1 = draw_w;
        }
        let x_coords = &guard.2;

        let max_y = fh - 1;
        let y_step = if draw_h > 1 {
            (((fh as u64) << 16) / draw_h as u64) as u32
        } else {
            0
        };
        let mut y_acc = y_step / 2;
        let src_stride = fw * 4;
        for y in 0..draw_h {
            let row = &mut dst[(dy + y) * cw..(dy + y + 1) * cw];
            if dx > 0 {
                row[..dx].fill(BG_BGRA);
            }
            if right_start < cw {
                row[right_start..].fill(BG_BGRA);
            }
            let y0 = ((y_acc >> 16) as usize).min(max_y);
            let y1 = (y0 + 1).min(max_y);
            let fy = (y_acc & 0xFFFF) >> 8;
            let iy = 256 - fy;
            let r0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
            let r1 = &src[y1 * src_stride..(y1 + 1) * src_stride];
            for (dpx, &(ox0, ox1, fx)) in row[dx..right_start].iter_mut().zip(x_coords.iter()) {
                let ix = 256 - fx;
                let w00 = ix * iy;
                let w10 = fx * iy;
                let w01 = ix * fy;
                let w11 = fx * fy;
                let b = ((r0[ox0] as u32 * w00 + r0[ox1] as u32 * w10 + r1[ox0] as u32 * w01 + r1[ox1] as u32 * w11 + 32768) >> 16) as u8;
                let g = ((r0[ox0 + 1] as u32 * w00 + r0[ox1 + 1] as u32 * w10 + r1[ox0 + 1] as u32 * w01 + r1[ox1 + 1] as u32 * w11 + 32768) >> 16) as u8;
                let r = ((r0[ox0 + 2] as u32 * w00 + r0[ox1 + 2] as u32 * w10 + r1[ox0 + 2] as u32 * w01 + r1[ox1 + 2] as u32 * w11 + 32768) >> 16) as u8;
                *dpx = u32::from_le_bytes([b, g, r, 0xFF]);
            }
            y_acc = y_acc.saturating_add(y_step);
        }
    });
}

struct WndData {
    shared: Arc<SharedViewer>,
    bg_brush: isize,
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
    rendered_seq: u64,
    rendered_w: i32,
    rendered_h: i32,
    dragging: bool,
    last_nx: f32,
    last_ny: f32,
    pressed_keys: Vec<u32>,
    suppress_k_keyup: bool,
    bench_active: bool,
}

impl WndData {
    /// Ensures an offscreen top-down 32-bit `CreateDIBSection` matching `(cw, ch)` exists so
    /// `WM_PAINT` scales in fast Rust SIMD/bilinear (~1 ms, zero GDI HALFTONE stall) and presents
    /// atomically in one `BitBlt` with zero flicker.
    unsafe fn ensure_backbuffer(&mut self, hdc: isize, cw: i32, ch: i32) -> isize {
        if self.mem_dc != 0 && self.mem_bmp != 0 && !self.mem_bits.is_null() && self.mem_w == cw && self.mem_h == ch {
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
                bi_height: -ch, // top-down DIB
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

                let target_dc = {
                    let off = data.ensure_backbuffer(hdc, cw, ch);
                    if off != 0 { off } else { hdc }
                };

                // O(1) lock-free-paint handoff: swap only when a newer frame arrived, then drop the
                // mutex immediately BEFORE running GDI StretchDIBits/BitBlt so `rx_thread` never stalls.
                if let Ok(mut slot) = data.shared.frame.lock() {
                    if slot.seq != data.paint_seq
                        && slot.w > 0
                        && slot.h > 0
                        && slot.bgra.len() >= (slot.w as usize) * (slot.h as usize) * 4
                    {
                        std::mem::swap(&mut data.paint_bgra, &mut slot.bgra);
                        data.paint_w = slot.w;
                        data.paint_h = slot.h;
                        data.paint_seq = slot.seq;
                    }
                }

                let painted = if data.paint_w > 0
                    && data.paint_h > 0
                    && data.paint_bgra.len() >= (data.paint_w as usize) * (data.paint_h as usize) * 4
                {
                    let (dx, dy, dw, dh) = aspect_fit_rect(cw, ch, data.paint_w, data.paint_h);
                    if target_dc != hdc && !data.mem_bits.is_null() {
                        if data.rendered_seq != data.paint_seq || data.rendered_w != cw || data.rendered_h != ch {
                            let dst = std::slice::from_raw_parts_mut(
                                data.mem_bits as *mut u32,
                                (cw as usize) * (ch as usize),
                            );
                            render_frame_to_dib(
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
                            );
                            data.rendered_seq = data.paint_seq;
                            data.rendered_w = cw;
                            data.rendered_h = ch;
                        }
                    } else {
                        // Fallback if CreateDIBSection failed: direct COLORONCOLOR StretchDIBits + full-margin letterbox.
                        if dx > 0 {
                            let left_bar = Rect { left: 0, top: 0, right: dx, bottom: ch };
                            FillRect(target_dc, &left_bar, data.bg_brush);
                        }
                        if dx + dw < cw {
                            let right_bar = Rect { left: dx + dw, top: 0, right: cw, bottom: ch };
                            FillRect(target_dc, &right_bar, data.bg_brush);
                        }
                        if dy > 0 {
                            let top_bar = Rect { left: 0, top: 0, right: cw, bottom: dy };
                            FillRect(target_dc, &top_bar, data.bg_brush);
                        }
                        if dy + dh < ch {
                            let bot_bar = Rect { left: 0, top: dy + dh, right: cw, bottom: ch };
                            FillRect(target_dc, &bot_bar, data.bg_brush);
                        }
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
                        SetStretchBltMode(target_dc, COLORONCOLOR);
                        StretchDIBits(
                            target_dc,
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
                    true
                } else {
                    false
                };

                if painted {
                    data.shared.frames_painted.fetch_add(1, Ordering::Relaxed);
                } else {
                    FillRect(target_dc, &rc, data.bg_brush);
                }
                if target_dc != hdc {
                    BitBlt(hdc, 0, 0, cw, ch, target_dc, 0, 0, SRCCOPY);
                }
                EndPaint(hwnd, &ps);
            }
            0
        }
        WM_SIZE => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let mx = (lparam & 0xFFFF) as i16 as i32;
            let my = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = Rect::default();
            GetClientRect(hwnd, &mut rc);
            let (fw, fh) = if data.paint_w > 0 && data.paint_h > 0 {
                (data.paint_w, data.paint_h)
            } else {
                data.shared
                    .frame
                    .lock()
                    .map(|s| (s.w, s.h))
                    .unwrap_or((393, 852))
            };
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
                let (fw, fh) = if data.paint_w > 0 && data.paint_h > 0 {
                    (data.paint_w, data.paint_h)
                } else {
                    data.shared
                        .frame
                        .lock()
                        .map(|s| (s.w, s.h))
                        .unwrap_or((393, 852))
                };
                let (nx, ny) = client_to_norm(mx, my, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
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
                let (fw, fh) = if data.paint_w > 0 && data.paint_h > 0 {
                    (data.paint_w, data.paint_h)
                } else {
                    data.shared
                        .frame
                        .lock()
                        .map(|s| (s.w, s.h))
                        .unwrap_or((393, 852))
                };
                let (nx, ny) = client_to_norm(mx, my, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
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
            let (fw, fh) = if data.paint_w > 0 && data.paint_h > 0 {
                (data.paint_w, data.paint_h)
            } else {
                data.shared
                    .frame
                    .lock()
                    .map(|s| (s.w, s.h))
                    .unwrap_or((393, 852))
            };
            let (nx, ny) = client_to_norm(pt.x, pt.y, rc.right - rc.left, rc.bottom - rc.top, fw, fh);
            // Positive HID wheel dy scrolls down (content moves up); Win32 negative delta = wheel down.
            let notches = -delta * 3.0;
            data.shared
                .send_hid(&format!("wheel notch 0.000 {notches:.3} {nx:.5} {ny:.5}"));
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u32;
            let is_repeat = (lparam & (1isize << 30)) != 0;
            let ctrl_down = GetKeyState(0x11) < 0; // VK_CONTROL
            let shift_down = GetKeyState(0x10) < 0; // VK_SHIFT
            match vk {
                0x70 if !is_repeat => data.shared.send_hid("press home"),     // F1
                0x71 if !is_repeat => data.shared.send_hid("press lock"),     // F2
                0x72 if !is_repeat => data.shared.send_hid("rotate left"),    // F3
                0x73 if !is_repeat => data.shared.send_hid("rotate right"),   // F4
                0x74 if !is_repeat => data.shared.send_hid("shake"),          // F5
                0x75 if !is_repeat => data.shared.send_hid("softkb"),         // F6 (Toggle Software Keyboard)
                0x70..=0x75 => {}
                0x4B if ctrl_down => {
                    data.suppress_k_keyup = true;
                    if !is_repeat {
                        if shift_down {
                            data.shared.send_hid("hwkb toggle");    // Ctrl+Shift+K (Toggle Hardware Keyboard)
                        } else {
                            data.shared.send_hid("softkb");         // Ctrl+K (Toggle Software Keyboard)
                        }
                    }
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
            if msg == WM_SYSKEYDOWN && vk == 0x73 && GetKeyState(0x12) < 0 {
                // Allow Alt+F4 to close the window via DefWindowProcW.
                return DefWindowProcW(hwnd, msg, wparam, lparam);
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
                let (fw, fh) = if data.paint_w > 0 && data.paint_h > 0 {
                    (data.paint_w, data.paint_h)
                } else {
                    data.shared
                        .frame
                        .lock()
                        .map(|s| (s.w, s.h))
                        .unwrap_or((0, 0))
                };
                let title = if fw > 0 && fh > 0 {
                    format!(
                        "{} · {}x{} · {:.1} FPS · {}",
                        data.shared.title_prefix, fw, fh, fps, data.shared.transport_label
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
    bail!("could not connect to guest raw-stream on port {} ({last_err})", offer.port)
}

/// Runs `darwinkit view [DEVICE] [--scale F] [--start] [--bench-secs N] [--title TEXT]`.
pub fn run_view(args: &[String]) -> Result<i32> {
    let mut device: Option<String> = None;
    let mut scale: f64 = 1.0;
    let mut auto_start = false;
    let mut bench_secs: Option<u64> = None;
    let mut custom_title: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!("Usage: darwinkit view [DEVICE] [--scale F] [--start] [--bench-secs N] [--title TEXT]");
                println!();
                println!("Opens a native 60 FPS Win32 desktop simulator window (zero browser/H.264 overhead)");
                println!("streaming raw BGRA frames over direct hv_netvsc TCP from simfb.");
                println!();
                println!("Controls:");
                println!("  Left Drag         Touch / Swipe / Edge gestures (Home bar & Control Center)");
                println!("  Mouse Wheel       Scroll");
                println!("  Right Click / F1  Home button");
                println!("  F2                Lock / Power button");
                println!("  F3 / F4           Rotate Left / Right");
                println!("  F5                Shake gesture");
                println!("  F6 / Ctrl+K       Toggle iOS on-screen software keyboard");
                println!("  Ctrl+Shift+K      Toggle hardware keyboard attachment");
                println!("  Keyboard          Direct hardware keyboard HID input");
                return Ok(0);
            }
            "--start" => {
                auto_start = true;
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
    let mut cmd = Command::new(&wsl);
    cmd.args(["-d", &distro, "-u", "darwinkit", "--", "/usr/local/bin/x86sim", "raw-stream"]);
    if let Some(dev) = &device {
        cmd.arg(dev);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child: Child = cmd.spawn().context("spawning guest x86sim raw-stream")?;
    let _child_stdin = child.stdin.take();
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
    let offer: RawStreamOffer = serde_json::from_str(offer_line.trim())
        .with_context(|| format!("invalid raw-stream offer: {}", offer_line.trim()))?;
    if offer.proto != "frm1" {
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
        "loopback TCP".to_string()
    } else {
        "hv_netvsc TCP".to_string()
    };
    let title_prefix = custom_title
        .unwrap_or_else(|| format!("DarwinKit — {} ({})", offer.device, offer.model));

    let hid_queue = Arc::new(HidQueue::new());
    let shared = Arc::new(SharedViewer {
        frame: Mutex::new(FrameSlot {
            w: offer.width,
            h: offer.height,
            seq: 0,
            bgra: Vec::new(),
        }),
        metrics: Mutex::new(BenchMetrics {
            gaps_ms: Vec::new(),
            prev_t: None,
            total_bytes: 0,
        }),
        bench_enabled: bench_secs.is_some(),
        frames_rx: AtomicU64::new(0),
        frames_painted: AtomicU64::new(0),
        hwnd: AtomicIsize::new(0),
        stop: AtomicBool::new(false),
        hid_queue: Arc::clone(&hid_queue),
        hid_shutdown: Mutex::new(Some(shutdown_stream)),
        title_prefix: title_prefix.clone(),
        transport_label: transport_label.clone(),
        fps_last_count: AtomicU64::new(0),
        fps_last_tick: Mutex::new(Instant::now()),
    });

    // Dedicated off-UI-thread HID sender: drains discrete events immediately and paces coalesced
    // `touch move` events to <= 120 Hz using a single write per command.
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

    /// Reads exactly `buf.len()` bytes without losing partial progress on read timeouts (`WouldBlock`/`TimedOut`),
    /// preventing `FRM1` stream desynchronization when a timeout lands mid-header or mid-frame.
    fn read_full_resumable(stream: &mut TcpStream, buf: &mut [u8], stop: &AtomicBool) -> bool {
        let mut off = 0usize;
        while off < buf.len() {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            match stream.read(&mut buf[off..]) {
                Ok(0) => return false,
                Ok(n) => off += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return false,
            }
        }
        true
    }

    // Dedicated TCP receiver thread: zero-allocation double-buffered swap into SharedViewer.
    let rx_shared = Arc::clone(&shared);
    let rx_thread = std::thread::spawn(move || {
        let mut hdr = [0u8; FRM1_HDR_LEN];
        let mut recv_buf: Vec<u8> = Vec::new();
        while !rx_shared.stop.load(Ordering::SeqCst) {
            if !read_full_resumable(&mut rx_stream, &mut hdr, &rx_shared.stop) {
                break;
            }
            let Some((w, h, stride, _seq, _t_ns)) = decode_frm1_header(&hdr) else {
                break;
            };
            let need = (stride as usize).saturating_mul(h as usize);
            if recv_buf.len() != need {
                recv_buf.resize(need, 0);
            }
            if !read_full_resumable(&mut rx_stream, &mut recv_buf, &rx_shared.stop) {
                break;
            }

            if let Ok(mut slot) = rx_shared.frame.lock() {
                slot.w = w;
                slot.h = h;
                slot.seq = slot.seq.wrapping_add(1);
                std::mem::swap(&mut slot.bgra, &mut recv_buf);
            }
            rx_shared.frames_rx.fetch_add(1, Ordering::Relaxed);
            if rx_shared.bench_enabled {
                let now = Instant::now();
                if let Ok(mut m) = rx_shared.metrics.lock() {
                    if let Some(prev) = m.prev_t {
                        m.gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1000.0);
                    }
                    m.prev_t = Some(now);
                    m.total_bytes = m.total_bytes.saturating_add((FRM1_HDR_LEN + need) as u64);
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
    let win_res = run_win32_window(Arc::clone(&shared), offer.width, offer.height, scale, bench_secs);

    // Tear down TCP + HID sender + WSL child cleanly so zero orphan processes remain.
    shared.stop.store(true, Ordering::Release);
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

    win_res?;

    if bench_secs.is_some() {
        let elapsed = bench_start.elapsed().as_secs_f64().max(0.001);
        let rx_n = shared.frames_rx.load(Ordering::Relaxed);
        let paint_n = shared.frames_painted.load(Ordering::Relaxed);
        let (fw, fh) = shared.frame.lock().map(|s| (s.w, s.h)).unwrap_or((0, 0));
        let (p50, p95, p99, max_gap, avg_mb) = shared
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
                )
            })
            .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0));
        let report = serde_json::json!({
            "viewer": "windows-win32-native",
            "transport": transport_label,
            "addr": connected_addr.to_string(),
            "device": offer.device,
            "width": fw,
            "height": fh,
            "elapsed_s": (elapsed * 100.0).round() / 100.0,
            "frames_rx": rx_n,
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
        let _ = SetProcessDPIAware();
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("DarwinKitNativeSimViewer");
        let bg_brush = CreateSolidBrush(0x0014_1212); // COLORREF 0x00BBGGRR for #121214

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

        let wnd_data = Box::into_raw(Box::new(WndData {
            shared: Arc::clone(&shared),
            bg_brush,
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
            rendered_seq: 0,
            rendered_w: 0,
            rendered_h: 0,
            dragging: false,
            last_nx: 0.5,
            last_ny: 0.5,
            pressed_keys: Vec::new(),
            suppress_k_keyup: false,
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
        // Guard against abnormal GetMessageW exit (-1 or external WM_QUIT) before WM_NCDESTROY.
        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
        }
        let mut boxed = Box::from_raw(wnd_data);
        boxed.free_backbuffer();
        DeleteObject(boxed.bg_brush);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // 393x852 inside 800x852 -> dx=203, dw=393
        assert_eq!(aspect_fit_rect(800, 852, 393, 852), (203, 0, 393, 852));
        let (x0, y0) = client_to_norm(203, 0, 800, 852, 393, 852);
        assert!((x0 - 0.0).abs() < 1e-6 && (y0 - 0.0).abs() < 1e-6);
        let (x1, y1) = client_to_norm(203 + 393, 852, 800, 852, 393, 852);
        assert!((x1 - 1.0).abs() < 1e-6 && (y1 - 1.0).abs() < 1e-6);
        // Outside left letterbox clamps to 0.0
        let (xc, _) = client_to_norm(-50, 426, 800, 852, 393, 852);
        assert_eq!(xc, 0.0);
    }

    #[test]
    fn vk_to_hid_maps_common_keys() {
        assert_eq!(vk_to_hid_usage(0x41), Some(0x04)); // 'A'
        assert_eq!(vk_to_hid_usage(0x5A), Some(0x1D)); // 'Z'
        assert_eq!(vk_to_hid_usage(0x0D), Some(0x28)); // Enter
        assert_eq!(vk_to_hid_usage(0x08), Some(0x2A)); // Backspace
        assert_eq!(vk_to_hid_usage(0x20), Some(0x2C)); // Space
        assert_eq!(vk_to_hid_usage(0x25), Some(0x50)); // Left arrow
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
        // All 50 rapid moves coalesce to the final position (0.59, 0.69).
        assert_eq!(
            q.pop_next(&mut last_move, Duration::from_millis(8)).as_deref(),
            Some("touch move 0.59000 0.69000")
        );
        // `touch up` clears any pending intermediate move and emits immediately.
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
        // 2x2 solid red BGRA frame rendered into 5x5 client area at dx=0, dy=0, dw=4, dh=4
        // -> rightmost column (x=4) and bottom row (y=4) must be filled with BG_BGRA (no 1px garbage).
        let red_px = [0u8, 0, 255, 255];
        let src: Vec<u8> = (0..4).flat_map(|_| red_px).collect();
        let mut dst = vec![0xDEAD_BEEFu32; 25];
        render_frame_to_dib(&mut dst, 5, 5, &src, 2, 2, 0, 0, 4, 4);
        let red_u32 = u32::from_le_bytes([0, 0, 255, 255]);
        for y in 0..5 {
            for x in 0..5 {
                let want = if x < 4 && y < 4 { red_u32 } else { BG_BGRA };
                assert_eq!(dst[y * 5 + x], want, "pixel ({x},{y})");
            }
        }
    }
}
