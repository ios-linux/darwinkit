//! Allocate or bind a single Compose color plane.
use super::*;
use std::collections::hash_map::Entry;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::sync::{LazyLock, Weak};

type FileKey = (u64, u64);
type BrokerViewKey = (u32, u32, TextureSwizzleChannels);
const MAX_BROKER_DERIVED_VIEWS: usize = 8;

static SURFACES: LazyLock<Mutex<HashMap<FileKey, Weak<BrokerPlane>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedBrokerView {
    // Drop the Texture before releasing its descriptor index.
    texture: Texture,
    _index: Option<Arc<HeldIndex>>,
}

fn broker_view_key(desc: &TextureDescriptor) -> BrokerViewKey {
    (desc.pixel_format.as_raw(), desc.texture_type.as_raw(), desc.swizzle)
}

// A shared Buffer/Texture pair, including its numbered descriptor and bounded cache of derived
// views (e.g. BGRA8Unorm_sRGB over BGRA8Unorm). An IOSurface ID or a guest-supplied tag cannot
// authenticate a mapping. Only a shared fd for these pages can.
pub(super) struct BrokerPlane {
    pub(super) key: FileKey,
    pub(super) buffer: Buffer,
    // Drop derived views before the root texture, and both before `_index`.
    derived_views: Mutex<HashMap<BrokerViewKey, CachedBrokerView>>,
    texture: Texture,
    pub(super) pitch: u64,
    /// Cross-connection lock-free packed `TexAlphaState` for mip 0 / slice 0:
    /// `0` = `NonOpaque`, `1` = `Opaque`, or `(x0)|(y0<<16)|(x1<<32)|(y1<<48)` = `OpaqueWithHole`.
    pub(super) alpha_state: std::sync::atomic::AtomicU64,
    /// Cross-connection two-way access gate synchronizing GPU CBs against CPU SIMD broker blits.
    access: BrokerAccessGate,
    _index: Option<Arc<HeldIndex>>,
}

const BROKER_GPU_MASK: u64 = 0xFFFF_FFFF;
const BROKER_CPU_READER_UNIT: u64 = 1u64 << 32;
const BROKER_CPU_WRITER_BIT: u64 = 1u64 << 63;

/// Packed 64-bit two-way exclusion gate between GPU command-buffer work and CPU SIMD broker blits:
/// - bits `0..32`: `in_flight_gpu_ops` (`u32`)
/// - bits `32..63`: `cpu_readers` (shared CPU SIMD blit readers)
/// - bit `63`: `CPU_WRITER_BIT` (exclusive CPU SIMD blit writer)
struct BrokerAccessGate {
    state: std::sync::atomic::AtomicU64,
    mu: Mutex<()>,
    cv: std::sync::Condvar,
}

impl BrokerAccessGate {
    fn new() -> Self {
        Self {
            state: std::sync::atomic::AtomicU64::new(0),
            mu: Mutex::new(()),
            cv: std::sync::Condvar::new(),
        }
    }

    fn inc_gpu(&self) {
        loop {
            let cur = self.state.load(std::sync::atomic::Ordering::Acquire);
            if (cur >> 32) == 0 && (cur & BROKER_GPU_MASK) < BROKER_GPU_MASK {
                if self
                    .state
                    .compare_exchange_weak(
                        cur,
                        cur + 1,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    )
                    .is_ok()
                {
                    return;
                }
                continue;
            }
            let mut g = self.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while (self.state.load(std::sync::atomic::Ordering::Acquire) >> 32) != 0 {
                g = self.cv.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    fn dec_gpu(&self) {
        let mut cur = self.state.load(std::sync::atomic::Ordering::Acquire);
        loop {
            let gpu = cur & BROKER_GPU_MASK;
            let next = (cur & !BROKER_GPU_MASK) | gpu.saturating_sub(1);
            match self.state.compare_exchange_weak(
                cur,
                next,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    fn has_gpu(&self) -> bool {
        (self.state.load(std::sync::atomic::Ordering::Acquire) & BROKER_GPU_MASK) > 0
    }

    fn try_begin_cpu_read(&self) -> Option<BrokerCpuReadGuard<'_>> {
        let mut cur = self.state.load(std::sync::atomic::Ordering::Acquire);
        loop {
            if (cur & BROKER_GPU_MASK) != 0 || (cur & BROKER_CPU_WRITER_BIT) != 0 {
                return None;
            }
            let next = cur.checked_add(BROKER_CPU_READER_UNIT)?;
            if (next & BROKER_CPU_WRITER_BIT) != 0 {
                return None;
            }
            match self.state.compare_exchange_weak(
                cur,
                next,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => return Some(BrokerCpuReadGuard(self)),
                Err(actual) => cur = actual,
            }
        }
    }

    fn try_begin_cpu_write(&self) -> Option<BrokerCpuWriteGuard<'_>> {
        self.state
            .compare_exchange(
                0,
                BROKER_CPU_WRITER_BIT,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()
            .map(|_| BrokerCpuWriteGuard(self))
    }
}

pub(super) struct BrokerCpuReadGuard<'a>(&'a BrokerAccessGate);
impl Drop for BrokerCpuReadGuard<'_> {
    fn drop(&mut self) {
        let prev = self.0.state.fetch_sub(BROKER_CPU_READER_UNIT, std::sync::atomic::Ordering::AcqRel);
        if ((prev - BROKER_CPU_READER_UNIT) >> 32) == 0 {
            let _g = self.0.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.0.cv.notify_all();
        }
    }
}

pub(super) struct BrokerCpuWriteGuard<'a>(&'a BrokerAccessGate);
impl Drop for BrokerCpuWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.state.fetch_and(!BROKER_CPU_WRITER_BIT, std::sync::atomic::Ordering::AcqRel);
        let _g = self.0.mu.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.0.cv.notify_all();
    }
}

impl Drop for BrokerPlane {
    fn drop(&mut self) {
        let mut surfaces = SURFACES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Entry::Occupied(entry) = surfaces.entry(self.key) {
            if entry.get().strong_count() == 0 {
                entry.remove();
            }
        }
    }
}

fn view_compatible(root: &TextureDescriptor, root_pitch: u64, desc: TextureDescriptor, pitch: u64) -> bool {
    let requested_usage = if desc.usage.is_empty() {
        // Metal's MTLTextureUsageUnknown grants all four standard usages (0x17).
        TextureUsage::SHADER_READ
            | TextureUsage::SHADER_WRITE
            | TextureUsage::RENDER_TARGET
            | TextureUsage::PIXEL_FORMAT_VIEW
    } else {
        desc.usage
    };
    if pitch != root_pitch || !root.usage.contains(requested_usage) {
        return false;
    }
    let format_ok = desc.pixel_format == root.pixel_format
        || matches!(
            (root.pixel_format, desc.pixel_format),
            (PixelFormat::BGRA8Unorm, PixelFormat::BGRA8UnormSRGB)
                | (PixelFormat::RGBA8Unorm, PixelFormat::RGBA8UnormSRGB)
        )
        || root.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW);
    if !format_ok {
        return false;
    }
    let mut expected = desc;
    expected.pixel_format = root.pixel_format;
    expected.usage = root.usage;
    // Buffer::new_texture derives storage mode from the buffer.
    expected.storage_mode = root.storage_mode;
    expected.swizzle = root.swizzle;
    expected == *root
}

impl BrokerPlane {
    /// Increments the GPU-ops count for this plane. Lock-free on the uncontended fast path; if a
    /// sibling connection is mid-CPU-blit, waits briefly for active CPU readers/writers to drain
    /// so GPU submission never races with `unsafe { linear_rect_blit(...) }`.
    pub(super) fn inc_in_flight_gpu_ops(&self) {
        self.access.inc_gpu();
    }

    pub(super) fn dec_in_flight_gpu_ops(&self) {
        self.access.dec_gpu();
    }

    pub(super) fn has_in_flight_gpu_ops(&self) -> bool {
        self.access.has_gpu()
    }

    /// Non-blocking shared CPU-read acquisition; succeeds only while no GPU ops and no CPU writer are active.
    pub(super) fn try_begin_cpu_read(&self) -> Option<BrokerCpuReadGuard<'_>> {
        self.access.try_begin_cpu_read()
    }

    /// Non-blocking exclusive CPU-write acquisition; succeeds only while completely idle (0 GPU ops, 0 CPU readers/writers).
    pub(super) fn try_begin_cpu_write(&self) -> Option<BrokerCpuWriteGuard<'_>> {
        self.access.try_begin_cpu_write()
    }

    pub(super) fn lookup(key: FileKey) -> Option<Arc<Self>> {
        SURFACES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key).and_then(Weak::upgrade)
    }

    pub(super) fn root_descriptor(&self) -> &TextureDescriptor {
        self.texture.descriptor()
    }

    pub(super) fn view_source(&self, desc: TextureDescriptor, pitch: u64) -> Option<&Texture> {
        view_compatible(self.texture.descriptor(), self.pitch, desc, pitch).then_some(&self.texture)
    }

    /// Returns a cached non-identity 1-mip, 1-slice derived view of this broker plane (such as
    /// `BGRA8UnormSRGB` over `BGRA8Unorm`), creating and caching it on first use up to
    /// `MAX_BROKER_DERIVED_VIEWS`. Returns `Ok(None)` if the cache is full so the caller falls
    /// back to an uncached connection-owned view.
    pub(super) fn cached_derived_view(&self, desc: TextureDescriptor) -> Res<Option<Texture>> {
        let key = broker_view_key(&desc);
        {
            let cache = self.derived_views.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&key) {
                return Ok(Some(entry.texture.clone()));
            }
            if cache.len() >= MAX_BROKER_DERIVED_VIEWS {
                return Ok(None);
            }
        }
        // Perform Vulkan image view creation outside `derived_views` mutex so sibling connections
        // reading existing views never block behind `vkCreateImageView`.
        let usage = self.texture.descriptor().usage;
        let index = if texture_reached(desc.pixel_format, usage) {
            Some(take_index(IndexClass::Texture)?)
        } else {
            None
        };
        let texture = match self.texture.new_texture_view_with_swizzle(
            desc.pixel_format,
            desc.texture_type,
            0..1,
            0..1,
            desc.swizzle,
            index,
        ) {
            Ok(t) => t,
            Err(e) => {
                if let Some(i) = index {
                    release_unused_index(IndexClass::Texture, i);
                }
                return Err(err("broker surface view")(e));
            }
        };
        let mut cache = self.derived_views.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.get(&key) {
            // Another thread raced us and populated the view; drop our texture BEFORE releasing its descriptor index.
            let winner = entry.texture.clone();
            drop(cache);
            drop(texture);
            drop(index.map(|i| HeldIndex(IndexClass::Texture, i)));
            return Ok(Some(winner));
        }
        if cache.len() >= MAX_BROKER_DERIVED_VIEWS {
            drop(cache);
            drop(texture);
            drop(index.map(|i| HeldIndex(IndexClass::Texture, i)));
            return Ok(None);
        }
        cache.insert(
            key,
            CachedBrokerView {
                texture: texture.clone(),
                _index: index.map(|i| Arc::new(HeldIndex(IndexClass::Texture, i))),
            },
        );
        Ok(Some(texture))
    }
}

fn broker_format_bpp(format: PixelFormat) -> Option<u64> {
    match format {
        PixelFormat::RGBA8Unorm
        | PixelFormat::BGRA8Unorm
        | PixelFormat::RGB10A2Unorm
        | PixelFormat::BGR10A2Unorm => Some(4),
        PixelFormat::RGBA16Float => Some(8),
        _ => None,
    }
}

const MAX_LOGICAL_TAIL: u64 = 1024 * 1024;
const MAX_MAPPED_TAIL: u64 = 65536;

#[cfg_attr(not(feature = "surface-diag"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LayoutMissKind {
    Decode,
    NoLayout,
    DriverPitch,
    PitchMismatch { larger: bool, align256: bool },
    LogicalUnder,
    LogicalTail,
    Mapped,
}

#[derive(Debug)]
pub(super) struct LayoutQueryError {
    #[cfg_attr(not(feature = "surface-diag"), allow(dead_code))]
    pub(super) kind: LayoutMissKind,
    pub(super) message: String,
}

impl LayoutQueryError {
    pub(super) fn new(kind: LayoutMissKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

#[derive(Debug)]
pub(super) struct SurfaceLayout {
    pub(super) pitch: u32,
    pub(super) logical: u64,
    pub(super) mapped: u64,
}

#[derive(Debug)]
struct LayoutQuery {
    desc: TextureDescriptor,
    pitch: u64,
    logical: u64,
}

impl LayoutQuery {
    fn decode(payload: &[u8]) -> Result<Self, LayoutQueryError> {
        let mut r = Rd::new(payload);
        let (width, height, format, usage) = (r.u32(), r.u32(), r.u32(), r.u32());
        let (pitch, logical) = (r.u64(), r.u64());
        if r.short || r.at != payload.len() || payload.len() != 32 || width == 0 || height == 0 {
            return Err(LayoutQueryError::new(LayoutMissKind::Decode, "invalid surface layout query"));
        }
        let format = PixelFormat::try_from(format)
            .map_err(|e| LayoutQueryError::new(LayoutMissKind::Decode, format!("surface format: {e}")))?;
        let bpp = broker_format_bpp(format)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::Decode, "unsupported surface layout"))?;
        let mut desc = TextureDescriptor::new(TextureType::Type2D, format, width, height);
        desc.storage_mode = StorageMode::Shared;
        desc.usage = TextureUsage::try_from(usage)
            .map_err(|e| LayoutQueryError::new(LayoutMissKind::Decode, format!("surface usage: {e}")))?;
        let min_pitch = u64::from(width)
            .checked_mul(bpp)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::Decode, "surface size overflow"))?;
        if pitch != 0 && (pitch < min_pitch || pitch % bpp != 0 || pitch > i32::MAX as u64) {
            return Err(LayoutQueryError::new(LayoutMissKind::Decode, "unsupported surface pitch"));
        }
        Ok(Self { desc, pitch, logical })
    }

    fn resolve(
        self,
        layout: impl FnOnce(&TextureDescriptor) -> Option<(u64, u64)>,
    ) -> Result<SurfaceLayout, LayoutQueryError> {
        let bpp = broker_format_bpp(self.desc.pixel_format)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::Decode, "unsupported surface layout"))?;
        let (driver_pitch, required) = layout(&self.desc)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::NoLayout, "no external linear surface layout"))?;
        let min_pitch = u64::from(self.desc.width)
            .checked_mul(bpp)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::Decode, "surface size overflow"))?;
        let pitch = if self.pitch == 0 {
            if driver_pitch < min_pitch || driver_pitch > i32::MAX as u64 || driver_pitch % 64 != 0 {
                return Err(LayoutQueryError::new(
                    LayoutMissKind::DriverPitch,
                    "driver pitch violates IOSurface limits",
                ));
            }
            driver_pitch
        } else {
            if driver_pitch != self.pitch {
                return Err(LayoutQueryError::new(
                    LayoutMissKind::PitchMismatch {
                        larger: self.pitch > driver_pitch,
                        align256: self.pitch % 256 == 0,
                    },
                    "surface pitch does not match driver linear layout",
                ));
            }
            self.pitch
        };
        let rows = pitch
            .checked_mul(u64::from(self.desc.height))
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::LogicalTail, "surface size overflow"))?;
        let logical = if self.logical != 0 { self.logical } else { rows };
        if logical < rows {
            return Err(LayoutQueryError::new(
                LayoutMissKind::LogicalUnder,
                "driver layout exceeds IOSurface length",
            ));
        }
        if logical > i32::MAX as u64 || logical - rows >= MAX_LOGICAL_TAIL {
            return Err(LayoutQueryError::new(
                LayoutMissKind::LogicalTail,
                "IOSurface logical tail exceeds broker limit",
            ));
        }
        let mapped = required
            .max(logical)
            .checked_next_multiple_of(PAGE)
            .ok_or_else(|| LayoutQueryError::new(LayoutMissKind::Mapped, "surface size overflow"))?;
        if mapped < logical
            || mapped - logical >= MAX_MAPPED_TAIL
            || mapped > metal2vulkan_runtime::MAX_BUFFER_LENGTH
            || mapped > isize::MAX as u64
        {
            return Err(LayoutQueryError::new(LayoutMissKind::Mapped, "invalid logical IOSurface length"));
        }
        Ok(SurfaceLayout {
            pitch: pitch as u32,
            logical,
            mapped,
        })
    }
}

struct Plane {
    id: u64,
    desc: TextureDescriptor,
    pitch: u64,
    logical: Option<u64>,
    length: usize,
    negotiated: bool,
}

impl Plane {
    #[cfg(test)]
    fn decode(payload: &[u8]) -> Res<Self> {
        Self::decode_with_layout(payload, |_| None)
    }

    fn decode_bind(payload: &[u8]) -> Res<Self> {
        if payload.len() != 48 {
            return Err("invalid surface bind request".into());
        }
        let plane = Self::decode_with_layout(payload, |_| None)?;
        let Some(logical) = plane.logical else {
            return Err("surface bind requires explicit logical and mapping sizes".into());
        };
        if plane.negotiated || plane.pitch > i32::MAX as u64 || logical > i32::MAX as u64 {
            return Err("surface bind layout exceeds IOSurface limits".into());
        }
        Ok(plane)
    }

    fn decode_with_layout(
        payload: &[u8],
        layout: impl FnOnce(&TextureDescriptor) -> Option<(u64, u64)>,
    ) -> Res<Self> {
        let mut r = Rd::new(payload);
        let id = r.u64();
        let (width, height, format, usage) = (r.u32(), r.u32(), r.u32(), r.u32());
        let pitch = r.u64();
        // Broker requests append logical and mapped lengths to the legacy request.
        let sizes = (payload.len() == 48).then(|| (r.u64(), r.u64()));
        if r.short || r.at != payload.len() || id == 0 || width == 0 || height == 0 {
            return Err("invalid surface allocation request".into());
        }
        let format = PixelFormat::try_from(format).map_err(err("surface format"))?;
        let bpp = broker_format_bpp(format).ok_or("unsupported surface layout")?;
        let mut desc = TextureDescriptor::new(TextureType::Type2D, format, width, height);
        desc.storage_mode = StorageMode::Shared;
        desc.usage = TextureUsage::try_from(usage).map_err(err("surface usage"))?;
        let min_pitch = u64::from(width)
            .checked_mul(bpp)
            .ok_or("surface size overflow")?;
        let negotiated = pitch == 0 && sizes.is_some_and(|(_, mapped)| mapped == 0);
        let (pitch, sizes) = if negotiated {
            let (pitch, required) = layout(&desc).ok_or("no external linear surface layout")?;
            if pitch < min_pitch || pitch > i32::MAX as u64 || pitch % 64 != 0 {
                return Err("driver pitch violates IOSurface limits".into());
            }
            let rows = pitch.checked_mul(height.into()).ok_or("surface size overflow")?;
            let logical = match sizes {
                Some((fixed, _)) if fixed != 0 => fixed,
                _ => rows,
            };
            if logical < rows || logical > i32::MAX as u64 {
                return Err("driver layout exceeds IOSurface length".into());
            }
            let mapped = required.max(logical).checked_next_multiple_of(PAGE)
                .ok_or("surface size overflow")?;
            (pitch, Some((logical, mapped)))
        } else {
            (pitch, sizes)
        };
        if pitch < min_pitch || pitch % bpp != 0 {
            return Err("unsupported surface pitch".into());
        }
        let span = pitch
            .checked_mul(height.into())
            .ok_or("surface size exceeds buffer limit")?;
        let minimum = span
            .checked_add(PAGE - 1)
            .ok_or("surface size exceeds buffer limit")?
            & !(PAGE - 1);
        let (bytes, mapped) = sizes.unwrap_or((minimum, minimum));
        if bytes < span || bytes > mapped || mapped < minimum || mapped % PAGE != 0
            || mapped - bytes >= MAX_MAPPED_TAIL || bytes - span >= MAX_LOGICAL_TAIL
            || mapped > metal2vulkan_runtime::MAX_BUFFER_LENGTH || mapped > isize::MAX as u64
        {
            return Err("invalid logical IOSurface length".into());
        }
        Ok(Self {
            id,
            desc,
            pitch,
            logical: sizes.map(|(bytes, _)| bytes),
            length: mapped as usize,
            negotiated,
        })
    }
}

/// Validates a caller-supplied memfd before importing it as an unpublished broker surface.
/// Requires a regular, writable, shrink-sealed memfd of exact `mapped` byte length.
fn validate_bind_fd(file: &File, mapped: u64) -> Res<FileKey> {
    let raw = file.as_raw_fd();
    let meta = file.metadata().map_err(err("surface fstat"))?;
    if !meta.is_file() {
        return Err("surface backing is not a regular file".into());
    }
    if meta.len() != mapped {
        return Err("surface backing size mismatch".into());
    }
    // SAFETY: raw is the open fd owned by `file`. F_GET_SEALS succeeds only on sealable
    // memfd/shmem files; F_SEAL_SHRINK prevents the peer from truncating mapped pages.
    let seals = unsafe { libc::fcntl(raw, libc::F_GET_SEALS) };
    if seals < 0 {
        return Err("surface backing must be a sealable memfd".into());
    }
    if seals & libc::F_SEAL_WRITE != 0 {
        return Err("surface backing is write-sealed".into());
    }
    if seals & libc::F_SEAL_SHRINK == 0 {
        // SAFETY: raw is a sealable memfd owned by `file`.
        if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
            return Err("surface backing cannot be shrink-sealed".into());
        }
    }
    Ok((meta.dev(), meta.ino()))
}

impl State {
    fn create_broker_texture(
        &mut self,
        id: u64,
        buf: &Buffer,
        desc: TextureDescriptor,
        pitch: u64,
        mapped: u64,
        promote: bool,
        require_direct: bool,
        baseline: Option<(u64, u64)>,
    ) -> Res<Texture> {
        let device = self.device.clone();
        let mut make = |candidate: TextureDescriptor, direct: bool| {
            self.indexed(id, candidate.pixel_format, candidate.usage, |_, index| {
                // SAFETY: no fd or object has escaped. Failed candidates are dropped
                // before another image can use these still-unpublished pages.
                let texture = unsafe { buf.new_unpublished_surface_texture(&candidate, index, pitch) }
                    .map_err(err("surface texture"))?;
                if direct && !texture.host_reads() {
                    return Err("driver layout could not bind shared pages".into());
                }
                Ok(texture)
            })
        };
        let base_usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
        let mut promoted = None;
        if promote && desc.usage == base_usage {
            let base = baseline.or_else(|| device.unpublished_surface_layout(&desc));
            if base.is_some_and(|(row, size)| row == pitch && size <= mapped) {
                let write = TextureUsage::SHADER_WRITE;
                let view = TextureUsage::PIXEL_FORMAT_VIEW;
                for extra in [write | view, view, write] {
                    let mut candidate = desc;
                    candidate.usage |= extra;
                    if device
                        .unpublished_surface_layout(&candidate)
                        .is_some_and(|(row, size)| row == pitch && size <= mapped)
                    {
                        if let Ok(texture) = make(candidate, true) {
                            promoted = Some(texture);
                            break;
                        }
                    }
                }
            }
        }
        match promoted {
            Some(texture) => Ok(texture),
            None => make(desc, require_direct),
        }
    }

    pub(super) fn query_surface_layout(&self, payload: &[u8]) -> Result<SurfaceLayout, LayoutQueryError> {
        LayoutQuery::decode(payload)?.resolve(|desc| self.device.unpublished_surface_layout(desc))
    }

    pub(super) fn bind_surface(&mut self, payload: &[u8], fd: Option<OwnedFd>) -> Res<(u64, u32)> {
        let Some(fd) = fd else {
            return Err("surface bind requires a backing fd".into());
        };
        let Plane { id, desc, pitch, logical, length, .. } = Plane::decode_bind(payload)?;
        let mapped = length as u64;
        let bytes = logical.ok_or("missing logical surface length")?;
        if self.objs.contains_key(&id) {
            return Err("surface id already in use".into());
        }
        let file = File::from(fd);
        let key = validate_bind_fd(&file, mapped)?;
        if BrokerPlane::lookup(key).is_some() {
            return Err("surface backing already registered".into());
        }
        let raw = file.as_raw_fd();
        let rc = unsafe { libc::posix_fallocate(raw, 0, length as libc::off_t) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc).to_string());
        }
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                raw,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().to_string());
        }
        let map = Arc::new(Mapping {
            base: base.cast(),
            len: length,
        });
        let keep = map.clone();
        // SAFETY: the release retains the complete writable mapping for all GPU users.
        let (block, _) = unsafe {
            self.device.import_host_memory(
                NonNull::new(map.base).ok_or("null mapping")?,
                mapped,
                Some(Box::new(move || drop(keep))),
            )
        }
        .map_err(err("surface host import"))?;
        let buf = self
            .device
            .new_buffer(block.id, 0, mapped, None)
            .map_err(err("surface buffer"))?;
        let logical_buffer = if bytes == mapped {
            buf.clone()
        } else {
            self.device
                .new_buffer(block.id, 0, bytes, None)
                .map_err(err("surface logical buffer"))?
        };
        let t = self.create_broker_texture(id, &buf, desc, pitch, mapped, true, true, None)?;
        // The initial transition has retired. Initialize even the page-rounded tail before export.
        unsafe { map.base.write_bytes(0, length) };
        let rid = t.gpu_resource_id().to_bits();
        let plane = Arc::new(BrokerPlane {
            key,
            buffer: logical_buffer,
            derived_views: Mutex::new(HashMap::new()),
            texture: t.clone(),
            pitch,
            alpha_state: std::sync::atomic::AtomicU64::new(0),
            access: BrokerAccessGate::new(),
            _index: self.idx.remove(&id),
        });
        {
            let mut surfaces = SURFACES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // Never call Weak::upgrade() while holding SURFACES: if the last external Arc drops
            // concurrently, dropping the temporary Arc here would re-enter BrokerPlane::drop and
            // self-deadlock on SURFACES (darwinkit#31).
            if surfaces.get(&key).is_some_and(|w| w.strong_count() > 0) {
                return Err("surface backing already registered".into());
            }
            surfaces.insert(key, Arc::downgrade(&plane));
        }
        self.broker_planes.insert(id, plane);
        self.objs.insert(id, Obj::Tex(t));
        self.kinds.insert(id, (Kind::TexOverBuf, 0));
        self.tex_gen_state.borrow_mut().on_new(id, true);
        crate::bufstate::imported(false);
        Ok((rid, pitch as u32))
    }

    pub(super) fn alloc_surface(&mut self, payload: &[u8]) -> Res<(u64, File, u32)> {
        let mut baseline = None;
        let Plane { id, desc, pitch, logical, length, negotiated } = Plane::decode_with_layout(
            payload, |desc| {
                baseline = self.device.unpublished_surface_layout(desc);
                baseline
            },
        )?;
        let mapped = length as u64;
        let bytes = logical.unwrap_or(mapped);
        if self.objs.contains_key(&id) {
            return Err("surface id already in use".into());
        }
        let raw = unsafe {
            libc::memfd_create(
                c"mtlvk-surface".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        // SAFETY: raw is the newly created, exclusively owned fd.
        let file = unsafe { File::from_raw_fd(raw) };
        let meta = file.metadata().map_err(err("surface fstat"))?;
        let rc = unsafe { libc::posix_fallocate(raw, 0, length as libc::off_t) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc).to_string());
        }
        if unsafe {
            libc::fcntl(
                raw,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
            )
        } < 0
        {
            return Err(io::Error::last_os_error().to_string());
        }
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                raw,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().to_string());
        }
        let map = Arc::new(Mapping {
            base: base.cast(),
            len: length,
        });
        let keep = map.clone();
        // SAFETY: the release retains the complete writable mapping for all GPU users.
        let (block, _) = unsafe {
            self.device.import_host_memory(
                NonNull::new(map.base).ok_or("null mapping")?,
                length as u64,
                Some(Box::new(move || drop(keep))),
            )
        }
        .map_err(err("surface host import"))?;
        let buf = self
            .device
            .new_buffer(block.id, 0, mapped, None)
            .map_err(err("surface buffer"))?;
        // The runtime needs the complete imported block for the fresh transition. The
        // buffer exposed by BUF_NEW still has the caller's logical size.
        let logical_buffer = if bytes == mapped {
            buf.clone()
        } else {
            self.device.new_buffer(block.id, 0, bytes, None).map_err(err("surface logical buffer"))?
        };
        let t = self.create_broker_texture(
            id,
            &buf,
            desc,
            pitch,
            mapped,
            logical.is_some(),
            negotiated,
            baseline,
        )?;
        // The initial transition has retired. Initialize even the page-rounded tail before export.
        unsafe { map.base.write_bytes(0, length) };
        let rid = t.gpu_resource_id().to_bits();
        if logical.is_some() {
            let key = (meta.dev(), meta.ino());
            let plane = Arc::new(BrokerPlane {
                key,
                buffer: logical_buffer,
                derived_views: Mutex::new(HashMap::new()),
                texture: t.clone(),
                pitch,
                alpha_state: std::sync::atomic::AtomicU64::new(0),
                access: BrokerAccessGate::new(),
                _index: self.idx.remove(&id),
            });
            SURFACES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, Arc::downgrade(&plane));
            self.broker_planes.insert(id, plane);
        }
        self.objs.insert(id, Obj::Tex(t));
        self.kinds.insert(id, (Kind::TexOverBuf, 0));
        self.tex_gen_state.borrow_mut().on_new(id, true);
        crate::bufstate::imported(false);
        // Legacy requests reserve reply word 1 as zero.
        let reply_pitch = if negotiated { pitch as u32 } else { 0 };
        Ok((rid, file, reply_pitch))
    }
}

/// Attach one fd to the first byte of a framed reply. Hold the connection writer across
/// both writes so an asynchronous command-buffer completion cannot split the frame.
pub(super) fn send_reply(
    stream: &mut UnixStream,
    seq: u64,
    result: Res<(u64, File, u32)>,
) -> io::Result<()> {
    let mut w = Wr::default();
    w.u32(TEX_ALLOC_SURFACE | REPLY).u32(16).u64(seq);
    let (rid, file, pitch) = match result {
        Ok(pair) => pair,
        Err(reason) => {
            eprintln!("mtlvk: TEX_ALLOC_SURFACE: {reason}");
            w.i32(-1).u32(0).u64(0);
            return stream.write_all(&w.0);
        }
    };
    w.i32(0).u32(pitch).u64(rid);
    let mut iov = libc::iovec {
        iov_base: w.0.as_mut_ptr().cast(),
        iov_len: w.0.len(),
    };
    let mut control = [0usize; 8];
    // SAFETY: control has cmsghdr alignment and space for one fd. All pointers
    // remain valid through sendmsg. A short send still delivers the fd exactly once.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as _) as _;
        let cm = libc::CMSG_FIRSTHDR(&msg);
        (*cm).cmsg_level = libc::SOL_SOCKET;
        (*cm).cmsg_type = libc::SCM_RIGHTS;
        (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as _) as _;
        libc::CMSG_DATA(cm).cast::<RawFd>().write(file.as_raw_fd());
        loop {
            let n = libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n > 0 {
                break n as usize;
            }
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    };
    stream.write_all(&w.0[sent..])
}

pub(super) fn dispatch<T>(
    op: u32,
    seq: u64,
    supplied_fd: bool,
    allocate: impl FnOnce() -> Res<T>,
) -> Option<Res<T>> {
    if op != TEX_ALLOC_SURFACE {
        return None;
    }
    Some(if seq == 0 || supplied_fd {
        Err("surface allocation requires a reply and accepts no backing fd".into())
    } else {
        allocate()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_pages_never_reach_allocator() {
        assert!(dispatch::<()>(TEX_NEW_BUF, 1, true, || panic!()).is_none());
        assert!(dispatch::<()>(TEX_NEW_BUF, 1, false, || panic!()).is_none());
        assert!(dispatch::<()>(TEX_ALLOC_SURFACE, 1, true, || panic!())
            .unwrap()
            .is_err());
        assert!(dispatch::<()>(TEX_ALLOC_SURFACE, 0, false, || panic!())
            .unwrap()
            .is_err());
        assert_eq!(dispatch(TEX_ALLOC_SURFACE, 1, false, || Ok(7)), Some(Ok(7)));
        assert!(
            dispatch::<()>(TEX_ALLOC_SURFACE, 1, false, || Err("import refused".into()))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn tight_and_padded_rows_cover_the_entire_plane() {
        let request = |pitch| {
            let mut w = Wr::default();
            w.u64(1).u32(64).u32(16).u32(80).u32(5).u64(pitch);
            w.0
        };
        assert_eq!(Plane::decode(&request(256)).unwrap().length, 4096);
        assert_eq!(Plane::decode(&request(260)).unwrap().length, 8192);
        for invalid in [0, 252, 257, u64::MAX - 3] {
            assert!(Plane::decode(&request(invalid)).is_err());
        }
        assert!(Plane::decode(&request(256)[..31]).is_err());
    }

    #[test]
    fn broker_accepts_whole_texel_compose_rows() {
        let request = |height, pitch, logical, mapped| {
            let mut w = Wr::default();
            w.u64(1).u32(1206).u32(height).u32(80).u32(5)
                .u64(pitch).u64(logical).u64(mapped);
            dispatch(TEX_ALLOC_SURFACE, 1, false, || Plane::decode(&w.0)).unwrap()
        };
        for (height, pitch) in [(8, 4864), (8, 4868), (2622, 4864)] {
            let bytes = u64::from(height) * pitch;
            let mapped = (bytes + PAGE - 1) & !(PAGE - 1);
            let plane = request(height, pitch, bytes, mapped).unwrap();
            assert_eq!((plane.pitch, plane.logical, plane.length), (pitch, Some(bytes), mapped as usize));
        }
        assert!(request(8, 4820, 38912, 40960).is_err());
        assert!(request(8, 4865, 38920, 40960).is_err());
        assert!(request(8, 4864, 38911, 40960).is_err());
        assert!(request(8, 4864, 38912, 36864).is_err());
        assert!(request(8, 4864, 38912, 40959).is_err());
    }

    #[test]
    fn driver_pitch_requires_an_implicit_broker_layout() {
        let mut w = Wr::default();
        w.u64(1).u32(804).u32(968).u32(80).u32(5).u64(0).u64(0).u64(0);
        let decode = |pitch, required| Plane::decode_with_layout(&w.0, |_| Some((pitch, required)));
        let plane = decode(3264, 3264 * 968).unwrap();
        assert_eq!(plane.logical, Some(3264 * 968));
        for pitch in [0, 3200, 3216, 1 << 32] {
            assert!(decode(pitch, 0).is_err());
        }
        assert!(decode(3264, u64::MAX).is_err());
        let fixed = 3264u64 * 968 + 64;
        w.0[32..40].copy_from_slice(&fixed.to_le_bytes());
        assert_eq!(Plane::decode_with_layout(&w.0, |_| Some((3264, 0))).unwrap().logical, Some(fixed));
        w.0[40] = 1;
        assert!(Plane::decode_with_layout(&w.0, |_| panic!()).is_err());
    }

    #[test]
    fn layout_query_validates_negotiated_and_explicit_pitches() {
        let encode = |w_px, h_px, fmt, usage, pitch, logical| {
            let mut w = Wr::default();
            w.u32(w_px).u32(h_px).u32(fmt).u32(usage).u64(pitch).u64(logical);
            w.0
        };
        let resolved = LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((3264, 3264 * 1748)))
            .unwrap();
        assert_eq!((resolved.pitch, resolved.logical, resolved.mapped), (3264, 5_705_472, 5_705_728));

        // Explicit pitch must match the driver's linear pitch so non-direct surfaces bail out early.
        let explicit = LayoutQuery::decode(&encode(804, 968, 80, 5, 3264, 3264 * 968))
            .unwrap()
            .resolve(|_| Some((3264, 3264 * 968)))
            .unwrap();
        assert_eq!((explicit.pitch, explicit.logical, explicit.mapped), (3264, 3_159_552, 3_162_112));
        assert!(LayoutQuery::decode(&encode(804, 968, 80, 5, 3328, 3328 * 968))
            .unwrap()
            .resolve(|_| Some((3264, 3264 * 968)))
            .is_err());

        // Fixed logical length is preserved when within bounds.
        let fixed = 3264u64 * 968 + 64;
        let resolved = LayoutQuery::decode(&encode(804, 968, 70, 5, 0, fixed))
            .unwrap()
            .resolve(|_| Some((3264, 3264 * 968)))
            .unwrap();
        assert_eq!(resolved.logical, fixed);

        // Reject invalid wire lengths, dimensions, formats, driver pitches, and overflow.
        assert!(LayoutQuery::decode(&encode(804, 968, 80, 5, 0, 0)[..31]).is_err());
        assert!(LayoutQuery::decode(&encode(0, 968, 80, 5, 0, 0)).is_err());
        assert!(LayoutQuery::decode(&encode(804, 968, 81, 5, 0, 0)).is_err());
        assert!(LayoutQuery::decode(&encode(804, 968, 80, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((3216, 3216 * 968)))
            .is_err());
        assert!(LayoutQuery::decode(&encode(804, 968, 80, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((3264, u64::MAX)))
            .is_err());
    }

    #[test]
    fn bind_request_requires_explicit_layout_and_valid_bounds() {
        let encode = |id, w_px, h_px, pitch, logical, mapped| {
            let mut w = Wr::default();
            w.u64(id).u32(w_px).u32(h_px).u32(80).u32(5).u64(pitch).u64(logical).u64(mapped);
            w.0
        };
        // 804x1748 rounded up to 16 KiB guest pages (arm64 Darling getpagesize() == 16384).
        let logical = 3264u64 * 1748;
        let mapped_16k = (logical + 16383) & !16383;
        assert_eq!(mapped_16k, 5_718_016);
        let plane = Plane::decode_bind(&encode(1, 804, 1748, 3264, logical, mapped_16k)).unwrap();
        assert_eq!((plane.pitch, plane.logical, plane.length), (3264, Some(logical), mapped_16k as usize));

        // Reject legacy 32-byte payload, negotiated pitch/mapped zeros, bad alignment, or oversized tail.
        assert!(Plane::decode_bind(&encode(1, 804, 1748, 3264, logical, mapped_16k)[..32]).is_err());
        assert!(Plane::decode_bind(&encode(1, 804, 1748, 0, 0, 0)).is_err());
        assert!(Plane::decode_bind(&encode(0, 804, 1748, 3264, logical, mapped_16k)).is_err());
        assert!(Plane::decode_bind(&encode(1, 804, 1748, 3264, logical, mapped_16k - 1)).is_err());
        assert!(Plane::decode_bind(&encode(1, 804, 1748, 3264, logical, logical + 65536)).is_err());
    }

    #[test]
    fn validate_bind_fd_enforces_sealable_memfd_invariants() {
        let make_memfd = |flags: libc::c_uint, size: u64, seals: libc::c_int| {
            let raw = unsafe { libc::memfd_create(c"darling-memory-entry".as_ptr(), flags) };
            assert!(raw >= 0);
            let file = unsafe { File::from_raw_fd(raw) };
            file.set_len(size).unwrap();
            if seals != 0 {
                assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) }, 0);
            }
            file
        };
        // Exact darlingserver memfd: F_SEAL_SHRINK | F_SEAL_SEAL, 16 KiB size.
        let darling = make_memfd(
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            16384,
            libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
        );
        let key = validate_bind_fd(&darling, 16384).unwrap();
        let meta = darling.metadata().unwrap();
        assert_eq!(key, (meta.dev(), meta.ino()));

        // Sealable memfd without F_SEAL_SHRINK gets shrink-sealed on bind.
        let unsealed = make_memfd(libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING, 16384, 0);
        validate_bind_fd(&unsealed, 16384).unwrap();
        let seals = unsafe { libc::fcntl(unsealed.as_raw_fd(), libc::F_GET_SEALS) };
        assert_ne!(seals & libc::F_SEAL_SHRINK, 0);

        // Reject: wrong size, non-sealable memfd, write-sealed memfd, non-regular file.
        assert!(validate_bind_fd(&darling, 8192).is_err());
        let non_sealable = make_memfd(libc::MFD_CLOEXEC, 16384, 0);
        assert!(validate_bind_fd(&non_sealable, 16384).is_err());
        let write_sealed = make_memfd(
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            16384,
            libc::F_SEAL_SHRINK | libc::F_SEAL_WRITE,
        );
        assert!(validate_bind_fd(&write_sealed, 16384).is_err());
        let dev_null = File::open("/dev/null").unwrap();
        assert!(validate_bind_fd(&dev_null, 0).is_err());
    }

    #[test]
    fn view_compatible_handles_unknown_usage_and_srgb_views() {
        let mut root = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 804, 968);
        root.storage_mode = StorageMode::Shared;
        root.usage = TextureUsage::try_from(23u32).unwrap();

        let make_desc = |pf, usage| {
            let mut d = TextureDescriptor::new(TextureType::Type2D, pf, 804, 968);
            d.storage_mode = StorageMode::Shared;
            d.usage = TextureUsage::try_from(usage).unwrap();
            d
        };
        for usage in [0u32, 1, 5, 7, 17, 23] {
            assert!(view_compatible(&root, 3264, make_desc(PixelFormat::BGRA8Unorm, usage), 3264));
        }
        assert!(view_compatible(&root, 3264, make_desc(PixelFormat::BGRA8UnormSRGB, 1), 3264));
        assert!(view_compatible(&root, 3264, make_desc(PixelFormat::RGBA8Unorm, 1), 3264));
        assert!(!view_compatible(&root, 3264, make_desc(PixelFormat::BGRA8Unorm, 1), 3328));

        // Without PIXEL_FORMAT_VIEW/SHADER_WRITE, Unknown (0) and cross-order RGBA are rejected,
        // while the sRGB twin remains allowed.
        let mut basic = root;
        basic.usage = TextureUsage::try_from(5u32).unwrap();
        assert!(!view_compatible(&basic, 3264, make_desc(PixelFormat::BGRA8Unorm, 0), 3264));
        assert!(!view_compatible(&basic, 3264, make_desc(PixelFormat::RGBA8Unorm, 1), 3264));
        assert!(view_compatible(&basic, 3264, make_desc(PixelFormat::BGRA8UnormSRGB, 1), 3264));
    }

    #[test]
    fn layout_query_supports_bgr10a2_and_rgba16f_with_exact_bpp() {
        let encode = |w_px, h_px, fmt, usage, pitch, logical| {
            let mut w = Wr::default();
            w.u32(w_px).u32(h_px).u32(fmt).u32(usage).u64(pitch).u64(logical);
            w.0
        };
        // BGR10A2Unorm (94, 4 bpp) — 406x182 and 804x1748.
        let bgr10_small = LayoutQuery::decode(&encode(406, 182, 94, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((1664, 1664 * 184)))
            .unwrap();
        assert_eq!((bgr10_small.pitch, bgr10_small.logical, bgr10_small.mapped), (1664, 302_848, 307_200));

        let bgr10_full = LayoutQuery::decode(&encode(804, 1748, 94, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((3264, 3264 * 1748)))
            .unwrap();
        assert_eq!((bgr10_full.pitch, bgr10_full.logical, bgr10_full.mapped), (3264, 5_705_472, 5_705_728));

        // RGBA16Float (115, 8 bpp) — 192x192 and 174x174.
        let half_sq = LayoutQuery::decode(&encode(192, 192, 115, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((1536, 1536 * 192)))
            .unwrap();
        assert_eq!((half_sq.pitch, half_sq.logical, half_sq.mapped), (1536, 294_912, 294_912));

        let half_odd = LayoutQuery::decode(&encode(174, 174, 115, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((1408, 1408 * 176)))
            .unwrap();
        assert_eq!((half_odd.pitch, half_odd.logical, half_odd.mapped), (1408, 244_992, 249_856));

        // Reject 4-byte-sized pitch for 8-byte RGBA16Float and non-8-byte-aligned explicit pitch.
        assert!(LayoutQuery::decode(&encode(192, 192, 115, 5, 768, 768 * 192)).is_err());
        assert!(LayoutQuery::decode(&encode(192, 192, 115, 5, 1540, 1540 * 192)).is_err());
        assert!(LayoutQuery::decode(&encode(192, 192, 115, 5, 0, 0))
            .unwrap()
            .resolve(|_| Some((768, 768 * 192)))
            .is_err());
    }

    #[test]
    fn bind_request_supports_bgr10a2_rgba16f_and_padded_logical_tail() {
        let encode = |id, w_px, h_px, fmt, pitch, logical, mapped| {
            let mut w = Wr::default();
            w.u64(id).u32(w_px).u32(h_px).u32(fmt).u32(5).u64(pitch).u64(logical).u64(mapped);
            w.0
        };
        // BGR10A2Unorm (94) with 16-row tile-padded IOSurfaceAllocSize (39,168 B tail: 16 KiB < tail < 64 KiB).
        let span = 3264u64 * 1748;
        let padded_logical = 3264u64 * 1760;
        assert_eq!(padded_logical - span, 39_168);
        let mapped_16k = (padded_logical + 16383) & !16383;
        let p94 = Plane::decode_bind(&encode(1, 804, 1748, 94, 3264, padded_logical, mapped_16k)).unwrap();
        assert_eq!((p94.desc.pixel_format, p94.pitch, p94.logical, p94.length), (PixelFormat::BGR10A2Unorm, 3264, Some(padded_logical), mapped_16k as usize));

        // RGBA16Float (115, 8 bpp) at 174x174 rounded to 16 KiB guest pages.
        let half_logical = 1408u64 * 174;
        let half_mapped = (1408u64 * 176 + 16383) & !16383;
        let p115 = Plane::decode_bind(&encode(2, 174, 174, 115, 1408, half_logical, half_mapped)).unwrap();
        assert_eq!((p115.desc.pixel_format, p115.pitch, p115.logical, p115.length), (PixelFormat::RGBA16Float, 1408, Some(half_logical), half_mapped as usize));

        // RGB10A2Unorm (90, 4 bpp) is accepted; 8-bpp pitch < width*8 or % 8 != 0 is rejected.
        let p90 = Plane::decode_bind(&encode(3, 64, 16, 90, 256, 4096, 16384)).unwrap();
        assert_eq!(p90.desc.pixel_format, PixelFormat::RGB10A2Unorm);
        assert!(Plane::decode_bind(&encode(4, 174, 174, 115, 1344, 1344 * 174, 245760)).is_err());
        assert!(Plane::decode_bind(&encode(5, 174, 174, 115, 1404, 1404 * 174, 245760)).is_err());
        // 64-row tile-padded IOSurfaceAllocSize (143,616 B tail) and 832x1792x4 (258,304 B tail)
        // are accepted while >= 1 MiB logical tail and >= 64 KiB mapped tail remain rejected.
        let padded64 = 3264u64 * 1792;
        assert_eq!(padded64 - span, 143_616);
        let mapped64 = (padded64 + 16383) & !16383;
        let p64 = Plane::decode_bind(&encode(6, 804, 1748, 80, 3264, padded64, mapped64)).unwrap();
        assert_eq!(p64.logical, Some(padded64));

        let padded_tile = 832u64 * 1792 * 4;
        assert_eq!(padded_tile - span, 258_304);
        let mapped_tile = (padded_tile + 16383) & !16383;
        let pt = Plane::decode_bind(&encode(7, 804, 1748, 80, 3264, padded_tile, mapped_tile)).unwrap();
        assert_eq!(pt.logical, Some(padded_tile));

        assert!(Plane::decode_bind(&encode(8, 804, 1748, 94, 3264, span + MAX_LOGICAL_TAIL, (span + MAX_LOGICAL_TAIL + 16383) & !16383)).is_err());
        assert!(Plane::decode_bind(&encode(9, 804, 1748, 94, 3264, padded_logical, mapped_16k + MAX_MAPPED_TAIL)).is_err());
    }

    #[test]
    fn layout_query_classifies_every_miss_kind() {
        let encode = |w_px, h_px, fmt, usage, pitch, logical| {
            let mut w = Wr::default();
            w.u32(w_px).u32(h_px).u32(fmt).u32(usage).u64(pitch).u64(logical);
            w.0
        };
        // Decode error (truncated / unsupported format / unaligned pitch).
        assert_eq!(LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, 0)[..31]).unwrap_err().kind, LayoutMissKind::Decode);
        assert_eq!(LayoutQuery::decode(&encode(804, 1748, 81, 5, 0, 0)).unwrap_err().kind, LayoutMissKind::Decode);
        assert_eq!(LayoutQuery::decode(&encode(804, 1748, 80, 5, 3218, 0)).unwrap_err().kind, LayoutMissKind::Decode);

        // No external linear layout from driver.
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, 0)).unwrap().resolve(|_| None).unwrap_err().kind,
            LayoutMissKind::NoLayout
        );

        // Driver pitch violates IOSurface 64B alignment limit.
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, 0)).unwrap().resolve(|_| Some((3216, 3216 * 1748))).unwrap_err().kind,
            LayoutMissKind::DriverPitch
        );

        // Explicit 256B-aligned pitch 3328 vs Lavapipe 3264 on 804x1748 BGRA8.
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 3328, 3328 * 1748))
                .unwrap()
                .resolve(|_| Some((3264, 3264 * 1748)))
                .unwrap_err()
                .kind,
            LayoutMissKind::PitchMismatch { larger: true, align256: true }
        );
        // Explicit non-256B pitch larger/smaller than driver pitch.
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 3392, 3392 * 1748))
                .unwrap()
                .resolve(|_| Some((3264, 3264 * 1748)))
                .unwrap_err()
                .kind,
            LayoutMissKind::PitchMismatch { larger: true, align256: false }
        );
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 3264, 3264 * 1748))
                .unwrap()
                .resolve(|_| Some((3328, 3328 * 1748)))
                .unwrap_err()
                .kind,
            LayoutMissKind::PitchMismatch { larger: false, align256: false }
        );

        // Logical underflow and logical tail >= 1 MiB.
        let rows = 3264u64 * 1748;
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, rows - 64))
                .unwrap()
                .resolve(|_| Some((3264, rows)))
                .unwrap_err()
                .kind,
            LayoutMissKind::LogicalUnder
        );
        // 64-row tile-padded (143,616 B) and 832x1792x4 (258,304 B) succeed under 1 MiB cap.
        let resolved = LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, 832 * 1792 * 4))
            .unwrap()
            .resolve(|_| Some((3264, rows)))
            .unwrap();
        assert_eq!((resolved.pitch, resolved.logical), (3264, 832 * 1792 * 4));
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, rows + MAX_LOGICAL_TAIL))
                .unwrap()
                .resolve(|_| Some((3264, rows)))
                .unwrap_err()
                .kind,
            LayoutMissKind::LogicalTail
        );

        // Mapped tail >= 64 KiB rejected.
        assert_eq!(
            LayoutQuery::decode(&encode(804, 1748, 80, 5, 0, rows))
                .unwrap()
                .resolve(|_| Some((3264, rows + MAX_MAPPED_TAIL)))
                .unwrap_err()
                .kind,
            LayoutMissKind::Mapped
        );
    }

    #[test]
    fn view_compatible_supports_bgr10a2_rgba16f_and_untagged_cross_format_views() {
        let make = |pf, w, h, usage| {
            let mut d = TextureDescriptor::new(TextureType::Type2D, pf, w, h);
            d.storage_mode = StorageMode::Shared;
            d.usage = TextureUsage::try_from(usage).unwrap();
            d
        };
        // RGBA16Float promoted to usage 21 (SHADER_READ | RENDER_TARGET | PIXEL_FORMAT_VIEW) serves usage 5 and 17.
        let half_root = make(PixelFormat::RGBA16Float, 192, 192, 21);
        assert!(view_compatible(&half_root, 1536, make(PixelFormat::RGBA16Float, 192, 192, 5), 1536));
        assert!(view_compatible(&half_root, 1536, make(PixelFormat::RGBA16Float, 192, 192, 17), 1536));
        assert!(!view_compatible(&half_root, 1536, make(PixelFormat::RGBA16Float, 192, 192, 7), 1536));

        // BGR10A2Unorm promoted to usage 23 serves usage 1, 5, 17, and Unknown (0).
        let bgr10_root = make(PixelFormat::BGR10A2Unorm, 406, 182, 23);
        for usage in [0u32, 1, 5, 17, 23] {
            assert!(view_compatible(&bgr10_root, 1664, make(PixelFormat::BGR10A2Unorm, 406, 182, usage), 1664));
        }

        // Untagged 4-bpp root bound as BGRA8Unorm with PIXEL_FORMAT_VIEW accepts BGR10A2Unorm/RGBA8 views.
        let untagged_root = make(PixelFormat::BGRA8Unorm, 804, 1748, 23);
        assert!(view_compatible(&untagged_root, 3264, make(PixelFormat::BGR10A2Unorm, 804, 1748, 5), 3264));
        assert!(view_compatible(&untagged_root, 3264, make(PixelFormat::RGBA8Unorm, 804, 1748, 5), 3264));
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD with coherent host imports"]
    fn negotiated_compose_surfaces_are_direct() {
        let (device, _) = crate::open_device().unwrap();
        let mut state = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        for (id, w, h) in [(1, 804, 1556), (2, 804, 1748), (3, 804, 968), (4, 1206, 2622)] {
            let mut request = Wr::default();
            request.u64(id).u32(w).u32(h).u32(80).u32(5).u64(0).u64(0).u64(0);
            let before = device.counters().metrics();
            let (_, fd, pitch) = state.alloc_surface(&request.0).unwrap();
            let after = device.counters().metrics();
            assert_eq!(after.fresh_host_textures - before.fresh_host_textures, 1);
            assert_eq!(after.unpublished_textures_staged, before.unpublished_textures_staged);
            let bytes = u64::from(pitch) * u64::from(h);
            assert_eq!(state.broker_planes[&id].buffer.length(), bytes);
            assert!(pitch >= 4 * w && pitch % 64 == 0 && fd.metadata().unwrap().len() >= bytes);

            let mut client = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
            let mut buffer = Wr::default();
            buffer.u64(10).u64(bytes).u64(0).u64(0).u32(1).u32(1);
            let reply = client.handle(BUF_NEW, &buffer.0, Some(fd.into())).unwrap();
            assert_eq!(reply.len(), 20);
            let mut texture = Wr::default();
            texture.u64(11).u64(10).u32(2).u32(80).u64(w.into()).u64(h.into()).u64(1)
                .u32(1).u32(1).u64(1).u64(0).u64(1).u32(0x05040302).u32(1)
                .u64(0).u64(pitch.into()).u32(1).u32(0).u32(1);
            assert_eq!(client.handle(TEX_NEW_BUF, &texture.0, None).unwrap()[0], 0);
            assert!(Arc::ptr_eq(&client.broker_planes[&11], &state.broker_planes[&id]));
        }
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD with coherent host imports"]
    fn darling_bound_surfaces_hit_zero_copy_broker_views() {
        use std::os::unix::fs::FileExt;

        let (device, _) = crate::open_device().unwrap();
        let mut broker = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let mut client = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let mut next_client_id = 100u64;

        for (id, w, h) in [(1u64, 804u32, 1556u32), (2, 804, 1748), (3, 804, 968), (4, 1206, 2622)] {
            let mut lreq = Wr::default();
            lreq.u32(w).u32(h).u32(80).u32(5).u64(0).u64(0);
            let lrep = broker.handle(TEX_SURFACE_LAYOUT, &lreq.0, None).unwrap();
            assert_eq!(lrep.len(), 24);
            let mut lr = Rd::new(&lrep);
            let (status, pitch, logical, min_mapped) = (lr.i32(), lr.u32(), lr.u64(), lr.u64());
            assert_eq!(status, 0);
            assert!(pitch >= 4 * w && pitch % 64 == 0);
            assert_eq!(logical, u64::from(pitch) * u64::from(h));
            // Simulate arm64 Darling 16 KiB guest page rounding.
            let mapped = (min_mapped + 16383) & !16383;
            assert!(mapped - logical < 65536);

            let raw = unsafe {
                libc::memfd_create(
                    c"darling-memory-entry".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                )
            };
            assert!(raw >= 0);
            let file = unsafe { File::from_raw_fd(raw) };
            file.set_len(mapped).unwrap();
            // Fill with non-zero bytes before bind to prove bind_surface zeroes the whole mapping.
            file.write_all_at(&[0xaa; 4096], 0).unwrap();
            file.write_all_at(&[0x55; 4096], mapped - 4096).unwrap();
            assert_eq!(
                unsafe {
                    libc::fcntl(
                        file.as_raw_fd(),
                        libc::F_ADD_SEALS,
                        libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
                    )
                },
                0
            );

            let mut breq = Wr::default();
            breq.u64(id).u32(w).u32(h).u32(80).u32(5).u64(pitch.into()).u64(logical).u64(mapped);
            let before = device.counters().metrics();
            let brep = broker
                .handle(TEX_BIND_SURFACE, &breq.0, Some(file.try_clone().unwrap().into()))
                .unwrap();
            let after = device.counters().metrics();
            let mut br = Rd::new(&brep);
            assert_eq!((br.i32(), br.u32()), (0, pitch));
            assert_eq!(after.fresh_host_textures - before.fresh_host_textures, 1);
            assert_eq!(after.unpublished_textures_staged, before.unpublished_textures_staged);
            assert_eq!(broker.broker_planes[&id].buffer.length(), logical);

            let mut edge = [0xffu8; 4096];
            file.read_exact_at(&mut edge, 0).unwrap();
            assert!(edge.iter().all(|&b| b == 0));
            file.read_exact_at(&mut edge, mapped - 4096).unwrap();
            assert!(edge.iter().all(|&b| b == 0));

            // Duplicate bind of an already-registered memfd must be refused.
            let mut dup_req = Wr::default();
            dup_req.u64(id + 1000).u32(w).u32(h).u32(80).u32(5).u64(pitch.into()).u64(logical).u64(mapped);
            let dup_rep = broker
                .handle(TEX_BIND_SURFACE, &dup_req.0, Some(file.try_clone().unwrap().into()))
                .unwrap();
            assert_ne!(Rd::new(&dup_rep).i32(), 0);

            // Client (metalhostd) opens BUF_NEW with the same Darling memfd and gets a broker hit.
            let buf_id = next_client_id;
            next_client_id += 1;
            let mut buf = Wr::default();
            buf.u64(buf_id).u64(logical).u64(0).u64(0).u32(1).u32(1);
            let reopened = client
                .handle(BUF_NEW, &buf.0, Some(file.try_clone().unwrap().into()))
                .unwrap();
            assert_eq!(reopened.len(), 20);
            assert_eq!(u32::from_le_bytes(reopened[16..20].try_into().unwrap()), 1);

            for (pf, usage) in [(80u32, 1u64), (80, 7), (80, 0), (81, 1)] {
                let tex_id = next_client_id;
                next_client_id += 1;
                let mut tex = Wr::default();
                tex.u64(tex_id).u64(buf_id).u32(2).u32(pf).u64(w.into()).u64(h.into()).u64(1)
                    .u32(1).u32(1).u64(1).u64(0).u64(usage).u32(0x05040302).u32(1)
                    .u64(0).u64(pitch.into()).u32(1).u32(0).u32(1);
                let trep = client.handle(TEX_NEW_BUF, &tex.0, None).unwrap();
                assert_eq!(Rd::new(&trep).i32(), 0);
                assert!(Arc::ptr_eq(&client.broker_planes[&tex_id], &broker.broker_planes[&id]));
                assert!(client.tex(tex_id).unwrap().host_reads());
            }
            let after_views = device.counters().metrics();
            assert_eq!(after_views.over_copies, before.over_copies);
            assert_eq!(after_views.over_copy_bytes, before.over_copy_bytes);

            // An unrelated Darling-style memfd of the same size must NOT match the broker plane.
            let other_raw = unsafe {
                libc::memfd_create(
                    c"darling-memory-entry".as_ptr(),
                    libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
                )
            };
            assert!(other_raw >= 0);
            let other = unsafe { File::from_raw_fd(other_raw) };
            other.set_len(mapped).unwrap();
            assert_eq!(
                unsafe {
                    libc::fcntl(
                        other.as_raw_fd(),
                        libc::F_ADD_SEALS,
                        libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
                    )
                },
                0
            );
            let other_buf_id = next_client_id;
            next_client_id += 1;
            let mut other_buf = Wr::default();
            other_buf.u64(other_buf_id).u64(logical).u64(0).u64(0).u32(1).u32(1);
            let other_rep = client
                .handle(BUF_NEW, &other_buf.0, Some(other.into()))
                .unwrap();
            assert_eq!(other_rep.len(), 16);
            assert!(!client.broker_planes.contains_key(&other_buf_id));
        }

        // Dropping the broker while client holds views keeps the plane alive; dropping both clears SURFACES.
        let key = broker.broker_planes[&1].key;
        drop(broker);
        assert!(BrokerPlane::lookup(key).is_some());
        drop(client);
        assert!(BrokerPlane::lookup(key).is_none());
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD with coherent host imports"]
    fn lavapipe_publishes_initialized_direct_and_staged_planes() {
        use std::os::unix::fs::FileExt;
        let (device, _) = crate::open_device().unwrap();
        let mut state = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        for (id, width, pitch, length, direct) in [
            (1, 64, 256, 4096, true),
            (2, 64, 260, 4096, false),
            (3, 1206, 4864, 40960, true),
            (4, 1206, 4868, 40960, false),
        ] {
            let mut w = Wr::default();
            w.u64(id).u32(width).u32(8).u32(70).u32(5).u64(pitch);
            if width == 1206 {
                w.u64(pitch * 8).u64(length as u64);
            }
            let before = device.counters().metrics();
            let (_, file, _) = state.alloc_surface(&w.0).unwrap();
            let after = device.counters().metrics();
            assert_eq!(
                after.fresh_host_textures - before.fresh_host_textures,
                u64::from(direct)
            );
            assert_eq!(
                after.unpublished_textures_staged - before.unpublished_textures_staged,
                u64::from(!direct)
            );
            let mut pages = vec![0xff; length];
            file.read_exact_at(&mut pages, 0).unwrap();
            assert!(pages.iter().all(|&b| b == 0));
            assert!(state.tex(id).is_ok());
            assert!(state.alloc_surface(&w.0).is_err());
        }
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD"]
    fn broker_reopen_preserves_published_pixels_and_tail() {
        use std::os::unix::fs::FileExt;

        let (device, _) = crate::open_device().unwrap();
        let mut broker = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let mut metal = State::new(device, Arc::new(|_, _, _| {})).unwrap();
        let mut request = Wr::default();
        request.u64(1).u32(64).u32(8).u32(80).u32(5).u64(256).u64(2048).u64(4096);
        let (_, file, _) = broker.alloc_surface(&request.0).unwrap();
        let pattern: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        file.write_all_at(&pattern, 0).unwrap();

        let mut buffer = Wr::default();
        buffer.u64(2).u64(2048).u64(0).u64(0).u32(1).u32(1);
        let reply = metal.handle(BUF_NEW, &buffer.0, Some(file.try_clone().unwrap().into())).unwrap();
        assert_eq!(reply.len(), 20);
        assert_eq!(metal.buf(2).unwrap().length(), 2048);
        let mut tex = Wr::default();
        tex.u64(3).u64(2).u32(2).u32(80).u64(64).u64(8).u64(1)
            .u32(1).u32(1).u64(1).u64(0).u64(4).u32(0x05040302).u32(1)
            .u64(0).u64(256).u32(1).u32(0).u32(1);
        drop(broker);
        assert_eq!(metal.handle(TEX_NEW_BUF, &tex.0, None).unwrap()[0], 0);
        assert!(metal.broker_planes.contains_key(&3));
        let mut observed = vec![0; pattern.len()];
        file.read_exact_at(&mut observed, 0).unwrap();
        assert_eq!(observed, pattern);

        // An unrelated fd of the same size and with the same data has no broker identity.
        let raw = unsafe { libc::memfd_create(c"ordinary".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0);
        let ordinary = unsafe { File::from_raw_fd(raw) };
        ordinary.set_len(4096).unwrap();
        ordinary.write_all_at(&pattern, 0).unwrap();
        buffer.0[..8].copy_from_slice(&4u64.to_le_bytes());
        let reply = metal.handle(BUF_NEW, &buffer.0, Some(ordinary.try_clone().unwrap().into())).unwrap();
        assert_eq!(reply.len(), 16);
        assert_eq!(reply[0], 0);
        tex.0[..8].copy_from_slice(&5u64.to_le_bytes());
        tex.0[8..16].copy_from_slice(&4u64.to_le_bytes());
        assert_eq!(metal.handle(TEX_NEW_BUF, &tex.0, None).unwrap()[0], 0);
        assert!(!metal.broker_planes.contains_key(&5));
        ordinary.read_exact_at(&mut observed, 0).unwrap();
        assert_eq!(observed, pattern);
    }

    #[test]
    fn only_a_success_reply_publishes_an_fd() {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let mut rbuf = RecvBuf::new(rx.as_raw_fd());
        for success in [false, true] {
            let result = if success {
                Ok((42, File::open("/dev/null").unwrap(), 3264))
            } else {
                Err("unsupported".into())
            };
            send_reply(&mut tx, 9, result).unwrap();
            let (header, hdr_start) = rbuf.recv_header().unwrap();
            let mut h = Rd::new(&header);
            assert_eq!(
                (h.u32(), h.u32(), h.u64()),
                (TEX_ALLOC_SURFACE | REPLY, 16, 9)
            );
            let mut body = [0; 16];
            rbuf.read_exact(&mut body).unwrap();
            let fd = rbuf.take_fd_for_frame(hdr_start, false);
            assert_eq!(fd.is_some(), success);
            let mut b = Rd::new(&body);
            assert_eq!(
                (b.i32(), b.u32(), b.u64()),
                if success { (0, 3264, 42) } else { (-1, 0, 0) }
            );
        }
    }
}

#[cfg(test)]
mod multi_usage {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    #[ignore = "requires the qualification lavapipe ICD with mutable coherent storage images"]
    fn lavapipe_storage_and_format_views_share_broker_pages() {
        let (device, gpu) = crate::open_device().unwrap();
        assert!(gpu.name.to_lowercase().contains("llvmpipe"), "{}", gpu.name);
        let mut broker = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let mut client = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let before = device.counters().metrics();
        let mut req = Wr::default();
        req.u64(1).u32(804).u32(968).u32(80).u32(5).u64(0).u64(0).u64(0);
        let (_, fd, pitch) = broker.alloc_surface(&req.0).unwrap();
        let root = &broker.broker_planes[&1];
        assert_eq!(root.texture.descriptor().usage, TextureUsage::try_from(23u32).unwrap());

        let mut buf = Wr::default();
        buf.u64(2).u64(u64::from(pitch) * 968).u64(0).u64(0).u32(1).u32(1);
        let reopened = client.handle(BUF_NEW, &buf.0, Some(fd.try_clone().unwrap().into())).unwrap();
        assert_eq!(reopened.len(), 20);
        for (id, usage) in [(3, 7), (4, 17)] {
            let mut tex = Wr::default();
            tex.u64(id).u64(2).u32(2).u32(80).u64(804).u64(968).u64(1)
                .u32(1).u32(1).u64(1).u64(0).u64(usage).u32(0x05040302).u32(1)
                .u64(0).u64(pitch.into()).u32(1).u32(0).u32(1);
            assert_eq!(client.handle(TEX_NEW_BUF, &tex.0, None).unwrap()[..4], [0; 4]);
            assert!(Arc::ptr_eq(&client.broker_planes[&id], root));
            assert!(client.tex(id).unwrap().host_reads());
        }
        // Reinterpret BGRA as RGBA, a view beyond the unflagged sRGB sibling.
        let mut view = Wr::default();
        view.u64(5).u64(4).u32(70).u32(2).u64(0).u64(1).u64(0).u64(1).u32(0).u32(0);
        assert_eq!(client.handle(TEX_VIEW, &view.0, None).unwrap()[..4], [0; 4]);
        assert!(Arc::ptr_eq(&client.broker_planes[&5], root));
        assert!(client.tex(5).unwrap().host_reads());

        // Reuse mtlprobe's checked-in metallib and its fill_tex and sample_tex kernels.
        let header = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/metal/shaders/probe_metallib.h"));
        let (_, array) = header.split_once('{').unwrap();
        let (array, _) = array.split_once('}').unwrap();
        let bytes: Vec<_> = array.split(',').map(|word|
            u8::from_str_radix(word.trim().strip_prefix("0x").unwrap(), 16).unwrap()
        ).collect();
        let library = Library::parse(&bytes).unwrap();
        let pipeline = |name: &str| {
            let function = FunctionDescriptor::new(library.function(name).unwrap());
            let desc = ComputePipelineDescriptor::new(StageSource::Function(function));
            device.new_compute_pipeline_state(&desc, sampler_ids).unwrap()
        };
        let queue = device.new_command_queue(4).unwrap();
        let finish = |cb: &CommandBuffer| {
            cb.commit().unwrap();
            cb.wait_until_completed().unwrap();
            assert_eq!(cb.status(), CommandBufferStatus::Completed);
        };
        let writer = queue.command_buffer().unwrap();
        let mut enc = writer.compute_command_encoder(DispatchType::Serial).unwrap();
        enc.set_compute_pipeline_state(&pipeline("fill_tex")).unwrap();
        enc.set_texture(Some(client.tex(3).unwrap()), 0).unwrap();
        enc.dispatch_threads([4, 4, 1], [4, 4, 1]).unwrap();
        enc.end_encoding();
        finish(&writer);
        // At (2,3) fill_tex wrote RGBA (2,3,5,255) in byte units.
        let mut pixel = [0; 4];
        fd.read_exact_at(&mut pixel, 3 * u64::from(pitch) + 8).unwrap();
        assert_eq!(pixel, [5, 3, 2, 255]);

        let sampler_index = take_index(IndexClass::Sampler).unwrap();
        let sampler = device.new_sampler_state(&SamplerDescriptor::default(), sampler_index).unwrap();
        client.objs.insert(6, Obj::Sampler(sampler));
        client.hold_index(6, IndexClass::Sampler, Some(sampler_index));
        let size = 804 * 4 * 16;
        let block = device.take_block(MemoryClass::Shared, size).unwrap();
        let output = device.new_buffer(block.id, 0, size, None).unwrap();
        let reader = queue.command_buffer().unwrap();
        let mut enc = reader.compute_command_encoder(DispatchType::Serial).unwrap();
        enc.set_compute_pipeline_state(&pipeline("sample_tex")).unwrap();
        enc.set_texture(Some(client.tex(5).unwrap()), 0).unwrap();
        enc.set_sampler_state(Some(client.sampler(6).unwrap()), 0).unwrap();
        enc.set_buffer(Some(&output), 0, 0).unwrap();
        enc.dispatch_threads([4, 4, 1], [4, 4, 1]).unwrap();
        enc.end_encoding();
        finish(&reader);
        // SAFETY: sample_tex wrote one float4 per invoked coordinate, and has retired.
        let values = unsafe { output.contents().unwrap().as_ptr().cast::<[f32; 4]>().add(3 * 804 + 2).read() };
        assert_eq!(values.map(|v| (v * 255.0).round() as u32), [5, 3, 2, 255]);
        let after = device.counters().metrics();
        assert_eq!(after.fresh_host_textures - before.fresh_host_textures, 1);
        assert_eq!(after.unpublished_textures_staged, before.unpublished_textures_staged);
        assert_eq!(after.over_copies, before.over_copies);
        assert_eq!(after.over_copy_bytes, before.over_copy_bytes);
        device.release_block(block).unwrap();
    }

    #[test]
    fn broker_access_gate_synchronizes_cpu_and_gpu_two_ways() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let gate = Arc::new(BrokerAccessGate::new());

        // Multiple shared CPU readers coexist, exclude CPU writer, and block GPU submit until drained.
        let r1 = gate.try_begin_cpu_read().expect("r1");
        let r2 = gate.try_begin_cpu_read().expect("r2");
        assert!(gate.try_begin_cpu_write().is_none());
        let gpu_entered = Arc::new(AtomicBool::new(false));
        let g2 = gate.clone();
        let entered2 = gpu_entered.clone();
        let th = std::thread::spawn(move || {
            g2.inc_gpu();
            entered2.store(true, Ordering::Release);
            g2.dec_gpu();
        });
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!gpu_entered.load(Ordering::Acquire), "GPU op must wait for active CPU readers");
        drop(r1);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(!gpu_entered.load(Ordering::Acquire), "GPU op must wait for last CPU reader");
        drop(r2);
        th.join().unwrap();
        assert!(gpu_entered.load(Ordering::Acquire));

        // Exclusive CPU writer blocks both CPU readers/writers and GPU ops until dropped.
        let w = gate.try_begin_cpu_write().expect("w");
        assert!(gate.try_begin_cpu_read().is_none());
        assert!(gate.try_begin_cpu_write().is_none());
        let gpu_entered2 = Arc::new(AtomicBool::new(false));
        let g3 = gate.clone();
        let e3 = gpu_entered2.clone();
        let th2 = std::thread::spawn(move || {
            g3.inc_gpu();
            e3.store(true, Ordering::Release);
            g3.dec_gpu();
        });
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!gpu_entered2.load(Ordering::Acquire), "GPU op must wait for active CPU writer");
        drop(w);
        th2.join().unwrap();
        assert!(gpu_entered2.load(Ordering::Acquire));

        // In-flight GPU ops reject both CPU readers and writers until dec_gpu drains to zero.
        gate.inc_gpu();
        assert!(gate.has_gpu());
        assert!(gate.try_begin_cpu_read().is_none());
        assert!(gate.try_begin_cpu_write().is_none());
        gate.dec_gpu();
        assert!(!gate.has_gpu());
        assert!(gate.try_begin_cpu_write().is_some());
    }

    #[test]
    fn broker_view_key_distinguishes_format_type_and_swizzle() {
        let mut a = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 100, 100);
        let mut b = a;
        b.pixel_format = PixelFormat::BGRA8UnormSRGB;
        assert_ne!(broker_view_key(&a), broker_view_key(&b));

        let mut c = a;
        c.texture_type = TextureType::Type2DArray;
        assert_ne!(broker_view_key(&a), broker_view_key(&c));

        a.swizzle = TextureSwizzleChannels::new(
            TextureSwizzle::Blue,
            TextureSwizzle::Green,
            TextureSwizzle::Red,
            TextureSwizzle::Alpha,
        );
        let d = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 100, 100);
        assert_ne!(broker_view_key(&a), broker_view_key(&d));
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD with mutable coherent storage images"]
    fn lavapipe_broker_plane_caches_derived_views_and_reuses_identity_tex_view() {
        let (device, gpu) = crate::open_device().unwrap();
        assert!(gpu.name.to_lowercase().contains("llvmpipe"), "{}", gpu.name);
        let mut broker = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let mut client = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();

        let mut req = Wr::default();
        req.u64(1).u32(256).u32(256).u32(80).u32(5).u64(0).u64(0).u64(0);
        let (_, fd, pitch) = broker.alloc_surface(&req.0).unwrap();
        let root = &broker.broker_planes[&1];

        let mut buf = Wr::default();
        buf.u64(2).u64(u64::from(pitch) * 256).u64(0).u64(0).u32(1).u32(1);
        assert_eq!(client.handle(BUF_NEW, &buf.0, Some(fd.try_clone().unwrap().into())).unwrap().len(), 20);

        // First BGRA8UnormSRGB (81) broker view creates and caches 1 derived view; second & third reuse it (0 new vkCreateImageView).
        let make_srgb_tex_new_buf = |id: u64| {
            let mut tex = Wr::default();
            tex.u64(id).u64(2).u32(2).u32(81).u64(256).u64(256).u64(1)
                .u32(1).u32(1).u64(1).u64(0).u64(5).u32(0x05040302).u32(1)
                .u64(0).u64(pitch.into()).u32(1).u32(0).u32(1);
            tex.0
        };
        assert_eq!(client.handle(TEX_NEW_BUF, &make_srgb_tex_new_buf(10), None).unwrap()[..4], [0; 4]);
        let after_first = device.counters().metrics().image_view_creates.count;

        for id in [11u64, 12, 13] {
            assert_eq!(client.handle(TEX_NEW_BUF, &make_srgb_tex_new_buf(id), None).unwrap()[..4], [0; 4]);
            assert!(Arc::ptr_eq(&client.broker_planes[&id], root));
        }
        assert_eq!(
            device.counters().metrics().image_view_creates.count,
            after_first,
            "repeated BGRA8UnormSRGB broker views must hit BrokerPlane derived_views cache"
        );

        // Identity TEX_VIEW over cached view (id 10) must reuse parent Texture without vkCreateImageView.
        let mut id_view = Wr::default();
        id_view.u64(20).u64(10).u32(81).u32(2).u64(0).u64(1).u64(0).u64(1).u32(0).u32(0);
        assert_eq!(client.handle(TEX_VIEW, &id_view.0, None).unwrap()[..4], [0; 4]);
        assert_eq!(
            device.counters().metrics().image_view_creates.count,
            after_first,
            "identity TEX_VIEW must not call vkCreateImageView"
        );
        // Deleting parent (id 10) keeps identity view (id 20) alive and valid via BrokerPlane.
        let mut del = Wr::default();
        del.u64(10);
        client.handle(OBJ_DEL, &del.0, None);
        assert!(client.tex(20).is_ok());
    }
}
