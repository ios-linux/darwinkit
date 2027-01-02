//! Reader for host/simfb's shared-memory frame ring (<rundir>/x86sim-<device>-simfb.ring, linked as $SIMFB_RING_LINUX;
//! layout: docs/protocols/SIMFB.md and host/simfb/simfb.c). Frames are BGRA; `latest` copies the newest slot and checks
//! its seq afterwards (torn read -> None). `wait` sleeps on the header's seq word with a futex (version-2 rings). The
//! fallback is the framebuffer.bgra dump ({w, h, stride, seq} u32 + rows) simfb writes every 2 s ([`latest_frame`]).
use memmap2::{Mmap, MmapMut};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HDR: usize = 4096;

/// `ring_hdr` layout versions:
/// - v1: initial `SFBR` frame ring
/// - v2: futex wakeup on `seq`
/// - v3: GPU-deferred `held == 2` + `stats` block at bytes `192..272`
/// - v4: backward-compatible dirty-rect damage tracking appended immediately after `stats` at
///   offset `272` (top-level latest damage) and `304` (per-slot atomic damage table).
pub const RING_HDR_VERSION_V3: u32 = 3;
pub const RING_HDR_VERSION_V4: u32 = 4;

/// Byte offset of v4 latest dirty-rect fields in `ring_hdr` (immediately after `st_pid` at `192..272`):
/// - `272..276`: `dirty_x: u32` (LE)
/// - `276..280`: `dirty_y: u32` (LE)
/// - `280..284`: `dirty_w: u32` (LE)
/// - `284..288`: `dirty_h: u32` (LE)
/// - `288..292`: `damage_flags: u32` (LE)
/// - `292..296`: `damage_reserved: u32` (LE, 0)
/// - `296..304`: `damage_seq: u64` (LE; 0 if omitted by flat v4 writers, else matches frame `seq`)
pub const RING_V4_DAMAGE_OFFSET: usize = 272;
pub const RING_V4_DIRTY_X_OFF: usize = RING_V4_DAMAGE_OFFSET;
pub const RING_V4_DIRTY_Y_OFF: usize = RING_V4_DAMAGE_OFFSET + 4;
pub const RING_V4_DIRTY_W_OFF: usize = RING_V4_DAMAGE_OFFSET + 8;
pub const RING_V4_DIRTY_H_OFF: usize = RING_V4_DAMAGE_OFFSET + 12;
pub const RING_V4_DAMAGE_FLAGS_OFF: usize = RING_V4_DAMAGE_OFFSET + 16;
pub const RING_V4_DAMAGE_SEQ_OFF: usize = RING_V4_DAMAGE_OFFSET + 24;

/// Per-slot v4 damage table at offset `304` (`4` entries * `24` bytes = `96` bytes, ending at `400`).
/// Each 24-byte slot record holds `(dirty_x, dirty_y, dirty_w, dirty_h, damage_flags, damage_seq_lo)` as LE `u32`.
pub const RING_V4_SLOT_DAMAGE_OFFSET: usize = 304;
pub const RING_V4_SLOT_DAMAGE_STRIDE: usize = 24;
pub const RING_V4_MAX_SLOT_DAMAGE: usize = 4;

/// `damage_flags` bitmask values for `ring_hdr` v4.
pub const RING_DAMAGE_FLAG_VALID: u32 = 1 << 0;
pub const RING_DAMAGE_FLAG_FULL_FRAME: u32 = 1 << 1;
pub const RING_DAMAGE_FLAG_EMPTY: u32 = 1 << 2;
pub const RING_DAMAGE_FLAG_PER_SLOT: u32 = 1 << 3;

/// Dirty-rectangle damage metadata attached to a `ring_hdr` v4 frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DamageRect {
    pub dirty_x: u32,
    pub dirty_y: u32,
    pub dirty_w: u32,
    pub dirty_h: u32,
    pub damage_flags: u32,
}

impl DamageRect {
    pub fn full(w: u32, h: u32) -> Self {
        Self {
            dirty_x: 0,
            dirty_y: 0,
            dirty_w: w,
            dirty_h: h,
            damage_flags: RING_DAMAGE_FLAG_VALID | RING_DAMAGE_FLAG_FULL_FRAME,
        }
    }

    pub fn partial(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self {
            dirty_x: x,
            dirty_y: y,
            dirty_w: w,
            dirty_h: h,
            damage_flags: RING_DAMAGE_FLAG_VALID,
        }
    }

    pub fn empty() -> Self {
        Self {
            dirty_x: 0,
            dirty_y: 0,
            dirty_w: 0,
            dirty_h: 0,
            damage_flags: RING_DAMAGE_FLAG_VALID | RING_DAMAGE_FLAG_EMPTY,
        }
    }

    pub fn is_valid(&self) -> bool {
        (self.damage_flags & RING_DAMAGE_FLAG_VALID) != 0
    }

    pub fn is_full_frame(&self) -> bool {
        (self.damage_flags & RING_DAMAGE_FLAG_FULL_FRAME) != 0
    }

    pub fn is_empty(&self) -> bool {
        (self.damage_flags & RING_DAMAGE_FLAG_EMPTY) != 0 || self.dirty_w == 0 || self.dirty_h == 0
    }

    pub fn area(&self) -> u64 {
        (self.dirty_w as u64).saturating_mul(self.dirty_h as u64)
    }

    /// Clamps this damage rectangle to `(frame_w, frame_h)`, rejecting invalid flags and
    /// normalizing full-screen or out-of-bounds rectangles cleanly.
    pub fn clamped(&self, frame_w: u32, frame_h: u32) -> Option<Self> {
        if !self.is_valid() {
            return None;
        }
        if (self.damage_flags & RING_DAMAGE_FLAG_EMPTY) != 0 {
            return Some(Self::empty());
        }
        if self.is_full_frame() {
            return Some(Self {
                dirty_x: 0,
                dirty_y: 0,
                dirty_w: frame_w,
                dirty_h: frame_h,
                damage_flags: self.damage_flags | RING_DAMAGE_FLAG_VALID | RING_DAMAGE_FLAG_FULL_FRAME,
            });
        }
        if self.dirty_x >= frame_w || self.dirty_y >= frame_h || self.dirty_w == 0 || self.dirty_h == 0 {
            return Some(Self::empty());
        }
        let max_w = frame_w - self.dirty_x;
        let max_h = frame_h - self.dirty_y;
        let w = self.dirty_w.min(max_w);
        let h = self.dirty_h.min(max_h);
        let mut flags = self.damage_flags | RING_DAMAGE_FLAG_VALID;
        if self.dirty_x == 0 && self.dirty_y == 0 && w == frame_w && h == frame_h {
            flags |= RING_DAMAGE_FLAG_FULL_FRAME;
        }
        Some(Self { dirty_x: self.dirty_x, dirty_y: self.dirty_y, dirty_w: w, dirty_h: h, damage_flags: flags })
    }
}

pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub stride: u32,
    pub seq: u64,
    pub t_ns: u64,
    pub bgra: Vec<u8>,
}

impl Frame {
    /// The frame upright as an RGB PNG. `rot`: the panel's mounting (as hid::unrotate; the viewer's convert turns it
    /// the same way): 270 = shown a quarter clockwise, 90 = counter-clockwise.
    pub fn png(&self, rot: u32) -> anyhow::Result<Vec<u8>> {
        self.png_reduced(rot, 1)
    }

    /// The frame as an RGB PNG, `div` times smaller (each output pixel the mean of its div x div box; a partial box at
    /// the right / bottom edge averaged over the pixels it has)
    pub fn png_reduced(&self, rot: u32, div: u32) -> anyhow::Result<Vec<u8>> {
        let (ow, oh, rgb) = self.rgb(rot, div);
        let mut out = Vec::with_capacity((ow * oh).max(4096));
        {
            let mut e = png::Encoder::new(&mut out, ow as u32, oh as u32);
            e.set_color(png::ColorType::Rgb);
            e.set_depth(png::BitDepth::Eight);
            e.set_compression(png::Compression::Fast);
            e.set_filter(png::Filter::Sub);
            e.write_header()?.write_image_data(&rgb)?;
        }
        Ok(out)
    }

    /// (width, height, RGB rows) of the frame turned by `rot` and reduced by `div` (png_reduced)
    pub fn rgb(&self, rot: u32, div: u32) -> (usize, usize, Vec<u8>) {
        let (w, h, s) = (self.w as usize, self.h as usize, self.stride as usize);
        if w == 0 || h == 0 || s < w.saturating_mul(4) || self.bgra.len() < s.saturating_mul(h) {
            return (0, 0, Vec::new());
        }
        let rot = rot % 360;
        let (ow, oh) = if rot % 180 == 90 { (h, w) } else { (w, h) };
        let mut rgb = vec![0u8; ow * oh * 3];
        if rot == 0 {
            for y in 0..h {
                let src_row = &self.bgra[y * s..y * s + w * 4];
                let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
                for (px, dst) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(3)) {
                    dst[0] = px[2];
                    dst[1] = px[1];
                    dst[2] = px[0];
                }
            }
        } else {
            let px = |x: usize, y: usize| {
                let o = y * s + x * 4;
                [self.bgra[o + 2], self.bgra[o + 1], self.bgra[o]]
            };
            let mut dst_off = 0usize;
            for yo in 0..oh {
                for xo in 0..ow {
                    let p = match rot {
                        270 => px(yo, h - 1 - xo),
                        90 => px(w - 1 - yo, xo),
                        180 => px(w - 1 - xo, h - 1 - yo),
                        _ => px(xo, yo),
                    };
                    rgb[dst_off..dst_off + 3].copy_from_slice(&p);
                    dst_off += 3;
                }
            }
        }
        if div <= 1 {
            return (ow, oh, rgb);
        }
        let d = div as usize;
        let (rw, rh) = (ow.div_ceil(d), oh.div_ceil(d));
        let mut red = Vec::with_capacity(rw * rh * 3);
        for by in 0..rh {
            let ys = by * d..((by + 1) * d).min(oh);
            for bx in 0..rw {
                let xs = bx * d..((bx + 1) * d).min(ow);
                let n = (ys.len() * xs.len()) as u32;
                let mut sum = [0u32; 3];
                for y in ys.clone() {
                    for x in xs.clone() {
                        let o = (y * ow + x) * 3;
                        for c in 0..3 {
                            sum[c] += rgb[o + c] as u32;
                        }
                    }
                }
                red.extend(sum.map(|c| ((c + n / 2) / n) as u8));
            }
        }
        (rw, rh, red)
    }
}

pub struct Ring {
    pub path: PathBuf,
    mm: Option<Mmap>,
    ino: Option<(u64, u64)>,
    fx: Option<MmapMut>,
    stamped: Option<Instant>,
}

/// Load 1: header offset 48, u64: the wall time (CLOCK_REALTIME ns) until which a reader wants frames. Every read
/// (seq, latest, latest_with: a viewer, a settle, a screenshot) moves it to now + WANT_AHEAD; while it is past, simfb
/// publishes a changed screen at most once a second (the newest present is held and published then, or at once when a
/// reader comes back) instead of copying every frame no one looks at (~20% of backboardd's CPU under load).
const WANT_AT: usize = 48;
const WANT_AHEAD: Duration = Duration::from_secs(3);
/// header offset 56, u64: 1 while simfb holds a newer present unpublished (lazy_hold: publishes within ~100 ms),
/// 2 while simfb deferred a present waiting for slow GPU completion (e.g. cold Lavapipe shader compile, darwinkit#94).
const HELD_AT: usize = 56;
const HELD_WAIT: Duration = Duration::from_millis(250);
const DEFER_HELD_WAIT: Duration = Duration::from_millis(5000);

fn held_wait_for(held: u64, wait_deferred: bool) -> Option<Duration> {
    match held {
        0 => None,
        1 => Some(HELD_WAIT),
        _ if wait_deferred => Some(DEFER_HELD_WAIT),
        _ => None,
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
/// Atomic acquire load from a naturally aligned header word in shared mmap (prevents LLVM CSE from
/// eliding torn-frame seqlock re-checks on concurrently mutated `simfb` memory, darwinkit#35).
fn atomic_u32_acq(b: &[u8], o: usize) -> u32 {
    debug_assert!(o % 4 == 0 && o + 4 <= b.len());
    // SAFETY: `b` is a page-aligned mmap and `o` is a 4-byte-aligned header offset within bounds.
    unsafe { (*(b.as_ptr().add(o) as *const std::sync::atomic::AtomicU32)).load(std::sync::atomic::Ordering::Acquire) }
}
fn atomic_u64_acq(b: &[u8], o: usize) -> u64 {
    debug_assert!(o % 8 == 0 && o + 8 <= b.len());
    // SAFETY: `b` is a page-aligned mmap and `o` is an 8-byte-aligned header offset within bounds.
    unsafe { (*(b.as_ptr().add(o) as *const std::sync::atomic::AtomicU64)).load(std::sync::atomic::Ordering::Acquire) }
}
#[inline]
fn load_u32_acq_or_le(b: &[u8], o: usize) -> u32 {
    if ((b.as_ptr() as usize) + o) % std::mem::align_of::<std::sync::atomic::AtomicU32>() == 0 {
        atomic_u32_acq(b, o)
    } else {
        u32_at(b, o)
    }
}
#[inline]
fn load_u64_acq_or_le(b: &[u8], o: usize) -> u64 {
    if ((b.as_ptr() as usize) + o) % std::mem::align_of::<std::sync::atomic::AtomicU64>() == 0 {
        atomic_u64_acq(b, o)
    } else {
        u64_at(b, o)
    }
}

/// Reads the `ring_hdr` v4 dirty-rect damage metadata for `slot_idx` / `slot_seq`.
///
/// Returns `None` cleanly for v1/v2/v3 rings (`version < 4`), absent/unvalidated damage fields,
/// or torn concurrent writes where the damage sequence does not match `slot_seq`.
pub fn read_slot_damage_v4(
    hdr: &[u8],
    slot_idx: usize,
    slot_seq: u64,
    frame_w: u32,
    frame_h: u32,
) -> Option<DamageRect> {
    let min_len = RING_V4_SLOT_DAMAGE_OFFSET + RING_V4_MAX_SLOT_DAMAGE * RING_V4_SLOT_DAMAGE_STRIDE;
    if hdr.len() < min_len || &hdr[..4] != b"SFBR" {
        return None;
    }
    if load_u32_acq_or_le(hdr, 4) < RING_HDR_VERSION_V4 {
        return None;
    }
    // Prefer the lock-free per-slot damage entry when present.
    if slot_idx < RING_V4_MAX_SLOT_DAMAGE {
        let base = RING_V4_SLOT_DAMAGE_OFFSET + slot_idx * RING_V4_SLOT_DAMAGE_STRIDE;
        let seq_lo_before = load_u32_acq_or_le(hdr, base + 20);
        let flags = load_u32_acq_or_le(hdr, base + 16);
        if (flags & RING_DAMAGE_FLAG_VALID) != 0 && seq_lo_before == (slot_seq as u32) {
            let dirty_x = load_u32_acq_or_le(hdr, base);
            let dirty_y = load_u32_acq_or_le(hdr, base + 4);
            let dirty_w = load_u32_acq_or_le(hdr, base + 8);
            let dirty_h = load_u32_acq_or_le(hdr, base + 12);
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            if load_u32_acq_or_le(hdr, base + 20) == seq_lo_before {
                return DamageRect { dirty_x, dirty_y, dirty_w, dirty_h, damage_flags: flags }
                    .clamped(frame_w, frame_h);
            }
            return None;
        }
        if (flags & RING_DAMAGE_FLAG_PER_SLOT) != 0 && seq_lo_before != (slot_seq as u32) {
            // Per-slot writer is active and this slot's damage is stale/torn.
            return None;
        }
    }
    // Fallback to top-level v4 fields at offset 272..304 (supports simple flat v4 writers).
    let dseq_before = load_u64_acq_or_le(hdr, RING_V4_DAMAGE_SEQ_OFF);
    let flags = load_u32_acq_or_le(hdr, RING_V4_DAMAGE_FLAGS_OFF);
    if (flags & RING_DAMAGE_FLAG_VALID) != 0 && (dseq_before == 0 || dseq_before == slot_seq) {
        let dirty_x = load_u32_acq_or_le(hdr, RING_V4_DIRTY_X_OFF);
        let dirty_y = load_u32_acq_or_le(hdr, RING_V4_DIRTY_Y_OFF);
        let dirty_w = load_u32_acq_or_le(hdr, RING_V4_DIRTY_W_OFF);
        let dirty_h = load_u32_acq_or_le(hdr, RING_V4_DIRTY_H_OFF);
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        if load_u64_acq_or_le(hdr, RING_V4_DAMAGE_SEQ_OFF) == dseq_before {
            return DamageRect { dirty_x, dirty_y, dirty_w, dirty_h, damage_flags: flags }
                .clamped(frame_w, frame_h);
        }
    }
    None
}

/// Writes `ring_hdr` v4 dirty-rect damage fields into both the top-level header (`272..304`)
/// and the per-slot table (`304 + 24 * slot_idx`). Does not alter bytes `0..272` (v3 prefix).
pub fn write_slot_damage_v4(hdr: &mut [u8], slot_idx: usize, slot_seq: u64, rect: DamageRect) -> bool {
    let min_len = RING_V4_SLOT_DAMAGE_OFFSET + RING_V4_MAX_SLOT_DAMAGE * RING_V4_SLOT_DAMAGE_STRIDE;
    if hdr.len() < min_len {
        return false;
    }
    let top_flags = rect.damage_flags | RING_DAMAGE_FLAG_VALID;
    hdr[RING_V4_DIRTY_X_OFF..RING_V4_DIRTY_X_OFF + 4].copy_from_slice(&rect.dirty_x.to_le_bytes());
    hdr[RING_V4_DIRTY_Y_OFF..RING_V4_DIRTY_Y_OFF + 4].copy_from_slice(&rect.dirty_y.to_le_bytes());
    hdr[RING_V4_DIRTY_W_OFF..RING_V4_DIRTY_W_OFF + 4].copy_from_slice(&rect.dirty_w.to_le_bytes());
    hdr[RING_V4_DIRTY_H_OFF..RING_V4_DIRTY_H_OFF + 4].copy_from_slice(&rect.dirty_h.to_le_bytes());
    hdr[RING_V4_DAMAGE_FLAGS_OFF..RING_V4_DAMAGE_FLAGS_OFF + 4].copy_from_slice(&top_flags.to_le_bytes());
    hdr[RING_V4_DAMAGE_FLAGS_OFF + 4..RING_V4_DAMAGE_FLAGS_OFF + 8].copy_from_slice(&0u32.to_le_bytes());
    hdr[RING_V4_DAMAGE_SEQ_OFF..RING_V4_DAMAGE_SEQ_OFF + 8].copy_from_slice(&slot_seq.to_le_bytes());
    if slot_idx < RING_V4_MAX_SLOT_DAMAGE {
        let base = RING_V4_SLOT_DAMAGE_OFFSET + slot_idx * RING_V4_SLOT_DAMAGE_STRIDE;
        let slot_flags = top_flags | RING_DAMAGE_FLAG_PER_SLOT;
        hdr[base..base + 4].copy_from_slice(&rect.dirty_x.to_le_bytes());
        hdr[base + 4..base + 8].copy_from_slice(&rect.dirty_y.to_le_bytes());
        hdr[base + 8..base + 12].copy_from_slice(&rect.dirty_w.to_le_bytes());
        hdr[base + 12..base + 16].copy_from_slice(&rect.dirty_h.to_le_bytes());
        hdr[base + 16..base + 20].copy_from_slice(&slot_flags.to_le_bytes());
        hdr[base + 20..base + 24].copy_from_slice(&(slot_seq as u32).to_le_bytes());
    }
    true
}

/// Computes the tightest bounding `DamageRect` covering all differing BGRA pixels between
/// `prev_bgra` and `cur_bgra`. Identical rows are skipped via fast slice comparison.
pub fn compute_frame_damage_rect(
    prev_bgra: &[u8],
    cur_bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
) -> DamageRect {
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;
    let Some(row_bytes) = w.checked_mul(4) else { return DamageRect::full(width, height) };
    let Some(need) = s.checked_mul(h) else { return DamageRect::full(width, height) };
    if w == 0 || h == 0 || s < row_bytes || prev_bgra.len() < need || cur_bgra.len() < need {
        return DamageRect::full(width, height);
    }
    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    for y in 0..h {
        let off = y * s;
        let prev_row = &prev_bgra[off..off + row_bytes];
        let cur_row = &cur_bgra[off..off + row_bytes];
        if prev_row == cur_row {
            continue;
        }
        if y < min_y {
            min_y = y;
        }
        max_y = y;
        let mut lx = 0usize;
        while lx < w && prev_row[lx * 4..lx * 4 + 4] == cur_row[lx * 4..lx * 4 + 4] {
            lx += 1;
        }
        let mut rx = w - 1;
        while rx > lx && prev_row[rx * 4..rx * 4 + 4] == cur_row[rx * 4..rx * 4 + 4] {
            rx -= 1;
        }
        if lx < min_x {
            min_x = lx;
        }
        if rx > max_x {
            max_x = rx;
        }
    }
    if min_y == h {
        return DamageRect::empty();
    }
    let dw = (max_x - min_x + 1) as u32;
    let dh = (max_y - min_y + 1) as u32;
    if min_x == 0 && min_y == 0 && dw == width && dh == height {
        DamageRect::full(width, height)
    } else {
        DamageRect::partial(min_x as u32, min_y as u32, dw, dh)
    }
}

impl Ring {
    pub fn new(path: &Path) -> Ring {
        Ring { path: path.to_path_buf(), mm: None, ino: None, fx: None, stamped: None }
    }

    fn clear_mapping(&mut self) {
        self.mm = None;
        self.ino = None;
        self.fx = None;
        self.stamped = None;
    }

    fn open(&mut self) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(st) = std::fs::metadata(&self.path) else {
            self.clear_mapping();
            return false;
        };
        let key = (st.dev(), st.ino());
        if let Some(mm) = &self.mm {
            if self.ino == Some(key) && mm.len() as u64 == st.len() {
                return true;
            }
        }
        if st.len() < HDR as u64 {
            self.clear_mapping();
            return false;
        }
        let Ok(f) = std::fs::File::open(&self.path) else {
            self.clear_mapping();
            return false;
        };
        let Ok(mm) = (unsafe { Mmap::map(&f) }) else {
            self.clear_mapping();
            return false;
        };
        self.mm = Some(mm);
        self.ino = Some(key);
        self.fx = None;
        self.stamped = None;
        true
    }

    /// Marks frames as wanted for the next WANT_AHEAD (at most every 500 ms: one header store, no syscall but the first
    /// mapping). An older simfb leaves the word alone (it is padding there).
    fn stamp(&mut self) {
        if self.stamped.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) || !self.map_header_rw() {
            return;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let until = (now + WANT_AHEAD).as_nanos() as u64;
        let fx = self.fx.as_mut().unwrap();
        // SAFETY: an aligned u64 inside the mapped 4 KiB header; simfb only reads it
        unsafe { (*(fx.as_mut_ptr().add(WANT_AT) as *const std::sync::atomic::AtomicU64)).store(until, std::sync::atomic::Ordering::Relaxed) };
        self.stamped = Some(Instant::now());
    }

    /// After a stamp: if simfb holds a newer present (lazy or GPU-deferred), wait for it to be published
    /// (stamp first: the lazy hold ends on it; GPU-deferred wakes immediately via futex on completion or clear).
    fn take_held(&mut self, wait_deferred: bool) {
        let Some(mm) = self.mm.as_ref() else { return };
        // Read seq BEFORE held (Acquire): simfb publishes ring->seq BEFORE clearing ring->held -> 0 (Release),
        // so observing held != 0 guarantees seq was not yet bumped for that completion.
        let seq = atomic_u64_acq(mm, 32);
        let held = atomic_u64_acq(mm, HELD_AT);
        let Some(budget) = held_wait_for(held, wait_deferred) else { return };
        let end = Instant::now() + budget;
        loop {
            let Some(mm) = self.mm.as_ref() else { return };
            if atomic_u64_acq(mm, 32) != seq || atomic_u64_acq(mm, HELD_AT) == 0 {
                return;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let v2 = u32_at(mm, 4) >= 2;
            if !v2 || !self.futex_wait(seq, left.min(Duration::from_millis(250))) {
                std::thread::sleep(left.min(Duration::from_millis(4)));
            }
        }
    }

    fn map_header_rw(&mut self) -> bool {
        if self.fx.is_none() {
            let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&self.path) else { return false };
            let Ok(m) = (unsafe { memmap2::MmapOptions::new().len(HDR).map_mut(&f) }) else { return false };
            self.fx = Some(m);
        }
        true
    }

    /// The mapped ring, if it is one
    fn header(&mut self) -> Option<&Mmap> {
        if !self.open() {
            return None;
        }
        self.mm.as_ref().filter(|mm| &mm[..4] == b"SFBR")
    }

    pub fn seq(&mut self) -> u64 {
        if self.header().is_none() {
            return 0;
        }
        self.stamp();
        self.mm.as_ref().map_or(0, |mm| atomic_u64_acq(mm, 32))
    }

    /// Ring file identity `(dev, ino)` of the currently mapped ring (changes if the ring is recreated).
    pub fn generation(&self) -> Option<(u64, u64)> {
        self.ino
    }

    /// Every slot's record that holds a frame: (seq, time_ns, age_us), in slot order
    pub fn slots(&mut self) -> Vec<(u64, u64, u32)> {
        let Some(mm) = self.header() else { return vec![] };
        let n = (u32_at(mm, 8) as usize).min((HDR - 64) / 32);
        (0..n).map(|i| 64 + 32 * i).map(|o| (u64_at(mm, o), u64_at(mm, o + 8), u32_at(mm, o + 28))).filter(|s| s.0 != 0).collect()
    }

    /// simfb's present statistics (header offset 192, u64 each, in STATS order), None without a ring
    pub fn stats(&mut self) -> Option<[u64; 10]> {
        let mm = self.header()?;
        Some(std::array::from_fn(|i| u64_at(mm, 192 + 8 * i)))
    }

    pub fn size(&mut self) -> Option<(u32, u32)> {
        let mm = self.header()?;
        Some((u32_at(mm, 16), u32_at(mm, 20)))
    }

    /// The ring header protocol version (`1`, `2`, `3`, or `RING_HDR_VERSION_V4 = 4`), or `None` without a valid ring.
    pub fn version(&mut self) -> Option<u32> {
        let mm = self.header()?;
        Some(atomic_u32_acq(mm, 4))
    }

    /// Returns the `ring_hdr` v4 dirty-rect damage for the latest published frame, or `None` on v1/v2/v3 rings.
    pub fn latest_damage(&mut self) -> Option<DamageRect> {
        let mm = self.header()?;
        if atomic_u32_acq(mm, 4) < RING_HDR_VERSION_V4 {
            return None;
        }
        let max_slots = (HDR - 64) / 32;
        let nslots = (atomic_u32_acq(mm, 8) as usize).min(max_slots);
        if nslots == 0 {
            return None;
        }
        for _ in 0..4 {
            let seq = atomic_u64_acq(mm, 32);
            let latest = atomic_u32_acq(mm, 40) as usize;
            if seq == 0 || latest >= nslots {
                return None;
            }
            let o = 64 + 32 * latest;
            let sseq = atomic_u64_acq(mm, o);
            let (w, h) = (atomic_u32_acq(mm, o + 16), atomic_u32_acq(mm, o + 20));
            if sseq == 0 || sseq < seq || w == 0 || h == 0 {
                continue;
            }
            let dmg = read_slot_damage_v4(mm, latest, sseq, w, h);
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            if atomic_u64_acq(mm, o) == sseq {
                return dmg;
            }
        }
        None
    }

    pub fn latest(&mut self) -> Option<Frame> {
        self.latest_with_damage_opts(true, |f, px, _dmg| Frame {
            w: f.w,
            h: f.h,
            stride: f.stride,
            seq: f.seq,
            t_ns: f.t_ns,
            bgra: px.to_vec(),
        })
    }

    /// Share: runs `f` on the newest slot in place, without copying the frame (a Frame whose `bgra` is empty; the pixels
    /// are the slice), and returns its result if the slot was not rewritten meanwhile (retries up to 4 times on torn/stale reads).
    /// Streaming viewers and status pollers do not block up to 5 s on `held == 2`; one-shot `latest()` readers do.
    pub fn latest_with<R>(&mut self, mut f: impl FnMut(&Frame, &[u8]) -> R) -> Option<R> {
        self.latest_with_damage_opts(false, |fr, px, _dmg| f(fr, px))
    }

    /// Like [`Ring::latest_with`], also passing the `ring_hdr` v4 [`DamageRect`] (`None` for v1/v2/v3 rings or
    /// when damage metadata is absent/torn) verified under the same seqlock fence as the frame pixels.
    pub fn latest_with_damage<R>(&mut self, f: impl FnMut(&Frame, &[u8], Option<DamageRect>) -> R) -> Option<R> {
        self.latest_with_damage_opts(false, f)
    }

    fn latest_with_damage_opts<R>(
        &mut self,
        wait_deferred: bool,
        mut f: impl FnMut(&Frame, &[u8], Option<DamageRect>) -> R,
    ) -> Option<R> {
        if !self.open() {
            return None;
        }
        {
            let mm = self.mm.as_ref()?;
            if mm.len() < HDR || &mm[..4] != b"SFBR" {
                return None;
            }
        }
        self.stamp();
        self.take_held(wait_deferred);
        let mm = self.mm.as_ref()?;
        if mm.len() < HDR || &mm[..4] != b"SFBR" {
            return None;
        }
        let max_slots = (HDR - 64) / 32;
        let nslots = (atomic_u32_acq(mm, 8) as usize).min(max_slots);
        let slot_bytes = atomic_u32_acq(mm, 12) as usize;
        if nslots == 0 || slot_bytes == 0 {
            return None;
        }
        for _ in 0..4 {
            // Read global seq BEFORE latest slot index so a racing publish cannot yield a regressed slot.
            let seq = atomic_u64_acq(mm, 32);
            let latest = atomic_u32_acq(mm, 40) as usize;
            if seq == 0 || latest >= nslots {
                return None;
            }
            let o = 64 + 32 * latest;
            let sseq = atomic_u64_acq(mm, o);
            let t_ns = atomic_u64_acq(mm, o + 8);
            let (w, h, stride) = (atomic_u32_acq(mm, o + 16), atomic_u32_acq(mm, o + 20), atomic_u32_acq(mm, o + 24));
            if sseq == 0 || sseq < seq || w == 0 || h == 0 {
                continue;
            }
            let Some(min_stride) = (w as usize).checked_mul(4) else { continue };
            let Some(frame_bytes) = (stride as usize).checked_mul(h as usize) else { continue };
            if (stride as usize) < min_stride || frame_bytes > slot_bytes {
                continue;
            }
            let Some(slot_off) = latest.checked_mul(slot_bytes) else { continue };
            let Some(base) = HDR.checked_add(slot_off) else { continue };
            let Some(end) = base.checked_add(frame_bytes) else { continue };
            if end > mm.len() {
                return None;
            }
            let dmg = read_slot_damage_v4(mm, latest, sseq, w, h);
            let fr = Frame { w, h, stride, seq: sseq, t_ns, bgra: Vec::new() };
            let r = f(&fr, &mm[base..end], dmg);
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            if atomic_u64_acq(mm, o) == sseq {
                return Some(r);
            }
        }
        None
    }

    /// Blocks until seq differs from `seq`, a previously mapped ring is recreated/removed, or `timeout` passes.
    pub fn wait(&mut self, seq: u64, timeout: Duration) -> u64 {
        let end = Instant::now() + timeout;
        let had_ring = self.mm.is_some();
        loop {
            let cur = self.seq();
            if cur != seq {
                return cur;
            }
            if self.mm.is_none() {
                // If a previously mapped ring disappeared, return immediately so callers detect generation reset.
                // If the device is off or booting (seq == 0 and no ring yet), sleep cleanly instead of busy-spinning at 100% CPU.
                if had_ring || seq != 0 {
                    return cur;
                }
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return cur;
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
                continue;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return cur;
            }
            let v2 = self.mm.as_ref().is_some_and(|m| u32_at(m, 4) >= 2);
            if !v2 || !self.futex_wait(cur, left.min(Duration::from_secs(1))) {
                std::thread::sleep(left.min(Duration::from_millis(4)));
            }
        }
    }

    fn futex_wait(&mut self, seq: u64, d: Duration) -> bool {
        if !self.map_header_rw() {
            return false;
        }
        let Some(fx) = self.fx.as_mut() else { return false };
        let addr = unsafe { fx.as_mut_ptr().add(32) } as *mut u32;
        let ts = libc::timespec { tv_sec: d.as_secs() as libc::time_t, tv_nsec: d.subsec_nanos() as libc::c_long };
        let rc = unsafe {
            libc::syscall(libc::SYS_futex, addr, 0 as libc::c_int /* FUTEX_WAIT */, (seq & 0xffff_ffff) as u32, &ts as *const libc::timespec, std::ptr::null::<u32>(), 0u32)
        };
        if rc == 0 {
            return true;
        }
        matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EAGAIN | libc::EINTR | libc::ETIMEDOUT))
    }

    /// The launcher's home test on the newest frame published after `after_unix_s`, unified with
    /// `framecheck::stats_slice` + `framecheck::is_home_stats` so `Monitor::poll`, `bootwatch`, and `wait home`
    /// never disagree (avoiding false-positive HSV saturation hits on dark-tinted boot frames) and avoiding a full
    /// BGRA Vec allocation via `latest_with`.
    pub fn home_frame(&mut self, after_unix_s: f64, tvos: bool) -> bool {
        self.latest_with(|f, bgra| {
            if (f.t_ns as f64) / 1e9 < after_unix_s {
                return false;
            }
            crate::framecheck::stats_slice(f.w, f.h, f.stride, f.seq, bgra)
                .is_some_and(|st| crate::framecheck::is_home_stats(&st, tvos))
        })
        .unwrap_or(false)
    }
}

/// The names of [`Ring::stats`]'s values
pub const STATS: [&str; 10] = ["submits", "superseded", "watchdog", "copied", "ready_at_submit", "wait_ns", "wait_max_ns", "copy_ns", "copy_max_ns", "pid"];

/// The ring a tool reads when not given one: $SIMFB_RING_LINUX, which cli/lib/config.sh
/// and `x86sim --phone` set to the device's ring, else the main phone's old fixed path
pub fn default_path() -> PathBuf {
    std::env::var_os("SIMFB_RING_LINUX").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/dev/shm/x86sim-a64-simfb.ring"))
}

/// The ring's newest frame, else the old framebuffer.bgra dump ({w, h, stride, seq} u32 +
/// BGRA rows, which simfb still writes every 2 s) if written in the last 10 s (an old dump is a dead sim's, or another
/// device's); None if neither. A frame from the dump has t_ns 0.
pub fn latest_frame(ring: &Path, dump: &Path) -> Option<Frame> {
    if let Some(f) = Ring::new(ring).latest() {
        return Some(f);
    }
    let age = std::fs::metadata(dump).ok()?.modified().ok()?.elapsed().unwrap_or_default();
    if age > Duration::from_secs(10) {
        return None;
    }
    parse_dump(&std::fs::read(dump).ok()?)
}

/// A framebuffer.bgra dump's frame ({w, h, stride, seq} u32 + BGRA rows; the rows as far as the file has them)
pub fn parse_dump(b: &[u8]) -> Option<Frame> {
    if b.len() < 16 {
        return None;
    }
    let (w, h, stride, seq) = (u32_at(b, 0), u32_at(b, 4), u32_at(b, 8), u32_at(b, 12));
    if w == 0 || h == 0 || (stride as usize) < (w as usize).checked_mul(4)? {
        return None;
    }
    let need = (stride as usize).checked_mul(h as usize)?;
    let end = 16usize.checked_add(need)?;
    if end > b.len() {
        return None;
    }
    Some(Frame { w, h, stride, seq: seq as u64, t_ns: 0, bgra: b[16..end].to_vec() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The header as the module doc and simfb.c lay it out
    #[test]
    fn layout_as_documented() {
        use super::Ring;
        let t = std::env::temp_dir().join(format!("x86sim-ring-{}", std::process::id()));
        let (w, h, stride, nslots) = (3u32, 2u32, 16u32, 2u32);
        let slot = stride * h;
        let mut b = vec![0u8; 4096 + (slot * nslots) as usize];
        b[0..4].copy_from_slice(b"SFBR");
        for (o, v) in [(4usize, 2u32), (8, nslots), (12, slot), (16, w), (20, h), (24, stride)] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[32..40].copy_from_slice(&7u64.to_le_bytes()); // seq
        b[40..44].copy_from_slice(&1u32.to_le_bytes()); // latest slot
        let o = 64 + 32; // slot 1's record
        b[o..o + 8].copy_from_slice(&7u64.to_le_bytes());
        b[o + 8..o + 16].copy_from_slice(&123u64.to_le_bytes());
        for (k, v) in [(16usize, w), (20, h), (24, stride)] {
            b[o + k..o + k + 4].copy_from_slice(&v.to_le_bytes());
        }
        let px = 4096 + slot as usize;
        b[px] = 0xab;
        std::fs::write(&t, &b).unwrap();
        let mut r = Ring::new(&t);
        assert_eq!(r.size(), Some((3, 2)));
        let f = r.latest().unwrap();
        assert_eq!((f.w, f.h, f.stride, f.seq, f.t_ns, f.bgra.len(), f.bgra[0]), (3, 2, 16, 7, 123, 32, 0xab));
        // a reader stamps want_ns (offset 48) about 3 s ahead
        let want = u64::from_le_bytes(std::fs::read(&t).unwrap()[48..56].try_into().unwrap());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
        assert!(want > now && want < now + 4_000_000_000);
        std::fs::remove_file(&t).unwrap();
        let d = super::parse_dump(&[2, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 5, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!((d.w, d.h, d.stride, d.seq, d.bgra.len()), (2, 1, 8, 5, 8));
    }

    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut r = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        (info.width, info.height, buf[..info.buffer_size()].to_vec())
    }

    #[test]
    fn png_upright_and_rotated() {
        // 2x1 BGRA, stride 12 (padding): left pixel red, right pixel blue
        let f = Frame { w: 2, h: 1, stride: 12, seq: 1, t_ns: 0, bgra: vec![0, 0, 255, 255, 255, 0, 0, 255, 9, 9, 9, 9] };
        assert_eq!(decode(&f.png(0).unwrap()), (2, 1, vec![255, 0, 0, 0, 0, 255]));
        // 270 (the viewer's convert): framebuffer x runs down the picture
        assert_eq!(decode(&f.png(270).unwrap()), (1, 2, vec![255, 0, 0, 0, 0, 255]));
        assert_eq!(decode(&f.png(90).unwrap()), (1, 2, vec![0, 0, 255, 255, 0, 0]));
        assert_eq!(decode(&f.png(180).unwrap()), (2, 1, vec![0, 0, 255, 255, 0, 0]));
    }

    #[test]
    fn reduce_as_pillow() {
        // 3x1 grey 10, 21, 200 by 2: a full box (10+21 -> (31+1)>>1 = 16) and a partial one (200 alone), size rounded up
        let f = Frame { w: 3, h: 1, stride: 12, seq: 1, t_ns: 0, bgra: [10u8, 21, 200].iter().flat_map(|&v| [v, v, v, 255]).collect() };
        assert_eq!(decode(&f.png_reduced(0, 2).unwrap()), (2, 1, vec![16, 16, 16, 200, 200, 200]));
        // 3x3 box: (sum + 4) * floor(2^32 / 2304 in float32) >> 24
        let f = Frame {
            w: 3,
            h: 3,
            stride: 12,
            seq: 1,
            t_ns: 0,
            bgra: (0..9)
                .flat_map(|i| {
                    let v = [0u8, 255][i % 2];
                    [v, v, v, 255]
                })
                .collect(),
        };
        assert_eq!(decode(&f.png_reduced(0, 3).unwrap()), (1, 1, vec![113, 113, 113]));
    }

    #[test]
    fn wait_on_missing_ring_sleeps_instead_of_spinning() {
        let missing = std::env::temp_dir().join(format!("x86sim-ring-missing-{}.ring", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        let mut ring = Ring::new(&missing);
        #[cfg(target_os = "linux")]
        let cpu_before = {
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
            ru.ru_utime.tv_sec as u64 * 1_000_000
                + ru.ru_utime.tv_usec as u64
                + ru.ru_stime.tv_sec as u64 * 1_000_000
                + ru.ru_stime.tv_usec as u64
        };
        let t0 = Instant::now();
        let seq = ring.wait(0, Duration::from_millis(80));
        assert_eq!(seq, 0);
        assert!(t0.elapsed() >= Duration::from_millis(60), "Ring::wait(0) returned prematurely: {:?}", t0.elapsed());
        #[cfg(target_os = "linux")]
        {
            let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) };
            let cpu_after = ru.ru_utime.tv_sec as u64 * 1_000_000
                + ru.ru_utime.tv_usec as u64
                + ru.ru_stime.tv_sec as u64 * 1_000_000
                + ru.ru_stime.tv_usec as u64;
            assert!(
                cpu_after.saturating_sub(cpu_before) < 40_000,
                "Ring::wait(0) burned {} us CPU during 80 ms wait (hot spin regression)",
                cpu_after.saturating_sub(cpu_before)
            );
        }
        // Respect short timeouts (e.g. rawview's 12 ms wait): must not overshoot into an unclamped 50 ms sleep.
        let t1 = Instant::now();
        assert_eq!(ring.wait(0, Duration::from_millis(5)), 0);
        assert!(t1.elapsed() < Duration::from_millis(45), "Ring::wait must clamp sleep to remaining timeout (elapsed {:?})", t1.elapsed());
    }

    #[test]
    fn home_frame_matches_framecheck_on_dark_tinted_frame() {
        let t = std::env::temp_dir().join(format!("x86sim-ring-home-{}.ring", std::process::id()));
        let (w, h, stride) = (120u32, 260u32, 120u32 * 4);
        let slot_bytes = (stride * h) as usize;
        let mut buf = vec![0u8; HDR + slot_bytes];
        buf[0..4].copy_from_slice(b"SFBR");
        buf[4..8].copy_from_slice(&2u32.to_le_bytes());
        buf[8..12].copy_from_slice(&1u32.to_le_bytes());
        buf[12..16].copy_from_slice(&(slot_bytes as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&w.to_le_bytes());
        buf[20..24].copy_from_slice(&h.to_le_bytes());
        buf[32..40].copy_from_slice(&1u64.to_le_bytes());
        buf[40..44].copy_from_slice(&0u32.to_le_bytes());
        buf[64..72].copy_from_slice(&1u64.to_le_bytes());
        buf[72..80].copy_from_slice(&1_000_000_000_000u64.to_le_bytes());
        buf[80..84].copy_from_slice(&w.to_le_bytes());
        buf[84..88].copy_from_slice(&h.to_le_bytes());
        buf[88..92].copy_from_slice(&stride.to_le_bytes());
        // Near-black red-tinted boot pixels (R=2, G=1, B=1): old HSV math scored saturation=127.5 (>25)
        // and falsely declared Home while framecheck (chroma=1) said false. Both must agree: false!
        for px in buf[HDR..HDR + slot_bytes].chunks_exact_mut(4) {
            px.copy_from_slice(&[1, 1, 2, 255]);
        }
        std::fs::write(&t, &buf).unwrap();
        let mut ring = Ring::new(&t);
        assert!(!ring.home_frame(0.0, false), "dark-tinted frame must not trigger home_frame");
        let f = ring.latest().unwrap();
        assert!(!crate::framecheck::check(crate::framecheck::stats(&f), "home", None, false).0);
        let _ = std::fs::remove_file(&t);
    }

    #[test]
    fn held_wait_policy_and_gpu_defer_wakeup() {
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        assert_eq!(held_wait_for(0, true), None);
        assert_eq!(held_wait_for(0, false), None);
        assert_eq!(held_wait_for(1, true), Some(HELD_WAIT));
        assert_eq!(held_wait_for(1, false), Some(HELD_WAIT));
        assert_eq!(held_wait_for(2, true), Some(DEFER_HELD_WAIT));
        assert_eq!(held_wait_for(2, false), None);

        // Verify Ring::latest() waits for a GPU-deferred frame (held == 2) and wakes promptly on seq publish,
        // while Ring::latest_with() (streaming/status pollers) returns immediately without stalling.
        let t = std::env::temp_dir().join(format!("x86sim-ring-defer-{}.ring", std::process::id()));
        let (w, h, stride, nslots) = (2u32, 1u32, 8u32, 2u32);
        let slot = stride * h;
        let mut b = vec![0u8; HDR + (slot * nslots) as usize];
        b[0..4].copy_from_slice(b"SFBR");
        for (o, v) in [(4usize, 3u32), (8, nslots), (12, slot), (16, w), (20, h), (24, stride)] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        // Initial frame seq=1 in slot 0 with pixel 0x11, held=2 (GPU-deferred present in progress).
        b[32..40].copy_from_slice(&1u64.to_le_bytes());
        b[40..44].copy_from_slice(&0u32.to_le_bytes());
        b[56..64].copy_from_slice(&2u64.to_le_bytes());
        b[64..72].copy_from_slice(&1u64.to_le_bytes());
        for (k, v) in [(16usize, w), (20, h), (24, stride)] {
            b[64 + k..64 + k + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[HDR] = 0x11;
        std::fs::write(&t, &b).unwrap();

        let mut fast_ring = Ring::new(&t);
        let t_fast = Instant::now();
        let fast_seq = fast_ring.latest_with(|f, px| (f.seq, px[0])).unwrap();
        assert_eq!(fast_seq, (1, 0x11));
        assert!(t_fast.elapsed() < Duration::from_millis(200), "latest_with must not block on held==2");

        let writer_path = t.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let f = std::fs::OpenOptions::new().read(true).write(true).open(&writer_path).unwrap();
            let mut mm = unsafe { memmap2::MmapOptions::new().map_mut(&f).unwrap() };
            let ptr = mm.as_mut_ptr();
            // Write frame seq=2 into slot 1 with pixel 0x22, then publish slot->latest->seq->held=0 with Release ordering.
            mm[HDR + slot as usize] = 0x22;
            let o1 = 64 + 32;
            for (k, v) in [(16usize, w), (20, h), (24, stride)] {
                mm[o1 + k..o1 + k + 4].copy_from_slice(&v.to_le_bytes());
            }
            // SAFETY: page-aligned mmap with naturally aligned header/slot fields.
            unsafe {
                (*(ptr.add(o1) as *const AtomicU64)).store(2, Ordering::Release);
                (*(ptr.add(40) as *const AtomicU32)).store(1, Ordering::Release);
                (*(ptr.add(32) as *const AtomicU64)).store(2, Ordering::Release);
                (*(ptr.add(56) as *const AtomicU64)).store(0, Ordering::Release);
                #[cfg(target_os = "linux")]
                libc::syscall(libc::SYS_futex, ptr.add(32), libc::FUTEX_WAKE, i32::MAX);
            }
        });

        let mut ring = Ring::new(&t);
        let t0 = Instant::now();
        let res = ring.latest();
        let elapsed = t0.elapsed();
        handle.join().unwrap();
        let _ = std::fs::remove_file(&t);

        let f = res.expect("Ring::latest() returned None");
        assert_eq!(f.seq, 2, "Ring::latest() must wait for GPU-deferred frame instead of returning stale seq=1");
        assert_eq!(f.bgra[0], 0x22);
        assert!(elapsed < Duration::from_secs(2), "GPU-deferred wakeup took too long: {elapsed:?}");
    }

    #[test]
    fn stale_ino_and_fx_cleared_when_ring_unlinked_and_recreated() {
        let t = std::env::temp_dir().join(format!("x86sim-ring-unlink-{}.ring", std::process::id()));
        let make_ring = |seq: u64, px0: u8| {
            let (w, h, stride, nslots) = (2u32, 1u32, 8u32, 2u32);
            let slot = stride * h;
            let mut b = vec![0u8; HDR + (slot * nslots) as usize];
            b[0..4].copy_from_slice(b"SFBR");
            for (o, v) in [(4usize, 3u32), (8, nslots), (12, slot), (16, w), (20, h), (24, stride)] {
                b[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            b[32..40].copy_from_slice(&seq.to_le_bytes());
            b[40..44].copy_from_slice(&0u32.to_le_bytes());
            b[64..72].copy_from_slice(&seq.to_le_bytes());
            for (k, v) in [(16usize, w), (20, h), (24, stride)] {
                b[64 + k..64 + k + 4].copy_from_slice(&v.to_le_bytes());
            }
            b[HDR] = px0;
            b
        };

        std::fs::write(&t, make_ring(5, 0xaa)).unwrap();
        let mut ring = Ring::new(&t);
        let f1 = ring.latest().expect("initial ring must read");
        assert_eq!((f1.seq, f1.bgra[0]), (5, 0xaa));
        assert!(ring.generation().is_some());
        assert!(ring.fx.is_some());
        assert!(ring.stamped.is_some());

        // Unlink the ring: open() must clear mm, ino, fx, and stamped so generation() resets
        // (preventing tmpfs inode-recycle freeze) and wait() sleeps cleanly without busy-spinning.
        std::fs::remove_file(&t).unwrap();
        assert_eq!(ring.seq(), 0);
        assert!(ring.mm.is_none());
        assert!(ring.generation().is_none());
        assert!(ring.fx.is_none());
        assert!(ring.stamped.is_none());

        let t0 = Instant::now();
        assert_eq!(ring.wait(0, Duration::from_millis(80)), 0);
        assert!(t0.elapsed() >= Duration::from_millis(50), "wait() on missing ring must sleep instead of busy-spinning");

        // Recreate ring with reset seq=1 and verify fresh mapping & read.
        std::fs::write(&t, make_ring(1, 0xbb)).unwrap();
        let f2 = ring.latest().expect("recreated ring must read");
        assert_eq!((f2.seq, f2.bgra[0]), (1, 0xbb));
        assert!(ring.generation().is_some());
        assert!(ring.fx.is_some());

        // Truncated ring (< HDR) while currently mapped must also drop stale mm/ino/fx.
        std::fs::write(&t, [0u8; 16]).unwrap();
        assert_eq!(ring.seq(), 0);
        assert!(ring.mm.is_none());
        assert!(ring.generation().is_none());
        assert!(ring.fx.is_none());
        assert!(ring.stamped.is_none());

        let _ = std::fs::remove_file(&t);
    }

    #[test]
    fn ring_hdr_v4_damage_roundtrip_and_v3_backward_compat() {
        let t = std::env::temp_dir().join(format!("x86sim-ring-v4-compat-{}.ring", std::process::id()));
        let (w, h, stride, nslots) = (100u32, 80u32, 400u32, 3u32);
        let slot_bytes = stride * h;
        let mut buf = vec![0u8; HDR + (slot_bytes * nslots) as usize];
        buf[0..4].copy_from_slice(b"SFBR");
        for (o, v) in [
            (4usize, RING_HDR_VERSION_V3),
            (8, nslots),
            (12, slot_bytes),
            (16, w),
            (20, h),
            (24, stride),
        ] {
            buf[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        buf[32..40].copy_from_slice(&11u64.to_le_bytes());
        buf[40..44].copy_from_slice(&1u32.to_le_bytes());
        // Write stats[0..10] at 192..272 so we verify v4 damage never overlaps v3 prefix.
        for i in 0..10usize {
            let v = 1000u64 + i as u64;
            buf[192 + 8 * i..192 + 8 * (i + 1)].copy_from_slice(&v.to_le_bytes());
        }
        let o1 = 64 + 32;
        buf[o1..o1 + 8].copy_from_slice(&11u64.to_le_bytes());
        buf[o1 + 8..o1 + 16].copy_from_slice(&999u64.to_le_bytes());
        for (k, v) in [(16usize, w), (20, h), (24, stride)] {
            buf[o1 + k..o1 + k + 4].copy_from_slice(&v.to_le_bytes());
        }
        buf[HDR + slot_bytes as usize] = 0x5c;

        // 1. v3 ring: latest_damage() & latest_with_damage() return None cleanly, stats & pixels intact.
        std::fs::write(&t, &buf).unwrap();
        let mut ring = Ring::new(&t);
        assert_eq!(ring.version(), Some(RING_HDR_VERSION_V3));
        assert_eq!(ring.latest_damage(), None);
        let (seq, px0, dmg) = ring.latest_with_damage(|f, px, d| (f.seq, px[0], d)).unwrap();
        assert_eq!((seq, px0, dmg), (11, 0x5c, None));
        assert_eq!(ring.stats().unwrap()[9], 1009);

        // 2. Upgrade to v4 and write partial damage into slot 1; verify v3 prefix bytes 0..272 unchanged (except version).
        let v3_stats_snapshot = buf[192..272].to_vec();
        buf[4..8].copy_from_slice(&RING_HDR_VERSION_V4.to_le_bytes());
        let partial = DamageRect::partial(12, 20, 30, 15);
        assert!(write_slot_damage_v4(&mut buf, 1, 11, partial));
        assert_eq!(&buf[192..272], v3_stats_snapshot.as_slice());

        std::fs::write(&t, &buf).unwrap();
        let mut ring_v4 = Ring::new(&t);
        assert_eq!(ring_v4.version(), Some(RING_HDR_VERSION_V4));
        let got_dmg = ring_v4.latest_damage().expect("v4 ring must expose DamageRect");
        assert_eq!((got_dmg.dirty_x, got_dmg.dirty_y, got_dmg.dirty_w, got_dmg.dirty_h), (12, 20, 30, 15));
        assert!(got_dmg.is_valid() && !got_dmg.is_full_frame() && !got_dmg.is_empty());
        let (seq2, px2, dmg2) = ring_v4.latest_with_damage(|f, px, d| (f.seq, px[0], d)).unwrap();
        assert_eq!((seq2, px2), (11, 0x5c));
        assert_eq!(dmg2, Some(got_dmg));
        assert_eq!(ring_v4.stats().unwrap()[9], 1009);

        // 3. Torn/stale per-slot damage_seq_lo must be rejected cleanly (returns None, no stale rect).
        let slot1_seq_off = RING_V4_SLOT_DAMAGE_OFFSET + RING_V4_SLOT_DAMAGE_STRIDE + 20;
        buf[slot1_seq_off..slot1_seq_off + 4].copy_from_slice(&9999u32.to_le_bytes());
        assert_eq!(read_slot_damage_v4(&buf, 1, 11, w, h), None);

        // 4. Simple flat v4 writer (writes only 272..292, leaves damage_seq==0 & slot_damage zeroed) works too.
        buf[RING_V4_SLOT_DAMAGE_OFFSET..RING_V4_SLOT_DAMAGE_OFFSET + 96].fill(0);
        buf[RING_V4_DAMAGE_SEQ_OFF..RING_V4_DAMAGE_SEQ_OFF + 8].fill(0);
        let flat = read_slot_damage_v4(&buf, 1, 11, w, h).expect("flat v4 header must parse");
        assert_eq!((flat.dirty_x, flat.dirty_y, flat.dirty_w, flat.dirty_h), (12, 20, 30, 15));

        let _ = std::fs::remove_file(&t);
    }

    #[test]
    fn compute_frame_damage_rect_finds_tight_bounds_and_empty() {
        let (w, h) = (64u32, 48u32);
        let stride = w * 4;
        let prev = vec![0x20u8; (stride * h) as usize];
        // Identical frame -> empty damage.
        let same = compute_frame_damage_rect(&prev, &prev, w, h, stride);
        assert!(same.is_valid() && same.is_empty());

        // Mutate a 10x8 sub-rect at (14, 22).
        let mut cur = prev.clone();
        for y in 22..30usize {
            for x in 14..24usize {
                let off = y * (stride as usize) + x * 4;
                cur[off..off + 4].copy_from_slice(&[0xff, 0x00, 0x80, 0xff]);
            }
        }
        let dmg = compute_frame_damage_rect(&prev, &cur, w, h, stride);
        assert_eq!(dmg, DamageRect::partial(14, 22, 10, 8));
        assert_eq!(dmg.area(), 80);

        // Out-of-bounds damage clamps safely to frame dimensions.
        let clamped = DamageRect::partial(60, 44, 100, 100).clamped(w, h).unwrap();
        assert_eq!((clamped.dirty_x, clamped.dirty_y, clamped.dirty_w, clamped.dirty_h), (60, 44, 4, 4));
    }
}
