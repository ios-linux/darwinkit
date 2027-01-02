//! Shared `FRM1`/`FRM2` dirty-rect wire protocol codec and runtime-detected AVX2/scalar
//! BGRA bilinear scaler + partial-rect blitter (Wave Q / E10, Seam B with `rawview.rs`).
//!
//! ## `FRM2` Wire Contract (Little-Endian)
//! - Header (`28` bytes):
//!   - `0..4`   `magic: [u8; 4] = *b"FRM2"`
//!   - `4..12`  `seq: u64`
//!   - `12..16` `width: u32`
//!   - `16..20` `height: u32`
//!   - `20..24` `stride: u32` (`>= width * 4`, 4-byte aligned; supports padded producer strides)
//!   - `24..26` `rect_count: u16` (`0` = 0-byte heartbeat; full-frame uses `FRM1` or 1 full rect)
//!   - `26..28` `flags: u16` (`bit 0` = `FRM2_FLAG_KEYFRAME`, `bit 1` = `FRM2_FLAG_PARTIAL`,
//!     `bit 2` = `FRM2_FLAG_RING_V4_DAMAGE`)
//! - Followed by `rect_count` **interleaved** dirty-rect entries, each:
//!   - Rect header (`20` bytes LE): `(x: u32, y: u32, w: u32, h: u32, payload_len: u32)`
//!   - Immediately followed by `payload_len` (`== w * h * 4`) raw packed BGRA pixel bytes.
//! - Backward compatible with `FRM1` (`32`-byte header + full-frame BGRA payload) on the same stream.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

pub const FRM1_MAGIC: [u8; 4] = *b"FRM1";
pub const FRM1_HDR_LEN: usize = 32;

pub const FRM2_MAGIC: [u8; 4] = *b"FRM2";
pub const FRM2_HDR_LEN: usize = 28;
pub const FRM2_RECT_HDR_LEN: usize = 20;
pub const FRM2_FLAG_KEYFRAME: u16 = 1 << 0;
pub const FRM2_FLAG_PARTIAL: u16 = 1 << 1;
pub const FRM2_FLAG_RING_V4_DAMAGE: u16 = 1 << 2;

pub const MAX_FRAME_DIM: u32 = 8192;
pub const MAX_FRM2_RECTS: usize = 256;

/// Solid letterbox background color (`#121214`, little-endian BGRA).
pub const BG_BGRA: u32 = u32::from_le_bytes([0x14, 0x12, 0x12, 0xFF]);

/// Single dirty rectangle in source framebuffer pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl DirtyRect {
    pub fn payload_len(self) -> Option<u32> {
        let px = self.w.checked_mul(self.h)?;
        px.checked_mul(4)
    }

    pub fn fits_in(self, frame_w: u32, frame_h: u32) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some_and(|e| e <= frame_w)
            && self.y.checked_add(self.h).is_some_and(|e| e <= frame_h)
    }
}

/// Decoded 28-byte `FRM2` frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frm2Header {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub rect_count: u16,
    pub flags: u16,
}

/// Decoded 20-byte `FRM2` dirty-rect header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frm2RectHeader {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub payload_len: u32,
}

/// Decoded frame metadata returned after applying an `FRM1` or `FRM2` frame onto a canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrameInfo {
    pub is_frm2: bool,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub wire_bytes: usize,
    /// `None` means full frame update; `Some(rects)` means incremental dirty-rect update.
    pub dirty_rects: Option<Vec<DirtyRect>>,
}

/// Encodes a 32-byte little-endian `FRM1` header.
pub fn encode_frm1_header(w: u32, h: u32, stride: u32, seq: u64, t_ns: u64) -> [u8; FRM1_HDR_LEN] {
    let mut hdr = [0u8; FRM1_HDR_LEN];
    hdr[0..4].copy_from_slice(&FRM1_MAGIC);
    hdr[4..8].copy_from_slice(&w.to_le_bytes());
    hdr[8..12].copy_from_slice(&h.to_le_bytes());
    hdr[12..16].copy_from_slice(&stride.to_le_bytes());
    hdr[16..24].copy_from_slice(&seq.to_le_bytes());
    hdr[24..32].copy_from_slice(&t_ns.to_le_bytes());
    hdr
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

/// Encodes a 28-byte little-endian `FRM2` frame header.
pub fn encode_frm2_header(h: &Frm2Header) -> [u8; FRM2_HDR_LEN] {
    let mut out = [0u8; FRM2_HDR_LEN];
    out[0..4].copy_from_slice(&FRM2_MAGIC);
    out[4..12].copy_from_slice(&h.seq.to_le_bytes());
    out[12..16].copy_from_slice(&h.width.to_le_bytes());
    out[16..20].copy_from_slice(&h.height.to_le_bytes());
    out[20..24].copy_from_slice(&h.stride.to_le_bytes());
    out[24..26].copy_from_slice(&h.rect_count.to_le_bytes());
    out[26..28].copy_from_slice(&h.flags.to_le_bytes());
    out
}

/// Decodes a 28-byte little-endian `FRM2` frame header.
pub fn decode_frm2_header(hdr: &[u8; FRM2_HDR_LEN]) -> Option<Frm2Header> {
    if hdr[0..4] != FRM2_MAGIC {
        return None;
    }
    let seq = u64::from_le_bytes(hdr[4..12].try_into().ok()?);
    let width = u32::from_le_bytes(hdr[12..16].try_into().ok()?);
    let height = u32::from_le_bytes(hdr[16..20].try_into().ok()?);
    let stride = u32::from_le_bytes(hdr[20..24].try_into().ok()?);
    let rect_count = u16::from_le_bytes(hdr[24..26].try_into().ok()?);
    let flags = u16::from_le_bytes(hdr[26..28].try_into().ok()?);
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return None;
    }
    let min_stride = width.saturating_mul(4);
    let max_stride = MAX_FRAME_DIM.saturating_mul(8);
    if stride < min_stride
        || stride > max_stride
        || (stride % 4) != 0
        || (rect_count as usize) > MAX_FRM2_RECTS
    {
        return None;
    }
    Some(Frm2Header {
        seq,
        width,
        height,
        stride,
        rect_count,
        flags,
    })
}

/// Encodes a 20-byte little-endian `FRM2` dirty-rect header.
pub fn encode_frm2_rect_header(r: &Frm2RectHeader) -> [u8; FRM2_RECT_HDR_LEN] {
    let mut out = [0u8; FRM2_RECT_HDR_LEN];
    out[0..4].copy_from_slice(&r.x.to_le_bytes());
    out[4..8].copy_from_slice(&r.y.to_le_bytes());
    out[8..12].copy_from_slice(&r.w.to_le_bytes());
    out[12..16].copy_from_slice(&r.h.to_le_bytes());
    out[16..20].copy_from_slice(&r.payload_len.to_le_bytes());
    out
}

/// Decodes a 20-byte little-endian `FRM2` dirty-rect header.
pub fn decode_frm2_rect_header(
    hdr: &[u8; FRM2_RECT_HDR_LEN],
    frame_w: u32,
    frame_h: u32,
) -> Option<Frm2RectHeader> {
    let x = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
    let y = u32::from_le_bytes(hdr[4..8].try_into().ok()?);
    let w = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    let h = u32::from_le_bytes(hdr[12..16].try_into().ok()?);
    let payload_len = u32::from_le_bytes(hdr[16..20].try_into().ok()?);
    let rect = DirtyRect { x, y, w, h };
    if !rect.fits_in(frame_w, frame_h) {
        return None;
    }
    if rect.payload_len() != Some(payload_len) {
        return None;
    }
    Some(Frm2RectHeader {
        x,
        y,
        w,
        h,
        payload_len,
    })
}

/// Encodes a full `FRM1` packet (32-byte header + full BGRA frame bytes).
pub fn encode_frm1_packet(w: u32, h: u32, seq: u64, t_ns: u64, bgra: &[u8]) -> Option<Vec<u8>> {
    let stride = w.checked_mul(4)?;
    let need = (stride as usize).checked_mul(h as usize)?;
    if bgra.len() < need {
        return None;
    }
    let mut out = Vec::with_capacity(FRM1_HDR_LEN + need);
    out.extend_from_slice(&encode_frm1_header(w, h, stride, seq, t_ns));
    out.extend_from_slice(&bgra[..need]);
    Some(out)
}

/// Encodes an `FRM2` dirty-rect packet with interleaved 20-byte rect headers + packed BGRA
/// payloads, falling back automatically to an `FRM1` full-frame packet when `rects` is empty
/// or the total dirty area covers >= 75% of the frame.
pub fn encode_frm2_or_frm1_packet(
    w: u32,
    h: u32,
    seq: u64,
    t_ns: u64,
    bgra: &[u8],
    rects: &[DirtyRect],
) -> Option<Vec<u8>> {
    let stride = w.checked_mul(4)?;
    let full_bytes = (stride as usize).checked_mul(h as usize)?;
    if bgra.len() < full_bytes {
        return None;
    }
    let valid_rects: Vec<DirtyRect> = rects
        .iter()
        .copied()
        .filter(|r| r.fits_in(w, h))
        .take(MAX_FRM2_RECTS)
        .collect();
    if valid_rects.is_empty() {
        return encode_frm1_packet(w, h, seq, t_ns, bgra);
    }
    let dirty_bytes: usize = valid_rects
        .iter()
        .filter_map(|r| r.payload_len().map(|n| n as usize))
        .sum();
    if dirty_bytes * 4 >= full_bytes * 3 {
        return encode_frm1_packet(w, h, seq, t_ns, bgra);
    }

    let total_cap = FRM2_HDR_LEN + valid_rects.len() * FRM2_RECT_HDR_LEN + dirty_bytes;
    let mut out = Vec::with_capacity(total_cap);
    let hdr = Frm2Header {
        seq,
        width: w,
        height: h,
        stride,
        rect_count: valid_rects.len() as u16,
        flags: FRM2_FLAG_PARTIAL,
    };
    out.extend_from_slice(&encode_frm2_header(&hdr));
    let src_stride = stride as usize;
    for r in &valid_rects {
        let payload_len = r.payload_len()?;
        let rh = Frm2RectHeader {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
            payload_len,
        };
        out.extend_from_slice(&encode_frm2_rect_header(&rh));
        let rx_bytes = (r.x as usize) * 4;
        let row_bytes = (r.w as usize) * 4;
        for row in 0..(r.h as usize) {
            let off = (r.y as usize + row) * src_stride + rx_bytes;
            out.extend_from_slice(&bgra[off..off + row_bytes]);
        }
    }
    Some(out)
}

/// Applies a packed dirty-rect BGRA payload into a persistent full-frame BGRA canvas.
pub fn blit_dirty_rect_to_canvas(
    canvas: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    rect: DirtyRect,
    payload: &[u8],
) -> bool {
    if !rect.fits_in(frame_w, frame_h) {
        return false;
    }
    let Some(need) = rect.payload_len().map(|n| n as usize) else {
        return false;
    };
    let stride = (frame_w as usize) * 4;
    if canvas.len() < stride * (frame_h as usize) || payload.len() < need {
        return false;
    }
    let rx_bytes = (rect.x as usize) * 4;
    let row_bytes = (rect.w as usize) * 4;
    for row in 0..(rect.h as usize) {
        let dst_off = (rect.y as usize + row) * stride + rx_bytes;
        let src_off = row * row_bytes;
        canvas[dst_off..dst_off + row_bytes]
            .copy_from_slice(&payload[src_off..src_off + row_bytes]);
    }
    true
}

fn read_full_resumable<R: Read>(reader: &mut R, buf: &mut [u8], stop: &AtomicBool) -> bool {
    let mut off = 0usize;
    while off < buf.len() {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        match reader.read(&mut buf[off..]) {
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

/// Reads the next `FRM1` or `FRM2` frame from `reader` and updates `(canvas_w, canvas_h, canvas)`
/// in-place, returning `Some(DecodedFrameInfo)` or `None` on EOF / protocol error / stop.
pub fn read_next_frame_into_canvas<R: Read>(
    reader: &mut R,
    canvas_w: &mut u32,
    canvas_h: &mut u32,
    canvas: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    stop: &AtomicBool,
) -> Option<DecodedFrameInfo> {
    let mut magic = [0u8; 4];
    if !read_full_resumable(reader, &mut magic, stop) {
        return None;
    }

    if magic == FRM1_MAGIC {
        let mut hdr = [0u8; FRM1_HDR_LEN];
        hdr[0..4].copy_from_slice(&magic);
        if !read_full_resumable(reader, &mut hdr[4..], stop) {
            return None;
        }
        let (w, h, stride, seq, _t_ns) = decode_frm1_header(&hdr)?;
        let need = (stride as usize).checked_mul(h as usize)?;
        if canvas.len() != need {
            canvas.resize(need, 0);
        }
        if !read_full_resumable(reader, canvas, stop) {
            return None;
        }
        *canvas_w = w;
        *canvas_h = h;
        return Some(DecodedFrameInfo {
            is_frm2: false,
            width: w,
            height: h,
            seq,
            wire_bytes: FRM1_HDR_LEN + need,
            dirty_rects: None,
        });
    }

    if magic == FRM2_MAGIC {
        let mut hdr = [0u8; FRM2_HDR_LEN];
        hdr[0..4].copy_from_slice(&magic);
        if !read_full_resumable(reader, &mut hdr[4..], stop) {
            return None;
        }
        let h = decode_frm2_header(&hdr)?;
        let packed_stride = (h.width as usize).checked_mul(4)?;
        let full_need = packed_stride.checked_mul(h.height as usize)?;
        let resized = *canvas_w != h.width || *canvas_h != h.height || canvas.len() != full_need;
        if resized {
            canvas.resize(full_need, 0);
            *canvas_w = h.width;
            *canvas_h = h.height;
        }

        // Per Seam B contract with M7 `rawview.rs`: `rect_count == 0` has 0 payload bytes
        // (zero-damage heartbeat; full-frame updates use `FRM1` or a 1-rect `FRM2_FLAG_KEYFRAME`).
        if h.rect_count == 0 {
            return Some(DecodedFrameInfo {
                is_frm2: true,
                width: h.width,
                height: h.height,
                seq: h.seq,
                wire_bytes: FRM2_HDR_LEN,
                dirty_rects: Some(Vec::new()),
            });
        }

        let mut wire_bytes = FRM2_HDR_LEN;
        let mut rects = Vec::with_capacity(h.rect_count as usize);
        let mut rhdr_buf = [0u8; FRM2_RECT_HDR_LEN];
        for _ in 0..h.rect_count {
            if !read_full_resumable(reader, &mut rhdr_buf, stop) {
                return None;
            }
            let rh = decode_frm2_rect_header(&rhdr_buf, h.width, h.height)?;
            let plen = rh.payload_len as usize;
            if scratch.len() < plen {
                scratch.resize(plen, 0);
            }
            if !read_full_resumable(reader, &mut scratch[..plen], stop) {
                return None;
            }
            let rect = DirtyRect {
                x: rh.x,
                y: rh.y,
                w: rh.w,
                h: rh.h,
            };
            if !blit_dirty_rect_to_canvas(canvas, h.width, h.height, rect, &scratch[..plen]) {
                return None;
            }
            rects.push(rect);
            wire_bytes += FRM2_RECT_HDR_LEN + plen;
        }

        let is_keyframe = (h.flags & FRM2_FLAG_KEYFRAME) != 0;
        return Some(DecodedFrameInfo {
            is_frm2: true,
            width: h.width,
            height: h.height,
            seq: h.seq,
            wire_bytes,
            // Force a full destination repaint on resize or keyframe.
            dirty_rects: if resized || is_keyframe {
                None
            } else {
                Some(rects)
            },
        });
    }

    None
}

// =================================================================================================
// Runtime-detected AVX2 + Bit-Exact Scalar BGRA Bilinear Scaler & Partial-Rect Blitter
// =================================================================================================

/// Precomputed horizontal 16.16 fixed-point sampling tables for fast AVX2 & scalar row scaling.
struct HorizScaleTable {
    fw: usize,
    draw_w: usize,
    ox0: Vec<usize>,
    ox1: Vec<usize>,
    fx: Vec<i32>,
    ix: Vec<i32>,
}

impl HorizScaleTable {
    const fn empty() -> Self {
        Self {
            fw: 0,
            draw_w: 0,
            ox0: Vec::new(),
            ox1: Vec::new(),
            fx: Vec::new(),
            ix: Vec::new(),
        }
    }

    fn ensure(&mut self, fw: usize, draw_w: usize) {
        if self.fw == fw && self.draw_w == draw_w && self.ox0.len() == draw_w {
            return;
        }
        self.ox0.clear();
        self.ox1.clear();
        self.fx.clear();
        self.ix.clear();
        self.ox0.reserve(draw_w);
        self.ox1.reserve(draw_w);
        self.fx.reserve(draw_w);
        self.ix.reserve(draw_w);

        let max_x = fw.saturating_sub(1);
        let x_step = if draw_w > 1 {
            (((fw as u64) << 16) / draw_w as u64) as u32
        } else {
            0
        };
        let mut x_acc = x_step / 2;
        for _ in 0..draw_w {
            let x0 = ((x_acc >> 16) as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let fx = ((x_acc & 0xFFFF) >> 8) as i32; // 0..=255
            self.ox0.push(x0 * 4);
            self.ox1.push(x1 * 4);
            self.fx.push(fx);
            self.ix.push(256 - fx);
            x_acc = x_acc.saturating_add(x_step);
        }
        self.fw = fw;
        self.draw_w = draw_w;
    }
}

/// Returns `true` when the runtime CPU supports AVX2 (always `false` on ARM64 / non-x86_64).
#[inline]
pub fn cpu_has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Bit-exact scalar BGRA bilinear row scaler (used on ARM64, non-AVX2 x86_64, and AVX2 tail).
#[inline]
fn scale_row_scalar(
    dst_slice: &mut [u32],
    r0: &[u8],
    r1: &[u8],
    ox0: &[usize],
    ox1: &[usize],
    fx: &[i32],
    ix: &[i32],
    fy: i32,
    iy: i32,
) {
    let n = dst_slice.len();
    for i in 0..n {
        let o0 = ox0[i];
        let o1 = ox1[i];
        let fxi = fx[i] as u32;
        let ixi = ix[i] as u32;
        let fyu = fy as u32;
        let iyu = iy as u32;
        let w00 = ixi * iyu;
        let w10 = fxi * iyu;
        let w01 = ixi * fyu;
        let w11 = fxi * fyu;
        let b = ((r0[o0] as u32 * w00
            + r0[o1] as u32 * w10
            + r1[o0] as u32 * w01
            + r1[o1] as u32 * w11
            + 32768)
            >> 16) as u8;
        let g = ((r0[o0 + 1] as u32 * w00
            + r0[o1 + 1] as u32 * w10
            + r1[o0 + 1] as u32 * w01
            + r1[o1 + 1] as u32 * w11
            + 32768)
            >> 16) as u8;
        let r = ((r0[o0 + 2] as u32 * w00
            + r0[o1 + 2] as u32 * w10
            + r1[o0 + 2] as u32 * w01
            + r1[o1 + 2] as u32 * w11
            + 32768)
            >> 16) as u8;
        dst_slice[i] = u32::from_le_bytes([b, g, r, 0xFF]);
    }
}

/// Runtime-detected AVX2 BGRA bilinear row scaler processing 8 destination pixels per vector
/// iteration, mathematically **100% bit-exact** with [`scale_row_scalar`] across every odd/even size.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scale_row_avx2(
    dst_slice: &mut [u32],
    r0: &[u8],
    r1: &[u8],
    ox0: &[usize],
    ox1: &[usize],
    fx: &[i32],
    ix: &[i32],
    fy: i32,
    iy: i32,
) {
    use std::arch::x86_64::*;

    let n = dst_slice.len();
    let chunks = n / 8;
    let v_fy = _mm256_set1_epi32(fy);
    let v_iy = _mm256_set1_epi32(iy);
    let v_round = _mm256_set1_epi32(32768);
    let v_mask_ff = _mm256_set1_epi32(0xFF);
    let v_alpha = _mm256_set1_epi32(0xFF00_0000u32 as i32);

    let r0_ptr = r0.as_ptr();
    let r1_ptr = r1.as_ptr();

    #[inline(always)]
    unsafe fn load_u32_as_i32(base: *const u8, byte_off: usize) -> i32 {
        std::ptr::read_unaligned(base.add(byte_off) as *const i32)
    }

    for c in 0..chunks {
        let base = c * 8;
        // Every offset in ox0/ox1 is guaranteed `<= (fw - 1) * 4`, so `off + 4 <= r0.len()`.
        let o0_0 = *ox0.get_unchecked(base);
        let o0_1 = *ox0.get_unchecked(base + 1);
        let o0_2 = *ox0.get_unchecked(base + 2);
        let o0_3 = *ox0.get_unchecked(base + 3);
        let o0_4 = *ox0.get_unchecked(base + 4);
        let o0_5 = *ox0.get_unchecked(base + 5);
        let o0_6 = *ox0.get_unchecked(base + 6);
        let o0_7 = *ox0.get_unchecked(base + 7);

        let o1_0 = *ox1.get_unchecked(base);
        let o1_1 = *ox1.get_unchecked(base + 1);
        let o1_2 = *ox1.get_unchecked(base + 2);
        let o1_3 = *ox1.get_unchecked(base + 3);
        let o1_4 = *ox1.get_unchecked(base + 4);
        let o1_5 = *ox1.get_unchecked(base + 5);
        let o1_6 = *ox1.get_unchecked(base + 6);
        let o1_7 = *ox1.get_unchecked(base + 7);

        let p00 = _mm256_setr_epi32(
            load_u32_as_i32(r0_ptr, o0_0),
            load_u32_as_i32(r0_ptr, o0_1),
            load_u32_as_i32(r0_ptr, o0_2),
            load_u32_as_i32(r0_ptr, o0_3),
            load_u32_as_i32(r0_ptr, o0_4),
            load_u32_as_i32(r0_ptr, o0_5),
            load_u32_as_i32(r0_ptr, o0_6),
            load_u32_as_i32(r0_ptr, o0_7),
        );
        let p10 = _mm256_setr_epi32(
            load_u32_as_i32(r0_ptr, o1_0),
            load_u32_as_i32(r0_ptr, o1_1),
            load_u32_as_i32(r0_ptr, o1_2),
            load_u32_as_i32(r0_ptr, o1_3),
            load_u32_as_i32(r0_ptr, o1_4),
            load_u32_as_i32(r0_ptr, o1_5),
            load_u32_as_i32(r0_ptr, o1_6),
            load_u32_as_i32(r0_ptr, o1_7),
        );
        let p01 = _mm256_setr_epi32(
            load_u32_as_i32(r1_ptr, o0_0),
            load_u32_as_i32(r1_ptr, o0_1),
            load_u32_as_i32(r1_ptr, o0_2),
            load_u32_as_i32(r1_ptr, o0_3),
            load_u32_as_i32(r1_ptr, o0_4),
            load_u32_as_i32(r1_ptr, o0_5),
            load_u32_as_i32(r1_ptr, o0_6),
            load_u32_as_i32(r1_ptr, o0_7),
        );
        let p11 = _mm256_setr_epi32(
            load_u32_as_i32(r1_ptr, o1_0),
            load_u32_as_i32(r1_ptr, o1_1),
            load_u32_as_i32(r1_ptr, o1_2),
            load_u32_as_i32(r1_ptr, o1_3),
            load_u32_as_i32(r1_ptr, o1_4),
            load_u32_as_i32(r1_ptr, o1_5),
            load_u32_as_i32(r1_ptr, o1_6),
            load_u32_as_i32(r1_ptr, o1_7),
        );

        let v_fx = _mm256_loadu_si256(fx.as_ptr().add(base) as *const __m256i);
        let v_ix = _mm256_loadu_si256(ix.as_ptr().add(base) as *const __m256i);
        let v_w00 = _mm256_mullo_epi32(v_ix, v_iy);
        let v_w10 = _mm256_mullo_epi32(v_fx, v_iy);
        let v_w01 = _mm256_mullo_epi32(v_ix, v_fy);
        let v_w11 = _mm256_mullo_epi32(v_fx, v_fy);

        // Blue channel (byte 0)
        let b00 = _mm256_and_si256(p00, v_mask_ff);
        let b10 = _mm256_and_si256(p10, v_mask_ff);
        let b01 = _mm256_and_si256(p01, v_mask_ff);
        let b11 = _mm256_and_si256(p11, v_mask_ff);
        let b_sum = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(b00, v_w00), _mm256_mullo_epi32(b10, v_w10)),
            _mm256_add_epi32(
                _mm256_add_epi32(_mm256_mullo_epi32(b01, v_w01), _mm256_mullo_epi32(b11, v_w11)),
                v_round,
            ),
        );
        let b_out = _mm256_srli_epi32(b_sum, 16);

        // Green channel (byte 1)
        let g00 = _mm256_and_si256(_mm256_srli_epi32(p00, 8), v_mask_ff);
        let g10 = _mm256_and_si256(_mm256_srli_epi32(p10, 8), v_mask_ff);
        let g01 = _mm256_and_si256(_mm256_srli_epi32(p01, 8), v_mask_ff);
        let g11 = _mm256_and_si256(_mm256_srli_epi32(p11, 8), v_mask_ff);
        let g_sum = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(g00, v_w00), _mm256_mullo_epi32(g10, v_w10)),
            _mm256_add_epi32(
                _mm256_add_epi32(_mm256_mullo_epi32(g01, v_w01), _mm256_mullo_epi32(g11, v_w11)),
                v_round,
            ),
        );
        let g_out = _mm256_slli_epi32(_mm256_srli_epi32(g_sum, 16), 8);

        // Red channel (byte 2)
        let r00 = _mm256_and_si256(_mm256_srli_epi32(p00, 16), v_mask_ff);
        let r10 = _mm256_and_si256(_mm256_srli_epi32(p10, 16), v_mask_ff);
        let r01 = _mm256_and_si256(_mm256_srli_epi32(p01, 16), v_mask_ff);
        let r11 = _mm256_and_si256(_mm256_srli_epi32(p11, 16), v_mask_ff);
        let r_sum = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(r00, v_w00), _mm256_mullo_epi32(r10, v_w10)),
            _mm256_add_epi32(
                _mm256_add_epi32(_mm256_mullo_epi32(r01, v_w01), _mm256_mullo_epi32(r11, v_w11)),
                v_round,
            ),
        );
        let r_out = _mm256_slli_epi32(_mm256_srli_epi32(r_sum, 16), 16);

        let px = _mm256_or_si256(_mm256_or_si256(b_out, g_out), _mm256_or_si256(r_out, v_alpha));
        _mm256_storeu_si256(dst_slice.as_mut_ptr().add(base) as *mut __m256i, px);
    }

    let tail = chunks * 8;
    if tail < n {
        scale_row_scalar(
            &mut dst_slice[tail..],
            r0,
            r1,
            &ox0[tail..],
            &ox1[tail..],
            &fx[tail..],
            &ix[tail..],
            fy,
            iy,
        );
    }
}

/// Computes merged destination row ranges `[start..end)` affected by `dirty_rects` when scaling
/// `fh -> draw_h`, accounting for ±1 bilinear filter tap support.
pub fn dirty_dest_row_ranges(
    fh: usize,
    draw_h: usize,
    dirty_rects: &[DirtyRect],
) -> Vec<(usize, usize)> {
    if fh == 0 || draw_h == 0 || dirty_rects.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(dirty_rects.len());
    let scale = draw_h as f64 / fh as f64;
    for r in dirty_rects {
        if r.h == 0 {
            continue;
        }
        let sy0 = (r.y as usize).saturating_sub(1);
        let sy1 = ((r.y as usize).saturating_add(r.h as usize).saturating_add(1)).min(fh);
        let dy0 = ((sy0 as f64 * scale).floor() as usize).saturating_sub(1).min(draw_h);
        let dy1 = (((sy1 as f64 * scale).ceil() as usize).saturating_add(1)).min(draw_h);
        if dy0 < dy1 {
            ranges.push((dy0, dy1));
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

/// Scales/blits top-down BGRA `src (fw x fh)` into top-down 32-bit BGRA `dst (cw x ch)` at
/// `(dx, dy, dw, dh)` using runtime-detected AVX2 on `x86_64` (with bit-exact scalar fallback on
/// ARM64 & non-AVX2 CPUs).
///
/// When `dirty_rects` is `Some(rects)`, assumes letterbox bands and untouched pixels in `dst` are
/// already populated from the previous frame and rescales **only** the affected destination rows
/// (partial-rect blitter).
#[allow(clippy::too_many_arguments)]
pub fn render_frame_to_dib_ex(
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
    dirty_rects: Option<&[DirtyRect]>,
    force_scalar: bool,
) {
    if cw == 0 || ch == 0 || dst.len() < cw * ch {
        return;
    }
    let dx = dx.min(cw);
    let dy = dy.min(ch);
    let bot_start = dy.saturating_add(dh).min(ch);
    if dirty_rects.is_none() {
        if dy > 0 {
            dst[..dy * cw].fill(BG_BGRA);
        }
        if bot_start < ch {
            dst[bot_start * cw..ch * cw].fill(BG_BGRA);
        }
    }
    if fw == 0 || fh == 0 || dw == 0 || dh == 0 || src.len() < fw * fh * 4 {
        dst[..cw * ch].fill(BG_BGRA);
        return;
    }
    let right_start = dx.saturating_add(dw).min(cw);
    let draw_w = right_start.saturating_sub(dx);
    let draw_h = bot_start.saturating_sub(dy);
    if draw_w == 0 || draw_h == 0 {
        return;
    }

    let row_ranges = match dirty_rects {
        Some(rects) => dirty_dest_row_ranges(fh, draw_h, rects),
        None => vec![(0, draw_h)],
    };
    if row_ranges.is_empty() {
        return;
    }

    if draw_w == fw && draw_h == fh {
        let row_bytes = fw * 4;
        for (ys, ye) in row_ranges {
            for y in ys..ye {
                let row = &mut dst[(dy + y) * cw..(dy + y + 1) * cw];
                if dirty_rects.is_none() {
                    if dx > 0 {
                        row[..dx].fill(BG_BGRA);
                    }
                    if right_start < cw {
                        row[right_start..].fill(BG_BGRA);
                    }
                }
                let srow = &src[y * row_bytes..(y + 1) * row_bytes];
                // SAFETY: `row[dx..right_start]` has `draw_w == fw` u32s (`row_bytes` bytes) and
                // does not overlap `srow`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        srow.as_ptr(),
                        row[dx..right_start].as_mut_ptr() as *mut u8,
                        row_bytes,
                    );
                }
            }
        }
        return;
    }

    let use_avx2 = !force_scalar && cpu_has_avx2();

    thread_local! {
        static X_TABLE: std::cell::RefCell<HorizScaleTable> =
            const { std::cell::RefCell::new(HorizScaleTable::empty()) };
    }

    X_TABLE.with(|cell| {
        let mut table = cell.borrow_mut();
        table.ensure(fw, draw_w);
        let max_y = fh - 1;
        let y_step = if draw_h > 1 {
            (((fh as u64) << 16) / draw_h as u64) as u32
        } else {
            0
        };
        let y_init = y_step / 2;
        let src_stride = fw * 4;

        for (ys, ye) in row_ranges {
            let mut y_acc = y_init.saturating_add(y_step.saturating_mul(ys as u32));
            for y in ys..ye {
                let row = &mut dst[(dy + y) * cw..(dy + y + 1) * cw];
                if dirty_rects.is_none() {
                    if dx > 0 {
                        row[..dx].fill(BG_BGRA);
                    }
                    if right_start < cw {
                        row[right_start..].fill(BG_BGRA);
                    }
                }
                let y0 = ((y_acc >> 16) as usize).min(max_y);
                let y1 = (y0 + 1).min(max_y);
                let fy = ((y_acc & 0xFFFF) >> 8) as i32;
                let iy = 256 - fy;
                let r0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
                let r1 = &src[y1 * src_stride..(y1 + 1) * src_stride];

                #[cfg(target_arch = "x86_64")]
                if use_avx2 {
                    // SAFETY: `cpu_has_avx2()` checked `is_x86_feature_detected!("avx2")`, and
                    // `table.ox0`/`table.ox1` entries are all `<= (fw - 1) * 4`.
                    unsafe {
                        scale_row_avx2(
                            &mut row[dx..right_start],
                            r0,
                            r1,
                            &table.ox0,
                            &table.ox1,
                            &table.fx,
                            &table.ix,
                            fy,
                            iy,
                        );
                    }
                } else {
                    scale_row_scalar(
                        &mut row[dx..right_start],
                        r0,
                        r1,
                        &table.ox0,
                        &table.ox1,
                        &table.fx,
                        &table.ix,
                        fy,
                        iy,
                    );
                }

                #[cfg(not(target_arch = "x86_64"))]
                {
                    let _ = use_avx2;
                    scale_row_scalar(
                        &mut row[dx..right_start],
                        r0,
                        r1,
                        &table.ox0,
                        &table.ox1,
                        &table.fx,
                        &table.ix,
                        fy,
                        iy,
                    );
                }

                y_acc = y_acc.saturating_add(y_step);
            }
        }
    });
}

/// Full-frame convenience wrapper using runtime AVX2 detection.
#[allow(clippy::too_many_arguments)]
pub fn render_frame_to_dib(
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
    render_frame_to_dib_ex(dst, cw, ch, src, fw, fh, dx, dy, dw, dh, None, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_pattern_bgra(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut out = vec![0u8; w * h * 4];
        let mut state = seed.wrapping_add(0x9E37_79B9);
        for px in out.chunks_exact_mut(4) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            px[0] = (state & 0xFF) as u8;
            px[1] = ((state >> 8) & 0xFF) as u8;
            px[2] = ((state >> 16) & 0xFF) as u8;
            px[3] = 0xFF;
        }
        out
    }

    #[test]
    fn frm2_header_and_interleaved_rect_wire_layout_exact_bytes() {
        let hdr = Frm2Header {
            seq: 0x0102_0304_0506_0708,
            width: 393,
            height: 852,
            stride: 393 * 4 + 64, // padded producer stride must be accepted
            rect_count: 2,
            flags: FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE,
        };
        let raw = encode_frm2_header(&hdr);
        assert_eq!(raw.len(), 28);
        assert_eq!(&raw[0..4], b"FRM2");
        assert_eq!(u64::from_le_bytes(raw[4..12].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(u32::from_le_bytes(raw[12..16].try_into().unwrap()), 393);
        assert_eq!(u32::from_le_bytes(raw[16..20].try_into().unwrap()), 852);
        assert_eq!(u32::from_le_bytes(raw[20..24].try_into().unwrap()), 393 * 4 + 64);
        assert_eq!(u16::from_le_bytes(raw[24..26].try_into().unwrap()), 2);
        assert_eq!(
            u16::from_le_bytes(raw[26..28].try_into().unwrap()),
            FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE
        );
        assert_eq!(decode_frm2_header(&raw), Some(hdr));

        // Stride smaller than width * 4 or unaligned must still be rejected.
        let mut bad_stride = raw;
        bad_stride[20..24].copy_from_slice(&(393u32 * 4 - 4).to_le_bytes());
        assert_eq!(decode_frm2_header(&bad_stride), None);

        // rect_count == 0 carries 0 payload bytes even if FRM2_FLAG_KEYFRAME is set.
        let hb_hdr = encode_frm2_header(&Frm2Header {
            seq: 99,
            width: 16,
            height: 16,
            stride: 64,
            rect_count: 0,
            flags: FRM2_FLAG_KEYFRAME,
        });
        let mut hb_cur = Cursor::new(hb_hdr.to_vec());
        let (mut hbw, mut hbh) = (0u32, 0u32);
        let (mut hb_canvas, mut hb_scratch) = (Vec::new(), Vec::new());
        let hb_info = read_next_frame_into_canvas(
            &mut hb_cur,
            &mut hbw,
            &mut hbh,
            &mut hb_canvas,
            &mut hb_scratch,
            &AtomicBool::new(false),
        )
        .expect("0-rect FRM2 frame");
        assert_eq!(hb_info.wire_bytes, FRM2_HDR_LEN);
        assert_eq!(hb_info.dirty_rects, Some(Vec::new()));

        let rh = Frm2RectHeader {
            x: 10,
            y: 20,
            w: 30,
            h: 40,
            payload_len: 30 * 40 * 4,
        };
        let rraw = encode_frm2_rect_header(&rh);
        assert_eq!(rraw.len(), 20);
        assert_eq!(decode_frm2_rect_header(&rraw, 393, 852), Some(rh));
        // Out-of-bounds rect or mismatched payload_len rejected cleanly.
        assert_eq!(decode_frm2_rect_header(&rraw, 25, 852), None);
    }

    #[test]
    fn frm2_ten_percent_damage_is_under_15_percent_of_frm1_and_reconstructs_exact_pixels() {
        let (w, h) = (400u32, 800u32);
        let base_frame = make_pattern_bgra(w as usize, h as usize, 1);
        let mut updated_frame = base_frame.clone();
        // Mutate a 10% area dirty rect (400x80 = 32,000 / 320,000 = 10.0% of frame).
        let rect = DirtyRect {
            x: 0,
            y: 200,
            w: 400,
            h: 80,
        };
        for y in rect.y..(rect.y + rect.h) {
            for x in rect.x..(rect.x + rect.w) {
                let off = ((y * w + x) as usize) * 4;
                updated_frame[off] = 0x11;
                updated_frame[off + 1] = 0x77;
                updated_frame[off + 2] = 0xEE;
                updated_frame[off + 3] = 0xFF;
            }
        }

        let frm1_pkt = encode_frm1_packet(w, h, 1, 100, &base_frame).unwrap();
        let frm2_pkt = encode_frm2_or_frm1_packet(w, h, 2, 200, &updated_frame, &[rect]).unwrap();
        assert_eq!(&frm2_pkt[0..4], b"FRM2");
        assert!(
            frm2_pkt.len() * 100 <= frm1_pkt.len() * 15,
            "10% damage FRM2 ({} B) exceeded 15% of FRM1 ({} B)",
            frm2_pkt.len(),
            frm1_pkt.len()
        );

        let mut wire = Vec::new();
        wire.extend_from_slice(&frm1_pkt);
        wire.extend_from_slice(&frm2_pkt);

        let mut cursor = Cursor::new(wire);
        let stop = AtomicBool::new(false);
        let (mut cw, mut ch) = (0u32, 0u32);
        let mut canvas = Vec::new();
        let mut scratch = Vec::new();

        let f1 = read_next_frame_into_canvas(&mut cursor, &mut cw, &mut ch, &mut canvas, &mut scratch, &stop).unwrap();
        assert!(!f1.is_frm2);
        assert!(f1.dirty_rects.is_none());
        assert_eq!(canvas, base_frame);

        let f2 = read_next_frame_into_canvas(&mut cursor, &mut cw, &mut ch, &mut canvas, &mut scratch, &stop).unwrap();
        assert!(f2.is_frm2);
        assert_eq!(f2.seq, 2);
        assert_eq!(f2.dirty_rects, Some(vec![rect]));
        assert_eq!(canvas, updated_frame);
    }

    #[test]
    fn frm2_falls_back_to_frm1_when_empty_or_full_frame() {
        let (w, h) = (32u32, 32u32);
        let frame = make_pattern_bgra(32, 32, 7);
        let p_empty = encode_frm2_or_frm1_packet(w, h, 1, 0, &frame, &[]).unwrap();
        assert_eq!(&p_empty[0..4], b"FRM1");

        let p_full = encode_frm2_or_frm1_packet(
            w,
            h,
            2,
            0,
            &frame,
            &[DirtyRect { x: 0, y: 0, w, h }],
        )
        .unwrap();
        assert_eq!(&p_full[0..4], b"FRM1");
    }

    #[test]
    fn avx2_bgra_scaler_is_bit_exact_with_scalar_across_odd_and_even_sizes() {
        let cases = [
            (1, 1, 1, 1, 0, 0, 1, 1),
            (3, 5, 7, 11, 0, 0, 7, 11),
            (17, 19, 31, 29, 1, 2, 29, 25),
            (64, 64, 64, 64, 0, 0, 64, 64),
            (127, 253, 85, 171, 3, 5, 79, 161),
            (393, 852, 401, 871, 4, 9, 393, 853),
            (603, 1311, 319, 691, 2, 1, 315, 689),
        ];
        for (idx, &(fw, fh, cw, ch, dx, dy, dw, dh)) in cases.iter().enumerate() {
            let src = make_pattern_bgra(fw, fh, idx as u32 + 42);
            let mut dst_auto = vec![0xDEAD_BEEFu32; cw * ch];
            let mut dst_scalar = vec![0xDEAD_BEEFu32; cw * ch];
            render_frame_to_dib_ex(&mut dst_auto, cw, ch, &src, fw, fh, dx, dy, dw, dh, None, false);
            render_frame_to_dib_ex(&mut dst_scalar, cw, ch, &src, fw, fh, dx, dy, dw, dh, None, true);
            assert_eq!(
                dst_auto, dst_scalar,
                "AVX2/auto vs scalar mismatch for case {idx}: ({fw}x{fh} -> {cw}x{ch} rect {dx},{dy} {dw}x{dh})"
            );
        }
    }

    #[test]
    fn partial_dirty_rect_blitter_matches_full_frame_render_bit_for_bit() {
        let (fw, fh) = (121usize, 243usize);
        let (cw, ch) = (87usize, 175usize);
        let (dx, dy, dw, dh) = (3usize, 5usize, 81usize, 165usize);

        let mut src = make_pattern_bgra(fw, fh, 99);
        let mut dst_inc = vec![0u32; cw * ch];
        render_frame_to_dib_ex(&mut dst_inc, cw, ch, &src, fw, fh, dx, dy, dw, dh, None, false);

        // Mutate a 10% region in the middle of src and apply ONLY partial dirty-rect blit.
        let dirty = DirtyRect {
            x: 15,
            y: 90,
            w: 80,
            h: 35,
        };
        for y in dirty.y..(dirty.y + dirty.h) {
            for x in dirty.x..(dirty.x + dirty.w) {
                let o = ((y as usize) * fw + (x as usize)) * 4;
                src[o] = (x & 0xFF) as u8;
                src[o + 1] = (y & 0xFF) as u8;
                src[o + 2] = 0xCC;
                src[o + 3] = 0xFF;
            }
        }
        render_frame_to_dib_ex(
            &mut dst_inc,
            cw,
            ch,
            &src,
            fw,
            fh,
            dx,
            dy,
            dw,
            dh,
            Some(&[dirty]),
            false,
        );

        let mut dst_full = vec![0u32; cw * ch];
        render_frame_to_dib_ex(&mut dst_full, cw, ch, &src, fw, fh, dx, dy, dw, dh, None, false);
        assert_eq!(dst_inc, dst_full);
    }
}
