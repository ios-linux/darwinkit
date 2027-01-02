//! Self-contained offline HTML DVR trace generator (`darwinkit-trace.html`, `FEAT-S-DX` / Wave S).
//!
//! Captures simulator frame thumbnails (JPEG/PNG), Accessibility tree snapshots, network requests,
//! and device/app logs into one zero-dependency, CSP-safe, XSS-hardened offline HTML file with
//! timeline scrubbing, interactive AX bounding-box inspection, network waterfall, and log search.
//!
//! Seam B (`M7` `ring_hdr` v4 / `FRM2` interoperability):
//! - Decodes both legacy full-frame `FRM1` (`b"FRM1"`) and dirty-rect delta `FRM2` (`b"FRM2"`)
//!   frame packets via [`FrameStreamDecoder`], compositing partial damage rectangles cleanly onto
//!   a persistent BGRA framebuffer.
//! - Directly captures frames from [`crate::ring::Ring`] on Unix hosts (`capture_from_ring`),
//!   automatically skipping unchanged frames when `FRM2` reports zero damage rects.

use anyhow::{bail, ensure, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Magic header for full-frame BGRA packets (`rawview.rs`).
pub const FRM1_MAGIC: [u8; 4] = *b"FRM1";
/// Header length of `FRM1`: magic(4) + w(4) + h(4) + stride(4) + seq(8) + t_ns(8).
pub const FRM1_HDR_LEN: usize = 32;
/// Magic header for dirty-rect delta BGRA packets (`ring_hdr` v4 / `FRM2`, Seam B with `rawview.rs` & `frm2.rs`).
pub const FRM2_MAGIC: [u8; 4] = *b"FRM2";
/// Canonical 28-byte LE `FRM2` wire header:
/// `magic[4] | seq: u64 | width: u32 | height: u32 | stride: u32 | rect_count: u16 | flags: u16`.
pub const FRM2_HDR_LEN: usize = 28;
/// Canonical 20-byte LE `FRM2` per-rect header preceding `payload_len` raw packed BGRA bytes:
/// `x: u32 | y: u32 | w: u32 | h: u32 | payload_len: u32`.
pub const FRM2_RECT_HDR_LEN: usize = 20;
/// `FRM2` flags bitmask (shared with M7 `rawview.rs` & M4 `frm2.rs`).
pub const FRM2_FLAG_KEYFRAME: u16 = 1 << 0;
pub const FRM2_FLAG_PARTIAL: u16 = 1 << 1;
pub const FRM2_FLAG_RING_V4_DAMAGE: u16 = 1 << 2;
/// Maximum allowed frame dimension (matches `rawview.rs::MAX_FRAME_DIM`).
pub const MAX_FRAME_DIM: u32 = 8192;
/// Maximum dirty rects permitted in a single `FRM2` packet (bounds untrusted allocation).
pub const MAX_DIRTY_RECTS: u16 = 256;

static DVR_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One dirty/damaged pixel rectangle inside a framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl DirtyRect {
    pub fn area(&self) -> u64 {
        u64::from(self.w) * u64::from(self.h)
    }

    pub fn within(&self, frame_w: u32, frame_h: u32) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some_and(|e| e <= frame_w)
            && self.y.checked_add(self.h).is_some_and(|e| e <= frame_h)
    }
}

/// A decoded BGRA frame together with any dirty-rect metadata carried by `FRM2` / `ring_hdr` v4.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub w: u32,
    pub h: u32,
    pub seq: u64,
    pub t_ns: u64,
    /// Tightly packed BGRA pixels (`w * 4 * h` bytes).
    pub bgra: Vec<u8>,
    /// Regions damaged since the previous frame (empty on full keyframes or identical frames).
    pub dirty_rects: Vec<DirtyRect>,
    /// True for `FRM1` frames and `FRM2` keyframes (`(flags & FRM2_FLAG_KEYFRAME) != 0`;
    /// `rect_count == 0` is an unchanged heartbeat).
    pub is_keyframe: bool,
}

/// Stateful decoder that accepts both `FRM1` full frames and `FRM2` dirty-rect delta packets
/// and maintains a composited BGRA framebuffer across frames.
#[derive(Clone, Debug, Default)]
pub struct FrameStreamDecoder {
    w: u32,
    h: u32,
    buf: Vec<u8>,
    last_seq: u64,
}

impl FrameStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current framebuffer dimensions `(w, h)` if at least one keyframe has been decoded.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        (self.w > 0 && self.h > 0).then_some((self.w, self.h))
    }

    /// Latest decoded frame sequence number.
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Decodes a single `FRM1` (32B header) or canonical `FRM2` (28B header + interleaved 20B rect
    /// headers) packet and updates the internal compositor buffer.
    pub fn decode_packet(&mut self, packet: &[u8]) -> Result<DecodedFrame> {
        self.decode_packet_with_time(packet, 0)
    }

    /// Decodes a single `FRM1` or canonical `FRM2` packet using `fallback_t_ns` for `FRM2` frames
    /// (which omit wire timestamps in the 28-byte header).
    pub fn decode_packet_with_time(&mut self, packet: &[u8], fallback_t_ns: u64) -> Result<DecodedFrame> {
        ensure!(packet.len() >= 4, "frame packet truncated ({} bytes)", packet.len());
        let magic: [u8; 4] = packet[0..4].try_into().unwrap();

        match magic {
            FRM1_MAGIC => {
                ensure!(
                    packet.len() >= FRM1_HDR_LEN,
                    "FRM1 header truncated ({} bytes)",
                    packet.len()
                );
                let w = u32::from_le_bytes(packet[4..8].try_into().unwrap());
                let h = u32::from_le_bytes(packet[8..12].try_into().unwrap());
                let stride = u32::from_le_bytes(packet[12..16].try_into().unwrap());
                let seq = u64::from_le_bytes(packet[16..24].try_into().unwrap());
                let t_ns = u64::from_le_bytes(packet[24..32].try_into().unwrap());
                ensure!(
                    w > 0 && h > 0 && w <= MAX_FRAME_DIM && h <= MAX_FRAME_DIM,
                    "invalid frame dimensions {w}x{h}"
                );
                let row_bytes = (w as usize)
                    .checked_mul(4)
                    .ok_or_else(|| anyhow::anyhow!("row byte overflow"))?;
                ensure!(
                    (stride as usize) >= row_bytes,
                    "invalid stride {stride} for width {w}"
                );
                let full_bytes = row_bytes
                    .checked_mul(h as usize)
                    .ok_or_else(|| anyhow::anyhow!("frame byte overflow"))?;
                let src_bytes = (stride as usize)
                    .checked_mul(h as usize)
                    .ok_or_else(|| anyhow::anyhow!("src frame overflow"))?;
                let payload = packet
                    .get(FRM1_HDR_LEN..FRM1_HDR_LEN.saturating_add(src_bytes))
                    .ok_or_else(|| anyhow::anyhow!("FRM1 payload truncated"))?;
                self.w = w;
                self.h = h;
                self.buf.resize(full_bytes, 0);
                if stride as usize == row_bytes {
                    self.buf.copy_from_slice(payload);
                } else {
                    for y in 0..h as usize {
                        let s = y * (stride as usize);
                        let d = y * row_bytes;
                        self.buf[d..d + row_bytes].copy_from_slice(&payload[s..s + row_bytes]);
                    }
                }
                self.last_seq = seq;
                Ok(DecodedFrame {
                    w,
                    h,
                    seq,
                    t_ns,
                    bgra: self.buf.clone(),
                    dirty_rects: vec![DirtyRect { x: 0, y: 0, w, h }],
                    is_keyframe: true,
                })
            }
            FRM2_MAGIC => {
                ensure!(
                    packet.len() >= FRM2_HDR_LEN,
                    "FRM2 header truncated ({} bytes)",
                    packet.len()
                );
                let seq = u64::from_le_bytes(packet[4..12].try_into().unwrap());
                let w = u32::from_le_bytes(packet[12..16].try_into().unwrap());
                let h = u32::from_le_bytes(packet[16..20].try_into().unwrap());
                let stride = u32::from_le_bytes(packet[20..24].try_into().unwrap());
                let rect_count = u16::from_le_bytes(packet[24..26].try_into().unwrap());
                let flags = u16::from_le_bytes(packet[26..28].try_into().unwrap());

                ensure!(
                    w > 0 && h > 0 && w <= MAX_FRAME_DIM && h <= MAX_FRAME_DIM,
                    "invalid FRM2 frame dimensions {w}x{h}"
                );
                let row_bytes = (w as usize)
                    .checked_mul(4)
                    .ok_or_else(|| anyhow::anyhow!("row byte overflow"))?;
                ensure!(
                    (stride as usize) >= row_bytes,
                    "invalid FRM2 stride {stride} for width {w}"
                );
                let full_bytes = row_bytes
                    .checked_mul(h as usize)
                    .ok_or_else(|| anyhow::anyhow!("frame byte overflow"))?;
                ensure!(
                    rect_count <= MAX_DIRTY_RECTS,
                    "FRM2 rect_count {rect_count} exceeds limit {MAX_DIRTY_RECTS}"
                );

                // rect_count == 0 is a 0-payload-byte unchanged/no-damage heartbeat (NOT a keyframe).
                if rect_count == 0 {
                    ensure!(
                        packet.len() == FRM2_HDR_LEN,
                        "FRM2 zero-rect heartbeat must have 0 payload bytes (got {} total)",
                        packet.len()
                    );
                    ensure!(
                        self.w == w && self.h == h && self.buf.len() == full_bytes,
                        "FRM2 no-damage heartbeat {w}x{h} received without prior matching frame ({}x{})",
                        self.w,
                        self.h
                    );
                    self.last_seq = seq;
                    return Ok(DecodedFrame {
                        w,
                        h,
                        seq,
                        t_ns: fallback_t_ns,
                        bgra: self.buf.clone(),
                        dirty_rects: Vec::new(),
                        is_keyframe: false,
                    });
                }

                let is_keyframe = (flags & FRM2_FLAG_KEYFRAME) != 0;
                if is_keyframe {
                    self.w = w;
                    self.h = h;
                    self.buf.resize(full_bytes, 0);
                } else {
                    ensure!(
                        self.w == w && self.h == h && self.buf.len() == full_bytes,
                        "FRM2 delta packet {w}x{h} received without matching prior keyframe ({}x{})",
                        self.w,
                        self.h
                    );
                }

                let mut pos = FRM2_HDR_LEN;
                let mut rects = Vec::with_capacity(rect_count as usize);
                for _ in 0..rect_count {
                    let rhdr = packet
                        .get(pos..pos + FRM2_RECT_HDR_LEN)
                        .ok_or_else(|| anyhow::anyhow!("FRM2 20-byte rect header truncated"))?;
                    pos += FRM2_RECT_HDR_LEN;
                    let rect = DirtyRect {
                        x: u32::from_le_bytes(rhdr[0..4].try_into().unwrap()),
                        y: u32::from_le_bytes(rhdr[4..8].try_into().unwrap()),
                        w: u32::from_le_bytes(rhdr[8..12].try_into().unwrap()),
                        h: u32::from_le_bytes(rhdr[12..16].try_into().unwrap()),
                    };
                    let payload_len = u32::from_le_bytes(rhdr[16..20].try_into().unwrap()) as usize;
                    ensure!(
                        rect.within(w, h),
                        "FRM2 dirty rect {:?} out of bounds for {w}x{h}",
                        rect
                    );
                    let r_row = (rect.w as usize)
                        .checked_mul(4)
                        .ok_or_else(|| anyhow::anyhow!("rect row overflow"))?;
                    let expected_bytes = r_row
                        .checked_mul(rect.h as usize)
                        .ok_or_else(|| anyhow::anyhow!("rect bytes overflow"))?;
                    ensure!(
                        payload_len == expected_bytes,
                        "FRM2 rect payload_len {payload_len} != w*h*4 ({expected_bytes})"
                    );
                    let patch = packet
                        .get(pos..pos.saturating_add(payload_len))
                        .ok_or_else(|| anyhow::anyhow!("FRM2 rect pixel patch truncated"))?;
                    pos += payload_len;
                    for ry in 0..rect.h as usize {
                        let dst_y = rect.y as usize + ry;
                        let dst_off = dst_y * row_bytes + (rect.x as usize) * 4;
                        let src_off = ry * r_row;
                        self.buf[dst_off..dst_off + r_row]
                            .copy_from_slice(&patch[src_off..src_off + r_row]);
                    }
                    rects.push(rect);
                }
                self.last_seq = seq;
                Ok(DecodedFrame {
                    w,
                    h,
                    seq,
                    t_ns: fallback_t_ns,
                    bgra: self.buf.clone(),
                    dirty_rects: rects,
                    is_keyframe,
                })
            }
            other => bail!("unsupported frame magic {:?}", other),
        }
    }
}

/// Computes the tight dirty bounding rectangle between two tightly packed BGRA frames.
/// Returns `None` when the frames are byte-identical.
pub fn compute_dirty_rect(prev_bgra: &[u8], cur_bgra: &[u8], w: u32, h: u32) -> Option<DirtyRect> {
    let row_bytes = (w as usize).checked_mul(4)?;
    let total = row_bytes.checked_mul(h as usize)?;
    if prev_bgra.len() < total || cur_bgra.len() < total || w == 0 || h == 0 {
        return Some(DirtyRect { x: 0, y: 0, w, h });
    }
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for y in 0..h as usize {
        let ro = y * row_bytes;
        let a = &prev_bgra[ro..ro + row_bytes];
        let b = &cur_bgra[ro..ro + row_bytes];
        if a == b {
            continue;
        }
        let yu = y as u32;
        if yu < min_y {
            min_y = yu;
        }
        if yu >= max_y {
            max_y = yu + 1;
        }
        for x in 0..w as usize {
            let po = x * 4;
            if a[po..po + 4] != b[po..po + 4] {
                let xu = x as u32;
                if xu < min_x {
                    min_x = xu;
                }
                if xu >= max_x {
                    max_x = xu + 1;
                }
            }
        }
    }
    if min_x < max_x && min_y < max_y {
        Some(DirtyRect {
            x: min_x,
            y: min_y,
            w: max_x - min_x,
            h: max_y - min_y,
        })
    } else {
        None
    }
}

/// Encodes a canonical 28-byte-header `FRM2` (`b"FRM2"`) packet from `cur_bgra` (and optional `prev_bgra`).
///
/// - When `prev_bgra` is `Some` and frames are byte-identical, emits a 28-byte zero-rect heartbeat
///   (`rect_count = 0`, `flags = FRM2_FLAG_PARTIAL`, 0 payload bytes).
/// - When `prev_bgra` is `Some` and dirty area is `<= 60%` of the frame, emits a partial delta
///   (`rect_count = 1`, `flags = FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE`) with a 20-byte rect header.
/// - Otherwise emits a keyframe (`rect_count = 1`, full-frame rect `(0,0,w,h)`, `flags = FRM2_FLAG_KEYFRAME`).
pub fn encode_frm2_delta(
    prev_bgra: Option<&[u8]>,
    cur_bgra: &[u8],
    w: u32,
    h: u32,
    seq: u64,
    _t_ns: u64,
) -> Result<Vec<u8>> {
    let row_bytes = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("width overflow"))?;
    let total = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow::anyhow!("frame overflow"))?;
    ensure!(
        w > 0 && h > 0 && w <= MAX_FRAME_DIM && h <= MAX_FRAME_DIM,
        "invalid frame dimensions {w}x{h}"
    );
    ensure!(cur_bgra.len() >= total, "cur_bgra too small for {w}x{h}");

    if let Some(prev) = prev_bgra.filter(|p| p.len() >= total) {
        match compute_dirty_rect(prev, cur_bgra, w, h) {
            None => {
                // Zero-damage unchanged heartbeat: 28-byte header, rect_count = 0, 0 payload bytes.
                return encode_frm2_with_flags(cur_bgra, w, h, seq, &[], FRM2_FLAG_PARTIAL);
            }
            Some(rect) => {
                let full_area = u64::from(w) * u64::from(h);
                if rect.area() * 10 <= full_area * 6 {
                    return encode_frm2_with_flags(
                        cur_bgra,
                        w,
                        h,
                        seq,
                        &[rect],
                        FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE,
                    );
                }
            }
        }
    }
    // Full keyframe: 1 full-frame rect with FRM2_FLAG_KEYFRAME.
    let full_rect = DirtyRect { x: 0, y: 0, w, h };
    encode_frm2_with_flags(cur_bgra, w, h, seq, &[full_rect], FRM2_FLAG_KEYFRAME)
}

/// Encodes an explicit list of dirty rects into a canonical `FRM2` (`b"FRM2"`) packet
/// (`28`-byte header + interleaved `20`-byte rect headers & BGRA payloads).
pub fn encode_frm2_rects(
    cur_bgra: &[u8],
    w: u32,
    h: u32,
    seq: u64,
    _t_ns: u64,
    rects: &[DirtyRect],
) -> Result<Vec<u8>> {
    ensure!(!rects.is_empty(), "encode_frm2_rects requires at least one dirty rect");
    encode_frm2_with_flags(
        cur_bgra,
        w,
        h,
        seq,
        rects,
        FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE,
    )
}

/// Encodes a canonical `FRM2` wire frame with explicit `flags` and `rects` (0 rects = heartbeat).
pub fn encode_frm2_with_flags(
    cur_bgra: &[u8],
    w: u32,
    h: u32,
    seq: u64,
    rects: &[DirtyRect],
    flags: u16,
) -> Result<Vec<u8>> {
    ensure!(
        rects.len() <= MAX_DIRTY_RECTS as usize,
        "too many dirty rects ({})",
        rects.len()
    );
    let row_bytes = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("width overflow"))?;
    let total = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow::anyhow!("frame overflow"))?;
    ensure!(cur_bgra.len() >= total, "cur_bgra too small for {w}x{h}");

    let mut out = Vec::with_capacity(FRM2_HDR_LEN + rects.len() * (FRM2_RECT_HDR_LEN + 64));
    out.extend_from_slice(&FRM2_MAGIC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&(row_bytes as u32).to_le_bytes());
    out.extend_from_slice(&(rects.len() as u16).to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    debug_assert_eq!(out.len(), FRM2_HDR_LEN);

    for r in rects {
        ensure!(r.within(w, h), "dirty rect {:?} out of bounds for {w}x{h}", r);
        let r_row = (r.w as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("rect row overflow"))?;
        let payload_len = u32::try_from(
            r_row
                .checked_mul(r.h as usize)
                .ok_or_else(|| anyhow::anyhow!("rect payload overflow"))?,
        )
        .map_err(|_| anyhow::anyhow!("rect payload exceeds u32::MAX"))?;
        out.extend_from_slice(&r.x.to_le_bytes());
        out.extend_from_slice(&r.y.to_le_bytes());
        out.extend_from_slice(&r.w.to_le_bytes());
        out.extend_from_slice(&r.h.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        for ry in 0..r.h as usize {
            let src_off = (r.y as usize + ry) * row_bytes + (r.x as usize) * 4;
            out.extend_from_slice(&cur_bgra[src_off..src_off + r_row]);
        }
    }
    Ok(out)
}

/// Encodes BGRA pixels (downscaled so longest side <= `max_dim`) to JPEG bytes.
pub fn encode_bgra_thumbnail_jpeg(
    bgra: &[u8],
    w: u32,
    h: u32,
    stride: u32,
    quality: u8,
    max_dim: u32,
) -> Result<(Vec<u8>, u32, u32)> {
    ensure!(w > 0 && h > 0, "empty frame dimensions {w}x{h}");
    let row_bytes = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("width overflow"))?;
    ensure!(
        (stride as usize) >= row_bytes && bgra.len() >= (stride as usize).saturating_mul(h as usize),
        "BGRA buffer smaller than stride*h"
    );
    let max_dim = max_dim.max(1);
    let div = w.max(h).div_ceil(max_dim).max(1) as usize;
    let ow = (w as usize).div_ceil(div);
    let oh = (h as usize).div_ceil(div);
    let mut rgb = Vec::with_capacity(ow * oh * 3);
    for by in 0..oh {
        let y0 = by * div;
        let y1 = (y0 + div).min(h as usize);
        for bx in 0..ow {
            let x0 = bx * div;
            let x1 = (x0 + div).min(w as usize);
            let mut acc = [0u32; 3];
            let mut count = 0u32;
            for y in y0..y1 {
                let row = y * (stride as usize);
                for x in x0..x1 {
                    let o = row + x * 4;
                    acc[0] += u32::from(bgra[o + 2]);
                    acc[1] += u32::from(bgra[o + 1]);
                    acc[2] += u32::from(bgra[o]);
                    count += 1;
                }
            }
            let c = count.max(1);
            rgb.push((acc[0] / c) as u8);
            rgb.push((acc[1] / c) as u8);
            rgb.push((acc[2] / c) as u8);
        }
    }
    let mut jpeg = Vec::with_capacity((ow * oh / 4).max(1024));
    let enc = jpeg_encoder::Encoder::new(&mut jpeg, quality.clamp(1, 100));
    enc.encode(&rgb, ow as u16, oh as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| anyhow::anyhow!("JPEG thumbnail encode failed: {e}"))?;
    Ok((jpeg, ow as u32, oh as u32))
}

/// One video frame stored in a DVR trace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrFrame {
    pub t_ms: u64,
    pub mime: String,
    pub data_b64: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_rects: Vec<DirtyRect>,
}

/// Lightweight accessibility node embedded inside a DVR trace snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrAxElement {
    #[serde(rename = "ref")]
    pub r: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub frame: [f64; 4],
    pub enabled: bool,
    pub focused: bool,
    pub layer: String,
}

/// One accessibility tree snapshot at timestamp `t_ms`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrAxSnapshot {
    pub t_ms: u64,
    pub screen: (f64, f64),
    pub front: Vec<String>,
    pub elements: Vec<DvrAxElement>,
}

/// One recorded network request in a DVR trace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrNetEvent {
    pub t_ms: u64,
    pub id: String,
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One recorded log entry in a DVR trace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrLogEvent {
    pub t_ms: u64,
    pub level: String,
    pub source: String,
    pub message: String,
}

/// Complete offline DVR trace serialized into `darwinkit-trace.html`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DvrTrace {
    pub schema: u32,
    pub title: String,
    pub device: String,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_bundle_id: Option<String>,
    pub started_unix_ms: u64,
    pub duration_ms: u64,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub frames: Vec<DvrFrame>,
    pub ax_snapshots: Vec<DvrAxSnapshot>,
    pub net_events: Vec<DvrNetEvent>,
    pub logs: Vec<DvrLogEvent>,
}

/// Summary statistics returned after writing `darwinkit-trace.html`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DvrWriteStats {
    pub path: String,
    pub bytes: usize,
    pub frames: usize,
    pub ax_snapshots: usize,
    pub net_events: usize,
    pub logs: usize,
}

impl DvrTrace {
    pub fn new(title: impl Into<String>, device: impl Into<String>, platform: impl Into<String>) -> Self {
        Self {
            schema: 1,
            title: title.into(),
            device: device.into(),
            platform: platform.into(),
            result: "recorded".into(),
            ..Default::default()
        }
    }

    /// Encodes a raw BGRA frame into a JPEG thumbnail and appends it to the trace.
    pub fn push_bgra_frame(
        &mut self,
        t_ms: u64,
        w: u32,
        h: u32,
        stride: u32,
        bgra: &[u8],
        quality: u8,
        max_dim: u32,
        dirty_rects: Vec<DirtyRect>,
    ) -> Result<()> {
        let (jpg, ow, oh) = encode_bgra_thumbnail_jpeg(bgra, w, h, stride, quality, max_dim)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpg);
        self.frames.push(DvrFrame {
            t_ms,
            mime: "image/jpeg".into(),
            data_b64: b64,
            width: ow,
            height: oh,
            dirty_rects,
        });
        if t_ms > self.duration_ms {
            self.duration_ms = t_ms;
        }
        Ok(())
    }

    /// Appends a frame decoded by [`FrameStreamDecoder`] (`FRM1` or `FRM2`).
    pub fn push_decoded_frame(
        &mut self,
        t_ms: u64,
        frame: &DecodedFrame,
        quality: u8,
        max_dim: u32,
    ) -> Result<()> {
        let stride = frame.w.saturating_mul(4);
        self.push_bgra_frame(
            t_ms,
            frame.w,
            frame.h,
            stride,
            &frame.bgra,
            quality,
            max_dim,
            frame.dirty_rects.clone(),
        )
    }

    /// Captures the newest frame directly from a live simulator [`crate::ring::Ring`].
    /// Returns `Ok(true)` if a frame was captured, `Ok(false)` if the ring had no frame yet.
    #[cfg(unix)]
    pub fn capture_from_ring(
        &mut self,
        ring: &mut crate::ring::Ring,
        t_ms: u64,
        quality: u8,
        max_dim: u32,
    ) -> Result<bool> {
        let Some(f) = ring.latest() else {
            return Ok(false);
        };
        let rect = vec![DirtyRect {
            x: 0,
            y: 0,
            w: f.w,
            h: f.h,
        }];
        self.push_bgra_frame(t_ms, f.w, f.h, f.stride, &f.bgra, quality, max_dim, rect)?;
        Ok(true)
    }

    /// Appends a live [`crate::ax::Snapshot`] into the DVR trace.
    #[cfg(unix)]
    pub fn push_ax_snapshot(&mut self, t_ms: u64, snap: &crate::ax::Snapshot) {
        let elements = snap
            .elements
            .iter()
            .filter(|e| !e.offscreen)
            .map(|e| DvrAxElement {
                r: e.r.clone(),
                role: e.role.clone(),
                label: e.label.clone(),
                value: e.value.clone(),
                frame: e.frame,
                enabled: e.enabled,
                focused: e.focused,
                layer: e.layer.clone(),
            })
            .collect();
        self.ax_snapshots.push(DvrAxSnapshot {
            t_ms,
            screen: snap.screen,
            front: snap.front.clone(),
            elements,
        });
        if t_ms > self.duration_ms {
            self.duration_ms = t_ms;
        }
    }

    pub fn push_net(&mut self, ev: DvrNetEvent) {
        if ev.t_ms > self.duration_ms {
            self.duration_ms = ev.t_ms;
        }
        self.net_events.push(ev);
    }

    pub fn push_log(&mut self, ev: DvrLogEvent) {
        if ev.t_ms > self.duration_ms {
            self.duration_ms = ev.t_ms;
        }
        self.logs.push(ev);
    }

    /// Renders a completely self-contained, zero-CDN, CSP-safe `darwinkit-trace.html` document.
    pub fn render_html(&self) -> Result<String> {
        let raw_json = serde_json::to_string(self).context("serializing DVR trace")?;
        let safe_json = escape_json_for_html_script(&raw_json);
        let safe_title = escape_html_text(&self.title);
        Ok(format!(
            r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'unsafe-inline';">
<title>{safe_title} — DarwinKit DVR Trace</title>
<style>
:root {{ color-scheme: dark; --bg: #0f1117; --card: #181c26; --border: #2b3245; --fg: #e6ebf5; --muted: #8b95ad; --acc: #4f8cff; --ok: #34d399; --err: #f87171; --warn: #fbbf24; }}
* {{ box-sizing: border-box; }}
body {{ margin: 0; font: 13px/1.45 ui-sans-serif, system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--fg); }}
header {{ display: flex; flex-wrap: wrap; align-items: center; gap: 12px; padding: 10px 16px; border-bottom: 1px solid var(--border); background: var(--card); }}
header h1 {{ margin: 0; font-size: 15px; font-weight: 600; }}
.meta {{ color: var(--muted); font-size: 12px; }}
.badge {{ padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; background: #232a3b; }}
.controls {{ display: flex; align-items: center; gap: 10px; padding: 10px 16px; border-bottom: 1px solid var(--border); background: #131722; }}
button {{ background: #232a3b; color: var(--fg); border: 1px solid var(--border); border-radius: 6px; padding: 4px 10px; cursor: pointer; font: inherit; }}
button:hover {{ border-color: var(--acc); }}
#scrubber {{ flex: 1; accent-color: var(--acc); }}
.grid {{ display: grid; grid-template-columns: minmax(280px, 420px) 1fr; gap: 12px; padding: 12px 16px; height: calc(100vh - 104px); }}
@media (max-width: 900px) {{ .grid {{ grid-template-columns: 1fr; height: auto; }} }}
.panel {{ background: var(--card); border: 1px solid var(--border); border-radius: 8px; display: flex; flex-direction: column; overflow: hidden; min-height: 0; }}
.panel h2 {{ margin: 0; padding: 8px 12px; font-size: 12px; text-transform: uppercase; letter-spacing: .06em; color: var(--muted); border-bottom: 1px solid var(--border); display: flex; justify-content: space-between; align-items: center; }}
.stage {{ position: relative; flex: 1; display: flex; align-items: center; justify-content: center; background: #07090d; overflow: hidden; padding: 8px; }}
.frame-box {{ position: relative; display: inline-block; max-width: 100%; max-height: 100%; }}
#frame-img {{ display: block; max-width: 100%; max-height: calc(100vh - 180px); object-fit: contain; border-radius: 6px; }}
#ax-overlay {{ position: absolute; inset: 0; pointer-events: none; }}
.ax-rect {{ position: absolute; border: 1px solid rgba(79,140,255,0.65); background: rgba(79,140,255,0.08); }}
.right {{ display: grid; grid-template-rows: 1fr 1fr 1fr; gap: 12px; min-height: 0; }}
.scroll {{ flex: 1; overflow: auto; padding: 6px 10px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
.row {{ padding: 3px 6px; border-radius: 4px; border-bottom: 1px solid rgba(255,255,255,0.04); white-space: pre-wrap; word-break: break-word; }}
.row.active {{ background: rgba(79,140,255,0.18); }}
.row.err {{ color: var(--err); }}
.row.warn {{ color: var(--warn); }}
input[type=search] {{ background: #0f1117; color: var(--fg); border: 1px solid var(--border); border-radius: 4px; padding: 2px 6px; font: inherit; width: 160px; }}
</style>
</head>
<body>
<header>
  <h1 id="hdr-title"></h1>
  <span class="badge" id="hdr-result"></span>
  <span class="meta" id="hdr-meta"></span>
</header>
<div class="controls">
  <button id="btn-play" type="button">Play</button>
  <button id="btn-prev" type="button">Prev</button>
  <button id="btn-next" type="button">Next</button>
  <input id="scrubber" type="range" min="0" max="0" value="0" aria-label="Timeline scrubber">
  <span class="meta" id="lbl-time">0 ms</span>
  <label class="meta"><input id="chk-ax" type="checkbox" checked> AX Overlay</label>
</div>
<main class="grid">
  <section class="panel">
    <h2><span>Screen</span><span id="lbl-frame"></span></h2>
    <div class="stage">
      <div class="frame-box">
        <img id="frame-img" alt="Recorded simulator frame">
        <div id="ax-overlay"></div>
      </div>
    </div>
  </section>
  <div class="right">
    <section class="panel">
      <h2><span>Accessibility Tree</span><span id="lbl-ax">0 elements</span></h2>
      <div class="scroll" id="ax-list"></div>
    </section>
    <section class="panel">
      <h2><span>Network</span><span id="lbl-net">0 requests</span></h2>
      <div class="scroll" id="net-list"></div>
    </section>
    <section class="panel">
      <h2><span>Logs</span><input id="log-filter" type="search" placeholder="Filter logs..."></h2>
      <div class="scroll" id="log-list"></div>
    </section>
  </div>
</main>
<script id="dk-trace-data" type="application/json">{safe_json}</script>
<script>
"use strict";
(function () {{
  const dataEl = document.getElementById("dk-trace-data");
  const trace = JSON.parse(dataEl.textContent || "{{}}");
  const frames = Array.isArray(trace.frames) ? trace.frames : [];
  const snaps = Array.isArray(trace.ax_snapshots) ? trace.ax_snapshots : [];
  const nets = Array.isArray(trace.net_events) ? trace.net_events : [];
  const logs = Array.isArray(trace.logs) ? trace.logs : [];

  document.getElementById("hdr-title").textContent = trace.title || "DarwinKit DVR Trace";
  document.getElementById("hdr-result").textContent = trace.result || "recorded";
  document.getElementById("hdr-meta").textContent =
    [trace.device, trace.platform, trace.app_bundle_id, (trace.duration_ms || 0) + " ms"].filter(Boolean).join(" · ");

  const scrubber = document.getElementById("scrubber");
  const maxT = Math.max(trace.duration_ms || 0, frames.length ? frames[frames.length - 1].t_ms : 0, 0);
  scrubber.max = String(maxT);

  const img = document.getElementById("frame-img");
  const overlay = document.getElementById("ax-overlay");
  const axList = document.getElementById("ax-list");
  const netList = document.getElementById("net-list");
  const logList = document.getElementById("log-list");
  const logFilter = document.getElementById("log-filter");
  const chkAx = document.getElementById("chk-ax");

  let curT = 0, playing = false, timer = 0;

  function latestAt(arr, t) {{
    let best = null;
    for (let i = 0; i < arr.length; i++) {{
      if (arr[i].t_ms <= t) best = arr[i]; else break;
    }}
    return best || (arr.length ? arr[0] : null);
  }}

  function renderAt(t) {{
    curT = Math.max(0, Math.min(maxT, t));
    scrubber.value = String(curT);
    document.getElementById("lbl-time").textContent = curT + " / " + maxT + " ms";

    const fr = latestAt(frames, curT);
    if (fr) {{
      img.src = "data:" + (fr.mime || "image/jpeg") + ";base64," + fr.data_b64;
      document.getElementById("lbl-frame").textContent = fr.width + "x" + fr.height + " @ " + fr.t_ms + " ms";
    }}

    const snap = latestAt(snaps, curT);
    overlay.replaceChildren();
    axList.replaceChildren();
    if (snap && Array.isArray(snap.elements)) {{
      document.getElementById("lbl-ax").textContent = snap.elements.length + " elements @ " + snap.t_ms + " ms";
      const sw = (snap.screen && snap.screen[0]) || 1, sh = (snap.screen && snap.screen[1]) || 1;
      for (const el of snap.elements) {{
        const row = document.createElement("div");
        row.className = "row";
        row.textContent = "@" + el.ref + " " + el.role + (el.label ? ' "' + el.label + '"' : "") +
          (el.value ? " value=" + el.value : "") + " [" + el.frame.map((v) => Math.round(v)).join(",") + "]";
        axList.appendChild(row);
        if (chkAx.checked && Array.isArray(el.frame) && el.frame[2] > 0 && el.frame[3] > 0) {{
          const box = document.createElement("div");
          box.className = "ax-rect";
          box.style.left = (el.frame[0] / sw * 100) + "%";
          box.style.top = (el.frame[1] / sh * 100) + "%";
          box.style.width = (el.frame[2] / sw * 100) + "%";
          box.style.height = (el.frame[3] / sh * 100) + "%";
          box.title = row.textContent;
          overlay.appendChild(box);
        }}
      }}
    }}

    netList.replaceChildren();
    document.getElementById("lbl-net").textContent = nets.length + " requests";
    for (const n of nets) {{
      const row = document.createElement("div");
      row.className = "row" + (n.t_ms <= curT ? " active" : "") + (n.error || (n.status && n.status >= 400) ? " err" : "");
      row.textContent = "[" + n.t_ms + "ms] " + n.method + " " + (n.status || "ERR") + " " + n.url +
        (n.duration_ms != null ? " (" + Math.round(n.duration_ms) + "ms)" : "") + (n.error ? " " + n.error : "");
      netList.appendChild(row);
    }}

    const q = (logFilter.value || "").toLowerCase();
    logList.replaceChildren();
    for (const l of logs) {{
      const txt = "[" + l.t_ms + "ms] [" + l.level + "] " + l.source + ": " + l.message;
      if (q && !txt.toLowerCase().includes(q)) continue;
      const row = document.createElement("div");
      row.className = "row" + (l.t_ms <= curT ? " active" : "") +
        (l.level === "error" ? " err" : l.level === "warn" ? " warn" : "");
      row.textContent = txt;
      logList.appendChild(row);
    }}
  }}

  function setPlay(on) {{
    playing = on;
    document.getElementById("btn-play").textContent = playing ? "Pause" : "Play";
    clearInterval(timer);
    if (playing) {{
      timer = setInterval(() => {{
        const next = curT + 100;
        if (next > maxT) {{ setPlay(false); renderAt(maxT); }} else renderAt(next);
      }}, 100);
    }}
  }}

  document.getElementById("btn-play").addEventListener("click", () => setPlay(!playing));
  document.getElementById("btn-prev").addEventListener("click", () => {{
    setPlay(false);
    const prev = frames.filter((f) => f.t_ms < curT).pop();
    renderAt(prev ? prev.t_ms : 0);
  }});
  document.getElementById("btn-next").addEventListener("click", () => {{
    setPlay(false);
    const next = frames.find((f) => f.t_ms > curT);
    renderAt(next ? next.t_ms : maxT);
  }});
  scrubber.addEventListener("input", () => {{ setPlay(false); renderAt(Number(scrubber.value) || 0); }});
  chkAx.addEventListener("change", () => renderAt(curT));
  logFilter.addEventListener("input", () => renderAt(curT));
  document.addEventListener("keydown", (e) => {{
    if (e.target === logFilter) return;
    if (e.code === "Space") {{ e.preventDefault(); setPlay(!playing); }}
    else if (e.code === "ArrowLeft") document.getElementById("btn-prev").click();
    else if (e.code === "ArrowRight") document.getElementById("btn-next").click();
  }});
  renderAt(0);
}})();
</script>
</body>
</html>
"#
        ))
    }

    /// Writes `darwinkit-trace.html` atomically to `path` (unique temp file + cleanup on failure + Windows overwrite).
    pub fn write_html(&self, path: &Path) -> Result<DvrWriteStats> {
        let html = self.render_html()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let seq = DVR_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("darwinkit-trace.html");
        let tmp = path.with_file_name(format!(".{file_stem}.tmp.{}.{seq}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, html.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("writing DVR trace {}", tmp.display()));
        }
        #[cfg(windows)]
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("moving DVR trace into {}", path.display()));
        }
        Ok(DvrWriteStats {
            path: path.display().to_string(),
            bytes: html.len(),
            frames: self.frames.len(),
            ax_snapshots: self.ax_snapshots.len(),
            net_events: self.net_events.len(),
            logs: self.logs.len(),
        })
    }
}

/// Escapes JSON embedded inside `<script type="application/json">` so untrusted strings
/// can never terminate the script element or break JS line parsers.
pub fn escape_json_for_html_script(json: &str) -> String {
    json.replace('<', r"\u003c")
        .replace('>', r"\u003e")
        .replace('&', r"\u0026")
        .replace('\u{2028}', r"\u2028")
        .replace('\u{2029}', r"\u2029")
}

fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frm1_and_frm2_dirty_rect_roundtrip_and_compositing() {
        let (w, h) = (16u32, 16u32);
        let stride = w * 4;
        let frame1 = vec![0x10u8; (stride * h) as usize];
        let mut frame2 = frame1.clone();
        // Modify a small 4x4 patch at (4, 6)
        for y in 6..10usize {
            for x in 4..8usize {
                let o = y * stride as usize + x * 4;
                frame2[o..o + 4].copy_from_slice(&[0x00, 0x80, 0xff, 0xff]);
            }
        }

        // Encode canonical 28B-header FRM2 keyframe (1 full-frame rect + 20B rect header, FRM2_FLAG_KEYFRAME)
        let pkt1 = encode_frm2_delta(None, &frame1, w, h, 1, 1000).unwrap();
        assert_eq!(&pkt1[0..4], b"FRM2");
        assert_eq!(u64::from_le_bytes(pkt1[4..12].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(pkt1[12..16].try_into().unwrap()), w);
        assert_eq!(u32::from_le_bytes(pkt1[16..20].try_into().unwrap()), h);
        assert_eq!(u32::from_le_bytes(pkt1[20..24].try_into().unwrap()), stride);
        assert_eq!(u16::from_le_bytes(pkt1[24..26].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(pkt1[26..28].try_into().unwrap()), FRM2_FLAG_KEYFRAME);
        // 20-byte interleaved rect header at [28..48]
        assert_eq!(u32::from_le_bytes(pkt1[44..48].try_into().unwrap()), w * h * 4);
        assert_eq!(pkt1.len(), FRM2_HDR_LEN + FRM2_RECT_HDR_LEN + (w * h * 4) as usize);

        // Encode canonical FRM2 partial delta (1 4x4 dirty rect = 28 + 20 + 64 = 112 bytes)
        let pkt2 = encode_frm2_delta(Some(&frame1), &frame2, w, h, 2, 2000).unwrap();
        assert_eq!(&pkt2[0..4], b"FRM2");
        assert_eq!(u64::from_le_bytes(pkt2[4..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(pkt2[24..26].try_into().unwrap()), 1);
        assert_eq!(
            u16::from_le_bytes(pkt2[26..28].try_into().unwrap()),
            FRM2_FLAG_PARTIAL | FRM2_FLAG_RING_V4_DAMAGE
        );
        assert_eq!(u32::from_le_bytes(pkt2[28..32].try_into().unwrap()), 4); // x
        assert_eq!(u32::from_le_bytes(pkt2[32..36].try_into().unwrap()), 6); // y
        assert_eq!(u32::from_le_bytes(pkt2[36..40].try_into().unwrap()), 4); // rw
        assert_eq!(u32::from_le_bytes(pkt2[40..44].try_into().unwrap()), 4); // rh
        assert_eq!(u32::from_le_bytes(pkt2[44..48].try_into().unwrap()), 64); // payload_len
        assert_eq!(pkt2.len(), FRM2_HDR_LEN + FRM2_RECT_HDR_LEN + 64);
        assert!(pkt2.len() < pkt1.len() / 4, "dirty rect delta should be far smaller than full frame");

        // Unchanged frame encodes as 28-byte zero-rect heartbeat (0 payload bytes)
        let pkt_hb = encode_frm2_delta(Some(&frame2), &frame2, w, h, 3, 3000).unwrap();
        assert_eq!(pkt_hb.len(), FRM2_HDR_LEN);
        assert_eq!(u16::from_le_bytes(pkt_hb[24..26].try_into().unwrap()), 0);

        let mut dec = FrameStreamDecoder::new();
        let d1 = dec.decode_packet(&pkt1).unwrap();
        assert!(d1.is_keyframe);
        assert_eq!(d1.bgra, frame1);

        let d2 = dec.decode_packet(&pkt2).unwrap();
        assert!(!d2.is_keyframe);
        assert_eq!(d2.dirty_rects, vec![DirtyRect { x: 4, y: 6, w: 4, h: 4 }]);
        assert_eq!(d2.bgra, frame2);

        let d_hb = dec.decode_packet(&pkt_hb).unwrap();
        assert!(!d_hb.is_keyframe);
        assert!(d_hb.dirty_rects.is_empty());
        assert_eq!(d_hb.bgra, frame2);

        // Also verify FRM1 decoding
        let mut frm1 = Vec::with_capacity(FRM1_HDR_LEN + frame2.len());
        frm1.extend_from_slice(&FRM1_MAGIC);
        frm1.extend_from_slice(&w.to_le_bytes());
        frm1.extend_from_slice(&h.to_le_bytes());
        frm1.extend_from_slice(&stride.to_le_bytes());
        frm1.extend_from_slice(&4u64.to_le_bytes());
        frm1.extend_from_slice(&4000u64.to_le_bytes());
        frm1.extend_from_slice(&frame2);
        let d3 = dec.decode_packet(&frm1).unwrap();
        assert!(d3.is_keyframe);
        assert_eq!(d3.seq, 4);
        assert_eq!(d3.bgra, frame2);
    }

    #[test]
    fn offline_html_dvr_is_csp_safe_zero_cdn_and_escapes_script_breakout() {
        let mut trace = DvrTrace::new("Login Flow </script><img onerror=alert(1)>", "iPhone-16", "ios");
        trace.app_bundle_id = Some("com.example.App".into());
        let bgra = vec![128u8; 32 * 32 * 4];
        trace
            .push_bgra_frame(0, 32, 32, 32 * 4, &bgra, 75, 16, vec![])
            .unwrap();
        trace.ax_snapshots.push(DvrAxSnapshot {
            t_ms: 0,
            screen: (390.0, 844.0),
            front: vec!["com.example.App".into()],
            elements: vec![DvrAxElement {
                r: "e1".into(),
                role: "button".into(),
                label: Some("</script><script>alert(1)</script>".into()),
                value: None,
                frame: [10.0, 20.0, 100.0, 44.0],
                enabled: true,
                focused: false,
                layer: "app".into(),
            }],
        });
        trace.push_net(DvrNetEvent {
            t_ms: 120,
            id: "1.1".into(),
            method: "POST".into(),
            url: "https://api.example.com/login".into(),
            status: Some(200),
            duration_ms: Some(42.0),
            size_bytes: Some(512),
            error: None,
        });
        trace.push_log(DvrLogEvent {
            t_ms: 150,
            level: "info".into(),
            source: "App".into(),
            message: "Signed in <!-- comment -->".into(),
        });

        let html = trace.render_html().unwrap();
        // Zero external CDN script/style links
        assert!(!html.contains("<script src="));
        assert!(!html.contains("<link rel=\"stylesheet\""));
        assert!(html.contains("Content-Security-Policy"));
        assert!(html.contains("default-src 'none'"));
        // Embedded JSON must NEVER contain unescaped </script> or <!--
        let start = html.find("<script id=\"dk-trace-data\" type=\"application/json\">").unwrap();
        let after_start = &html[start + "<script id=\"dk-trace-data\" type=\"application/json\">".len()..];
        let end = after_start.find("</script>").unwrap();
        let embedded = &after_start[..end];
        assert!(!embedded.contains("</script>"));
        assert!(!embedded.contains("<!--"));
        let parsed: DvrTrace = serde_json::from_str(embedded).unwrap();
        assert_eq!(parsed.frames.len(), 1);
        assert_eq!(parsed.frames[0].width, 16);
        assert_eq!(parsed.ax_snapshots[0].elements[0].label.as_deref(), Some("</script><script>alert(1)</script>"));

        let out = std::env::temp_dir().join(format!("dk-dvr-test-{}.html", std::process::id()));
        let stats = trace.write_html(&out).unwrap();
        assert!(stats.bytes > 1000 && stats.frames == 1 && stats.net_events == 1 && stats.logs == 1);
        let _ = std::fs::remove_file(&out);
    }
}
