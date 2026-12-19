//! Share: frames of a phone's screen for the browser. A `Streamer` per (phone, codec, width, quality, fps) reads the
//! phone's frame ring (sleeping on its futex while the screen is still), turns the frame upright as the launcher's
//! viewer does (the device orientation, a two-screen phone's inner panel), scales it with an area filter and encodes
//! it once for every viewer of that stream: H.264 (OpenH264, built from source into the binary: the AppImage carries
//! no ffmpeg) or JPEG. A viewer that falls behind skips to the next key frame instead of queueing.
use crate::hid;
use crate::instance::Instance;
use crate::ring::{Frame, Ring};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What a browser sees of a phone and where its touches go (the launcher's Viewer::set_display rule)
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub ring: PathBuf,
    /// the screen's size upright, device pixels
    pub size: (u32, u32),
    /// the picture's turn (hid::unrotate / Frame::png convention)
    pub rot: u32,
    /// for hid: a second display (SFB id, its turn) and the main screen's turn
    pub display: Option<(u32, u32)>,
    pub main_rot: u32,
}

/// Which screen a stream shows: `Auto` the one in use (target), or a two-screen phone's inner or outer screen as it
/// is, never turned by the device orientation (the web page's 3D model turns the phone instead, as duo3d.rs does)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    Auto,
    Inner,
    Outer,
}

/// The screen `which` shows (`Auto`: target's rule)
pub fn target_of(inst: &Instance, which: Screen, orient: &mut u32) -> Target {
    match (which, &inst.inner) {
        (Screen::Inner, Some(d)) => Target { ring: d.ring.clone(), size: d.upright(), rot: d.rotation, display: Some((d.id, d.rotation)), main_rot: 0 },
        (Screen::Outer, Some(_)) => Target { ring: inst.ring.clone(), size: inst.screen, rot: 0, display: None, main_rot: 0 },
        _ => target(inst, orient),
    }
}

/// The screen shown: a two-screen phone's inner one while the hinge is open; an iPhone / iPad turned to landscape is
/// shown turned (`orient` keeps the last turn for faceUp / faceDown, as Apple's Simulator does)
pub fn target(inst: &Instance, orient: &mut u32) -> Target {
    if inst.platform == "ios" {
        if let Some(o) = inst.orientation().and_then(|o| hid::orientation_rot(&o)) {
            *orient = o;
        }
    }
    let o = *orient;
    let (ring, screen, panel) = match &inst.inner {
        Some(d) if inst.inner_active() => (d.ring.clone(), d.upright(), Some((d.id, d.rotation))),
        _ => (inst.ring.clone(), inst.screen, None),
    };
    let size = if o % 180 == 90 { (screen.1, screen.0) } else { screen };
    Target { ring, size, rot: (panel.map(|p| p.1).unwrap_or(0) + o) % 360, display: panel.map(|(id, r)| (id, (r + o) % 360)), main_rot: o }
}

/// An RGB24 picture
pub struct Rgb {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// The output size for a frame `fw` x `fh` (framebuffer) turned by `rot`, at most `max_w` wide (and never larger than the
/// frame), both even (4:2:0)
pub fn out_size(fw: u32, fh: u32, rot: u32, max_w: u32) -> (u32, u32) {
    let (uw, uh) = if rot % 180 == 90 { (fh, fw) } else { (fw, fh) };
    let w = max_w.clamp(16, uw.max(16));
    let h = ((uh as u64 * w as u64) / uw.max(1) as u64) as u32;
    (w & !1, (h & !1).max(2))
}

/// Cached area-filter sample index plan for `(fw, fh, stride, rot, ow, oh)` so steady-state
/// streaming reuses the byte-offset tables instead of allocating 4 index Vecs on every frame.
#[derive(Clone, Debug)]
pub struct ScalePlan {
    fw: usize,
    fh: usize,
    stride: usize,
    rot: u32,
    ow: usize,
    oh: usize,
    kx: usize,
    ky: usize,
    col: Vec<usize>,
    row: Vec<usize>,
}

impl ScalePlan {
    pub fn matches(&self, fw: u32, fh: u32, stride: u32, rot: u32, ow: u32, oh: u32) -> bool {
        self.fw == fw as usize
            && self.fh == fh as usize
            && self.stride == stride as usize
            && self.rot == rot % 360
            && self.ow == ow as usize
            && self.oh == oh as usize
    }

    pub fn build(fw: u32, fh: u32, stride: u32, rot: u32, ow: u32, oh: u32) -> Self {
        let (fw, fh, stride) = (fw as usize, fh as usize, stride as usize);
        let (ow, oh) = (ow as usize, oh as usize);
        let rot = rot % 360;
        let (uw, uh) = if rot % 180 == 90 { (fh, fw) } else { (fw, fh) };
        let kx = uw.div_ceil(ow).clamp(1, 4);
        let ky = uh.div_ceil(oh).clamp(1, 4);
        let axis = |n_out: usize, n_up: usize, k: usize| -> Vec<usize> {
            let mut v = Vec::with_capacity(n_out * k);
            for o in 0..n_out {
                for s in 0..k {
                    let p = ((o as f64 + (s as f64 + 0.5) / k as f64) * n_up as f64 / n_out as f64) as usize;
                    v.push(p.min(n_up - 1));
                }
            }
            v
        };
        let ux = axis(ow, uw, kx);
        let uy = axis(oh, uh, ky);
        let (col, row): (Vec<usize>, Vec<usize>) = match rot {
            270 => (ux.iter().map(|&x| (fh - 1 - x) * stride).collect(), uy.iter().map(|&y| y * 4).collect()),
            90 => (ux.iter().map(|&x| x * stride).collect(), uy.iter().map(|&y| (fw - 1 - y) * 4).collect()),
            180 => (ux.iter().map(|&x| (fw - 1 - x) * 4).collect(), uy.iter().map(|&y| (fh - 1 - y) * stride).collect()),
            _ => (ux.iter().map(|&x| x * 4).collect(), uy.iter().map(|&y| y * stride).collect()),
        };
        Self { fw, fh, stride, rot, ow, oh, kx, ky, col, row }
    }

    #[inline(always)]
    fn sample_rgb(&self, px: &[u8], xo: usize, yo: usize) -> (i32, i32, i32) {
        let rows = &self.row[yo * self.ky..(yo + 1) * self.ky];
        let cols = &self.col[xo * self.kx..(xo + 1) * self.kx];
        let n = (self.kx * self.ky) as u32;
        let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
        if self.rot % 180 == 90 {
            for &ro in cols {
                for &co in rows {
                    let o = ro + co;
                    b += px[o] as u32;
                    g += px[o + 1] as u32;
                    r += px[o + 2] as u32;
                }
            }
        } else {
            for &ro in rows {
                for &co in cols {
                    let o = ro + co;
                    b += px[o] as u32;
                    g += px[o + 1] as u32;
                    r += px[o + 2] as u32;
                }
            }
        }
        (((r + n / 2) / n) as i32, ((g + n / 2) / n) as i32, ((b + n / 2) / n) as i32)
    }
}

/// Fused area-scaled & rotated BGRA -> BT.601 limited-range I420 directly into reusable planes.
/// Produces bit-identical Y/U/V planes to `scale(f, px, rot, ow, oh).i420()` with zero per-frame
/// intermediate RGB or plane allocations.
pub fn scale_bgra_to_i420_into(plan: &ScalePlan, px: &[u8], y_out: &mut Vec<u8>, u_out: &mut Vec<u8>, v_out: &mut Vec<u8>) {
    let (w, h) = (plan.ow, plan.oh);
    debug_assert!(w % 2 == 0 && h % 2 == 0, "scale_bgra_to_i420_into requires even dimensions");
    let cw = w / 2;
    let ch = h / 2;
    y_out.resize(w * h, 0);
    u_out.resize(cw * ch, 0);
    v_out.resize(cw * ch, 0);
    let write_block = |cx: usize, cy: usize, y_out: &mut [u8], u_out: &mut [u8], v_out: &mut [u8]| {
        let xo0 = cx * 2;
        let xo1 = xo0 + 1;
        let yo0 = cy * 2;
        let yo1 = yo0 + 1;
        let (r00, g00, b00) = plan.sample_rgb(px, xo0, yo0);
        let (r10, g10, b10) = plan.sample_rgb(px, xo1, yo0);
        let (r01, g01, b01) = plan.sample_rgb(px, xo0, yo1);
        let (r11, g11, b11) = plan.sample_rgb(px, xo1, yo1);
        y_out[yo0 * w + xo0] = (((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16) as u8;
        y_out[yo0 * w + xo1] = (((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16) as u8;
        y_out[yo1 * w + xo0] = (((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16) as u8;
        y_out[yo1 * w + xo1] = (((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16) as u8;
        let r = (r00 + r10 + r01 + r11) / 4;
        let g = (g00 + g10 + g01 + g11) / 4;
        let b = (b00 + b10 + b01 + b11) / 4;
        u_out[cy * cw + cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        v_out[cy * cw + cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
    };
    if plan.rot % 180 == 90 {
        // Tile 8 chroma rows (= 16 output rows) with cx outer so landscape reads walk framebuffer rows sequentially.
        const TILE_CY: usize = 8;
        for first_cy in (0..ch).step_by(TILE_CY) {
            let last_cy = (first_cy + TILE_CY).min(ch);
            for cx in 0..cw {
                for cy in first_cy..last_cy {
                    write_block(cx, cy, y_out, u_out, v_out);
                }
            }
        }
    } else {
        for cy in 0..ch {
            for cx in 0..cw {
                write_block(cx, cy, y_out, u_out, v_out);
            }
        }
    }
}

/// Area-scaled & rotated BGRA -> RGB into a reusable buffer (for JPEG mode).
pub fn scale_bgra_to_rgb_into(plan: &ScalePlan, px: &[u8], out: &mut Vec<u8>) {
    let (ow_, oh_) = (plan.ow, plan.oh);
    out.resize(ow_ * oh_ * 3, 0);
    if plan.rot == 0 && ow_ == plan.fw && oh_ == plan.fh {
        for y in 0..oh_ {
            let src = &px[y * plan.stride..y * plan.stride + ow_ * 4];
            let dst = &mut out[y * ow_ * 3..(y + 1) * ow_ * 3];
            for (sp, dp) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
            }
        }
        return;
    }
    let n = (plan.kx * plan.ky) as u32;
    let sample = |rows: &[usize], cols: &[usize], dst: &mut [u8]| {
        let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
        for &ro in rows {
            for &co in cols {
                let o = ro + co;
                b += px[o] as u32;
                g += px[o + 1] as u32;
                r += px[o + 2] as u32;
            }
        }
        dst[0] = ((r + n / 2) / n) as u8;
        dst[1] = ((g + n / 2) / n) as u8;
        dst[2] = ((b + n / 2) / n) as u8;
    };
    if plan.rot % 180 == 90 {
        const TILE_ROWS: usize = 16;
        for first_y in (0..oh_).step_by(TILE_ROWS) {
            let last_y = (first_y + TILE_ROWS).min(oh_);
            for (xo, source_rows) in plan.col.chunks_exact(plan.kx).enumerate() {
                for yo in first_y..last_y {
                    let source_cols = &plan.row[yo * plan.ky..(yo + 1) * plan.ky];
                    let d = (yo * ow_ + xo) * 3;
                    sample(source_rows, source_cols, &mut out[d..d + 3]);
                }
            }
        }
    } else {
        for (yo, rows) in plan.row.chunks_exact(plan.ky).enumerate() {
            let line = &mut out[yo * ow_ * 3..(yo + 1) * ow_ * 3];
            for (cols, dst) in plan.col.chunks_exact(plan.kx).zip(line.chunks_exact_mut(3)) {
                sample(rows, cols, dst);
            }
        }
    }
}

/// The frame upright, scaled to `ow` x `oh` with an area filter (up to 4 x 4 samples a pixel: small text stays legible)
pub fn scale(f: &Frame, px: &[u8], rot: u32, ow: u32, oh: u32) -> Rgb {
    let plan = ScalePlan::build(f.w, f.h, f.stride, rot, ow, oh);
    let mut out = Vec::new();
    scale_bgra_to_rgb_into(&plan, px, &mut out);
    Rgb { w: ow, h: oh, px: out }
}

impl Rgb {
    pub fn jpeg(&self, quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let e = jpeg_encoder::Encoder::new(&mut out, quality);
        let _ = e.encode(&self.px, self.w as u16, self.h as u16, jpeg_encoder::ColorType::Rgb);
        out
    }

    /// BT.601 limited range 4:2:0 planes (what a decoder assumes for a stream without colour info)
    pub fn i420(&self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut y = vec![0u8; w * h];
        let mut u = vec![0u8; w / 2 * (h / 2)];
        let mut v = vec![0u8; w / 2 * (h / 2)];
        let p = &self.px;
        for (i, yy) in y.iter_mut().enumerate() {
            let (r, g, b) = (p[i * 3] as i32, p[i * 3 + 1] as i32, p[i * 3 + 2] as i32);
            *yy = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
        }
        for cy in 0..h / 2 {
            for cx in 0..w / 2 {
                let (mut r, mut g, mut b) = (0i32, 0i32, 0i32);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let o = ((cy * 2 + dy) * w + cx * 2 + dx) * 3;
                    r += p[o] as i32;
                    g += p[o + 1] as i32;
                    b += p[o + 2] as i32;
                }
                let (r, g, b) = (r / 4, g / 4, b / 4);
                u[cy * (w / 2) + cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                v[cy * (w / 2) + cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
        (y, u, v)
    }
}

/// Zero-intermediate-allocation 1:1 unrotated BGRA -> BT.601 limited-range I420 fast-path.
/// Produces bit-identical Y/U/V planes to `scale(f, px, 0, f.w, f.h).i420()` while reusing
/// caller-owned plane buffers across frames (eliminating per-frame RGB + index Vec allocations).
pub fn bgra_to_i420_into(f: &Frame, px: &[u8], y_out: &mut Vec<u8>, u_out: &mut Vec<u8>, v_out: &mut Vec<u8>) {
    let (w, h, stride) = (f.w as usize, f.h as usize, f.stride as usize);
    debug_assert!(w % 2 == 0 && h % 2 == 0, "bgra_to_i420_into requires even dimensions");
    let cw = w / 2;
    let ch = h / 2;
    y_out.resize(w * h, 0);
    u_out.resize(cw * ch, 0);
    v_out.resize(cw * ch, 0);
    for cy in 0..ch {
        let r0 = &px[(cy * 2) * stride..(cy * 2) * stride + w * 4];
        let r1 = &px[(cy * 2 + 1) * stride..(cy * 2 + 1) * stride + w * 4];
        let (y_top, y_rest) = y_out[(cy * 2) * w..(cy * 2 + 2) * w].split_at_mut(w);
        let y_bot = &mut y_rest[..w];
        let u_row = &mut u_out[cy * cw..(cy + 1) * cw];
        let v_row = &mut v_out[cy * cw..(cy + 1) * cw];
        for cx in 0..cw {
            let x = cx * 2;
            let o0 = x * 4;
            let o1 = (x + 1) * 4;
            let (b00, g00, r00) = (r0[o0] as i32, r0[o0 + 1] as i32, r0[o0 + 2] as i32);
            let (b10, g10, r10) = (r0[o1] as i32, r0[o1 + 1] as i32, r0[o1 + 2] as i32);
            let (b01, g01, r01) = (r1[o0] as i32, r1[o0 + 1] as i32, r1[o0 + 2] as i32);
            let (b11, g11, r11) = (r1[o1] as i32, r1[o1 + 1] as i32, r1[o1 + 2] as i32);
            y_top[x] = (((66 * r00 + 129 * g00 + 25 * b00 + 128) >> 8) + 16) as u8;
            y_top[x + 1] = (((66 * r10 + 129 * g10 + 25 * b10 + 128) >> 8) + 16) as u8;
            y_bot[x] = (((66 * r01 + 129 * g01 + 25 * b01 + 128) >> 8) + 16) as u8;
            y_bot[x + 1] = (((66 * r11 + 129 * g11 + 25 * b11 + 128) >> 8) + 16) as u8;
            let r = (r00 + r10 + r01 + r11) / 4;
            let g = (g00 + g10 + g01 + g11) / 4;
            let b = (b00 + b10 + b01 + b11) / 4;
            u_row[cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            v_row[cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Jpeg,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StreamKey {
    pub phone: String,
    pub codec: Codec,
    /// the largest width wanted (rounded to 16)
    pub width: u32,
    /// 0 low, 1 medium, 2 high
    pub quality: u8,
    pub fps: u32,
    pub screen: Screen,
}

/// A message to a viewer's socket writer
pub enum Out {
    /// a binary video packet (header + payload); `key`: a viewer can start here
    Video(Arc<Vec<u8>>, bool),
    Text(String),
    Bin(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

/// The binary header of a video packet: kind (1 H.264 Annex B access unit, 2 JPEG; audio.rs: 3 Opus, 4 PCM; a
/// two-screen phone's outer screen beside the inner one: OUTER + 1 / 2), flags (1 key frame), width, height
/// (u16 LE each), the capture time (u64 LE microseconds, unix), then the payload
pub const HDR_LEN: usize = 14;
/// added to a video packet's kind for the outer screen of a both-screens socket
pub const OUTER: u8 = 16;
pub fn packet(kind: u8, key: bool, w: u32, h: u32, t_us: u64, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HDR_LEN + payload.len());
    v.push(kind);
    v.push(key as u8);
    v.extend_from_slice(&(w as u16).to_le_bytes());
    v.extend_from_slice(&(h as u16).to_le_bytes());
    v.extend_from_slice(&t_us.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

struct Sub {
    id: u64,
    tx: SyncSender<Out>,
    /// dropped a packet: skips to the next key frame
    waiting_key: bool,
}

pub struct Streamer {
    key: StreamKey,
    subs: Mutex<Vec<Sub>>,
    sub_count: std::sync::atomic::AtomicUsize,
    want_key: AtomicBool,
    /// frames sent / encoded (for the status page)
    pub stats: Mutex<StreamStats>,
}

#[derive(Default, Clone, serde::Serialize)]
pub struct StreamStats {
    pub frames: u64,
    pub bytes: u64,
    pub last_encode_ms: f64,
    pub viewers: usize,
    pub size: (u32, u32),
}

fn hub() -> &'static Mutex<HashMap<StreamKey, Arc<Streamer>>> {
    static H: OnceLock<Mutex<HashMap<StreamKey, Arc<Streamer>>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Every running stream's key and stats (status page / MCP)
pub fn streams() -> Vec<(StreamKey, StreamStats)> {
    hub().lock().unwrap().iter().map(|(k, s)| (k.clone(), s.stats.lock().unwrap().clone())).collect()
}

/// Subscribes `tx` to the stream `key` of `inst`, starting its encoder thread if needed. Returns an id for `leave`.
pub fn join(inst: &Instance, key: StreamKey, tx: SyncSender<Out>) -> (Arc<Streamer>, u64) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut h = hub().lock().unwrap();
    let s = h
        .entry(key.clone())
        .or_insert_with(|| {
            let s = Arc::new(Streamer {
                key: key.clone(),
                subs: Mutex::new(vec![]),
                sub_count: std::sync::atomic::AtomicUsize::new(0),
                want_key: AtomicBool::new(true),
                stats: Default::default(),
            });
            let (s2, inst2) = (s.clone(), inst.clone());
            std::thread::Builder::new().name(format!("stream-{}", key.phone)).spawn(move || s2.run(inst2)).ok();
            s
        })
        .clone();
    {
        let mut subs = s.subs.lock().unwrap();
        subs.push(Sub { id, tx, waiting_key: true });
        s.sub_count.store(subs.len(), Ordering::Release);
    }
    s.want_key.store(true, Ordering::Relaxed);
    (s, id)
}

impl Streamer {
    pub fn leave(&self, id: u64) {
        let mut subs = self.subs.lock().unwrap();
        subs.retain(|s| s.id != id);
        self.sub_count.store(subs.len(), Ordering::Release);
    }

    /// A viewer asks for a key frame (its decoder lost its place)
    pub fn request_key(&self) {
        self.want_key.store(true, Ordering::Relaxed);
    }

    fn broadcast(&self, pkt: Vec<u8>, key: bool) {
        let pkt = Arc::new(pkt);
        let mut subs = self.subs.lock().unwrap();
        let mut lost = false;
        subs.retain_mut(|s| {
            if s.waiting_key && !key {
                return true;
            }
            match s.tx.try_send(Out::Video(pkt.clone(), key)) {
                Ok(()) => {
                    s.waiting_key = false;
                    true
                }
                Err(TrySendError::Full(_)) => {
                    // H.264 frames depend on the ones before: this viewer waits for the next key frame
                    s.waiting_key = self.key.codec == Codec::H264;
                    lost = true;
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
        self.sub_count.store(subs.len(), Ordering::Release);
        if lost {
            self.want_key.store(true, Ordering::Relaxed);
        }
    }

    fn run(self: Arc<Self>, inst: Instance) {
        let mut orient = 0u32;
        let which = self.key.screen;
        let kind_add = if which == Screen::Outer { OUTER } else { 0 };
        let mut tgt = target_of(&inst, which, &mut orient);
        let mut ring = Ring::new(&tgt.ring);
        let mut enc: Option<(openh264::encoder::Encoder, (u32, u32))> = None;
        let (mut y_buf, mut u_buf, mut v_buf, mut rgb_buf) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut scale_plan: Option<ScalePlan> = None;
        let mut sent_seq = 0u64;
        let mut last_ring_gen: Option<(u64, u64)> = None;
        let mut last_idr = Instant::now().checked_sub(Duration::from_secs(2)).unwrap_or_else(Instant::now);
        let mut next_enc = Instant::now();
        let mut last_check = Instant::now();
        let mut idle_since: Option<Instant> = None;
        let mut refines = 0u32;
        let mut empty_since: Option<Instant> = None;
        let t0 = Instant::now();
        let min_gap = Duration::from_micros(1_000_000 / self.key.fps.clamp(1, 120) as u64);
        loop {
            // Lock-free subscriber count check avoids acquiring hub()/subs/stats mutexes 10x/s while idle.
            let n_fast = self.sub_count.load(Ordering::Acquire);
            if n_fast == 0 {
                let mut h = hub().lock().unwrap();
                let n = self.subs.lock().unwrap().len();
                self.sub_count.store(n, Ordering::Release);
                self.stats.lock().unwrap().viewers = n;
                if n == 0 {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(5) {
                        h.remove(&self.key);
                        return;
                    }
                } else {
                    empty_since = None;
                }
            } else {
                empty_since = None;
            }
            if last_check.elapsed() > Duration::from_millis(400) {
                last_check = Instant::now();
                let t = target_of(&inst, which, &mut orient);
                if t != tgt {
                    if t.ring != tgt.ring {
                        ring = Ring::new(&t.ring);
                    }
                    tgt = t;
                    sent_seq = 0;
                    self.want_key.store(true, Ordering::Relaxed);
                }
            }
            let want_key_raw = self.want_key.load(Ordering::Relaxed);
            // Rate-limit IDR keyframe storms when a single slow subscriber's queue stays full.
            let want_key = want_key_raw && (sent_seq == 0 || last_idr.elapsed() >= Duration::from_millis(500));
            let seq = ring.seq();
            let cur_gen = ring.generation();
            if cur_gen != last_ring_gen {
                last_ring_gen = cur_gen;
                sent_seq = 0;
            }
            let pending = seq > sent_seq || (seq != 0 && want_key);
            if !pending {
                // a still screen: after a motion burst, the last picture is encoded again (an H.264 P frame of the
                // same input sharpens what the bit budget blurred), then nothing runs until the next frame
                if self.key.codec == Codec::H264 && refines < 2 && idle_since.is_some_and(|t| t.elapsed() > Duration::from_millis(250)) && sent_seq != 0 {
                    refines += 1;
                    idle_since = Some(Instant::now());
                } else {
                    if seq != 0 {
                        idle_since.get_or_insert_with(Instant::now);
                    }
                    ring.wait(seq, Duration::from_millis(100));
                    continue;
                }
            } else {
                if let Some(wait) = next_enc.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                refines = 0;
                idle_since = Some(Instant::now());
            }
            let codec = self.key.codec;
            let (max_w, rot) = (self.key.width, tgt.rot);
            let started = Instant::now();
            enum Captured {
                Rgb(u32, u32),
                I420(u32, u32),
            }
            let Some((captured, fseq, t_ns)) = ring.latest_with(|f, px| {
                let (ow, oh) = out_size(f.w, f.h, rot, max_w);
                if codec == Codec::H264 && ow % 2 == 0 && oh % 2 == 0 {
                    if rot % 360 == 0 && ow == f.w && oh == f.h {
                        bgra_to_i420_into(f, px, &mut y_buf, &mut u_buf, &mut v_buf);
                    } else {
                        if !scale_plan.as_ref().is_some_and(|p| p.matches(f.w, f.h, f.stride, rot, ow, oh)) {
                            scale_plan = Some(ScalePlan::build(f.w, f.h, f.stride, rot, ow, oh));
                        }
                        scale_bgra_to_i420_into(scale_plan.as_ref().unwrap(), px, &mut y_buf, &mut u_buf, &mut v_buf);
                    }
                    (Captured::I420(ow, oh), f.seq, f.t_ns)
                } else {
                    if !scale_plan.as_ref().is_some_and(|p| p.matches(f.w, f.h, f.stride, rot, ow, oh)) {
                        scale_plan = Some(ScalePlan::build(f.w, f.h, f.stride, rot, ow, oh));
                    }
                    scale_bgra_to_rgb_into(scale_plan.as_ref().unwrap(), px, &mut rgb_buf);
                    (Captured::Rgb(ow, oh), f.seq, f.t_ns)
                }
            }) else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            // Carry the deadline across normal wake-up jitter and scaling time. After a
            // stall, cap the catch-up so consecutive encodes cannot begin back-to-back.
            next_enc = (next_enc + min_gap).max(started + min_gap / 2);
            let t_us = if t_ns > 0 { t_ns / 1000 } else { t0.elapsed().as_micros() as u64 };
            let (out_w, out_h, pkt, key) = match (codec, captured) {
                (Codec::Jpeg, Captured::Rgb(w, h)) => {
                    let q = [55, 72, 88][self.key.quality.min(2) as usize];
                    let mut jpg = Vec::new();
                    let _ = jpeg_encoder::Encoder::new(&mut jpg, q).encode(&rgb_buf, w as u16, h as u16, jpeg_encoder::ColorType::Rgb);
                    (w, h, packet(2 + kind_add, true, w, h, t_us, &jpg), true)
                }
                (Codec::H264, Captured::I420(w, h)) => {
                    if enc.as_ref().map(|e| e.1) != Some((w, h)) {
                        enc = new_encoder(w, h, self.key.quality, self.key.fps).map(|e| (e, (w, h)));
                        self.want_key.store(true, Ordering::Relaxed);
                    }
                    let Some((e, _)) = enc.as_mut() else {
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    };
                    if want_key && self.want_key.swap(false, Ordering::Relaxed) {
                        e.force_intra_frame();
                        last_idr = Instant::now();
                    }
                    let yuv = openh264::formats::YUVSlices::new((&y_buf, &u_buf, &v_buf), (w as usize, h as usize), (w as usize, w as usize / 2, w as usize / 2));
                    match e.encode_at(&yuv, openh264::Timestamp::from_millis(t0.elapsed().as_millis() as u64)) {
                        Ok(bs) => {
                            let ft = bs.frame_type();
                            if matches!(ft, openh264::encoder::FrameType::Skip | openh264::encoder::FrameType::Invalid) {
                                sent_seq = fseq;
                                continue;
                            }
                            let key = matches!(ft, openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I);
                            // Write header + Annex-B bitstream into one Vec directly (eliminating bs.to_vec() double-copy).
                            let mut pkt = Vec::with_capacity(HDR_LEN + 65536);
                            pkt.push(1 + kind_add);
                            pkt.push(key as u8);
                            pkt.extend_from_slice(&(w as u16).to_le_bytes());
                            pkt.extend_from_slice(&(h as u16).to_le_bytes());
                            pkt.extend_from_slice(&t_us.to_le_bytes());
                            bs.write_vec(&mut pkt);
                            (w, h, pkt, key)
                        }
                        Err(_) => {
                            enc = None;
                            continue;
                        }
                    }
                }
                _ => continue,
            };
            if codec == Codec::Jpeg {
                self.want_key.store(false, Ordering::Relaxed);
            }
            sent_seq = fseq;
            let len = pkt.len();
            self.broadcast(pkt, key);
            let mut st = self.stats.lock().unwrap();
            st.viewers = self.sub_count.load(Ordering::Relaxed);
            st.frames += 1;
            st.bytes += len as u64;
            st.last_encode_ms = started.elapsed().as_secs_f64() * 1000.0;
            st.size = (out_w, out_h);
        }
    }
}

fn new_encoder(w: u32, h: u32, quality: u8, fps: u32) -> Option<openh264::encoder::Encoder> {
    use openh264::encoder::*;
    // bits per pixel per second, scaled to the picture: a phone UI at 720 x 1560 gets ~1.5 / 3.5 / 8 Mbit/s
    let bpp = [1.4f64, 3.2, 7.0][quality.min(2) as usize];
    let bps = ((w as f64 * h as f64) / (720.0 * 1560.0) * bpp * 1e6).clamp(400e3, 20e6) as u32;
    let cfg = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .bitrate(BitRate::from_bps(bps))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(0));
    Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg).ok()
}

/// A still JPEG of a phone's newest frame, upright, at most `max_w` wide (dashboard thumbnails)
pub fn snapshot_jpeg(inst: &Instance, max_w: u32, quality: u8) -> Option<Vec<u8>> {
    let mut o = 0;
    let t = target(inst, &mut o);
    let mut ring = Ring::new(&t.ring);
    ring.latest_with(|f, px| {
        let (ow, oh) = out_size(f.w, f.h, t.rot, max_w);
        scale(f, px, t.rot, ow, oh).jpeg(quality)
    })
}

/// The newest frame as a full-size PNG, upright
pub fn snapshot_png(inst: &Instance) -> Option<Vec<u8>> {
    let mut o = 0;
    let t = target(inst, &mut o);
    Ring::new(&t.ring).latest()?.png(t.rot).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_turns_like_png() {
        // 2x1 BGRA: left red, right blue; 270 shows framebuffer x running down the picture (Frame::png)
        let f = Frame { w: 2, h: 1, stride: 8, seq: 1, t_ns: 0, bgra: vec![] };
        let px = vec![0, 0, 255, 255, 255, 0, 0, 255];
        let r = scale(&f, &px, 0, 2, 1);
        assert_eq!(r.px, vec![255, 0, 0, 0, 0, 255]);
        let r = scale(&f, &px, 270, 1, 2);
        assert_eq!(r.px, vec![255, 0, 0, 0, 0, 255]);
        let r = scale(&f, &px, 90, 1, 2);
        assert_eq!(r.px, vec![0, 0, 255, 255, 0, 0]);
        let r = scale(&f, &px, 180, 2, 1);
        assert_eq!(r.px, vec![0, 0, 255, 255, 0, 0]);
    }

    #[test]
    fn scale_turned_panels_across_tiles_with_padding() {
        let (w, h, stride) = (40u32, 12u32, 172u32);
        let f = Frame { w, h, stride, seq: 1, t_ns: 0, bgra: vec![] };
        let mut px = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let offset = (y * stride + x * 4) as usize;
                px[offset..offset + 3].copy_from_slice(&[x as u8, y as u8, (x + y) as u8]);
            }
        }
        let plain = scale(&f, &px, 0, 20, 6);
        for rot in [90, 270] {
            let turned = scale(&f, &px, rot, 6, 20);
            for y in 0..20 {
                for x in 0..6 {
                    let (source_x, source_y) = if rot == 90 { (19 - y, x) } else { (y, 5 - x) };
                    let source = (source_y * 20 + source_x) * 3;
                    let dest = (y * 6 + x) * 3;
                    assert_eq!(&turned.px[dest..dest + 3], &plain.px[source..source + 3]);
                }
            }
        }
    }

    #[test]
    fn scale_averages_and_sizes() {
        let f = Frame { w: 4, h: 2, stride: 16, seq: 1, t_ns: 0, bgra: vec![] };
        // checkerboard black / white: halved, every pixel is grey
        let mut px = vec![0u8; 32];
        for y in 0..2 {
            for x in 0..4 {
                let v = if (x + y) % 2 == 0 { 0 } else { 255 };
                px[y * 16 + x * 4..y * 16 + x * 4 + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let r = scale(&f, &px, 0, 2, 1);
        assert!(r.px.iter().all(|&v| v == 128), "{:?}", r.px);
        assert_eq!(out_size(1206, 2622, 0, 720), (720, 1564));
        assert_eq!(out_size(1206, 2622, 90, 720), (720, 330));
        assert_eq!(out_size(100, 200, 0, 720), (100, 200));
    }

    #[test]
    fn bgra_to_i420_fast_path_matches_scale_i420_bit_for_bit() {
        let (w, h, stride) = (18u32, 10u32, 96u32); // non-trivial row padding
        let f = Frame { w, h, stride, seq: 7, t_ns: 0, bgra: vec![] };
        let mut px = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = (y * stride + x * 4) as usize;
                px[o] = ((x * 13 + y * 7) % 256) as u8;
                px[o + 1] = ((x * 5 + y * 29 + 40) % 256) as u8;
                px[o + 2] = ((x * 31 + y * 3 + 11) % 256) as u8;
                px[o + 3] = 255;
            }
        }
        let (y_ref, u_ref, v_ref) = scale(&f, &px, 0, w, h).i420();
        let (mut y_fast, mut u_fast, mut v_fast) = (Vec::new(), Vec::new(), Vec::new());
        bgra_to_i420_into(&f, &px, &mut y_fast, &mut u_fast, &mut v_fast);
        assert_eq!(y_fast, y_ref);
        assert_eq!(u_fast, u_ref);
        assert_eq!(v_fast, v_ref);
    }

    #[test]
    fn scale_bgra_to_i420_matches_scale_i420_all_rotations() {
        let (w, h, stride) = (36u32, 24u32, 160u32);
        let f = Frame { w, h, stride, seq: 9, t_ns: 0, bgra: vec![] };
        let mut px = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = (y * stride + x * 4) as usize;
                px[o] = ((x * 19 + y * 11) % 256) as u8;
                px[o + 1] = ((x * 7 + y * 23 + 33) % 256) as u8;
                px[o + 2] = ((x * 29 + y * 5 + 17) % 256) as u8;
                px[o + 3] = 255;
            }
        }
        let (mut y_buf, mut u_buf, mut v_buf) = (Vec::new(), Vec::new(), Vec::new());
        for rot in [0u32, 90, 180, 270] {
            let (ow, oh) = out_size(w, h, rot, 16);
            let (y_ref, u_ref, v_ref) = scale(&f, &px, rot, ow, oh).i420();
            let plan = ScalePlan::build(w, h, stride, rot, ow, oh);
            scale_bgra_to_i420_into(&plan, &px, &mut y_buf, &mut u_buf, &mut v_buf);
            assert_eq!(y_buf, y_ref, "Y mismatch at rot={rot}");
            assert_eq!(u_buf, u_ref, "U mismatch at rot={rot}");
            assert_eq!(v_buf, v_ref, "V mismatch at rot={rot}");
        }
    }

    #[test]
    fn h264_encodes_a_key_frame() {
        let rgb = Rgb { w: 64, h: 128, px: (0..64 * 128 * 3).map(|i| (i % 251) as u8).collect() };
        let mut e = new_encoder(64, 128, 1, 30).unwrap();
        e.force_intra_frame();
        let (y, u, v) = rgb.i420();
        let yuv = openh264::formats::YUVSlices::new((&y, &u, &v), (64, 128), (64, 32, 32));
        let bs = e.encode(&yuv).unwrap();
        assert_eq!(bs.frame_type(), openh264::encoder::FrameType::IDR);
        let b = bs.to_vec();
        // Annex B with an SPS first (what the page reads the codec string from)
        assert_eq!(&b[..4], &[0, 0, 0, 1]);
        assert_eq!(b[4] & 0x1f, 7);
    }
}
