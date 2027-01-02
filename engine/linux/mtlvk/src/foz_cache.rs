//! Wave S / E7 Multi-SKU (AVX2 + AVX-512 + SSE4.2 + ARM64) `.foz` / `VkPipelineCache` manager
//! and `VK_EXT_graphics_pipeline_library` feature detection.
//!
//! Solves three root causes uncovered in the Wave O–S audit:
//! 1. **CPU ISA SKU collisions on Mesa Lavapipe `.foz` caches:** Free GitHub Actions runners mix
//!    AMD EPYC 7763 (AVX2) and EPYC 9V74 (AVX-512). Keying pipeline/Fossilize caches strictly by
//!    `(driver_uuid, cpu_isa_sku)` isolates `avx512`, `avx2`, `sse42`, and `arm64` archives so
//!    each SKU retains warm LLVM JIT code without cross-SKU invalidation.
//! 2. **>64 MiB cache persistence without starvation:** Replaces doubling-only flush triggers
//!    (which starve once `written > cap / 2`) with `min(written * 2, written + 16 MiB)` up to a
//!    configurable `max_bytes` (default 256 MiB), plus atomic `write-temp -> fsync -> rename`.
//! 3. **`SIGTERM` / `SIGINT` / clean shutdown flush + HW GPU GPL detection:** Persists dirty
//!    pipeline cache data atomically on signal/shutdown and probes `VK_EXT_graphics_pipeline_library`
//!    (`graphicsPipelineLibraryFastLinking` + `graphicsPipelineLibraryIndependentInterpolationDecoration`)
//!    on hardware GPUs while keeping monolithic LLVM pipelines by default on CPU Lavapipe.

use crate::spirv_cache::sha256;
use ash::vk;
use std::ffi::CStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const FOZ_ENVELOPE_MAGIC: [u8; 4] = *b"DKFZ";
const FOZ_ENVELOPE_VERSION: u32 = 1;
const FOZ_ENVELOPE_HEADER_LEN: usize = 4 + 4 + 4 + 4 + 8 + 32; // 56 bytes

/// Default maximum binary `.foz` / `VkPipelineCache` size (256 MiB; supports >64 MiB cleanly).
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 256 << 20;
/// Additive incremental flush step (16 MiB) preventing persistence starvation past half-cap (>64 MiB).
pub const FLUSH_STEP_BYTES: u64 = 16 << 20;

static FOZ_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Host CPU SIMD ISA SKU used to segregate CPU-dependent LLVM JIT / Mesa `.foz` caches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum CpuIsaSku {
    Avx512 = 1,
    Avx2 = 2,
    Sse42 = 3,
    Arm64 = 4,
    Generic = 5,
}

impl CpuIsaSku {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "avx512" | "avx-512" => Some(Self::Avx512),
            "avx2" => Some(Self::Avx2),
            "sse42" | "sse4.2" | "sse4_2" => Some(Self::Sse42),
            "arm64" | "aarch64" => Some(Self::Arm64),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    /// Detects the active host CPU ISA SKU (honoring `MTLVK_CPU_SKU` override when set).
    pub fn detect() -> Self {
        if let Ok(v) = std::env::var("MTLVK_CPU_SKU") {
            if let Some(sku) = Self::parse(&v) {
                return sku;
            }
        }
        Self::detect_hardware()
    }

    /// Hardware ISA detection without environment override.
    pub fn detect_hardware() -> Self {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
            {
                return Self::Avx512;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return Self::Avx2;
            }
            if std::arch::is_x86_feature_detected!("sse4.2") {
                return Self::Sse42;
            }
            return Self::Generic;
        }
        #[cfg(target_arch = "aarch64")]
        {
            return Self::Arm64;
        }
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
        {
            Self::Generic
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Avx512 => "avx512",
            Self::Avx2 => "avx2",
            Self::Sse42 => "sse42",
            Self::Arm64 => "arm64",
            Self::Generic => "generic",
        }
    }

    pub const fn id(self) -> u32 {
        self as u32
    }
}

/// Composite cache key separating binary caches by both Vulkan driver UUID and CPU ISA SKU.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FozCacheKey {
    pub driver_uuid: String,
    pub cpu_sku: CpuIsaSku,
}

impl FozCacheKey {
    pub fn new(driver_uuid: impl Into<String>, cpu_sku: CpuIsaSku) -> Self {
        let cleaned: String = driver_uuid
            .into()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let driver_uuid = if cleaned.is_empty() {
            "unknown-driver".to_string()
        } else {
            cleaned.to_ascii_lowercase()
        };
        Self {
            driver_uuid,
            cpu_sku,
        }
    }

    /// Deterministic filename stem `foz-<driver_uuid>-<cpu_sku>.vkpc`.
    pub fn file_name(&self) -> String {
        format!("foz-{}-{}.vkpc", self.driver_uuid, self.cpu_sku.as_str())
    }

    /// Per-SKU Mesa Fossilize cache directory name (`mesa-foz-<cpu_sku>`).
    pub fn mesa_foz_subdir(&self) -> String {
        format!("mesa-foz-{}", self.cpu_sku.as_str())
    }
}

/// Outcome of a `FozCacheManager` persistence attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum FlushOutcome {
    /// Written atomically to disk with `bytes` payload length.
    Persisted(u64),
    /// Skipped because payload had not grown past the flush threshold (not forced).
    SkippedThreshold,
    /// Skipped because payload exceeded `max_bytes`.
    SkippedOversized,
    /// Skipped because payload was empty or no cache directory was configured.
    SkippedEmpty,
}

/// Pure non-starving flush predicate supporting caches >64 MiB cleanly:
/// - Doubles while small (`written * 2`), then flushes every `+16 MiB` (`FLUSH_STEP_BYTES`).
/// - Always permits forced flush (e.g. `SIGTERM` / `SIGINT` / clean shutdown) when `0 < size <= max_bytes`
///   and `size != written`.
pub fn should_persist_cache(size: u64, written: u64, max_bytes: u64, force: bool) -> bool {
    if size == 0 || size > max_bytes {
        return false;
    }
    if force {
        return size != written;
    }
    if size <= written {
        return false;
    }
    let threshold = written
        .saturating_mul(2)
        .min(written.saturating_add(FLUSH_STEP_BYTES));
    size >= threshold
}

/// Ref-counted live `VkPipelineCache` guard keeping both the handle and its parent `Device`
/// alive until every in-flight pipeline creation using it finishes (eliminates concurrent
/// `vkDestroyPipelineCache` races on `SIGTERM` / `SetConsoleCtrlHandler`).
pub struct LiveVkCache {
    device: metal2vulkan_runtime::Device,
    cache: vk::PipelineCache,
}

impl LiveVkCache {
    pub fn raw(&self) -> vk::PipelineCache {
        self.cache
    }
}

impl Drop for LiveVkCache {
    fn drop(&mut self) {
        if self.cache != vk::PipelineCache::null() {
            // SAFETY: `self.device` clone keeps `VkDevice` alive until after `destroy_pipeline_cache`.
            unsafe { self.device.raw().device.destroy_pipeline_cache(self.cache, None) };
            self.cache = vk::PipelineCache::null();
        }
    }
}

struct FozInner {
    last_written_bytes: u64,
    pending_data: Option<Vec<u8>>,
    live_vk: Option<Arc<LiveVkCache>>,
    runtime_cache_dir: Option<PathBuf>,
    #[allow(dead_code)]
    flushed_on_shutdown: bool,
    flush_count: u64,
}

/// Multi-SKU `.foz` / `VkPipelineCache` persistence manager with atomic write-temp-rename
/// and signal-triggered shutdown flush support.
pub struct FozCacheManager {
    dir: Option<PathBuf>,
    key: FozCacheKey,
    max_bytes: u64,
    dirty: AtomicBool,
    inner: Mutex<FozInner>,
}

impl FozCacheManager {
    pub fn new(dir: Option<PathBuf>, key: FozCacheKey, max_bytes: u64) -> Self {
        let runtime_cache_dir = dir.clone();
        let dir = dir.map(|d| d.join("foz-sku-v1"));
        if let Some(ref d) = dir {
            let _ = fs::create_dir_all(d);
        }
        Self {
            dir,
            key,
            max_bytes: max_bytes.max(1 << 20),
            dirty: AtomicBool::new(false),
            inner: Mutex::new(FozInner {
                last_written_bytes: 0,
                pending_data: None,
                live_vk: None,
                runtime_cache_dir,
                flushed_on_shutdown: false,
                flush_count: 0,
            }),
        }
    }

    /// Creates a live `VkPipelineCache` on `device` seeded from `load_verified()` so `DKSV`
    /// pipeline builds share and grow the SKU-isolated Vulkan binary cache, and flushes it via
    /// `vkGetPipelineCacheData` on clean shutdown / `SIGTERM`.
    pub fn attach_vk_device(&self, device: metal2vulkan_runtime::Device) -> Result<vk::PipelineCache, String> {
        let initial = self.load_verified().ok().flatten();
        let raw_dev = device.raw().device;
        let cache = if let Some(ref bytes) = initial {
            let info = vk::PipelineCacheCreateInfo::default().initial_data(bytes);
            // SAFETY: `raw_dev` is live and `bytes` stays pinned for `create_pipeline_cache`.
            match unsafe { raw_dev.create_pipeline_cache(&info, None) } {
                Ok(c) => c,
                Err(_) => {
                    let empty = vk::PipelineCacheCreateInfo::default();
                    unsafe { raw_dev.create_pipeline_cache(&empty, None) }
                        .map_err(|e| format!("vkCreatePipelineCache(empty fallback): {e:?}"))?
                }
            }
        } else {
            let empty = vk::PipelineCacheCreateInfo::default();
            // SAFETY: `raw_dev` is live.
            unsafe { raw_dev.create_pipeline_cache(&empty, None) }
                .map_err(|e| format!("vkCreatePipelineCache: {e:?}"))?
        };
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.live_vk = Some(Arc::new(LiveVkCache { device, cache }));
        Ok(cache)
    }

    /// Returns a cloned `Arc<LiveVkCache>` guard keeping `VkPipelineCache` alive across
    /// concurrent pipeline creation even if a shutdown signal detaches it simultaneously.
    pub fn vk_pipeline_cache(&self) -> Option<Arc<LiveVkCache>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_vk
            .clone()
    }

    /// Marks the attached `VkPipelineCache` dirty after compiling a pipeline and performs a
    /// non-blocking incremental persistence check when the cache grows past the flush threshold.
    pub fn note_vk_pipeline_compiled(&self) {
        self.dirty.store(true, Ordering::Release);
        let live = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_vk
            .clone();
        let maybe_data = live.as_ref().and_then(|live| {
            // SAFETY: `live` Arc keeps `Device` and `VkPipelineCache` alive across this call.
            unsafe { live.device.raw().device.get_pipeline_cache_data(live.cache) }.ok()
        });
        if let Some(data) = maybe_data {
            let _ = self.persist_bytes(&data, false);
        }
    }

    #[allow(dead_code)]
    pub fn key(&self) -> &FozCacheKey {
        &self.key
    }

    pub fn cache_file_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(self.key.file_name()))
    }

    #[allow(dead_code)]
    pub fn flush_count(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).flush_count
    }

    #[allow(dead_code)]
    pub fn last_written_bytes(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).last_written_bytes
    }

    /// Configures `MESA_SHADER_CACHE_DIR` (SKU-isolated) and `MESA_DISK_CACHE_SINGLE_FILE=1`
    /// when not explicitly overridden by the user, preventing AVX2/AVX-512 `.foz` collisions.
    pub fn configure_mesa_foz_env(&self, base_cache_dir: &Path, is_cpu: bool) {
        if std::env::var_os("MESA_SHADER_CACHE_DIR").is_none() {
            let parent = base_cache_dir.parent().unwrap_or(base_cache_dir);
            let sku_dir = parent.join(self.key.mesa_foz_subdir());
            if fs::create_dir_all(&sku_dir).is_ok() {
                std::env::set_var("MESA_SHADER_CACHE_DIR", &sku_dir);
            }
        }
        if std::env::var_os("MESA_SHADER_CACHE_MAX_SIZE").is_none() {
            std::env::set_var("MESA_SHADER_CACHE_MAX_SIZE", "512M");
        }
        if is_cpu && std::env::var_os("MESA_DISK_CACHE_SINGLE_FILE").is_none() {
            std::env::set_var("MESA_DISK_CACHE_SINGLE_FILE", "1");
        }
    }

    /// Loads and integrity-verifies the SKU-matched cache blob from disk.
    /// Returns `Ok(None)` on missing file or corrupt/SKU-mismatched envelope (removing corrupt files).
    pub fn load_verified(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(path) = self.cache_file_path() else {
            return Ok(None);
        };
        let raw = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        match decode_foz_envelope(&raw, self.key.cpu_sku) {
            Ok(payload) => {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.last_written_bytes = payload.len() as u64;
                Ok(Some(payload))
            }
            Err(why) => {
                let _ = fs::remove_file(&path);
                Err(why)
            }
        }
    }

    /// Stages fresh pipeline cache bytes in memory so `flush_on_shutdown()` persists them
    /// atomically on `SIGTERM` / `SIGINT` even if the incremental threshold was not yet crossed.
    #[allow(dead_code)]
    pub fn stage_dirty_bytes(&self, data: Vec<u8>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pending_data = Some(data);
        g.flushed_on_shutdown = false;
        self.dirty.store(true, Ordering::Release);
    }

    /// Persists `data` atomically (`write tmp -> sync_all -> rename`) when `force == true` or
    /// `should_persist_cache` triggers.
    pub fn persist_bytes(&self, data: &[u8], force: bool) -> Result<FlushOutcome, String> {
        let Some(path) = self.cache_file_path() else {
            return Ok(FlushOutcome::SkippedEmpty);
        };
        let size = data.len() as u64;
        if size == 0 {
            return Ok(FlushOutcome::SkippedEmpty);
        }
        if size > self.max_bytes {
            return Ok(FlushOutcome::SkippedOversized);
        }
        let written = self.inner.lock().unwrap_or_else(|e| e.into_inner()).last_written_bytes;
        if !should_persist_cache(size, written, self.max_bytes, force) {
            return Ok(FlushOutcome::SkippedThreshold);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
        }
        let envelope = encode_foz_envelope(self.key.cpu_sku, data);
        write_atomic_foz(&path, &envelope)
            .map_err(|e| format!("atomic persist {}: {e}", path.display()))?;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.last_written_bytes = size;
        g.pending_data = None;
        g.flush_count += 1;
        if force {
            g.flushed_on_shutdown = true;
        }
        self.dirty.store(false, Ordering::Release);
        Ok(FlushOutcome::Persisted(size))
    }

    /// Extracts bytes from a live Vulkan `VkPipelineCache` via `vkGetPipelineCacheData` and
    /// persists them atomically.
    #[allow(dead_code)]
    pub fn persist_vk_pipeline_cache(
        &self,
        device: &ash::Device,
        cache: vk::PipelineCache,
        force: bool,
    ) -> Result<FlushOutcome, String> {
        // SAFETY: `cache` is a live `VkPipelineCache` created from `device`.
        let data = unsafe { device.get_pipeline_cache_data(cache) }
            .map_err(|e| format!("vkGetPipelineCacheData: {e:?}"))?;
        self.persist_bytes(&data, force)
    }

    /// Flushes staged dirty bytes and/or dirty `LiveVkCache` data, then detaches `LiveVkCache`
    /// so its `Device` clone drops cleanly BEFORE the caller drops the final `Device` handle
    /// (allowing `metal2vulkan-runtime` to finish writing `pipelines-*` to disk first).
    ///
    /// When `LiveVkCache` is clean (`dirty == false`, e.g. normal AIR workloads with zero `DKSV`
    /// compilations), its empty 32-byte Vulkan header is NOT persisted so it never shadows the
    /// real `pipelines-*` runtime blob.
    pub fn flush_live_and_detach_vk(&self) -> Result<FlushOutcome, String> {
        let was_dirty = self.dirty.swap(false, Ordering::AcqRel);
        let (staged, live_vk) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (g.pending_data.take(), g.live_vk.take())
        };
        let live_data = if was_dirty {
            live_vk.as_ref().and_then(|live| {
                // SAFETY: `live` Arc keeps `VkDevice` and `VkPipelineCache` alive here.
                unsafe { live.device.raw().device.get_pipeline_cache_data(live.cache) }.ok()
            })
        } else {
            None
        };
        // Drop our Arc handle so `VkPipelineCache` + our `Device` clone release before `DeviceCore::drop`.
        drop(live_vk);

        if let Some(bytes) = staged {
            return self.persist_bytes(&bytes, true);
        }
        if let Some(bytes) = live_data.filter(|b| !b.is_empty()) {
            return self.persist_bytes(&bytes, true);
        }
        Ok(FlushOutcome::SkippedEmpty)
    }

    /// Mirrors the newest `metal2vulkan-runtime` `pipelines-*` cache file (written by
    /// `DeviceCore::drop`) into this manager's SKU-isolated `DKFZ` archive.
    pub fn mirror_runtime_blob_after_device_drop(&self) -> Result<FlushOutcome, String> {
        let runtime_dir = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runtime_cache_dir
            .clone();
        let Some(bytes) = runtime_dir
            .as_deref()
            .and_then(read_newest_runtime_pipeline_blob)
            .filter(|b| !b.is_empty())
        else {
            return Ok(FlushOutcome::SkippedEmpty);
        };
        self.persist_bytes(&bytes, true)
    }

    /// Flushes staged dirty bytes and/or dirty `LiveVkCache` data during `SIGTERM` / `SIGINT` /
    /// clean shutdown, falling through cleanly to `pipelines-*` when `LiveVkCache` had no dirty
    /// `DKSV` compilations.
    pub fn flush_staged_on_shutdown(&self) -> Result<FlushOutcome, String> {
        let live_res = self.flush_live_and_detach_vk()?;
        if !matches!(
            live_res,
            FlushOutcome::SkippedEmpty | FlushOutcome::SkippedThreshold
        ) {
            return Ok(live_res);
        }
        self.mirror_runtime_blob_after_device_drop()
    }
}

/// Reads the newest `metal2vulkan-runtime` `pipelines-*` blob in `dir` (if present) so
/// `FozCacheManager` mirrors runtime pipeline cache state into its SKU-isolated `DKFZ` archive.
fn read_newest_runtime_pipeline_blob(dir: &Path) -> Option<Vec<u8>> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("pipelines-") || s.contains(".tmp") {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        if !md.is_file() || md.len() == 0 {
            continue;
        }
        let mtime = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, entry.path()));
        }
    }
    let (_, path) = best?;
    fs::read(path).ok()
}

fn encode_foz_envelope(sku: CpuIsaSku, payload: &[u8]) -> Vec<u8> {
    let digest = sha256(payload);
    let mut out = Vec::with_capacity(FOZ_ENVELOPE_HEADER_LEN + payload.len());
    out.extend_from_slice(&FOZ_ENVELOPE_MAGIC);
    out.extend_from_slice(&FOZ_ENVELOPE_VERSION.to_le_bytes());
    out.extend_from_slice(&sku.id().to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&digest);
    out.extend_from_slice(payload);
    out
}

fn decode_foz_envelope(raw: &[u8], expected_sku: CpuIsaSku) -> Result<Vec<u8>, String> {
    if raw.len() < FOZ_ENVELOPE_HEADER_LEN {
        return Err("truncated DKFZ cache header".into());
    }
    if raw[0..4] != FOZ_ENVELOPE_MAGIC {
        return Err("invalid DKFZ cache magic".into());
    }
    let ver = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if ver != FOZ_ENVELOPE_VERSION {
        return Err(format!("unsupported DKFZ cache version {ver}"));
    }
    let sku_id = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    if sku_id != expected_sku.id() {
        return Err(format!(
            "DKFZ SKU mismatch (file sku={sku_id}, host sku={})",
            expected_sku.id()
        ));
    }
    let payload_len = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let actual_payload = (raw.len() - FOZ_ENVELOPE_HEADER_LEN) as u64;
    if actual_payload != payload_len {
        return Err(format!(
            "DKFZ length mismatch (header={payload_len}, actual={actual_payload})"
        ));
    }
    let expected_hash: [u8; 32] = raw[24..56].try_into().unwrap();
    let payload = &raw[FOZ_ENVELOPE_HEADER_LEN..];
    if sha256(payload) != expected_hash {
        return Err("DKFZ SHA-256 integrity mismatch".into());
    }
    Ok(payload.to_vec())
}

fn write_atomic_foz(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let seq = FOZ_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("vkpc.tmp.{}.{seq}", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(dest);
            if fs::rename(&tmp, dest).is_ok() {
                return Ok(());
            }
        }
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Process-wide shutdown flush hook (invoked on SIGTERM / SIGINT / clean exit)
// ---------------------------------------------------------------------------

static ACTIVE_FOZ_MANAGER: OnceLock<Mutex<Option<Arc<FozCacheManager>>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Option<Arc<FozCacheManager>>> {
    ACTIVE_FOZ_MANAGER.get_or_init(|| Mutex::new(None))
}

/// Registers the active process `FozCacheManager` so clean shutdown (`SIGTERM` / `SIGINT` /
/// Windows Ctrl-C / mux EOF) flushes any staged cache data atomically before exit.
pub fn register_active_manager(mgr: Arc<FozCacheManager>) {
    *active_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(mgr);
}

/// Flushes dirty `LiveVkCache` / staged bytes and detaches the manager's `Device` clone
/// immediately BEFORE `drop(device)` so `metal2vulkan-runtime` completes its `pipelines-*` flush.
pub fn detach_active_vk_before_device_drop() -> Result<FlushOutcome, String> {
    let mgr = active_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    match mgr {
        Some(m) => m.flush_live_and_detach_vk(),
        None => Ok(FlushOutcome::SkippedEmpty),
    }
}

/// Flushes the active `FozCacheManager` on clean shutdown (`SIGTERM` / `SIGINT` / post-`Device` drop).
pub fn flush_active_on_shutdown() -> Result<FlushOutcome, String> {
    let mgr = active_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    match mgr {
        Some(m) => m.flush_staged_on_shutdown(),
        None => Ok(FlushOutcome::SkippedEmpty),
    }
}

/// Returns a ref-counted `Arc<LiveVkCache>` guard keeping `VkPipelineCache` valid across
/// pipeline creation even if shutdown runs concurrently.
pub fn active_vk_pipeline_cache() -> Option<Arc<LiveVkCache>> {
    let mgr = active_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    mgr.and_then(|m| m.vk_pipeline_cache())
}

/// Notifies the active manager that a Vulkan pipeline was compiled into `active_vk_pipeline_cache()`.
pub fn note_vk_pipeline_compiled() {
    let mgr = active_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(m) = mgr {
        m.note_vk_pipeline_compiled();
    }
}

// ---------------------------------------------------------------------------
// VK_EXT_graphics_pipeline_library capability probing for hardware GPUs
// ---------------------------------------------------------------------------

/// Probed `VK_EXT_graphics_pipeline_library` support on a Vulkan physical device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct GplCapabilities {
    pub has_pipeline_library_ext: bool,
    pub has_gpl_ext: bool,
    pub feature_supported: bool,
    pub fast_linking: bool,
    pub independent_interpolation: bool,
    pub recommended_enable: bool,
}

impl GplCapabilities {
    /// Pure policy decision: enable GPL on hardware GPUs when fast linking and independent
    /// interpolation are supported; keep monolithic LLVM pipelines by default on CPU Lavapipe
    /// unless overridden by `MTLVK_GPL=1` / `MTLVK_GPL=0`.
    pub fn decide_enable(
        is_cpu: bool,
        feature_supported: bool,
        fast_linking: bool,
        independent_interpolation: bool,
        env_override: Option<&str>,
    ) -> bool {
        let hw_ready = feature_supported && fast_linking && independent_interpolation;
        match env_override {
            Some("1") => hw_ready,
            Some("0") => false,
            _ => !is_cpu && hw_ready,
        }
    }

    /// Probes `VK_EXT_graphics_pipeline_library` and `VK_KHR_pipeline_library` directly from
    /// the Vulkan physical device.
    pub fn probe(
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        is_cpu: bool,
        env_override: Option<&str>,
    ) -> Self {
        // SAFETY: `physical` belongs to `instance`.
        let exts = unsafe { instance.enumerate_device_extension_properties(physical) }
            .unwrap_or_default();
        let has_ext = |want: &CStr| {
            exts.iter().any(|p| {
                p.extension_name_as_c_str()
                    .is_ok_and(|name| name == want)
            })
        };
        let has_pipeline_library_ext = has_ext(vk::KHR_PIPELINE_LIBRARY_NAME);
        let has_gpl_ext = has_ext(vk::EXT_GRAPHICS_PIPELINE_LIBRARY_NAME);

        let mut feature_supported = false;
        let mut fast_linking = false;
        let mut independent_interpolation = false;

        if has_pipeline_library_ext && has_gpl_ext {
            let mut gpl_feat = vk::PhysicalDeviceGraphicsPipelineLibraryFeaturesEXT::default();
            let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut gpl_feat);
            // SAFETY: Vulkan 1.3 physical device queried with valid `p_next` chain.
            unsafe { instance.get_physical_device_features2(physical, &mut feats2) };
            feature_supported = gpl_feat.graphics_pipeline_library == vk::TRUE;

            let mut gpl_props = vk::PhysicalDeviceGraphicsPipelineLibraryPropertiesEXT::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut gpl_props);
            // SAFETY: Vulkan 1.3 physical device queried with valid `p_next` chain.
            unsafe { instance.get_physical_device_properties2(physical, &mut props2) };
            fast_linking = gpl_props.graphics_pipeline_library_fast_linking == vk::TRUE;
            independent_interpolation =
                gpl_props.graphics_pipeline_library_independent_interpolation_decoration == vk::TRUE;
        }

        let recommended_enable = Self::decide_enable(
            is_cpu,
            feature_supported,
            fast_linking,
            independent_interpolation,
            env_override,
        );
        Self {
            has_pipeline_library_ext,
            has_gpl_ext,
            feature_supported,
            fast_linking,
            independent_interpolation,
            recommended_enable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDirGuard {
        let dir = std::env::temp_dir().join(format!(
            "mtlvk-foz-{tag}-{}-{}",
            std::process::id(),
            FOZ_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[test]
    fn over_64_mib_cache_persists_without_starvation_and_reloads_atomically() {
        // Pure threshold progression past 64 MiB (64 -> 80 -> 96 -> 112 -> 128 MiB).
        let max_bytes = DEFAULT_MAX_CACHE_BYTES; // 256 MiB
        assert!(should_persist_cache(16 << 20, 0, max_bytes, false));
        assert!(should_persist_cache(64 << 20, 32 << 20, max_bytes, false));
        // Previously a doubling-only rule (`written * 2 = 128 MiB`) starved here under 128 MiB cap!
        // With `+16 MiB` additive step, 80 MiB flushes cleanly after 64 MiB.
        assert!(!should_persist_cache(79 << 20, 64 << 20, max_bytes, false));
        assert!(should_persist_cache(80 << 20, 64 << 20, max_bytes, false));
        assert!(should_persist_cache(96 << 20, 80 << 20, max_bytes, false));
        assert!(should_persist_cache(112 << 20, 96 << 20, max_bytes, false));
        assert!(!should_persist_cache(max_bytes + 1, 112 << 20, max_bytes, false));

        // End-to-end atomic disk persistence of a real >64 MiB (65 MiB) cache payload.
        let tmp = temp_dir("over64m");
        let key = FozCacheKey::new("6d657361-3236-2e32-2e35-000000000000", CpuIsaSku::Avx2);
        let mgr = FozCacheManager::new(Some(tmp.0.clone()), key.clone(), DEFAULT_MAX_CACHE_BYTES);

        let payload_len: usize = (65 << 20) + 123;
        let mut big = vec![0x5Au8; payload_len];
        big[0..8].copy_from_slice(&0xDEADBEEF_CAFEBABEu64.to_le_bytes());
        big[payload_len - 8..].copy_from_slice(&0x01234567_89ABCDEFu64.to_le_bytes());

        let outcome = mgr.persist_bytes(&big, false).expect("65 MiB persist must succeed");
        assert_eq!(outcome, FlushOutcome::Persisted(payload_len as u64));

        // Ensure zero leftover `.tmp` files remain after atomic rename.
        let cache_dir = tmp.0.join("foz-sku-v1");
        let leftover_tmp: Vec<_> = fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmp.is_empty(), "atomic rename must leave no temp files");

        // Reload in a fresh manager instance and verify exact length + boundary markers + SHA-256.
        let mgr2 = FozCacheManager::new(Some(tmp.0.clone()), key, DEFAULT_MAX_CACHE_BYTES);
        let loaded = mgr2
            .load_verified()
            .expect("65 MiB reload must pass SHA-256 check")
            .expect("65 MiB cache file must exist");
        assert_eq!(loaded.len(), payload_len);
        assert_eq!(&loaded[..8], &big[..8]);
        assert_eq!(&loaded[payload_len - 8..], &big[payload_len - 8..]);
    }

    #[test]
    fn multi_sku_keys_separate_avx2_avx512_sse42_and_arm64_caches() {
        let tmp = temp_dir("sku-sep");
        let uuid = "6d657361-3236-2e32-2e35-000000000000";
        let k_avx2 = FozCacheKey::new(uuid, CpuIsaSku::Avx2);
        let k_avx512 = FozCacheKey::new(uuid, CpuIsaSku::Avx512);
        let k_sse42 = FozCacheKey::new(uuid, CpuIsaSku::Sse42);
        let k_arm64 = FozCacheKey::new(uuid, CpuIsaSku::Arm64);

        let names = [
            k_avx2.file_name(),
            k_avx512.file_name(),
            k_sse42.file_name(),
            k_arm64.file_name(),
        ];
        assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), 4);
        assert_ne!(k_avx2.mesa_foz_subdir(), k_avx512.mesa_foz_subdir());

        let m_avx2 = FozCacheManager::new(Some(tmp.0.clone()), k_avx2.clone(), DEFAULT_MAX_CACHE_BYTES);
        let m_avx512 = FozCacheManager::new(Some(tmp.0.clone()), k_avx512.clone(), DEFAULT_MAX_CACHE_BYTES);

        m_avx2.persist_bytes(b"avx2-llvmpipe-blob", true).unwrap();
        m_avx512.persist_bytes(b"avx512-llvmpipe-blob", true).unwrap();

        assert_eq!(m_avx2.load_verified().unwrap().as_deref(), Some(b"avx2-llvmpipe-blob".as_slice()));
        assert_eq!(
            m_avx512.load_verified().unwrap().as_deref(),
            Some(b"avx512-llvmpipe-blob".as_slice())
        );

        // Even if someone copies an AVX2 blob onto an AVX-512 path, SKU header validation rejects it!
        fs::copy(
            m_avx2.cache_file_path().unwrap(),
            m_avx512.cache_file_path().unwrap(),
        )
        .unwrap();
        assert!(
            m_avx512.load_verified().is_err(),
            "SKU mismatch inside DKFZ envelope must be rejected"
        );
    }

    #[test]
    fn shutdown_signal_flush_persists_staged_cache_atomically() {
        let tmp = temp_dir("sigterm-flush");
        let key = FozCacheKey::new("db9f2c19-5281-1700-f6e4-7ed08fa734f0", CpuIsaSku::detect());
        let mgr = Arc::new(FozCacheManager::new(
            Some(tmp.0.clone()),
            key.clone(),
            DEFAULT_MAX_CACHE_BYTES,
        ));
        register_active_manager(mgr.clone());

        // Stage small dirty payload (below normal incremental threshold after an initial write)
        // and simulate SIGTERM/SIGINT clean shutdown hook.
        mgr.persist_bytes(&vec![0x11u8; 4096], true).unwrap();
        assert_eq!(mgr.flush_count(), 1);
        mgr.stage_dirty_bytes(vec![0x22u8; 5000]);

        let outcome = flush_active_on_shutdown().expect("shutdown flush must succeed");
        assert_eq!(outcome, FlushOutcome::Persisted(5000));
        assert_eq!(mgr.flush_count(), 2);

        // Second shutdown call is a clean idempotent no-op.
        assert_eq!(flush_active_on_shutdown().unwrap(), FlushOutcome::SkippedEmpty);

        // Verify disk contains the post-SIGTERM updated 5000-byte payload.
        let reloaded = FozCacheManager::new(Some(tmp.0.clone()), key, DEFAULT_MAX_CACHE_BYTES)
            .load_verified()
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.len(), 5000);
        assert!(reloaded.iter().all(|&b| b == 0x22));
    }

    #[test]
    fn gpl_policy_enables_on_capable_hw_gpu_and_disables_on_cpu_lavapipe() {
        assert!(GplCapabilities::decide_enable(false, true, true, true, None));
        assert!(!GplCapabilities::decide_enable(false, true, false, true, None));
        assert!(!GplCapabilities::decide_enable(false, true, true, false, None));
        assert!(!GplCapabilities::decide_enable(true, true, true, true, None));
        assert!(GplCapabilities::decide_enable(true, true, true, true, Some("1")));
        assert!(!GplCapabilities::decide_enable(false, true, true, true, Some("0")));
    }

    #[test]
    fn decode_foz_envelope_rejects_u64_max_payload_len_without_overflow() {
        let mut raw = encode_foz_envelope(CpuIsaSku::Avx2, b"ok");
        // Overwrite payload_len with u64::MAX and u64::MAX - 10; must fail cleanly without panic/wrap.
        raw[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(decode_foz_envelope(&raw, CpuIsaSku::Avx2).is_err());
        raw[16..24].copy_from_slice(&(u64::MAX - 10).to_le_bytes());
        assert!(decode_foz_envelope(&raw, CpuIsaSku::Avx2).is_err());
    }

    #[test]
    fn clean_live_vk_cache_does_not_shadow_runtime_pipelines_blob() {
        let Ok((device, _)) = crate::open_device() else { return };
        let tmp = temp_dir("clean-live-vk");
        let key = FozCacheKey::new("6d657361-clean-live", CpuIsaSku::detect());
        let mgr = FozCacheManager::new(Some(tmp.0.clone()), key.clone(), DEFAULT_MAX_CACHE_BYTES);
        mgr.attach_vk_device(device.clone()).unwrap();

        // Hold an Arc guard concurrently while detaching to verify ref-counted safety.
        let guard = mgr.vk_pipeline_cache().expect("live vk cache attached");
        assert!(guard.raw() != vk::PipelineCache::null());

        // Write a real multi-KiB `pipelines-runtime` blob simulating metal2vulkan-runtime's flush.
        let runtime_blob = vec![0xABu8; 8192];
        fs::write(tmp.0.join("pipelines-abc123"), &runtime_blob).unwrap();

        // Because zero DKSV pipelines were compiled (`dirty == false`), flush must NOT shadow
        // `pipelines-abc123` with an empty 32-byte Vulkan header; it must persist `runtime_blob`!
        let outcome = mgr.flush_staged_on_shutdown().unwrap();
        assert_eq!(outcome, FlushOutcome::Persisted(runtime_blob.len() as u64));
        drop(guard);

        let reloaded = FozCacheManager::new(Some(tmp.0.clone()), key, DEFAULT_MAX_CACHE_BYTES)
            .load_verified()
            .unwrap()
            .unwrap();
        assert_eq!(reloaded, runtime_blob);
    }
}
