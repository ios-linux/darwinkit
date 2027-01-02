//! One metalhostd connection: object table and the VKMTL request handlers.
#[cfg(unix)]
mod surface;
#[cfg(windows)]
#[path = "conn/surface_win.rs"]
mod surface;
use crate::proto::*;
use metal2vulkan::bind::SamplerDescriptor;
use metal2vulkan::library::{FunctionConstantValue, FunctionConstantValues, FunctionStage, Library};
use metal2vulkan::metal::state::{DepthStencilDescriptor, StencilDescriptor};
use metal2vulkan::metal::{
    AttributeFormat, BindingType, BlendFactor, BlendOperation, ColorWriteMask, CompareFunction, CullMode, DataType, DepthClipMode, IndexType, PixelFormat, PrimitiveTopologyClass, PrimitiveType,
    SamplerAddressMode, SamplerBorderColor, SamplerMinMagFilter, SamplerMipFilter, StencilOperation, StepFunction, TextureSwizzle, TextureSwizzleChannels, TextureType, TextureUsage, TriangleFillMode,
    VertexFormat, VertexStepFunction, Winding,
};
use metal2vulkan::Budget;
use metal2vulkan::pipeline::{
    BufferKind, ColorAttachmentDescriptor, FunctionDescriptor, RenderPipelineDescriptor, SlotClass, SlotInterface, SlotRef, Stage, StageInputAttributeDescriptor, StageInputDescriptor,
    StageInputLayoutDescriptor, VertexAttributeDescriptor, VertexBufferLayoutDescriptor, VertexDescriptor, Window,
};
use metal2vulkan::pipeline::{ComputePipelineDescriptor, StageSource};
use metal2vulkan_runtime::{
    BlitCommandEncoder, Buffer, BufferLayout, ClearColor, CommandBuffer, CommandBufferStatus, CommandQueue, ComputeCommandEncoder, ComputePipelineState, DepthStencilState, Device, DispatchType,
    Event, HostBytes, IndexBuffer, IndexClass, LoadAction, MemoryClass, NumberedSampler, Region, RenderCommandEncoder, RenderPassDescriptor, RenderPipelineState, Resource, ResourceUsage,
    SamplerState, ScissorRect, SharedEvent, StorageMode, StoreAction, Texture, TextureDescriptor, TexturePlace, Viewport,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::io::{self, IoSlice, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::ptr::NonNull;
#[cfg(windows)]
pub struct OwnedFd;
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

/// Abstraction over `SharedEvent` so `WaitTimeoutMonitor` can be unit-tested deterministically
/// without a live Vulkan device (darwinkit#98).
trait SignalableEvent: Send + Sync + 'static {
    fn signaled_value(&self) -> u64;
    fn set_signaled_value(&self, v: u64);
}

impl SignalableEvent for SharedEvent {
    fn signaled_value(&self) -> u64 {
        SharedEvent::signaled_value(self)
    }
    fn set_signaled_value(&self, v: u64) {
        SharedEvent::set_signaled_value(self, v);
    }
}

struct PendingTimedWait<E: SignalableEvent = SharedEvent> {
    ev: E,
    target: u64,
    gate: E,
    deadline: std::time::Instant,
    timed_out: Arc<std::sync::atomic::AtomicBool>,
    conn_closed: Arc<std::sync::atomic::AtomicBool>,
}

struct WaitTimeoutMonitor<E: SignalableEvent = SharedEvent> {
    active: std::sync::atomic::AtomicUsize,
    shutdown: std::sync::atomic::AtomicBool,
    state: Mutex<Vec<PendingTimedWait<E>>>,
    cv: Condvar,
}

impl<E: SignalableEvent> WaitTimeoutMonitor<E> {
    fn spawn() -> Arc<Self> {
        let mon = Arc::new(Self {
            active: std::sync::atomic::AtomicUsize::new(0),
            shutdown: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        });
        let bg = mon.clone();
        let _ = std::thread::Builder::new().name("mtlvk-wait-mon".into()).spawn(move || bg.run());
        mon
    }

    fn register(&self, waits: Vec<PendingTimedWait<E>>) {
        if waits.is_empty() {
            return;
        }
        let mut list = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        list.extend(waits);
        self.active.store(list.len(), std::sync::atomic::Ordering::Release);
        self.cv.notify_one();
    }

    fn notify_progress(&self) {
        if self.active.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return;
        }
        let _guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cv.notify_one();
    }

    #[cfg(test)]
    fn stop(&self) {
        self.shutdown.store(true, std::sync::atomic::Ordering::Release);
        let _guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cv.notify_one();
    }

    fn run(&self) {
        let mut list = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            while list.is_empty() {
                if self.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                list = self.cv.wait(list).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            let now = std::time::Instant::now();
            let mut any_timed_out = false;
            let mut next_deadline: Option<std::time::Instant> = None;
            list.retain(|w| {
                if w.ev.signaled_value() >= w.target {
                    w.gate.set_signaled_value(1);
                    false
                } else if w.conn_closed.load(std::sync::atomic::Ordering::Acquire)
                    || w.timed_out.load(std::sync::atomic::Ordering::Acquire)
                {
                    w.timed_out.store(true, std::sync::atomic::Ordering::Release);
                    w.gate.set_signaled_value(1);
                    false
                } else if now >= w.deadline {
                    w.timed_out.store(true, std::sync::atomic::Ordering::Release);
                    w.gate.set_signaled_value(1);
                    any_timed_out = true;
                    false
                } else {
                    next_deadline = Some(match next_deadline {
                        Some(d) => d.min(w.deadline),
                        None => w.deadline,
                    });
                    true
                }
            });
            self.active.store(list.len(), std::sync::atomic::Ordering::Release);
            // If a wait timed out on a CB that also registered later gates, re-sweep immediately
            // so sibling gates on the same CB unblock in 0 ms without waiting for their own deadlines.
            if any_timed_out && !list.is_empty() {
                continue;
            }
            if let Some(dl) = next_deadline {
                let dur = dl
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(2));
                if !dur.is_zero() {
                    let (guard, _) = self
                        .cv
                        .wait_timeout(list, dur)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    list = guard;
                }
            }
        }
    }
}

static WAIT_TIMEOUT_MONITOR: OnceLock<Arc<WaitTimeoutMonitor<SharedEvent>>> = OnceLock::new();

fn wait_timeout_monitor() -> &'static Arc<WaitTimeoutMonitor<SharedEvent>> {
    WAIT_TIMEOUT_MONITOR.get_or_init(WaitTimeoutMonitor::<SharedEvent>::spawn)
}

fn notify_wait_timeout_monitor() {
    if let Some(mon) = WAIT_TIMEOUT_MONITOR.get() {
        mon.notify_progress();
    }
}

/// Parses a `C_WAIT` payload:
/// - 16 bytes `{u64 event, u64 value}` -> unbounded (`None`)
/// - 24 bytes `{u64 event, u64 value, u64 timeout_ms}` -> `Some(timeout_ms)` iff `0 < timeout_ms < u64::MAX`
fn parse_c_wait(body: &[u8]) -> Option<(u64, u64, Option<u64>)> {
    if body.len() < 16 {
        return None;
    }
    let mut c = Rd::new(body);
    let e = c.u64();
    let v = c.u64();
    let timeout_ms = if body.len() >= 24 {
        let t = c.u64();
        (t > 0 && t < u64::MAX).then_some(t)
    } else {
        None
    };
    Some((e, v, timeout_ms))
}

type Res<T> = Result<T, String>;

/// Cross-connection memoization cache for `RPS_NEW` analysis (`RpsMeta` + `ElisionPsoInfo`),
/// eliminating 2x-3x redundant uncached `translator.compile_render_pipeline()` calls per pipeline
/// across warm boots and sibling processes (`SpringBoard`, `backboardd`, apps).
#[derive(Clone)]
struct CachedRpsAnalysis {
    meta: RpsMeta,
    elision: Option<ElisionPsoInfo>,
    reads_unbound: bool,
}

type RpsCacheKey = (metal2vulkan::cache::PipelineKey, Arc<str>, bool);
const RPS_ANALYSIS_CACHE_CAP: usize = 4096;

fn rps_analysis_cache() -> &'static Mutex<HashMap<RpsCacheKey, CachedRpsAnalysis>> {
    static CACHE: OnceLock<Mutex<HashMap<RpsCacheKey, CachedRpsAnalysis>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

const CPS_WRITE_MASK_CACHE_CAP: usize = 4096;

fn cps_write_mask_cache() -> &'static Mutex<HashMap<metal2vulkan::cache::PipelineKey, PipeBufWriteMask>> {
    static CACHE: OnceLock<Mutex<HashMap<metal2vulkan::cache::PipelineKey, PipeBufWriteMask>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cps_reads_unbound_cache() -> &'static Mutex<HashMap<metal2vulkan::cache::PipelineKey, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<metal2vulkan::cache::PipelineKey, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cps_write_mask_cache_get_or_insert<K, F>(
    cache_mutex: &Mutex<HashMap<K, PipeBufWriteMask>>,
    key: K,
    compute: F,
) -> PipeBufWriteMask
where
    K: Eq + std::hash::Hash,
    F: FnOnce() -> PipeBufWriteMask,
{
    // Drop the guard before computing so `compute()` runs unlocked and never self-deadlocks
    // when re-locking to insert (Rust `if let` holds scrutinee temporaries across `else`).
    let cached = cache_mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key).copied();
    if let Some(hit) = cached {
        return hit;
    }
    let computed = compute();
    let mut cache = cache_mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= CPS_WRITE_MASK_CACHE_CAP {
        cache.clear();
    }
    cache.insert(key, computed);
    computed
}

enum PrecompileJob {
    Render(RenderPipelineState),
    Compute(ComputePipelineState),
}

struct PrecompileWorker {
    tx: Option<mpsc::SyncSender<PrecompileJob>>,
    joins: Vec<std::thread::JoinHandle<()>>,
    stopped: bool,
    dropped: u64,
}

fn precompile_worker() -> &'static Mutex<PrecompileWorker> {
    static WORKER: OnceLock<Mutex<PrecompileWorker>> = OnceLock::new();
    WORKER.get_or_init(|| {
        Mutex::new(PrecompileWorker {
            tx: None,
            joins: Vec::new(),
            stopped: false,
            dropped: 0,
        })
    })
}

static PRECOMPILE_CPU_ICD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Records whether the active Vulkan device is a software CPU ICD (e.g. Mesa Lavapipe) so
/// background precompilation defaults to 1 worker instead of contending with CPU rasterizer
/// threads and doubling LLVM malloc arenas.
pub(crate) fn set_cpu_icd(is_cpu: bool) {
    PRECOMPILE_CPU_ICD.store(is_cpu, std::sync::atomic::Ordering::Relaxed);
}

/// Low-priority background worker pool that calls `finish_pipeline()` right after `RPS_NEW`/`CPS_NEW`
/// so Lavapipe's LLVM NIR->x86 JIT overlaps with UIKit/XPC setup instead of stalling first-draw
/// inside `cb_commit`. Controlled by `MTLVK_ASYNC_PRECOMPILE` (default ON; `0` disables) and
/// `MTLVK_PRECOMPILE_THREADS` (default 1 on CPU Vulkan ICDs, 2 on >=4 vCPU hardware GPUs; clamped 1..=4).
fn enqueue_pipeline_precompile(job: PrecompileJob) {
    let mut guard = match precompile_worker().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if guard.stopped {
        return;
    }
    if guard.tx.is_none() {
        if std::env::var("MTLVK_ASYNC_PRECOMPILE").ok().as_deref() == Some("0") {
            guard.stopped = true;
            return;
        }
        let n_workers = std::env::var("MTLVK_PRECOMPILE_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| {
                if !PRECOMPILE_CPU_ICD.load(std::sync::atomic::Ordering::Relaxed)
                    && std::thread::available_parallelism().map_or(1, |n| n.get()) >= 4
                {
                    2
                } else {
                    1
                }
            })
            .clamp(1, 4);
        let (tx, rx) = mpsc::sync_channel::<PrecompileJob>(256);
        let rx = Arc::new(Mutex::new(rx));
        let mut joins = Vec::with_capacity(n_workers);
        for idx in 0..n_workers {
            let rx_worker = Arc::clone(&rx);
            match std::thread::Builder::new()
                .name(format!("mtlvk-precompile-{idx}"))
                .spawn(move || {
                    #[cfg(unix)]
                    unsafe {
                        // Nice +10 (below llvmpipe's +5) so speculative background LLVM JIT never
                        // steals CPU cores from active Lavapipe frame rasterization.
                        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
                        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
                    }
                    loop {
                        let next = {
                            let Ok(lock) = rx_worker.lock() else { break };
                            lock.recv()
                        };
                        let Ok(j) = next else { break };
                        match j {
                            PrecompileJob::Render(p) => {
                                let _ = p.finish_pipeline();
                            }
                            PrecompileJob::Compute(p) => {
                                let _ = p.finish_pipeline();
                            }
                        }
                    }
                }) {
                Ok(join) => joins.push(join),
                Err(_) => break,
            }
        }
        if joins.is_empty() {
            guard.stopped = true;
            return;
        }
        guard.tx = Some(tx);
        guard.joins = joins;
    }
    if let Some(tx) = guard.tx.as_ref() {
        if let Err(mpsc::TrySendError::Full(_)) = tx.try_send(job) {
            guard.dropped += 1;
            if guard.dropped == 1 || guard.dropped % 64 == 0 {
                eprintln!(
                    "mtlvk: precompile queue full (cap=256, dropped={}); falling back to first-draw compile",
                    guard.dropped
                );
            }
        }
    }
}

/// Closes the precompile queue and joins all workers so queued pipeline handles cannot keep
/// `DeviceCore` alive past shutdown (ensuring `VkPipelineCache` flushes cleanly on exit).
#[allow(dead_code)]
pub(crate) fn shutdown_pipeline_precompile() {
    let joins = {
        let Ok(mut guard) = precompile_worker().lock() else {
            return;
        };
        guard.stopped = true;
        guard.tx.take();
        std::mem::take(&mut guard.joins)
    };
    for handle in joins {
        let _ = handle.join();
    }
}

/// Fast multiplicative hasher for `u64` object IDs (`IdMap`).
///
/// Default `HashMap` runs SipHash-1-3 on every `self.objs.get(&id)` (binds, draws, passes).
/// Object IDs are dense sequential counters from our own `metalhostd` peer (not untrusted keys).
/// Multiplying by the 64-bit Fibonacci constant spreads sequential IDs across both the low bits
/// (hashbrown's `h1` bucket index) and the top 7 bits (hashbrown's `h2` control tag), avoiding
/// the `h2` collisions that a raw identity hasher suffers on sequential IDs.
#[derive(Clone, Copy, Default)]
struct BuildIdHasher;

#[derive(Default)]
struct IdHasher(u64);

impl std::hash::BuildHasher for BuildIdHasher {
    type Hasher = IdHasher;
    #[inline]
    fn build_hasher(&self) -> IdHasher {
        IdHasher(0)
    }
}

impl std::hash::Hasher for IdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        const K: u64 = 0x9e37_79b9_7f4a_7c15;
        let x = i ^ (i >> 32);
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(K);
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let (chunk, rest) = bytes.split_at(8);
            self.write_u64(u64::from_le_bytes(chunk.try_into().unwrap()));
            bytes = rest;
        }
        if !bytes.is_empty() {
            let mut tail = 0u64;
            for (i, &b) in bytes.iter().enumerate() {
                tail |= (b as u64) << (i * 8);
            }
            self.write_u64(tail ^ (bytes.len() as u64));
        }
    }
}

type IdMap<V> = HashMap<u64, V, BuildIdHasher>;
type IdSet = HashSet<u64, BuildIdHasher>;

/// x86Sim: VKMTL_CPS_NEW's trailing stage input descriptor (MTLComputePipelineDescriptor.stageInputDescriptor):
/// {u32 has, u32 indexType, u32 indexBufferIndex, u32 nlayouts, u32 nattrs, u32 pad, nlayouts x vkmtl_vlayout,
///  nattrs x vkmtl_vattr}; a layout's stride ~0 is MTLBufferLayoutStrideDynamic.
fn stage_input_desc(r: &mut Rd) -> Res<Option<StageInputDescriptor>> {
    let (has, index_type, index_buffer, nl, na, _) = (r.u32(), r.u32(), r.u32(), r.u32(), r.u32(), r.u32());
    let rem = r.b.len().saturating_sub(r.at);
    if r.short
        || (nl as u64)
            .checked_add(na as u64)
            .and_then(|tot| tot.checked_mul(16))
            .is_none_or(|need| need > rem as u64)
    {
        return Err("truncated CPS_NEW stage input".into());
    }
    let mut d = StageInputDescriptor::new();
    d.index_type = IndexType::try_from(index_type).map_err(err("stage input index type"))?;
    d.index_buffer_index = index_buffer;
    for _ in 0..nl {
        let (index, stride, step, rate) = (r.u32(), r.u32(), r.u32(), r.u32());
        if r.short {
            return Err("truncated CPS_NEW stage input".into());
        }
        let mut l = StageInputLayoutDescriptor::new(if stride == u32::MAX { None } else { Some(stride) });
        l.step_function = StepFunction::try_from(step).map_err(err("stage input step function"))?;
        l.step_rate = rate;
        d.layouts.insert(index, l);
    }
    for _ in 0..na {
        let (index, format, offset, bi) = (r.u32(), r.u32(), r.u32(), r.u32());
        if r.short {
            return Err("truncated CPS_NEW stage input".into());
        }
        let f = AttributeFormat::try_from(format).map_err(err("stage input attribute format"))?;
        d.attributes.insert(index, StageInputAttributeDescriptor::new(f, offset, bi));
    }
    if r.short {
        return Err("truncated CPS_NEW stage input".into());
    }
    Ok(if has != 0 { Some(d) } else { None })
}

fn err<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// The new runtime places every texture and sampler state at an index of set 1 that the consumer chooses from its
/// grants (Set 1 and index grants in metal2vulkan-runtime's README); one device serves every connection, so the
/// indices are the process's. The runtime leaves a placement at an index that work committed before its release still
/// reads undefined (and on software Vulkan, command buffers routinely outlive a fixed wall-clock delay). Each
/// command buffer registers a monotonic submission epoch in `in_flight` before encoding and retires it from its
/// completed handler (or via RAII drop on error). A released index records `barrier = next_epoch - 1` and cannot be
/// handed out again until `retired_horizon() > barrier` (every in-flight command buffer that started at or before
/// release has retired). Constexpr samplers keep the index their state words took first, for good (few distinct ones),
/// as the conformance suite's consumer does.
struct IndexPool {
    /// next never-used index of the class's range
    fresh: u32,
    end: u32,
    /// released indices with their retirement barrier epoch (monotonically non-decreasing)
    released: VecDeque<(u32, u64)>,
}

impl IndexPool {
    fn new(class: IndexClass) -> IndexPool {
        let r = class.range();
        Self::from_range(r.start, r.end)
    }
    fn from_range(start: u32, end: u32) -> IndexPool {
        IndexPool {
            fresh: start,
            end,
            released: VecDeque::new(),
        }
    }
    fn take(&mut self, retired_horizon: u64) -> Option<u32> {
        if self.released.front().is_some_and(|&(_, barrier)| barrier < retired_horizon) {
            return self.released.pop_front().map(|(i, _)| i);
        }
        if self.fresh < self.end {
            self.fresh += 1;
            return Some(self.fresh - 1);
        }
        None
    }
    fn release(&mut self, index: u32, barrier: u64) {
        self.released.push_back((index, barrier));
    }
    fn release_unused(&mut self, index: u32) {
        // Never exposed to any command buffer: barrier 0 is always strictly below retired_horizon (>= 1).
        self.released.push_front((index, 0));
    }
}

struct Indices {
    texture: IndexPool,
    sampler: IndexPool,
    constexprs: HashMap<[u64; 2], u32>,
    next_epoch: u64,
    in_flight: BTreeSet<u64>,
}

static INDICES: std::sync::LazyLock<Mutex<Indices>> = std::sync::LazyLock::new(|| {
    Mutex::new(Indices {
        texture: IndexPool::new(IndexClass::Texture),
        sampler: IndexPool::new(IndexClass::Sampler),
        constexprs: HashMap::new(),
        next_epoch: 1,
        in_flight: BTreeSet::new(),
    })
});

impl Indices {
    fn pool(&mut self, class: IndexClass) -> &mut IndexPool {
        if class == IndexClass::Texture {
            &mut self.texture
        } else {
            &mut self.sampler
        }
    }

    fn retired_horizon(&self) -> u64 {
        self.in_flight.first().copied().unwrap_or(self.next_epoch)
    }

    fn begin_flight(&mut self) -> u64 {
        let epoch = self.next_epoch;
        self.next_epoch += 1;
        self.in_flight.insert(epoch);
        epoch
    }

    fn end_flight(&mut self, epoch: u64) {
        self.in_flight.remove(&epoch);
    }

    fn release_index(&mut self, class: IndexClass, index: u32) {
        let barrier = self.next_epoch - 1;
        self.pool(class).release(index, barrier);
    }

    fn release_unused_index(&mut self, class: IndexClass, index: u32) {
        self.pool(class).release_unused(index);
    }

    fn take_ready(&mut self, class: IndexClass) -> Option<u32> {
        let horizon = self.retired_horizon();
        self.pool(class).take(horizon)
    }
}

fn indices() -> std::sync::MutexGuard<'static, Indices> {
    INDICES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// RAII guard for one active command buffer's submission epoch.
struct FlightGuard(u64);

fn begin_flight() -> FlightGuard {
    FlightGuard(indices().begin_flight())
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        indices().end_flight(self.0);
    }
}

/// Grants the device both classes' whole ranges, once, before any texture or sampler is made.
pub fn grant_indices(device: &Device) -> Res<()> {
    for class in [IndexClass::Texture, IndexClass::Sampler] {
        let r = class.range();
        // the grant lasts as long as the device; nothing needs its handle
        let _: metal2vulkan_runtime::IndexGrant = device.grant_indices(class, r.start, r.end - r.start).map_err(err("grant_indices"))?;
    }
    Ok(())
}

fn take_index(class: IndexClass) -> Res<u32> {
    indices()
        .take_ready(class)
        .ok_or_else(|| format!("no free {class:?} index (all released slots awaiting command buffer retirement)"))
}

fn release_index(class: IndexClass, index: u32) {
    indices().release_index(class, index);
}

fn release_unused_index(class: IndexClass, index: u32) {
    indices().release_unused_index(class, index);
}

/// Refcounted ownership of a set-1 descriptor index; returns the slot to the retirement queue
/// only after the last texture/view/plane handle referencing it drops.
struct HeldIndex(IndexClass, u32);

impl Drop for HeldIndex {
    fn drop(&mut self) {
        release_index(self.0, self.1);
    }
}

/// Canonical sampler descriptor key scoped to the owning `VkDevice` handle (safe across both
/// multi-connection single-device daemons and multi-device parallel unit tests).
type SamplerKey = (ash::vk::Device, [u32; 13]);

/// x86Sim (#295/#300): sampler states are shared by descriptor across connections on the same
/// device so multiple phones/SpringBoard/apps reuse the same set-1 sampler index and `gpuResourceID`
/// instead of exhausting the 3,999-entry sampler table.
struct SharedSampler {
    state: SamplerState,
    index: u32,
    holders: u32,
}

static SAMPLERS: std::sync::LazyLock<Mutex<HashMap<SamplerKey, SharedSampler>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn shared_samplers() -> std::sync::MutexGuard<'static, HashMap<SamplerKey, SharedSampler>> {
    SAMPLERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn take_sampler(key: SamplerKey, make: impl FnOnce(u32) -> Result<SamplerState, String>) -> Res<SamplerState> {
    let mut all = shared_samplers();
    if let Some(s) = all.get_mut(&key) {
        s.holders += 1;
        return Ok(s.state.clone());
    }
    let index = take_index(IndexClass::Sampler)?;
    match make(index) {
        Ok(state) => {
            all.insert(
                key,
                SharedSampler {
                    state: state.clone(),
                    index,
                    holders: 1,
                },
            );
            Ok(state)
        }
        Err(e) => {
            drop(all);
            release_unused_index(IndexClass::Sampler, index);
            Err(e)
        }
    }
}

fn give_sampler(key: &SamplerKey) {
    let gone = {
        let mut all = shared_samplers();
        let Some(s) = all.get_mut(key) else { return };
        s.holders -= 1;
        if s.holders > 0 {
            return;
        }
        all.remove(key)
    };
    if let Some(s) = gone {
        let index = s.index;
        drop(s);
        release_index(IndexClass::Sampler, index);
    }
}

/// A pipeline's numbered samplers: a constexpr sampler takes the index its state words took first; a texture read's
/// or write's sampler takes nothing at its index (0).
fn sampler_ids(samplers: &[NumberedSampler]) -> Result<Vec<u32>, metal2vulkan_runtime::Error> {
    let mut i = indices();
    let mut out = Vec::with_capacity(samplers.len());
    for s in samplers {
        out.push(match s {
            NumberedSampler::Constexpr(words) => match i.constexprs.get(words) {
                Some(&x) => x,
                None => {
                    // an exhausted pool answers 0: the runtime refuses the state rather than share an index
                    let x = i.take_ready(IndexClass::Sampler).unwrap_or(0);
                    if x != 0 {
                        i.constexprs.insert(*words, x);
                    }
                    x
                }
            },
            _ => 0,
        });
    }
    Ok(out)
}

/// The index a texture of `pf` and `usage` takes: where shaders reach it (shader read or write, no usage bit,
/// which is every usage, or a colour render target, which a fragment function reads through its attachment).
fn texture_reached(pf: PixelFormat, usage: TextureUsage) -> bool {
    let reached = TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE;
    let color_target = usage.contains(TextureUsage::RENDER_TARGET) && !metal2vulkan::metal::format::is_depth_stencil(pf);
    usage.is_empty() || usage.intersects(reached) || color_target
}

/// MTLTextureSwizzleChannels as metalhostd packs it (vk_swizzle_bits): red's source in the low byte, then green's,
/// blue's and alpha's.
fn swizzle_channels(bits: u32) -> Res<TextureSwizzleChannels> {
    let c = |b: u32| TextureSwizzle::try_from((bits >> b) & 0xff).map_err(err("swizzle"));
    Ok(TextureSwizzleChannels::new(c(0)?, c(8)?, c(16)?, c(24)?))
}

fn origin3(x: u64, y: u64, z: u64) -> [u32; 3] {
    [x as u32, y as u32, z as u32]
}

fn load_action(raw: u32) -> Res<LoadAction> {
    Ok(match raw {
        0 => LoadAction::DontCare,
        1 => LoadAction::Load,
        2 => LoadAction::Clear,
        _ => return Err(format!("load action {raw}")),
    })
}

fn store_action(raw: u32) -> Res<StoreAction> {
    Ok(match raw {
        0 => StoreAction::DontCare,
        1 => StoreAction::Store,
        2 => StoreAction::MultisampleResolve,
        3 => StoreAction::StoreAndMultisampleResolve,
        4 => StoreAction::Unknown,
        5 => StoreAction::CustomSampleDepthStore,
        _ => return Err(format!("store action {raw}")),
    })
}

/// Whether `raw` (`MTLStoreAction`) preserves/stores rendered data in the primary attachment.
/// `DontCare` (0) and `MultisampleResolve` (2) discard the primary attachment.
fn store_action_writes_attachment(raw: u32) -> bool {
    matches!(raw, 1 | 3 | 4 | 5)
}

/// Whether `raw` (`MTLStoreAction`) writes into `resolve_tex`.
fn store_action_writes_resolve(raw: u32) -> bool {
    matches!(raw, 2 | 3 | 4)
}

/// Whether a compute shader binding can write to a texture (`MTLTextureUsageShaderWrite`).
fn compute_texture_is_writable(usage: TextureUsage) -> bool {
    usage.contains(TextureUsage::SHADER_WRITE)
}

fn uncompressed_bpp(pixel_format: PixelFormat) -> u64 {
    match pixel_format.as_raw() {
        10 | 13 => 1,
        25 | 30 => 2,
        53 | 54 | 55 | 65 | 70 | 71 | 80 | 81 | 90 | 92 | 93 | 94 => 4,
        105 | 115 => 8,
        125 => 16,
        _ => 0,
    }
}

fn viewport(c: &mut Rd) -> Viewport {
    Viewport { origin_x: c.f64(), origin_y: c.f64(), width: c.f64(), height: c.f64(), znear: c.f64(), zfar: c.f64() }
}

/// MTLResourceUsage bits (read 1, write 2, sample 4) as the runtime's.
fn resource_usage(bits: u32) -> ResourceUsage {
    let mut u = ResourceUsage::READ;
    if bits & 2 != 0 {
        u = if bits & 1 != 0 { u | ResourceUsage::WRITE } else { ResourceUsage::WRITE };
    }
    if bits & 4 != 0 {
        u = u | ResourceUsage::SAMPLE;
    }
    u
}

fn place(slice: u64, level: u64, origin: [u32; 3]) -> TexturePlace {
    TexturePlace { slice: slice as u32, level: level as u32, origin }
}

/// The device's name and the `registryID` mtlvk answers for it: Vulkan's vendor and device ids (the old runtime's
/// `Device::name` / `registry_id`, which the new one does not keep).
pub fn device_identity(device: &Device) -> (String, u64) {
    let raw = device.raw();
    // SAFETY: a query of the device's own physical device.
    let p = unsafe { raw.instance.get_physical_device_properties(raw.physical_device) };
    let name = p.device_name_as_c_str().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    (name, ((p.vendor_id as u64) << 32) | p.device_id as u64)
}

/// MTLFunctionType of a library function's stage (0 where Metal names none).
fn function_type(stage: FunctionStage) -> u32 {
    match stage {
        FunctionStage::Vertex => 1,
        FunctionStage::Fragment => 2,
        FunctionStage::Kernel => 3,
        FunctionStage::Extern => 4,
        FunctionStage::Visible => 5,
        FunctionStage::Intersection => 6,
        FunctionStage::Mesh => 7,
        FunctionStage::Object => 8,
        _ => 0,
    }
}

/// A shared buffer of `len` bytes the runtime places in a block of its own (the block goes back with the buffer).
fn own_buffer(device: &Device, len: u64) -> Res<Buffer> {
    let block = device.take_block(MemoryClass::Shared, len.max(1)).map_err(err("take_block"))?;
    device.new_buffer(block.id, 0, len.max(1), Some(0)).map_err(err("new_buffer"))
}

/// A MAP_SHARED mapping of a memfd from metalhostd.
#[cfg_attr(windows, allow(dead_code))]
struct Mapping {
    base: *mut u8,
    len: usize,
}
// SAFETY: plain shared memory; the GPU and both processes access it under Metal's rules.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
thread_local! {
    // x86Sim debug: the color attachment ids of the render pass last decoded (MTLVK_DUMP_IDS)
    static LAST_PASS_IDS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    // x86Sim debug: MTLVK_DUMP_SAMPLED_BY=<fragment function>: the textures its draws sample are dumped with the pass
    static PIPE_NAMES: RefCell<IdMap<String>> = RefCell::new(IdMap::default());
    static SAMPLED_MATCH: Cell<bool> = const { Cell::new(false) };
    static SKIP_PASS: Cell<bool> = const { Cell::new(false) };
    static CUR_PSO: RefCell<String> = const { RefCell::new(String::new()) };
    static SKIP_PASS_RESOLVES: Cell<bool> = const { Cell::new(false) };
    static BOUND: RefCell<HashMap<(u32, u32), (u64, u64)>> = RefCell::new(HashMap::new());
    static SAMPLED: RefCell<Vec<(Texture, u64)>> = const { RefCell::new(Vec::new()) };
}

/// x86Sim perf: LAST_PASS_IDS is read only when MTLVK_DUMP_IDS is set; without that knob no pass clears or pushes
/// into the thread-local Vec.
fn last_pass_ids_clear(track: bool) {
    if track {
        LAST_PASS_IDS.with(|v| v.borrow_mut().clear());
    }
}

fn last_pass_ids_push(track: bool, id: u64) {
    if track && id != 0 {
        LAST_PASS_IDS.with(|v| v.borrow_mut().push(id));
    }
}

/// x86Sim perf: BOUND (the render buffer bindings) is read only at a draw while SAMPLED_MATCH is set, which only
/// MTLVK_DUMP_SAMPLED_BY does: without that knob no binding is noted. Every buffer bind of every pass hashed an insert
/// into it for a debug dump nobody asked for.
fn bound_set(track: bool, stage: u32, index: u32, b: u64, off: u64) {
    if track {
        BOUND.with(|m| {
            m.borrow_mut().insert((stage, index), (b, off));
        });
    }
}

/// The new offset of a binding [`bound_set`] noted (setVertexBufferOffset: / setFragmentBufferOffset:).
fn bound_offset(track: bool, stage: u32, index: u32, off: u64) {
    if track {
        BOUND.with(|m| {
            if let Some(e) = m.borrow_mut().get_mut(&(stage, index)) {
                e.1 = off;
            }
        });
    }
}

static DUMP_T0: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);

/// x86Sim debug knobs, read once (several are looked at for every command).
struct Knobs {
    /// MTLVK_LOG_PASSES: every pass, binding and draw on stderr
    log_passes: bool,
    /// MTLVK_DUMP_PASSES=<dir>
    dump_dir: Option<String>,
    /// MTLVK_DUMP_IDS=<hex ids,...>: only passes rendering into one of these textures
    dump_ids: Option<Vec<u64>>,
    /// MTLVK_DUMP_RESOLVES: only passes with a resolve texture
    dump_resolves: bool,
    /// MTLVK_DUMP_PASSES without MTLVK_DUMP_IDS or MTLVK_DUMP_RESOLVES: compute encoders are dumped too
    dump_compute: bool,
    /// MTLVK_DUMP_AFTER=<seconds since mtlvk started> before the pass dump starts
    dump_after: Option<f64>,
    /// MTLVK_DUMP_MAX: command buffers with render passes dumped (default 60)
    dump_max: u32,
    dump_sampled_by: Option<String>,
    /// MTLVK_DUMP_REPLACE=<dir>: every replaceRegion's bytes
    dump_replace: Option<std::ffi::OsString>,
    skip_resolve_draws: bool,
    skip_frag: Option<String>,
    skip_pso: Option<String>,
    draw_stats: bool,
    occlusion_hack: bool,
    /// MTLVK_ELIDE_EMPTY_PASSES: elide 0-draw Load-only render passes (default true; "0" disables)
    elide_empty_passes: bool,
    /// MTLVK_QUAD_BLIT_BYPASS: fold full-target opaque `Vfx/Xc` draws into `LoadAction::Clear` and
    /// bypass eligible 1:1 `VfxU10/TimgXc_Isrc` compositor quads via `copy_from_texture` (default true; "0" disables)
    quad_blit_bypass: bool,
    /// MTLVK_SCOPED_RENDER_AREA: scope `VkRenderingInfo::renderArea` on Load-only render passes to
    /// the proven union of draw/scissor rects (default true; "0" disables)
    scoped_render_area: bool,
    /// MTLVK_COALESCE_LOAD_PASSES: coalesce consecutive same-target single-color UNORM8 `LoadAction::Load`
    /// render passes within the same command buffer into one Vulkan render pass when hazard-free
    /// (default true; "0" disables)
    coalesce_load_passes: bool,
    /// MTLVK_TEX_POOL: reuse retired `Kind::TexPrivate` textures on `Conn` to avoid Lavapipe
    /// `lvp_CreateImageView` queue-lock stalls (default true; "0" disables)
    tex_pool: bool,
    /// MTLVK_CPU_PREMUL_BLIT: execute eligible 1:1 `BrokerPlane` linear UNORM8 `PremulSrcOver`
    /// and opaque copy quads directly in host SIMD on CPU Vulkan devices (default true; "0" disables)
    cpu_premul_blit: bool,
    /// MTLVK_ELIDE_UNCHANGED_SUBPASS: elide pure single-color Private offscreen render passes
    /// (`Clear`/`DontCare`) whose inputs and uniforms match the last rendered 128-bit digest
    /// (default true; "0" disables)
    elide_unchanged_subpass: bool,
    /// MTLVK_QUAD_DIAG: 1-shot diagnostic logger for QuartzCore `VfxU10/TimgXc_Isrc` & `Vfx/Xc` draws
    quad_diag: bool,
    /// True iff any render-pass debug knob (`MTLVK_LOG_PASSES`, `MTLVK_DUMP_*`, `MTLVK_SKIP_*`,
    /// `MTLVK_DRAW_STATS`) is enabled; lets `cb_commit`/`render_command` skip all debug TLS lookups.
    any_render_debug: bool,
}

fn elide_empty_passes_for(env_val: Option<&str>) -> bool {
    env_val != Some("0")
}

fn quad_blit_bypass_for(env_val: Option<&str>) -> bool {
    env_val != Some("0")
}

fn coalesce_load_passes_for(env_val: Option<&str>) -> bool {
    env_val != Some("0")
}

static KNOBS: std::sync::LazyLock<Knobs> = std::sync::LazyLock::new(|| {
    let var = |k: &str| std::env::var(k).ok();
    let set = |k: &str| std::env::var_os(k).is_some();
    let dump_dir = var("MTLVK_DUMP_PASSES");
    let log_passes = set("MTLVK_LOG_PASSES");
    let dump_sampled_by = var("MTLVK_DUMP_SAMPLED_BY");
    let skip_resolve_draws = set("MTLVK_SKIP_RESOLVE_DRAWS");
    let skip_frag = var("MTLVK_SKIP_FRAG");
    let skip_pso = var("MTLVK_SKIP_PSO");
    let draw_stats = set("MTLVK_DRAW_STATS");
    let elide_empty_passes = elide_empty_passes_for(var("MTLVK_ELIDE_EMPTY_PASSES").as_deref());
    let quad_blit_bypass = quad_blit_bypass_for(var("MTLVK_QUAD_BLIT_BYPASS").as_deref());
    let scoped_render_area = var("MTLVK_SCOPED_RENDER_AREA").as_deref() != Some("0");
    let coalesce_load_passes = coalesce_load_passes_for(var("MTLVK_COALESCE_LOAD_PASSES").as_deref());
    let tex_pool = var("MTLVK_TEX_POOL").as_deref() != Some("0");
    let cpu_premul_blit = var("MTLVK_CPU_PREMUL_BLIT").as_deref() != Some("0");
    let elide_unchanged_subpass = var("MTLVK_ELIDE_UNCHANGED_SUBPASS").as_deref() != Some("0");
    let quad_diag = set("MTLVK_QUAD_DIAG");
    let any_render_debug = log_passes
        || dump_dir.is_some()
        || dump_sampled_by.is_some()
        || skip_resolve_draws
        || skip_frag.is_some()
        || skip_pso.is_some();
    Knobs {
        log_passes,
        dump_compute: dump_dir.is_some() && !set("MTLVK_DUMP_IDS") && !set("MTLVK_DUMP_RESOLVES"),
        dump_dir,
        dump_ids: var("MTLVK_DUMP_IDS").map(|l| l.split(',').filter_map(|x| u64::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).collect()),
        dump_resolves: set("MTLVK_DUMP_RESOLVES"),
        dump_after: var("MTLVK_DUMP_AFTER").and_then(|v| v.parse().ok()),
        dump_max: var("MTLVK_DUMP_MAX").and_then(|v| v.parse().ok()).unwrap_or(60),
        dump_sampled_by,
        dump_replace: std::env::var_os("MTLVK_DUMP_REPLACE"),
        skip_resolve_draws,
        skip_frag,
        skip_pso,
        draw_stats,
        occlusion_hack: set("MTLVK_OCCLUSION_HACK"),
        elide_empty_passes,
        quad_blit_bypass,
        scoped_render_area,
        coalesce_load_passes,
        tex_pool,
        cpu_premul_blit,
        elide_unchanged_subpass,
        quad_diag,
        any_render_debug,
    }
});

impl Knobs {
    /// MTLVK_DUMP_AFTER has passed (or is unset)
    fn dump_started(&self) -> bool {
        self.dump_after.is_none_or(|after| DUMP_T0.elapsed().as_secs_f64() >= after)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: our own mapping, unmapped once.
        unsafe { libc::munmap(self.base.cast(), self.len) };
    }
}

/// A buffer whose pages could not be imported: the runtime owns the GPU copy, and the shared mapping
/// is synchronised with it around each command buffer (copy before commit, back after completion).
#[derive(Clone)]
struct Mirror {
    buffer: Buffer,
    /// keeps `ptr..ptr + len` mapped
    _map: Arc<Mapping>,
    ptr: usize,
    len: usize,
    /// x86Sim (#351/#647): bytes last copied to the GPU (`MTLVK_MIRROR_CHANGED`), compared against
    /// the GPU buffer on `to_host` so only GPU-modified 4-byte words are stored back.
    sent: Arc<Mutex<Vec<u8>>>,
    /// Number of in-flight operations expecting `to_host()` to diff against `sent`.
    /// Large (> 64 KiB) `sent` shadow buffers are released once this drops back to 0.
    in_flight_snapshots: Arc<std::sync::atomic::AtomicUsize>,
}

/// RAII token for a `Mirror` snapshot taken before GPU work that will call `to_host()`.
/// Dropping without calling `to_host()` (e.g. on encode/commit error) still releases the
/// snapshot count and frees large idle `sent` shadow buffers.
struct MirrorSnapshot {
    mirror: Mirror,
    consumed: bool,
}

impl MirrorSnapshot {
    fn to_host(mut self) {
        self.consumed = true;
        self.mirror.to_host_and_release();
    }
}

impl Drop for MirrorSnapshot {
    fn drop(&mut self) {
        if !self.consumed {
            self.mirror.release_snapshot();
        }
    }
}

/// x86Sim (#351): cache-line comparison unit for `Mirror::to_host`; within a changed chunk, only
/// modified 4-byte words are stored back to shared host pages.
const MIRROR_CHUNK: usize = 64;
/// x86Sim (#647): mirrors of at least 2 MiB are diffed back across threads (`MTLVK_MIRROR_THREADS`, default 4).
const MIRROR_PAR_MIN: usize = 2 << 20;
static MIRROR_CHANGED: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("MTLVK_MIRROR_CHANGED").ok().as_deref() != Some("0"));
static MIRROR_THREADS: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    std::env::var("MTLVK_MIRROR_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
        .clamp(1, 16)
});

/// Maximum shadow `sent` buffer capacity retained across `to_host` calls (64 KiB); larger shadow
/// buffers are released immediately after diffing so `mtlvk` never hoards dead host RAM.
const MIRROR_KEEP_SENT_MAX: usize = 64 << 10;

impl Mirror {
    /// Copies guest shared pages into the GPU mirror buffer without allocating a `sent` shadow
    /// snapshot (used for read-only uploads where `to_host()` will not be called).
    fn to_gpu(&self) {
        let Some(c) = self.buffer.contents() else { return };
        // SAFETY: both ranges are `len` bytes of live mappings.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr as *const u8, c.as_ptr(), self.len) };
    }

    /// Copies guest shared pages into the GPU mirror buffer AND records a byte-identical snapshot
    /// in `sent` (when `MTLVK_MIRROR_CHANGED` is enabled) so `to_host()` stores back only
    /// GPU-modified 4-byte words without clobbering concurrent guest CPU writes (#351).
    fn to_gpu_snapshot(&self) -> MirrorSnapshot {
        self.in_flight_snapshots.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(c) = self.buffer.contents() {
            if !*MIRROR_CHANGED {
                // SAFETY: both ranges are `len` bytes of live mappings.
                unsafe { std::ptr::copy_nonoverlapping(self.ptr as *const u8, c.as_ptr(), self.len) };
            } else {
                // Read shared host pages once into `sent` in 64 KiB cache-resident blocks, then copy from
                // `sent` to the GPU buffer so both agree byte-for-byte even under concurrent guest writes.
                let mut sent = self.sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                sent.resize(self.len, 0);
                const BLOCK: usize = 64 << 10;
                let mut at = 0usize;
                while at < self.len {
                    let n = BLOCK.min(self.len - at);
                    // SAFETY: `at..at + n` lies inside the host mapping, `sent`, and GPU buffer, each `len` bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping((self.ptr as *const u8).add(at), sent.as_mut_ptr().add(at), n);
                        std::ptr::copy_nonoverlapping(sent.as_ptr().add(at), c.as_ptr().add(at), n);
                    }
                    at += n;
                }
            }
        }
        MirrorSnapshot { mirror: self.clone(), consumed: false }
    }

    /// Snapshots the current GPU mirror bytes into `sent` before a GPU-write-only command buffer
    /// (where `to_gpu_snapshot` was skipped) so `to_host()` still writes back only GPU-modified words.
    fn snapshot_gpu(&self) -> MirrorSnapshot {
        self.in_flight_snapshots.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if *MIRROR_CHANGED {
            if let Some(c) = self.buffer.contents() {
                let mut sent = self.sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                sent.resize(self.len, 0);
                // SAFETY: both `c` and `sent` hold `self.len` live bytes.
                unsafe { std::ptr::copy_nonoverlapping(c.as_ptr() as *const u8, sent.as_mut_ptr(), self.len) };
            }
        }
        MirrorSnapshot { mirror: self.clone(), consumed: false }
    }

    fn release_snapshot(&self) {
        let mut sent = self.sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.in_flight_snapshots.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1
            && sent.capacity() > MIRROR_KEEP_SENT_MAX
        {
            *sent = Vec::new();
        }
    }

    fn to_host_and_release(&self) {
        struct ReleaseOnUnwind<'a>(&'a Mirror);
        impl Drop for ReleaseOnUnwind<'_> {
            fn drop(&mut self) {
                self.0.release_snapshot();
            }
        }
        let mut unwind = Some(ReleaseOnUnwind(self));
        let Some(c) = self.buffer.contents() else {
            return;
        };
        if !*MIRROR_CHANGED {
            // SAFETY: both ranges are `len` bytes of live mappings.
            unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), self.ptr as *mut u8, self.len) };
            return;
        }
        let mut sent = self.sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if sent.len() != self.len {
            // SAFETY: both ranges are `len` bytes of live mappings.
            unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), self.ptr as *mut u8, self.len) };
        } else {
            // SAFETY: the GPU buffer's `len` bytes; host pages are updated via raw stores below.
            let gpu = unsafe { std::slice::from_raw_parts(c.as_ptr() as *const u8, self.len) };
            let parts = if self.len >= MIRROR_PAR_MIN { *MIRROR_THREADS } else { 1 };
            if parts <= 1 {
                to_host_range(gpu, &mut sent, self.ptr);
            } else {
                let per = self.len.div_ceil(parts).next_multiple_of(MIRROR_CHUNK);
                std::thread::scope(|sc| {
                    for (k, (g, s)) in gpu.chunks(per).zip(sent.chunks_mut(per)).enumerate() {
                        let host = self.ptr + k * per;
                        sc.spawn(move || to_host_range(g, s, host));
                    }
                });
            }
        }
        // Normal path: release under the already-held `sent` lock (no second mutex acquisition)
        // and disarm the unwind guard so `in_flight_snapshots` is decremented exactly once.
        std::mem::forget(unwind.take());
        if self.in_flight_snapshots.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1
            && sent.capacity() > MIRROR_KEEP_SENT_MAX
        {
            *sent = Vec::new();
        }
    }
}

fn to_host_range(gpu: &[u8], sent: &mut [u8], host: usize) {
    let host = host as *mut u8;
    let mut at = 0usize;
    while at < gpu.len() {
        let end = (at + MIRROR_CHUNK).min(gpu.len());
        let (g, s) = (&gpu[at..end], &mut sent[at..end]);
        if g != &*s {
            let mut i = 0usize;
            while i + 4 <= g.len() {
                let w = u32::from_ne_bytes(g[i..i + 4].try_into().unwrap());
                if w != u32::from_ne_bytes(s[i..i + 4].try_into().unwrap()) {
                    // SAFETY: `at + i..at + i + 4` lies within this range of the host mapping.
                    unsafe { std::ptr::write_unaligned(host.add(at + i) as *mut u32, w) };
                }
                i += 4;
            }
            for j in i..g.len() {
                if g[j] != s[j] {
                    // SAFETY: `at + j` lies within this range of the host mapping.
                    unsafe { *host.add(at + j) = g[j] };
                }
            }
            s.copy_from_slice(g);
        }
        at = end;
    }
}

/// Returns whether `MTLResourceOptions` specifies `MTLStorageModePrivate` (bits 4..8 == 2).
#[inline]
fn is_storage_mode_private(options: u64) -> bool {
    ((options >> 4) & 0xf) == 2
}

/// Returns whether a texture with `usage` can be written by a shader (compute/render `setTexture`).
/// In Metal, empty usage (`MTLTextureUsageUnknown == 0`) permits all usages.
#[inline]
fn texture_shader_writable(usage: TextureUsage) -> bool {
    usage.is_empty() || usage.contains(TextureUsage::SHADER_WRITE)
}

/// Per-pipeline shader buffer write masks derived from `metal2vulkan`'s `PipelineInterface`.
/// Each bit `1u32 << slot` marks a Metal buffer slot (0..31) that the stage may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PipeBufWriteMask {
    vtx: u32,
    frag: u32,
    cs: u32,
    writes_unbound: bool,
}

impl PipeBufWriteMask {
    const FAIL_CLOSED: Self = Self {
        vtx: u32::MAX,
        frag: u32::MAX,
        cs: u32::MAX,
        writes_unbound: true,
    };

    const NONE: Self = Self {
        vtx: 0,
        frag: 0,
        cs: 0,
        writes_unbound: false,
    };
}

/// Per-command-buffer closed reachability sets for selective mirrored/copied buffer synchronization.
#[derive(Debug)]
struct CbBufferAccess {
    reads: IdSet,
    writes: IdSet,
    /// Backing buffer IDs written directly (non-texture writes such as COPY_BB/COPY_TB/FILL/shader buffers).
    buf_writes: IdSet,
    /// Buffer-backed texture (or view) IDs written in this CB.
    tex_writes: IdSet,
    cur_rps: u64,
    cur_cps: u64,
    vtx_bufs: [u64; 32],
    frag_bufs: [u64; 32],
    cs_bufs: [u64; 32],
}

impl Default for CbBufferAccess {
    fn default() -> Self {
        Self {
            reads: IdSet::default(),
            writes: IdSet::default(),
            buf_writes: IdSet::default(),
            tex_writes: IdSet::default(),
            cur_rps: 0,
            cur_cps: 0,
            vtx_bufs: [0; 32],
            frag_bufs: [0; 32],
            cs_bufs: [0; 32],
        }
    }
}

impl CbBufferAccess {
    fn clear(&mut self) {
        self.reads.clear();
        self.writes.clear();
        self.buf_writes.clear();
        self.tex_writes.clear();
        self.cur_rps = 0;
        self.cur_cps = 0;
        self.vtx_bufs = [0; 32];
        self.frag_bufs = [0; 32];
        self.cs_bufs = [0; 32];
    }
}

/// Maximum single `EV_BUF_DATA` proactive readback payload size (larger buffers fall back to `BUF_READ`).
const MAX_PUSH_READBACK_BYTES: usize = 64 * 1024 * 1024;
/// Maximum non-proxy buffer size eligible for pre/post diff-based `EV_BUF_DATA` readback.
/// Captures exact GPU-written byte ranges (e.g. 256-byte luminance outputs inside a 256 KiB ring slab)
/// so concurrent guest CPU writes to disjoint ring slices are never clobbered.
const MAX_DIFF_READBACK_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on fragmented diff spans before collapsing to the tight bounding box `[first..last)`.
const MAX_DIFF_SPANS: usize = 128;

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn skip_equal_avx2(pre: &[u8], post: &[u8], mut i: usize) -> usize {
    use std::arch::x86_64::*;
    let len = pre.len().min(post.len());
    while i + 32 <= len {
        let a = _mm256_loadu_si256(pre.as_ptr().add(i) as *const __m256i);
        let b = _mm256_loadu_si256(post.as_ptr().add(i) as *const __m256i);
        let eq = _mm256_movemask_epi8(_mm256_cmpeq_epi8(a, b)) as u32;
        if eq != u32::MAX {
            return i + (!eq).trailing_zeros() as usize;
        }
        i += 32;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn rfind_diff_avx2(pre: &[u8], post: &[u8], lower: usize, mut j: usize) -> usize {
    use std::arch::x86_64::*;
    while j >= lower + 32 {
        let start = j - 32;
        let a = _mm256_loadu_si256(pre.as_ptr().add(start) as *const __m256i);
        let b = _mm256_loadu_si256(post.as_ptr().add(start) as *const __m256i);
        let eq = _mm256_movemask_epi8(_mm256_cmpeq_epi8(a, b)) as u32;
        if eq != u32::MAX {
            return j - (!eq).leading_zeros() as usize;
        }
        j = start;
    }
    j
}

/// Returns exact contiguous byte ranges `(start, end)` where `pre[i] != post[i]`.
/// Never includes unmodified bytes between disjoint spans (unless span count exceeds `MAX_DIFF_SPANS`,
/// in which case it collapses to the single bounding range `[first_start, last_end)`).
fn diff_changed_spans(pre: &[u8], post: &[u8]) -> Vec<(usize, usize)> {
    debug_assert_eq!(pre.len(), post.len());
    let len = pre.len().min(post.len());
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::is_x86_feature_detected!("avx2");
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < len {
        #[cfg(target_arch = "x86_64")]
        if has_avx2 && i + 32 <= len {
            // SAFETY: `avx2` runtime-checked above; `i <= len` and `len <= pre.len().min(post.len())`.
            i = unsafe { skip_equal_avx2(pre, post, i) };
        }
        // Fast-skip matching 8-byte chunks at any byte alignment.
        while i + 8 <= len && pre[i..i + 8] == post[i..i + 8] {
            i += 8;
        }
        while i < len && pre[i] == post[i] {
            i += 1;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len && pre[i] != post[i] {
            i += 1;
        }
        let end = i;
        spans.push((start, end));
        if spans.len() > MAX_DIFF_SPANS {
            let first = spans[0].0;
            // Find the exact last differing byte in the buffer.
            let mut last = end;
            let mut j = len;
            #[cfg(target_arch = "x86_64")]
            if has_avx2 && j >= last + 32 {
                // SAFETY: `avx2` runtime-checked above; `last <= j <= len`.
                j = unsafe { rfind_diff_avx2(pre, post, last, j) };
            }
            while j > last {
                if j >= last + 8 && pre[j - 8..j] == post[j - 8..j] {
                    j -= 8;
                    continue;
                }
                if pre[j - 1] != post[j - 1] {
                    last = j;
                    break;
                }
                j -= 1;
            }
            return vec![(first, last)];
        }
    }
    spans
}

/// Per-connection metadata for sound, selective synchronization of host-mirrored buffers (`State::mirrors`).
///
/// Soundness invariant:
/// - A buffer `B` not in `exposed` has never had its `gpuAddress` (or a backing texture's `gpuResourceID`)
///   observed by guest CPU/shader code; a command buffer `CB` can reach `B` iff `B` or a `TexOverBuf` (or
///   view thereof) backed by `B` appears in `CB`'s command stream.
/// - Any buffer `B` in `exposed` is conservatively synced in both `to_gpu` and `to_host` of every CB.
/// - Any buffer `B` in `WriteSet(CB)` runs `to_host` on CB completion AND `to_gpu` before CB commit (so
///   full-buffer `Mirror::to_host()` cannot clobber host bytes outside a partial GPU write or row padding).
/// - Strictly read-only usages (`ReadSet(CB) \ WriteSet(CB)`) run `to_gpu` before commit and skip `to_host`.
/// - Untouched mirrors (`!(ReadSet ∪ WriteSet ∪ exposed)`) skip both `to_gpu` and `to_host`.
#[derive(Default)]
struct BufferSyncTracker {
    /// Buffer-backed texture (and any view of it) id -> (backing buffer id, shader_writable).
    tex_backing: IdMap<(u64, bool)>,
    /// Buffers whose `gpuAddress` (or a backing texture's `gpuResourceID`) was observed by the guest.
    exposed: IdSet,
    /// Live render/compute pipeline ID -> exact shader buffer write masks.
    pipe_write_masks: IdMap<PipeBufWriteMask>,
    /// Enabled from `HELLO` when the peer negotiates `CAP_SHADER_WRITE_MASKS` or does not use
    /// `CAP_PUSH_READBACK` (keeps legacy `CAP_PUSH_READBACK`-only clients in exact sync with server).
    use_pipe_masks: bool,
}

impl BufferSyncTracker {
    fn set_use_pipe_masks(&mut self, enabled: bool) {
        self.use_pipe_masks = enabled;
    }

    fn on_pipe_new(&mut self, id: u64, mask: PipeBufWriteMask) {
        self.pipe_write_masks.insert(id, mask);
    }

    fn on_buf_new(&mut self, id: u64) {
        self.exposed.remove(&id);
    }

    fn on_tex_new(&mut self, id: u64) {
        self.tex_backing.remove(&id);
    }

    fn on_tex_new_buf(&mut self, tex_id: u64, buf_id: u64, shader_writable: bool) {
        self.tex_backing.insert(tex_id, (buf_id, shader_writable));
    }

    fn on_tex_view(&mut self, view_id: u64, parent_id: u64) {
        if let Some(&info) = self.tex_backing.get(&parent_id) {
            self.tex_backing.insert(view_id, info);
        } else {
            self.tex_backing.remove(&view_id);
        }
    }

    fn mark_addr_exposed(&mut self, buf_id: u64) {
        if buf_id != 0 {
            self.exposed.insert(buf_id);
        }
    }

    fn on_obj_del(&mut self, id: u64) {
        self.tex_backing.remove(&id);
        self.exposed.remove(&id);
        self.pipe_write_masks.remove(&id);
    }

    fn backing_buf(&self, tex_id: u64) -> Option<u64> {
        self.tex_backing.get(&tex_id).map(|&(b, _)| b)
    }

    /// Returns all live texture (and view) IDs backed by `buf_id` (both `TexProxy` and `TexOverBuf`).
    fn textures_backed_by(&self, buf_id: u64) -> Vec<u64> {
        self.tex_backing
            .iter()
            .filter_map(|(&tid, &(b, _))| (b == buf_id).then_some(tid))
            .collect()
    }

    #[inline]
    fn note_buf_read(access: &mut CbBufferAccess, id: u64) {
        if id != 0 {
            access.reads.insert(id);
        }
    }

    #[inline]
    fn note_buf_write(access: &mut CbBufferAccess, id: u64) {
        if id != 0 {
            access.writes.insert(id);
            access.buf_writes.insert(id);
        }
    }

    #[inline]
    fn note_tex_read(&self, access: &mut CbBufferAccess, tex_id: u64) {
        if tex_id != 0 {
            if let Some(&(buf, _)) = self.tex_backing.get(&tex_id) {
                access.reads.insert(buf);
            }
        }
    }

    #[inline]
    fn note_tex_write(&self, access: &mut CbBufferAccess, tex_id: u64) {
        if tex_id != 0 {
            if let Some(&(buf, _)) = self.tex_backing.get(&tex_id) {
                access.writes.insert(buf);
                access.tex_writes.insert(tex_id);
            }
        }
    }

    #[inline]
    fn note_tex_shader(&self, access: &mut CbBufferAccess, tex_id: u64) {
        if tex_id != 0 {
            if let Some(&(buf, writable)) = self.tex_backing.get(&tex_id) {
                access.reads.insert(buf);
                if writable {
                    access.writes.insert(buf);
                    access.tex_writes.insert(tex_id);
                }
            }
        }
    }

    fn note_use(&self, access: &mut CbBufferAccess, res: u64, usage: u32, is_tex: u32) {
        if res == 0 {
            return;
        }
        let buf = if is_tex != 0 {
            let Some(&(b, _)) = self.tex_backing.get(&res) else { return };
            b
        } else {
            res
        };
        // MTLResourceUsage: Read = 1, Write = 2, Sample = 4.
        if usage & 2 != 0 {
            access.writes.insert(buf);
            if is_tex != 0 {
                access.tex_writes.insert(res);
            } else {
                access.buf_writes.insert(buf);
            }
            if usage & (1 | 4) != 0 {
                access.reads.insert(buf);
            }
        } else {
            access.reads.insert(buf);
        }
    }

    fn mark_bound_slot_writes(access: &mut CbBufferAccess, slots: &[u64; 32], mask: u32, all: bool) {
        for (slot, &bid) in slots.iter().enumerate() {
            if bid != 0 && (all || (mask & (1u32 << slot)) != 0) {
                Self::note_buf_write(access, bid);
            }
        }
    }

    /// Classifies one `VKMTL_CB_COMMIT` command's buffer/texture references into `access.reads` and `access.writes`.
    fn record_command(&self, access: &mut CbBufferAccess, kind: u32, body: &[u8]) {
        let mut c = Rd::new(body);
        match kind {
            C_COPY_BB => {
                let (src, _so, dst) = (c.u64(), c.u64(), c.u64());
                Self::note_buf_read(access, src);
                Self::note_buf_write(access, dst);
            }
            C_COPY_BT => {
                let src = c.u64();
                let _ = c.bytes(6 * 8); // so, bpr, bpi, w, h, d
                let dst = c.u64();
                Self::note_buf_read(access, src);
                self.note_tex_write(access, dst);
            }
            C_COPY_TB => {
                let src = c.u64();
                let _ = c.bytes(8 + 6 * 8); // slice, level, x, y, z, w, h, d
                let dst = c.u64();
                self.note_tex_read(access, src);
                Self::note_buf_write(access, dst);
            }
            C_COPY_TT => {
                let src = c.u64();
                let _ = c.bytes(8 + 6 * 8); // ss, sl, sx, sy, sz, w, h, d
                let dst = c.u64();
                self.note_tex_read(access, src);
                self.note_tex_write(access, dst);
            }
            C_FILL => {
                Self::note_buf_write(access, c.u64());
            }
            C_MIPMAPS => {
                let tex = c.u64();
                self.note_tex_read(access, tex);
                self.note_tex_write(access, tex);
            }
            C_RENDER_PASS => {
                access.vtx_bufs = [0; 32];
                access.frag_bufs = [0; 32];
                access.cur_rps = 0;
                for _ in 0..(MAX_COLOR + 2) {
                    let raw = read_att(&mut c);
                    if raw.tex != 0 {
                        self.note_tex_read(access, raw.tex);
                        if store_action_writes_attachment(raw.store) {
                            self.note_tex_write(access, raw.tex);
                        }
                    }
                    if raw.resolve_tex != 0 && store_action_writes_resolve(raw.store) {
                        self.note_tex_write(access, raw.resolve_tex);
                    }
                }
            }
            C_CS_BEGIN | C_CS_END => {
                access.cs_bufs = [0; 32];
                access.cur_cps = 0;
            }
            C_CS_PIPELINE => {
                access.cur_cps = c.u64();
            }
            C_CS_BYTES => {
                let idx = c.u32() as usize;
                if idx < 32 {
                    access.cs_bufs[idx] = 0;
                }
            }
            C_CS_BUFFER => {
                let b = c.u64();
                if !self.use_pipe_masks || body.len() < 20 {
                    Self::note_buf_read(access, b);
                    Self::note_buf_write(access, b);
                } else {
                    let _off = c.u64();
                    let idx = c.u32() as usize;
                    Self::note_buf_read(access, b);
                    if idx < 32 {
                        access.cs_bufs[idx] = b;
                    } else {
                        Self::note_buf_write(access, b);
                    }
                }
            }
            C_CS_DISPATCH => {
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_cps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let cs_bufs = access.cs_bufs;
                    Self::mark_bound_slot_writes(access, &cs_bufs, pm.map_or(0, |m| m.cs), all);
                }
            }
            C_RE_END => {
                access.vtx_bufs = [0; 32];
                access.frag_bufs = [0; 32];
                access.cur_rps = 0;
            }
            C_RE_PIPELINE => {
                access.cur_rps = c.u64();
            }
            C_RE_BYTES => {
                let stage = c.u32();
                let idx = c.u32() as usize;
                if idx < 32 {
                    if stage == 0 {
                        access.vtx_bufs[idx] = 0;
                    } else if stage == 1 {
                        access.frag_bufs[idx] = 0;
                    }
                }
            }
            C_RE_BUFFER => {
                let b = c.u64();
                if !self.use_pipe_masks || body.len() < 24 {
                    Self::note_buf_read(access, b);
                    Self::note_buf_write(access, b);
                } else {
                    let _off = c.u64();
                    let stage = c.u32();
                    let idx = c.u32() as usize;
                    Self::note_buf_read(access, b);
                    if idx < 32 && stage == 0 {
                        access.vtx_bufs[idx] = b;
                    } else if idx < 32 && stage == 1 {
                        access.frag_bufs[idx] = b;
                    } else {
                        Self::note_buf_write(access, b);
                    }
                }
            }
            C_CS_TEXTURE | C_RE_TEXTURE => {
                self.note_tex_shader(access, c.u64());
            }
            C_CS_USE | C_RE_USE => {
                let (res, usage, is_tex) = (c.u64(), c.u32(), c.u32());
                self.note_use(access, res, usage, is_tex);
            }
            C_CS_DISPATCH_INDIRECT => {
                Self::note_buf_read(access, c.u64());
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_cps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let cs_bufs = access.cs_bufs;
                    Self::mark_bound_slot_writes(access, &cs_bufs, pm.map_or(0, |m| m.cs), all);
                }
            }
            C_RE_DRAW => {
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_rps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let vtx_bufs = access.vtx_bufs;
                    let frag_bufs = access.frag_bufs;
                    Self::mark_bound_slot_writes(access, &vtx_bufs, pm.map_or(0, |m| m.vtx), all);
                    Self::mark_bound_slot_writes(access, &frag_bufs, pm.map_or(0, |m| m.frag), all);
                }
            }
            C_RE_DRAW_INDEXED => {
                let _ = c.bytes(4 * 4); // primitive, indexCount, indexType, instanceCount
                Self::note_buf_read(access, c.u64());
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_rps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let vtx_bufs = access.vtx_bufs;
                    let frag_bufs = access.frag_bufs;
                    Self::mark_bound_slot_writes(access, &vtx_bufs, pm.map_or(0, |m| m.vtx), all);
                    Self::mark_bound_slot_writes(access, &frag_bufs, pm.map_or(0, |m| m.frag), all);
                }
            }
            C_RE_DRAW_INDIRECT => {
                let _ = c.bytes(2 * 4); // primitive, pad
                Self::note_buf_read(access, c.u64());
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_rps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let vtx_bufs = access.vtx_bufs;
                    let frag_bufs = access.frag_bufs;
                    Self::mark_bound_slot_writes(access, &vtx_bufs, pm.map_or(0, |m| m.vtx), all);
                    Self::mark_bound_slot_writes(access, &frag_bufs, pm.map_or(0, |m| m.frag), all);
                }
            }
            C_RE_DRAW_INDEXED_INDIRECT => {
                let _ = c.bytes(2 * 4); // primitive, indexType
                let index_buf = c.u64();
                let _index_off = c.u64();
                let indirect_buf = c.u64();
                Self::note_buf_read(access, index_buf);
                Self::note_buf_read(access, indirect_buf);
                if self.use_pipe_masks {
                    let pm = self.pipe_write_masks.get(&access.cur_rps).copied();
                    let all = pm.is_none_or(|m| m.writes_unbound);
                    let vtx_bufs = access.vtx_bufs;
                    let frag_bufs = access.frag_bufs;
                    Self::mark_bound_slot_writes(access, &vtx_bufs, pm.map_or(0, |m| m.vtx), all);
                    Self::mark_bound_slot_writes(access, &frag_bufs, pm.map_or(0, |m| m.frag), all);
                }
            }
            C_TOUCH => {
                let n = c.u32();
                c.u32();
                let max_n = c.b.len().saturating_sub(c.at) / 8;
                if !c.short {
                    for _ in 0..(n as usize).min(max_n) {
                        let res = c.u64();
                        if c.short {
                            break;
                        }
                        if res != 0 {
                            if let Some((backing, _)) = self.tex_backing.get(&res).copied() {
                                Self::note_buf_read(access, backing);
                                access.writes.insert(backing);
                                access.tex_writes.insert(res);
                            } else {
                                Self::note_buf_read(access, res);
                                Self::note_buf_write(access, res);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Selects the live mirror IDs requiring `to_gpu` before commit (`ReadSet ∪ WriteSet ∪ exposed`) and
    /// `to_host` after completion (`WriteSet ∪ exposed`), without duplicates.
    fn select_sync_ids<V>(&self, access: &CbBufferAccess, mirrors: &IdMap<V>) -> (Vec<u64>, Vec<u64>) {
        if mirrors.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut to_gpu = Vec::new();
        let mut to_host = Vec::new();
        for &id in &self.exposed {
            if mirrors.contains_key(&id) {
                to_gpu.push(id);
                to_host.push(id);
            }
        }
        for &id in &access.writes {
            if !self.exposed.contains(&id) && mirrors.contains_key(&id) {
                to_gpu.push(id);
                to_host.push(id);
            }
        }
        for &id in &access.reads {
            if !access.writes.contains(&id) && !self.exposed.contains(&id) && mirrors.contains_key(&id) {
                to_gpu.push(id);
            }
        }
        (to_gpu, to_host)
    }
}

/// Wave S / E13: precompiled `DKSV` SPIR-V function with optional `VkSpecializationInfo` data.
#[derive(Clone)]
struct DksvFuncObj {
    module: crate::spirv_cache::DksvModule,
    spec_entries: Vec<ash::vk::SpecializationMapEntry>,
    spec_data: Vec<u8>,
}

/// Wave S / E13: real compiled Vulkan compute pipeline built directly from a `DKSV` SPIR-V module.
struct DksvComputePipeline {
    device: Device,
    shader_module: ash::vk::ShaderModule,
    desc_set_layout: ash::vk::DescriptorSetLayout,
    pipeline_layout: ash::vk::PipelineLayout,
    pipeline: ash::vk::Pipeline,
    reflection: crate::spirv_cache::SpirvReflection,
}

impl Drop for DksvComputePipeline {
    fn drop(&mut self) {
        let dev = self.device.raw().device;
        // SAFETY: `self.device` clone keeps `VkDevice` alive until after every destroy call.
        unsafe {
            if self.pipeline != ash::vk::Pipeline::null() {
                dev.destroy_pipeline(self.pipeline, None);
            }
            if self.pipeline_layout != ash::vk::PipelineLayout::null() {
                dev.destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.desc_set_layout != ash::vk::DescriptorSetLayout::null() {
                dev.destroy_descriptor_set_layout(self.desc_set_layout, None);
            }
            if self.shader_module != ash::vk::ShaderModule::null() {
                dev.destroy_shader_module(self.shader_module, None);
            }
        }
    }
}

/// Wave S / E13: real compiled Vulkan 1.3 dynamic-rendering graphics pipeline built from `DKSV` SPIR-V.
struct DksvRenderPipeline {
    device: Device,
    vert_module: ash::vk::ShaderModule,
    frag_module: ash::vk::ShaderModule,
    desc_set_layout: ash::vk::DescriptorSetLayout,
    pipeline_layout: ash::vk::PipelineLayout,
    pipeline: ash::vk::Pipeline,
    reflection: crate::spirv_cache::SpirvReflection,
    color_format: ash::vk::Format,
}

impl Drop for DksvRenderPipeline {
    fn drop(&mut self) {
        let dev = self.device.raw().device;
        // SAFETY: `self.device` clone keeps `VkDevice` alive until after every destroy call.
        unsafe {
            if self.pipeline != ash::vk::Pipeline::null() {
                dev.destroy_pipeline(self.pipeline, None);
            }
            if self.pipeline_layout != ash::vk::PipelineLayout::null() {
                dev.destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.desc_set_layout != ash::vk::DescriptorSetLayout::null() {
                dev.destroy_descriptor_set_layout(self.desc_set_layout, None);
            }
            if self.frag_module != ash::vk::ShaderModule::null() {
                dev.destroy_shader_module(self.frag_module, None);
            }
            if self.vert_module != ash::vk::ShaderModule::null() {
                dev.destroy_shader_module(self.vert_module, None);
            }
        }
    }
}

#[derive(Default)]
struct DksvPassBindings {
    compute_pso: Option<Arc<DksvComputePipeline>>,
    render_rps: Option<Arc<DksvRenderPipeline>>,
    cs_buffers: IdMap<(u64, u64)>,
    cs_bytes: IdMap<Vec<u8>>,
    re_push: Vec<u8>,
}

impl DksvPassBindings {
    fn clear_compute(&mut self) {
        self.compute_pso = None;
        self.cs_buffers.clear();
        self.cs_bytes.clear();
    }

    fn clear_render(&mut self) {
        self.render_rps = None;
        self.re_push.clear();
    }
}

fn find_vk_memory_type(
    instance: &ash::Instance,
    physical: ash::vk::PhysicalDevice,
    type_bits: u32,
    required: ash::vk::MemoryPropertyFlags,
) -> Option<u32> {
    // SAFETY: `physical` belongs to `instance`.
    let props = unsafe { instance.get_physical_device_memory_properties(physical) };
    for i in 0..props.memory_type_count {
        let bit = 1u32 << i;
        if (type_bits & bit) != 0 && props.memory_types[i as usize].property_flags.contains(required) {
            return Some(i);
        }
    }
    None
}

fn metal_pixel_format_to_vk(raw_pf: u32) -> ash::vk::Format {
    match raw_pf {
        70 => ash::vk::Format::R8G8B8A8_UNORM,
        71 => ash::vk::Format::R8G8B8A8_SRGB,
        80 => ash::vk::Format::B8G8R8A8_UNORM,
        81 => ash::vk::Format::B8G8R8A8_SRGB,
        90 => ash::vk::Format::A2B10G10R10_UNORM_PACK32,
        115 => ash::vk::Format::R16G16B16A16_SFLOAT,
        _ => ash::vk::Format::B8G8R8A8_UNORM,
    }
}

fn build_dksv_compute_pipeline(
    device: &Device,
    func: &DksvFuncObj,
) -> Res<Arc<DksvComputePipeline>> {
    use ash::vk;
    let raw = device.raw();
    let entry_c = std::ffi::CString::new(func.module.entry_name.as_str())
        .map_err(|_| format!("DKSV entry '{}' contains NUL byte", func.module.entry_name))?;
    let sm_info = vk::ShaderModuleCreateInfo::default().code(&func.module.spirv_words);
    // SAFETY: `func.module.spirv_words` is validated SPIR-V and `raw.device` is live.
    let shader_module = unsafe { raw.device.create_shader_module(&sm_info, None) }
        .map_err(|e| format!("DKSV vkCreateShaderModule({}): {e:?}", func.module.entry_name))?;

    let reflection = crate::spirv_cache::reflect_spirv_bindings(&func.module.spirv_words);
    let set0_bindings: Vec<vk::DescriptorSetLayoutBinding<'_>> = reflection
        .bindings
        .iter()
        .filter(|b| b.set == 0)
        .map(|b| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(b.binding)
                .descriptor_type(b.descriptor_type)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        })
        .collect();
    let dsl_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&set0_bindings);
    let desc_set_layout = match unsafe { raw.device.create_descriptor_set_layout(&dsl_info, None) } {
        Ok(l) => l,
        Err(e) => {
            unsafe { raw.device.destroy_shader_module(shader_module, None) };
            return Err(format!("DKSV vkCreateDescriptorSetLayout: {e:?}"));
        }
    };

    let set_layouts = [desc_set_layout];
    let push_ranges = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::COMPUTE)
        .offset(0)
        .size(128)];
    let mut pl_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
    if reflection.has_push_constants {
        pl_info = pl_info.push_constant_ranges(&push_ranges);
    }
    let pipeline_layout = match unsafe { raw.device.create_pipeline_layout(&pl_info, None) } {
        Ok(pl) => pl,
        Err(e) => {
            unsafe {
                raw.device.destroy_descriptor_set_layout(desc_set_layout, None);
                raw.device.destroy_shader_module(shader_module, None);
            }
            return Err(format!("DKSV vkCreatePipelineLayout: {e:?}"));
        }
    };

    let spec_info = vk::SpecializationInfo::default()
        .map_entries(&func.spec_entries)
        .data(&func.spec_data);
    let mut stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(shader_module)
        .name(&entry_c);
    if !func.spec_entries.is_empty() {
        stage = stage.specialization_info(&spec_info);
    }
    let ci = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(pipeline_layout);
    let cache = crate::foz_cache::active_vk_pipeline_cache();
    let pipeline = match unsafe { raw.device.create_compute_pipelines(cache, &[ci], None) } {
        Ok(mut pipes) => pipes.pop().unwrap_or(vk::Pipeline::null()),
        Err((pipes, e)) => {
            unsafe {
                for p in pipes {
                    if p != vk::Pipeline::null() {
                        raw.device.destroy_pipeline(p, None);
                    }
                }
                raw.device.destroy_pipeline_layout(pipeline_layout, None);
                raw.device.destroy_descriptor_set_layout(desc_set_layout, None);
                raw.device.destroy_shader_module(shader_module, None);
            }
            return Err(format!(
                "DKSV vkCreateComputePipelines({}): {e:?}",
                func.module.entry_name
            ));
        }
    };
    crate::foz_cache::note_vk_pipeline_compiled();
    Ok(Arc::new(DksvComputePipeline {
        device: device.clone(),
        shader_module,
        desc_set_layout,
        pipeline_layout,
        pipeline,
        reflection,
    }))
}

fn build_dksv_render_pipeline(
    device: &Device,
    vert: &DksvFuncObj,
    frag: Option<&DksvFuncObj>,
    color_format: ash::vk::Format,
) -> Res<Arc<DksvRenderPipeline>> {
    use ash::vk;
    let raw = device.raw();
    let v_entry = std::ffi::CString::new(vert.module.entry_name.as_str())
        .map_err(|_| format!("DKSV vertex entry '{}' contains NUL", vert.module.entry_name))?;
    let v_info = vk::ShaderModuleCreateInfo::default().code(&vert.module.spirv_words);
    let vert_module = unsafe { raw.device.create_shader_module(&v_info, None) }
        .map_err(|e| format!("DKSV vert vkCreateShaderModule: {e:?}"))?;

    let (frag_module, f_entry) = if let Some(fm) = frag {
        let fe = std::ffi::CString::new(fm.module.entry_name.as_str())
            .map_err(|_| format!("DKSV fragment entry '{}' contains NUL", fm.module.entry_name))?;
        let f_info = vk::ShaderModuleCreateInfo::default().code(&fm.module.spirv_words);
        match unsafe { raw.device.create_shader_module(&f_info, None) } {
            Ok(m) => (m, Some(fe)),
            Err(e) => {
                unsafe { raw.device.destroy_shader_module(vert_module, None) };
                return Err(format!("DKSV frag vkCreateShaderModule: {e:?}"));
            }
        }
    } else {
        (vk::ShaderModule::null(), None)
    };

    let mut reflection = crate::spirv_cache::reflect_spirv_bindings(&vert.module.spirv_words);
    if let Some(fm) = frag {
        let fr = crate::spirv_cache::reflect_spirv_bindings(&fm.module.spirv_words);
        reflection.has_push_constants |= fr.has_push_constants;
        reflection.bindings.extend(fr.bindings);
        reflection.bindings.sort_by_key(|b| (b.set, b.binding));
        reflection.bindings.dedup_by_key(|b| (b.set, b.binding));
    }

    let set0_bindings: Vec<vk::DescriptorSetLayoutBinding<'_>> = reflection
        .bindings
        .iter()
        .filter(|b| b.set == 0)
        .map(|b| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(b.binding)
                .descriptor_type(b.descriptor_type)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
        })
        .collect();
    let dsl_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&set0_bindings);
    let desc_set_layout = match unsafe { raw.device.create_descriptor_set_layout(&dsl_info, None) } {
        Ok(l) => l,
        Err(e) => {
            unsafe {
                if frag_module != vk::ShaderModule::null() {
                    raw.device.destroy_shader_module(frag_module, None);
                }
                raw.device.destroy_shader_module(vert_module, None);
            }
            return Err(format!("DKSV rps vkCreateDescriptorSetLayout: {e:?}"));
        }
    };

    let set_layouts = [desc_set_layout];
    let push_ranges = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
        .offset(0)
        .size(128)];
    let mut pl_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
    if reflection.has_push_constants {
        pl_info = pl_info.push_constant_ranges(&push_ranges);
    }
    let pipeline_layout = match unsafe { raw.device.create_pipeline_layout(&pl_info, None) } {
        Ok(pl) => pl,
        Err(e) => {
            unsafe {
                raw.device.destroy_descriptor_set_layout(desc_set_layout, None);
                if frag_module != vk::ShaderModule::null() {
                    raw.device.destroy_shader_module(frag_module, None);
                }
                raw.device.destroy_shader_module(vert_module, None);
            }
            return Err(format!("DKSV rps vkCreatePipelineLayout: {e:?}"));
        }
    };

    let v_spec = vk::SpecializationInfo::default()
        .map_entries(&vert.spec_entries)
        .data(&vert.spec_data);
    let mut stages = Vec::with_capacity(2);
    let mut v_stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::VERTEX)
        .module(vert_module)
        .name(&v_entry);
    if !vert.spec_entries.is_empty() {
        v_stage = v_stage.specialization_info(&v_spec);
    }
    stages.push(v_stage);

    let f_spec = frag.map(|fm| {
        vk::SpecializationInfo::default()
            .map_entries(&fm.spec_entries)
            .data(&fm.spec_data)
    });
    if let (Some(fm), Some(fe), Some(fs)) = (frag, f_entry.as_ref(), f_spec.as_ref()) {
        let mut f_stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(frag_module)
            .name(fe);
        if !fm.spec_entries.is_empty() {
            f_stage = f_stage.specialization_info(fs);
        }
        stages.push(f_stage);
    }

    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rast = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_state = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let color_formats = [color_format];
    let mut rendering = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_formats);
    let gpci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp)
        .rasterization_state(&rast)
        .multisample_state(&ms)
        .color_blend_state(&cb_state)
        .dynamic_state(&ds)
        .layout(pipeline_layout)
        .push_next(&mut rendering);

    let cache = crate::foz_cache::active_vk_pipeline_cache();
    let pipeline = match unsafe { raw.device.create_graphics_pipelines(cache, &[gpci], None) } {
        Ok(mut pipes) => pipes.pop().unwrap_or(vk::Pipeline::null()),
        Err((pipes, e)) => {
            unsafe {
                for p in pipes {
                    if p != vk::Pipeline::null() {
                        raw.device.destroy_pipeline(p, None);
                    }
                }
                raw.device.destroy_pipeline_layout(pipeline_layout, None);
                raw.device.destroy_descriptor_set_layout(desc_set_layout, None);
                if frag_module != vk::ShaderModule::null() {
                    raw.device.destroy_shader_module(frag_module, None);
                }
                raw.device.destroy_shader_module(vert_module, None);
            }
            return Err(format!("DKSV vkCreateGraphicsPipelines: {e:?}"));
        }
    };
    crate::foz_cache::note_vk_pipeline_compiled();
    Ok(Arc::new(DksvRenderPipeline {
        device: device.clone(),
        vert_module,
        frag_module,
        desc_set_layout,
        pipeline_layout,
        pipeline,
        reflection,
        color_format,
    }))
}

enum Obj {
    Buf(Buffer),
    Tex(Texture),
    Queue(CommandQueue),
    Event(SharedEvent),
    Lib(Library),
    /// Wave S / E13: precompiled `DKSV` SPIR-V library loaded directly without AIR translation.
    DksvLib(Arc<crate::spirv_cache::DksvLibrary>),
    /// a library function with the constant values it was made with
    Func(FunctionDescriptor),
    /// Wave S / E13: precompiled `DKSV` SPIR-V entry point with optional specialization constants.
    DksvFunc(DksvFuncObj),
    Pso(ComputePipelineState),
    /// Wave S / E13: real executable Vulkan compute pipeline compiled directly from `DKSV` SPIR-V.
    DksvPso(Arc<DksvComputePipeline>),
    Sampler(SamplerState),
    Rps(RenderPipelineState),
    /// Wave S / E13: real executable Vulkan 1.3 dynamic-rendering pipeline compiled from `DKSV` SPIR-V.
    DksvRps(Arc<DksvRenderPipeline>),
    /// A render pipeline whose functions did not translate. The app gets a pipeline object anyway: draws with it are
    /// skipped. Refusing it (a nil pipeline) let the app draw with nil, and Apple's MTLSimImplementation in metalhostd
    /// aborts the whole host for that ("Attempting to draw with nil pipeline state"): every app lost its GPU connection
    /// and the screen froze (Watch's Face Gallery, the Pride Weave face's barber_vertex_shader).
    RpsFailed,
    /// The same for a compute pipeline (its dispatches are skipped): "Attempting to dispatch without pipeline set"
    /// aborted metalhostd the same way.
    PsoFailed,
    Dss(DepthStencilState),
}

/// The encoder a command buffer's commands are going into.
enum Enc {
    None,
    // boxed: each encoder is 1-3.5 KB, moved at every encoder change
    Blit(Box<BlitCommandEncoder>),
    Compute(Box<ComputeCommandEncoder>),
    Render(Box<RenderCommandEncoder>),
}

impl Enc {
    fn end(&mut self) -> Res<()> {
        match std::mem::replace(self, Enc::None) {
            Enc::None => {}
            Enc::Blit(b) => b.end_encoding(),
            Enc::Compute(c) => c.end_encoding(),
            Enc::Render(r) => r.end_encoding(),
        }
        Ok(())
    }
}

/// x86Sim: where a VRAM render target's texels go back to: the IOSurface's buffer, at the plane's offset and pitch.
struct Proxy {
    buf_id: u64,
    buf: Buffer,
    offset: u64,
    bpr: u64,
}

/// A VRAM render target's surface: memfd (dev, inode, offset of the plane), bytes per row, width, height, pixel format.
type VramKey = (u64, u64, u64, u64, u64, u64, u32);

/// P5-1a: dirty bounding rectangle accumulated for a VRAM proxy texture during one command buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyRegion {
    Rect { x0: u32, y0: u32, x1: u32, y1: u32 },
    Full,
}

impl DirtyRegion {
    /// Unions a clamped `[x0, x1) x [y0, y1)` rectangle within `[0, w) x [0, h)` into `existing`.
    fn union_rect(
        existing: Option<Self>,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        w: u32,
        h: u32,
    ) -> Option<Self> {
        let (x0, y0) = (x0.min(w), y0.min(h));
        let (x1, y1) = (x1.min(w), y1.min(h));
        if x0 >= x1 || y0 >= y1 {
            return existing;
        }
        match existing {
            Some(Self::Full) => Some(Self::Full),
            Some(Self::Rect { x0: ax0, y0: ay0, x1: ax1, y1: ay1 }) => Some(Self::Rect {
                x0: ax0.min(x0),
                y0: ay0.min(y0),
                x1: ax1.max(x1),
                y1: ay1.max(y1),
            }),
            None => Some(Self::Rect { x0, y0, x1, y1 }),
        }
    }
}

/// Computes the clamped `(origin, size, BufferLayout)` for a VRAM proxy writeback, or `None`
/// when the dirty region is empty. Falls back to the full texture for compressed/unknown formats,
/// unaligned row strides, or sub-rectangles whose packed span would exceed `buf_len`.
fn clamped_proxy_copy(
    region: DirtyRegion,
    w: u32,
    h: u32,
    bpp: u64,
    p_offset: u64,
    p_bpr: u64,
    buf_len: u64,
) -> Option<([u32; 3], [u32; 3], BufferLayout)> {
    if w == 0 || h == 0 {
        return None;
    }
    let full = || {
        Some((
            [0, 0, 0],
            [w, h, 1],
            BufferLayout {
                offset: p_offset,
                bytes_per_row: p_bpr,
                bytes_per_image: p_bpr * u64::from(h),
            },
        ))
    };
    let DirtyRegion::Rect { mut x0, y0, x1, y1 } = region else {
        return full();
    };
    let (x1, y1) = (x1.min(w), y1.min(h));
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    if bpp == 0 || p_bpr % bpp != 0 {
        return full();
    }
    if bpp < 4 {
        let px_align = (4 / bpp) as u32;
        x0 = (x0 / px_align) * px_align;
    }
    let dw = x1 - x0;
    let dh = y1 - y0;
    let row_bytes = u64::from(dw).checked_mul(bpp)?;
    let off = p_offset
        .checked_add(u64::from(y0).checked_mul(p_bpr)?)?
        .checked_add(u64::from(x0).checked_mul(bpp)?)?;
    let span = if dh == 1 {
        row_bytes
    } else {
        u64::from(dh - 1).checked_mul(p_bpr)?.checked_add(row_bytes)?
    };
    if p_bpr < row_bytes
        || off % bpp.max(4) != 0
        || off.checked_add(span).is_none_or(|end| end > buf_len)
    {
        return full();
    }
    // Single-slice 2D copy: pass bytes_per_image = 0 so right/bottom sub-rects never overflow buf_len.
    Some((
        [x0, y0, 0],
        [dw, dh, 1],
        BufferLayout {
            offset: off,
            bytes_per_row: p_bpr,
            bytes_per_image: 0,
        },
    ))
}

/// Render pipeline blend classification for `color_attachments[0]` (used by `opaque_alpha`
/// invariant tracking and QuartzCore quad fast-paths).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpsBlendKind {
    /// `blending_enabled == false`, OR `(Add, One, Zero, Add, One, Zero)` with full RGBA write mask.
    OpaqueOverwrite,
    /// Premultiplied SrcOver: `(Add, One, OneMinusSrcAlpha, Add, One, OneMinusSrcAlpha)` with full RGBA write mask.
    PremulSrcOver,
    /// Any other blend mode, partial write mask, or absent color attachment 0.
    Other,
}

/// Exact QuartzCore fullscreen/compositor shader family classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuadFastKind {
    None,
    /// `VfxU10/TimgXc_Isrc`: pure texture sample, no color matrix, no constant tint.
    TimgXcIsrc,
    /// `Vfx/Xc`: solid constant-color quad, no texture.
    VfxXc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TexAlphaState {
    NonOpaque,
    Opaque,
    /// Every pixel of mip 0 / slice 0 strictly outside `[x0, x1) x [y0, y1)` is proven `alpha == 1.0`.
    OpaqueWithHole(u32, u32, u32, u32),
}

impl TexAlphaState {
    #[inline]
    pub(super) fn encode_u64(self) -> u64 {
        match self {
            TexAlphaState::NonOpaque => 0,
            TexAlphaState::Opaque => 1,
            TexAlphaState::OpaqueWithHole(x0, y0, x1, y1) => {
                if x0 < x1 && y0 < y1 && x1 <= u16::MAX as u32 && y1 <= u16::MAX as u32 {
                    (x0 as u64) | ((y0 as u64) << 16) | ((x1 as u64) << 32) | ((y1 as u64) << 48)
                } else {
                    0
                }
            }
        }
    }

    #[inline]
    pub(super) fn decode_u64(raw: u64) -> Self {
        match raw {
            0 => TexAlphaState::NonOpaque,
            1 => TexAlphaState::Opaque,
            v => {
                let x0 = (v & 0xffff) as u32;
                let y0 = ((v >> 16) & 0xffff) as u32;
                let x1 = ((v >> 32) & 0xffff) as u32;
                let y1 = ((v >> 48) & 0xffff) as u32;
                if x0 < x1 && y0 < y1 {
                    TexAlphaState::OpaqueWithHole(x0, y0, x1, y1)
                } else {
                    TexAlphaState::NonOpaque
                }
            }
        }
    }
}

/// Verified Skia pixel-space quad pipeline layout (`sk_RTAdjust` at vertex `Buffer[0]+0`,
/// `Float2` device-pixel positions in `vb_slot` with `PerVertex` stepping and zero view matrix).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SkiaPixelQuadLayout {
    vb_slot: u8,
    stride: u32,
    pos_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkiaColorFormat {
    UChar4Normalized,
    UChar4NormalizedBGRA,
    Half4,
    Float4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkiaScalarFormat {
    Float,
    Half,
    UCharNormalized,
}

/// Compiler-proven Skia solid-color pixel-space quad layout (e.g. Skia `FillRectOp` / `GrQuadPerEdgeAA`
/// draw-#0 full-target background clear), verified via `PipelineInterface` + `verify_skia_solid_spirv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SkiaSolidLayout {
    vb_slot: u8,
    stride: u32,
    pos_offset: u32,
    color_offset: u32,
    color_format: SkiaColorFormat,
    cov_attr: Option<(u32, SkiaScalarFormat)>,
}

/// Compiler-proven live byte window of QuartzCore's fragment `uniforms` (`Buffer[1]`, 384B),
/// derived once at `rps_new` from `PipelineInterface::slots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuadFragBufCheck {
    /// Compiled SPIR-V performs zero loads from fragment `Buffer[1]`.
    Unused,
    /// Compiled SPIR-V loads stay strictly within byte window `[start, end)`.
    Window(u32, u32),
    /// Unbounded / dynamic access: require full `quad_frag_uniforms_identity` check.
    Whole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
struct RpsMeta {
    quad_kind: QuadFastKind,
    blend: RpsBlendKind,
    /// True iff EVERY draw with this RPS mathematically preserves `dst_alpha == 1.0` on a UNORM8
    /// attachment that started at `alpha == 1.0`:
    /// - `write_mask` excludes `ALPHA`, OR
    /// - `blending_enabled && alpha_op == Add && src_alpha == One && (dst_alpha == OneMinusSourceAlpha || dst_alpha == One)`.
    preserves_opaque_alpha: bool,
    color0_format: Option<PixelFormat>,
    single_color_only: bool,
    skia_quad: Option<SkiaPixelQuadLayout>,
    skia_solid: Option<SkiaSolidLayout>,
    /// True unless `desc.slot_writes()` proves no vertex/fragment texture slot is writable.
    may_write_texture: bool,
    /// True unless `desc.slot_writes()` proves no vertex/fragment texture or buffer slot is writable.
    may_write_any_slot: bool,
    /// Exact per-stage writable buffer slot bitmasks for selective `_copied` / mirrored buffer sync.
    buf_write_mask: PipeBufWriteMask,
    /// Compiler-proven live read window for fragment `Buffer[1]` (`uniforms`) on `QuadFastKind != None`.
    frag_buf1: QuadFragBufCheck,
    /// True iff fragment `Buffer[2]` (`lod_bias`) is live in compiled `PipelineInterface`.
    frag_buf2_used: bool,
    /// True iff static reflection verified QuartzCore `Vfx`/`VfxU10`/`fixed_vert_lpf_spc` vertex
    /// shader layout (`Buffer[1]` stride-48 `float4 pos` at offset 0, `Buffer[2]` 4x4 matrix).
    vfx_pos_stride48: bool,
    /// True iff `Buffer[3]` (`texture_matrix`) is a 16-byte `Float4(sx, sy, ox, oy)` (as in
    /// `fixed_vert_lpf_spc`) rather than `VfxU10`'s 8-byte `Float2(sx, sy)`.
    uv_matrix_is_float4: bool,
    /// True iff `MTLVK_QUAD_DIAG=1` and this is a QuartzCore `fixed_vert_lpf_*` PSO.
    fixed_lpf_diag: bool,
    /// True iff the verified 1-tex fragment shader contains an unpremul/repremul roundtrip
    /// `((s.rgb / max(s.a, eps)) * s.a, s.a)` with `0 < eps <= 1.0`, which is bit-exact identity
    /// strictly on pixels with `s.a == 1.0` (`Opaque` or strictly outside `OpaqueWithHole`'s hole).
    opaque_only_sample: bool,
}

fn classify_rps_meta_parts(
    color_attachments: &[Option<ColorAttachmentDescriptor>],
    has_depth_or_stencil: bool,
    raster_sample_count: u32,
    alpha_to_coverage: bool,
    alpha_to_one: bool,
    rasterization_enabled: bool,
    names: &str,
) -> RpsMeta {
    let color0 = color_attachments.first().and_then(Option::as_ref);
    let single_color_only = color0.is_some()
        && color_attachments.get(1..).is_none_or(|rest| rest.iter().all(Option::is_none))
        && !has_depth_or_stencil
        && raster_sample_count == 1
        && !alpha_to_coverage
        && !alpha_to_one
        && rasterization_enabled;

    let (blend, preserves_opaque_alpha, color0_format) = match color0 {
        Some(a) => {
            let full_mask = a.write_mask == ColorWriteMask::ALL;
            let alpha_masked_out = !a.write_mask.contains(ColorWriteMask::ALPHA);
            let is_opaque = full_mask
                && (!a.blending_enabled
                    || (a.rgb_blend_operation == BlendOperation::Add
                        && a.source_rgb_blend_factor == BlendFactor::One
                        && a.destination_rgb_blend_factor == BlendFactor::Zero
                        && a.alpha_blend_operation == BlendOperation::Add
                        && a.source_alpha_blend_factor == BlendFactor::One
                        && a.destination_alpha_blend_factor == BlendFactor::Zero));
            let is_premul_src_over = full_mask
                && a.blending_enabled
                && a.rgb_blend_operation == BlendOperation::Add
                && a.source_rgb_blend_factor == BlendFactor::One
                && a.destination_rgb_blend_factor == BlendFactor::OneMinusSourceAlpha
                && a.alpha_blend_operation == BlendOperation::Add
                && a.source_alpha_blend_factor == BlendFactor::One
                && a.destination_alpha_blend_factor == BlendFactor::OneMinusSourceAlpha;
            let preserves = alpha_masked_out
                || (a.blending_enabled
                    && ((a.alpha_blend_operation == BlendOperation::Max
                        && matches!(
                            a.destination_alpha_blend_factor,
                            BlendFactor::One | BlendFactor::DestinationAlpha
                        ))
                        || (a.alpha_blend_operation == BlendOperation::Add
                            && matches!(
                                a.destination_alpha_blend_factor,
                                BlendFactor::One | BlendFactor::DestinationAlpha
                            ))
                        || (a.alpha_blend_operation == BlendOperation::Add
                            && matches!(
                                a.source_alpha_blend_factor,
                                BlendFactor::One | BlendFactor::DestinationAlpha
                            )
                            && a.destination_alpha_blend_factor == BlendFactor::OneMinusSourceAlpha)
                        || (a.alpha_blend_operation == BlendOperation::ReverseSubtract
                            && matches!(
                                a.source_alpha_blend_factor,
                                BlendFactor::Zero
                                    | BlendFactor::OneMinusDestinationAlpha
                                    | BlendFactor::SourceAlphaSaturated
                            )
                            && matches!(
                                a.destination_alpha_blend_factor,
                                BlendFactor::One | BlendFactor::DestinationAlpha
                            ))));
            let bk = if is_opaque {
                RpsBlendKind::OpaqueOverwrite
            } else if is_premul_src_over {
                RpsBlendKind::PremulSrcOver
            } else {
                RpsBlendKind::Other
            };
            (bk, preserves, Some(a.pixel_format))
        }
        None => (RpsBlendKind::Other, false, None),
    };

    let quad_kind = if single_color_only {
        match names {
            "VfxU10/TimgXc_Isrc" => QuadFastKind::TimgXcIsrc,
            "Vfx/Xc" => QuadFastKind::VfxXc,
            _ => QuadFastKind::None,
        }
    } else {
        QuadFastKind::None
    };

    RpsMeta {
        quad_kind,
        blend,
        preserves_opaque_alpha,
        color0_format,
        single_color_only,
        skia_quad: None,
        skia_solid: None,
        may_write_texture: true,
        may_write_any_slot: true,
        buf_write_mask: PipeBufWriteMask::FAIL_CLOSED,
        frag_buf1: QuadFragBufCheck::Whole,
        frag_buf2_used: true,
        vfx_pos_stride48: false,
        uv_matrix_is_float4: false,
        fixed_lpf_diag: false,
        opaque_only_sample: false,
    }
}

fn classify_rps_meta(desc: &RenderPipelineDescriptor, names: &str) -> RpsMeta {
    classify_rps_meta_parts(
        &desc.color_attachments,
        desc.depth_format.is_some() || desc.stencil_format.is_some(),
        desc.raster_sample_count,
        desc.alpha_to_coverage,
        desc.alpha_to_one,
        desc.rasterization_enabled,
        names,
    )
}

#[inline]
fn is_unorm8_rgba_or_bgra(pf: PixelFormat) -> bool {
    matches!(
        pf,
        PixelFormat::BGRA8Unorm
            | PixelFormat::BGRA8UnormSRGB
            | PixelFormat::RGBA8Unorm
            | PixelFormat::RGBA8UnormSRGB
    )
}

#[inline]
fn is_linear_unorm8_rgba_or_bgra(pf: PixelFormat) -> bool {
    matches!(pf, PixelFormat::BGRA8Unorm | PixelFormat::RGBA8Unorm)
}

fn format_reflection_bindings(bindings: &[metal2vulkan::reflection::Binding]) -> String {
    let mut parts = Vec::with_capacity(bindings.len());
    for b in bindings {
        let mut s = format!("{:?}[{}] name={:?} used={}", b.binding_type(), b.index(), b.name(), b.is_used());
        if let Some(bb) = b.buffer() {
            s.push_str(&format!(" size={} type={:?}", bb.buffer_data_size(), bb.buffer_data_type()));
            if let Some(st) = bb.buffer_struct_type() {
                let members: Vec<String> = st
                    .members()
                    .iter()
                    .take(16)
                    .map(|m| format!("{}@{}:{:?}", m.name(), m.offset(), m.data_type()))
                    .collect();
                s.push_str(&format!(" members=[{}]", members.join(", ")));
            }
        }
        parts.push(s);
    }
    parts.join("; ")
}

fn verify_ca_uniforms_members(members: &[(&str, u64, DataType)]) -> Result<(), String> {
    const REQUIRED: &[(&str, u64, DataType)] = &[
        ("edr_factors", 192, DataType::Array),
        ("hdr_scale", 200, DataType::Array),
        ("premultiply", 208, DataType::UChar),
        ("linear_edr", 209, DataType::UChar),
        ("clamp_range", 216, DataType::Float2),
    ];
    for &(name, off, dt) in REQUIRED {
        if !members.iter().any(|&(mn, mo, mdt)| mn == name && mo == off && mdt == dt) {
            return Err(format!("uniforms missing required member {name}@{off}:{dt:?}"));
        }
    }
    Ok(())
}

fn verify_ca_uniforms_binding(b: &metal2vulkan::reflection::Binding) -> Result<(), String> {
    if b.name() != "uniforms" {
        return Err(format!("fragment Buffer[1] name={:?} != \"uniforms\"", b.name()));
    }
    let Some(bb) = b.buffer() else {
        return Err("fragment Buffer[1] missing buffer reflection".into());
    };
    if bb.buffer_data_size() != 384 || bb.buffer_data_type() != DataType::Struct {
        return Err(format!(
            "fragment Buffer[1] size={} type={:?} != 384 Struct",
            bb.buffer_data_size(),
            bb.buffer_data_type()
        ));
    }
    let Some(st) = bb.buffer_struct_type() else {
        return Err("fragment Buffer[1] missing struct members".into());
    };
    let members: Vec<(&str, u64, DataType)> = st
        .members()
        .iter()
        .map(|m| (m.name(), m.offset(), m.data_type()))
        .collect();
    verify_ca_uniforms_members(&members)
}

#[inline]
fn is_unit_or_zero_8(b: &[u8]) -> bool {
    if b.len() < 8 {
        return false;
    }
    if b[..8] == [0u8; 8] {
        return true;
    }
    let f0 = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let f1 = f32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    if (f0 == 1.0 && (f1 == 1.0 || f1 == 0.0)) || (f0 == 0.0 && f1 == 1.0) {
        return true;
    }
    let h0 = u16::from_le_bytes([b[0], b[1]]);
    let h1 = u16::from_le_bytes([b[2], b[3]]);
    let h2 = u16::from_le_bytes([b[4], b[5]]);
    let h3 = u16::from_le_bytes([b[6], b[7]]);
    h0 == 0x3c00 && h1 == 0x3c00 && h2 == 0x3c00 && h3 == 0x3c00
}

/// Extracts exact per-stage writable buffer slot bitmasks (`vtx`, `frag`, `cs`, `writes_unbound`)
/// from a compiled `metal2vulkan` `PipelineInterface`, failing closed on unbound/pointer/unknown writes.
fn pipeline_buf_write_masks_from_interface(
    iface: &metal2vulkan::pipeline::PipelineInterface,
) -> PipeBufWriteMask {
    let mut vtx = 0u32;
    let mut frag = 0u32;
    let mut cs = 0u32;
    let mut writes_unbound = iface.writes_unbound_resources
        || iface.reaches_unbound_handles
        || iface.handle_image_writes
        || iface.unbound_storage_textures
        || iface.reaches_command_buffers;
    let mut has_tex_write = !iface.texture_writing_stages.is_empty();
    for (slot, si) in &iface.slots {
        match si {
            SlotInterface::Buffer(bs) => {
                if bs.access.write || bs.kind != BufferKind::Buffer {
                    if slot.index < 32 {
                        match slot.stage {
                            Stage::Vertex => vtx |= 1u32 << slot.index,
                            Stage::Fragment => frag |= 1u32 << slot.index,
                            Stage::Kernel => cs |= 1u32 << slot.index,
                            _ => writes_unbound = true,
                        }
                    } else {
                        writes_unbound = true;
                    }
                }
            }
            SlotInterface::Texture(ts) => {
                if ts.storage || ts.access.write {
                    has_tex_write = true;
                }
            }
            SlotInterface::Sampler(_) => {}
            _ => {
                writes_unbound = true;
            }
        }
    }
    if iface.writes_memory && vtx == 0 && frag == 0 && cs == 0 && !has_tex_write {
        writes_unbound = true;
    }
    PipeBufWriteMask {
        vtx,
        frag,
        cs,
        writes_unbound,
    }
}

/// Returns `(may_write_texture, may_write_any_slot, buf_write_mask)` from post-lowering
/// `CompiledPipeline::interface()`. Avoids pre-lowering AIR `slot_writes()` false positives on
/// unused `device` buffer arguments in `default.metallib` ubershaders while remaining fail-closed.
fn rps_interface_write_flags_from_compiled(
    compiled: Option<&metal2vulkan::pipeline::RenderPipeline>,
) -> (bool, bool, PipeBufWriteMask) {
    let Some(rp) = compiled else {
        return (true, true, PipeBufWriteMask::FAIL_CLOSED);
    };
    let iface = &rp.interface;
    let buf_mask = pipeline_buf_write_masks_from_interface(iface);
    let mut may_write_tex = iface.writes_unbound_resources
        || !iface.texture_writing_stages.is_empty()
        || iface.reaches_unbound_handles
        || iface.handle_image_writes
        || iface.unbound_storage_textures
        || iface.reaches_command_buffers;
    let mut may_write_any = may_write_tex
        || iface.writes_memory
        || buf_mask.writes_unbound
        || buf_mask.vtx != 0
        || buf_mask.frag != 0;
    for si in iface.slots.values() {
        match si {
            SlotInterface::Buffer(bs) => {
                if bs.access.write || bs.kind != BufferKind::Buffer {
                    may_write_any = true;
                }
            }
            SlotInterface::Texture(ts) => {
                if ts.storage || ts.access.write {
                    may_write_tex = true;
                    may_write_any = true;
                }
            }
            SlotInterface::Sampler(_) => {}
            _ => {
                may_write_tex = true;
                may_write_any = true;
            }
        }
    }
    (may_write_tex, may_write_any, buf_mask)
}

#[allow(dead_code)]
fn rps_interface_write_flags(
    desc: &RenderPipelineDescriptor,
    translator: &metal2vulkan::device::Device,
) -> (bool, bool) {
    let compiled = translator.compile_render_pipeline(desc, &Budget::default()).ok();
    let (tex, any, _) = rps_interface_write_flags_from_compiled(compiled.as_ref());
    (tex, any)
}

/// Runtime guard verifying QuartzCore's fragment `uniforms` (`Buffer[1]`, 384B) are in pure SDR
/// identity mode so bypassing `Vfx/Xc` / `VfxU10/TimgXc_Isrc` is bit-for-bit identical.
fn quad_frag_uniforms_identity(u: &[u8], alpha_is_one: bool) -> Result<(), &'static str> {
    if u.len() < 224 {
        return Err("short_uniforms");
    }
    if u[209] != 0 {
        return Err("linear_edr");
    }
    if !(u[208] == 0 || (u[208] == 1 && alpha_is_one)) {
        return Err("premultiply");
    }
    if !is_unit_or_zero_8(&u[192..200]) {
        return Err("edr_factors");
    }
    if !is_unit_or_zero_8(&u[200..208]) {
        return Err("hdr_scale");
    }
    let cmin = read_f32_le(u, 216);
    let cmax = read_f32_le(u, 220);
    let clamp_ok = (cmin == 0.0 && cmax == 0.0)
        || (cmin.is_finite() && cmax.is_finite() && cmin <= 0.0 && cmax >= 1.0);
    if !clamp_ok {
        return Err("clamp_range");
    }
    Ok(())
}

/// Windowed runtime guard validating ONLY the compiler-proven live byte window of `Buffer[1]`.
fn quad_frag_uniforms_identity_window(
    u: &[u8],
    alpha_is_one: bool,
    check: QuadFragBufCheck,
) -> Result<(), &'static str> {
    match check {
        QuadFragBufCheck::Unused => Ok(()),
        QuadFragBufCheck::Whole => quad_frag_uniforms_identity(u, alpha_is_one),
        QuadFragBufCheck::Window(ws, we) => {
            if ws >= we {
                return Ok(());
            }
            if ws < 192 || we > 224 {
                return Err("unexpected_window");
            }
            if u.len() < we as usize {
                return Err("short_uniforms");
            }
            let overlaps = |a0: u32, a1: u32| ws < a1 && a0 < we;
            if overlaps(209, 210) && (u.len() < 210 || u[209] != 0) {
                return Err("linear_edr");
            }
            if overlaps(208, 209) && (u.len() < 209 || !(u[208] == 0 || (u[208] == 1 && alpha_is_one))) {
                return Err("premultiply");
            }
            if overlaps(192, 200) && (u.len() < 200 || !is_unit_or_zero_8(&u[192..200])) {
                return Err("edr_factors");
            }
            if overlaps(200, 208) && (u.len() < 208 || !is_unit_or_zero_8(&u[200..208])) {
                return Err("hdr_scale");
            }
            if overlaps(216, 224) {
                if u.len() < 224 {
                    return Err("short_uniforms");
                }
                let cmin = read_f32_le(u, 216);
                let cmax = read_f32_le(u, 220);
                let clamp_ok = (cmin == 0.0 && cmax == 0.0)
                    || (cmin.is_finite() && cmax.is_finite() && cmin <= 0.0 && cmax >= 1.0);
                if !clamp_ok {
                    return Err("clamp_range");
                }
            }
            Ok(())
        }
    }
}

#[inline]
fn is_matrix_or_complex_data_type(dt: DataType) -> bool {
    matches!(
        dt,
        DataType::Struct
            | DataType::Array
            | DataType::Pointer
            | DataType::Float2x2
            | DataType::Float2x3
            | DataType::Float2x4
            | DataType::Float3x2
            | DataType::Float3x3
            | DataType::Float3x4
            | DataType::Float4x2
            | DataType::Float4x3
            | DataType::Float4x4
            | DataType::Half2x2
            | DataType::Half2x3
            | DataType::Half2x4
            | DataType::Half3x2
            | DataType::Half3x3
            | DataType::Half3x4
            | DataType::Half4x2
            | DataType::Half4x3
            | DataType::Half4x4
    )
}

fn classify_skia_pixel_quad_vd(vd: &VertexDescriptor) -> Result<SkiaPixelQuadLayout, String> {
    let Some(attr0) = vd.attributes.get(&0) else {
        return Err("missing attr[0]".into());
    };
    if attr0.format != VertexFormat::Float2 || attr0.buffer_index > 3 {
        return Err(format!("attr[0] format={:?} buf={}", attr0.format, attr0.buffer_index));
    }
    // Check PerVertex only on layouts actually referenced by active attributes.
    if vd.attributes.values().any(|a| {
        a.format != VertexFormat::Invalid
            && vd.layouts.get(&a.buffer_index).is_none_or(|l| l.step_function != VertexStepFunction::PerVertex)
    }) {
        return Err("non-PerVertex active attribute layout".into());
    }
    let Some(layout) = vd.layouts.get(&attr0.buffer_index) else {
        return Err(format!("missing layout[{}]", attr0.buffer_index));
    };
    let Some(stride) = layout.stride else {
        return Err("dynamic stride".into());
    };
    if !(8..=128).contains(&stride) || attr0.offset.saturating_add(8) > stride {
        return Err(format!("invalid stride={stride} pos_offset={}", attr0.offset));
    }
    Ok(SkiaPixelQuadLayout {
        vb_slot: attr0.buffer_index as u8,
        stride,
        pos_offset: attr0.offset,
    })
}

/// Static reflection guard executed once at `rps_new` for non-alpha-preserving single-color
/// pipelines (e.g. Skia's `0x327` `BlendMode.Clear` cutout). Returns `Ok(layout)` iff the
/// pipeline takes `Float2` positions from `PerVertex` buffer `vb_slot` and applies ONLY a
/// `Float4` `sk_RTAdjust` at vertex `Buffer[0]+0` with zero view/model matrix.
fn classify_skia_pixel_quad(desc: &RenderPipelineDescriptor) -> Result<SkiaPixelQuadLayout, String> {
    let Some(vd) = desc.vertex_descriptor.as_ref() else {
        return Err("no vertex_descriptor".into());
    };
    let sq = classify_skia_pixel_quad_vd(vd)?;
    let refl = desc
        .reflection(&Budget::default())
        .map_err(|e| format!("reflection failed: {e}"))?;
    let mut saw_buf0 = false;
    for b in refl.vertex_bindings().iter().filter(|b| b.is_used()) {
        if b.binding_type() != BindingType::Buffer {
            return Err(format!(
                "non-buffer vertex binding {:?}[{}] ({})",
                b.binding_type(),
                b.index(),
                format_reflection_bindings(refl.vertex_bindings())
            ));
        }
        if b.index() == 0 {
            saw_buf0 = true;
            let Some(bb) = b.buffer() else {
                return Err("vertex Buffer[0] missing buffer reflection".into());
            };
            let sz = bb.buffer_data_size();
            if !(16..=64).contains(&sz) {
                return Err(format!(
                    "vertex Buffer[0] size={sz} ({})",
                    format_reflection_bindings(refl.vertex_bindings())
                ));
            }
            match bb.buffer_data_type() {
                DataType::Float4 if sz == 16 => {}
                DataType::Struct => {
                    let Some(st) = bb.buffer_struct_type() else {
                        return Err("vertex Buffer[0] missing struct members".into());
                    };
                    let members = st.members();
                    let Some(first) = members.first() else {
                        return Err("vertex Buffer[0] empty struct".into());
                    };
                    if first.offset() != 0 || first.data_type() != DataType::Float4 {
                        return Err(format!(
                            "vertex Buffer[0] first member {}@{}:{:?} ({})",
                            first.name(),
                            first.offset(),
                            first.data_type(),
                            format_reflection_bindings(refl.vertex_bindings())
                        ));
                    }
                    if members.iter().any(|m| is_matrix_or_complex_data_type(m.data_type())) {
                        return Err(format!(
                            "vertex Buffer[0] has matrix/complex member ({})",
                            format_reflection_bindings(refl.vertex_bindings())
                        ));
                    }
                }
                dt => {
                    return Err(format!(
                        "vertex Buffer[0] type={dt:?} size={sz} ({})",
                        format_reflection_bindings(refl.vertex_bindings())
                    ));
                }
            }
        } else if b.index() != sq.vb_slot as u32 {
            return Err(format!(
                "unexpected vertex Buffer[{}] != vb_slot {} ({})",
                b.index(),
                sq.vb_slot,
                format_reflection_bindings(refl.vertex_bindings())
            ));
        }
    }
    if !saw_buf0 {
        return Err("missing used vertex Buffer[0]".into());
    }
    Ok(sq)
}

/// Investigation 169/172 (`C-P2-1` / `H1-A`): static `PipelineInterface` + SPIR-V SSA verifier
/// for Skia solid pixel-space quad PSOs (`Float2` pos + color attr + optional AA coverage attr,
/// `sk_RTAdjust` at vertex `Buffer[0]`, zero fragment textures/samplers/buffers). Allows folding
/// draw #0 full-target opaque solid/AA fills directly into `LoadAction::Clear`.
fn verify_skia_solid_quad_rps(
    desc: &RenderPipelineDescriptor,
    compiled: Result<&metal2vulkan::pipeline::RenderPipeline, &str>,
    blend: RpsBlendKind,
    sq: SkiaPixelQuadLayout,
) -> Result<SkiaSolidLayout, String> {
    if !matches!(blend, RpsBlendKind::OpaqueOverwrite | RpsBlendKind::PremulSrcOver) {
        return Err(format!("unsupported blend {blend:?}"));
    }
    let Some(vd) = desc.vertex_descriptor.as_ref() else {
        return Err("missing vertex_descriptor".into());
    };
    let active_attrs: Vec<(u32, &VertexAttributeDescriptor)> = vd
        .attributes
        .iter()
        .filter(|(_, a)| a.format != VertexFormat::Invalid)
        .map(|(&idx, a)| (idx, a))
        .collect();
    if !(2..=4).contains(&active_attrs.len()) {
        return Err(format!("expected 2..=4 active attrs, got {}", active_attrs.len()));
    }
    let Some(layout) = vd.layouts.get(&(sq.vb_slot as u32)) else {
        return Err(format!("missing layout[{}]", sq.vb_slot));
    };
    if layout.step_function != VertexStepFunction::PerVertex || layout.step_rate != 1 {
        return Err(format!(
            "invalid layout[{}] step={:?} rate={}",
            sq.vb_slot, layout.step_function, layout.step_rate
        ));
    }

    let rp = compiled.map_err(|e| format!("compile_render_pipeline failed: {e}"))?;
    let iface = &rp.interface;
    if iface.reads_unbound_resources
        || iface.writes_unbound_resources
        || iface.writes_memory
        || !iface.texture_writing_stages.is_empty()
        || iface.reaches_unbound_handles
        || iface.handle_image_writes
        || iface.unbound_storage_textures
        || iface.reaches_command_buffers
    {
        return Err("unsafe live interface".into());
    }
    if rp.stages.len() != 2
        || rp.stages[0].stage != metal2vulkan::vk::ShaderStage::VERTEX
        || rp.stages[1].stage != metal2vulkan::vk::ShaderStage::FRAGMENT
    {
        return Err("non-standard render stages".into());
    }
    let (vstage, fstage) = (&rp.stages[0], &rp.stages[1]);
    if !rp.vertex_input.pulled.is_empty() || !(2..=4).contains(&rp.vertex_input.attributes.len()) {
        return Err(format!(
            "pulled={} vk_attrs={}",
            rp.vertex_input.pulled.len(),
            rp.vertex_input.attributes.len()
        ));
    }
    if !fstage.rounded_colors.is_empty() {
        return Err("rounded_colors present".into());
    }
    let mut has_vbuf0 = false;
    let mut has_vbuf0_extra = false;
    for (slot, si) in &iface.slots {
        match (slot.stage, slot.class, slot.index) {
            (Stage::Vertex, SlotClass::Buffer, 0) => {
                let SlotInterface::Buffer(bs) = si else {
                    return Err("V:Buf0 not buffer".into());
                };
                match bs.window {
                    Window::Bounded { start: 0, len } if (16..=64).contains(&len) && !bs.access.write => {
                        has_vbuf0 = true;
                        has_vbuf0_extra = len > 16;
                    }
                    _ => return Err(format!("V:Buf0 window={:?} write={}", bs.window, bs.access.write)),
                }
            }
            (Stage::Vertex, SlotClass::Buffer, idx) if idx == sq.vb_slot as u32 => {
                let SlotInterface::Buffer(bs) = si else {
                    return Err("V:vb_slot not buffer".into());
                };
                if bs.access.write {
                    return Err("V:vb_slot writable".into());
                }
            }
            _ => return Err(format!("unexpected live slot {slot:?}")),
        }
    }
    if !has_vbuf0 {
        return Err("missing V:Buf0(0..16)".into());
    }
    let Some(vb_binding) = rp
        .vertex_input
        .bindings
        .iter()
        .find(|b| b.buffer_index == sq.vb_slot as u32)
    else {
        return Err("missing Vulkan vertex binding for vb_slot".into());
    };

    let (vert_color_loc, vert_cov_loc) = verify_skia_solid_spirv(&vstage.spirv, &fstage.spirv, has_vbuf0_extra)?;
    let Some(vk_color_attr) = rp
        .vertex_input
        .attributes
        .iter()
        .find(|a| a.binding == vb_binding.binding && a.location == vert_color_loc)
    else {
        return Err(format!("missing Vulkan color attr at loc {vert_color_loc}"));
    };
    let (color_format, color_bytes) = match vk_color_attr.format {
        metal2vulkan::vk::Format::R8G8B8A8_UNORM => (SkiaColorFormat::UChar4Normalized, 4u32),
        metal2vulkan::vk::Format::B8G8R8A8_UNORM => (SkiaColorFormat::UChar4NormalizedBGRA, 4u32),
        metal2vulkan::vk::Format::R16G16B16A16_SFLOAT => (SkiaColorFormat::Half4, 8u32),
        metal2vulkan::vk::Format::R32G32B32A32_SFLOAT => (SkiaColorFormat::Float4, 16u32),
        other => return Err(format!("unsupported Vulkan color attr format {other:?}")),
    };
    if vk_color_attr.offset.saturating_add(color_bytes) > sq.stride {
        return Err(format!(
            "color attr off {} + {} > stride {}",
            vk_color_attr.offset, color_bytes, sq.stride
        ));
    }
    let cov_attr = if let Some(cov_loc) = vert_cov_loc {
        if cov_loc == vert_color_loc {
            return Err("cov attr aliases color attr".into());
        }
        let Some(vk_cov_attr) = rp
            .vertex_input
            .attributes
            .iter()
            .find(|a| a.binding == vb_binding.binding && a.location == cov_loc)
        else {
            return Err(format!("missing Vulkan cov attr at loc {cov_loc}"));
        };
        let (cov_fmt, cov_bytes) = match vk_cov_attr.format {
            metal2vulkan::vk::Format::R32_SFLOAT => (SkiaScalarFormat::Float, 4u32),
            metal2vulkan::vk::Format::R16_SFLOAT => (SkiaScalarFormat::Half, 2u32),
            metal2vulkan::vk::Format::R8_UNORM => (SkiaScalarFormat::UCharNormalized, 1u32),
            other => return Err(format!("unsupported Vulkan cov attr format {other:?}")),
        };
        if vk_cov_attr.offset.saturating_add(cov_bytes) > sq.stride {
            return Err(format!(
                "cov attr off {} + {} > stride {}",
                vk_cov_attr.offset, cov_bytes, sq.stride
            ));
        }
        Some((vk_cov_attr.offset, cov_fmt))
    } else {
        None
    };

    Ok(SkiaSolidLayout {
        vb_slot: sq.vb_slot,
        stride: sq.stride,
        pos_offset: sq.pos_offset,
        color_offset: vk_color_attr.offset,
        color_format,
        cov_attr,
    })
}

/// Decodes a full-target opaque Skia solid-color quad (`C_RE_DRAW` or `C_RE_DRAW_INDEXED`) into an
/// exact `ClearColor` for folding draw #0 into `LoadAction::Clear`.
#[allow(clippy::too_many_arguments)]
fn decode_skia_fullscreen_clear_quad(
    rt_bytes: &[u8],
    vb_bytes: &[u8],
    ib: Option<(&[u8], IndexType, i32)>,
    prim: PrimitiveType,
    start: u32,
    count: u32,
    layout: SkiaSolidLayout,
    blend: RpsBlendKind,
    vp: Viewport,
    scissor: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
) -> Option<ClearColor> {
    if rt_bytes.len() < 16 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    if let Some((sx0, sy0, sx1, sy1)) = scissor {
        if sx0 != 0 || sy0 != 0 || sx1 < dst_w || sy1 < dst_h {
            return None;
        }
    }
    if vp.origin_x.abs() > 1e-4
        || vp.origin_y.abs() > 1e-4
        || (vp.width - dst_w as f64).abs() > 1e-4
        || (vp.height - dst_h as f64).abs() > 1e-4
    {
        return None;
    }
    let rt = [
        read_f32_le(rt_bytes, 0),
        read_f32_le(rt_bytes, 4),
        read_f32_le(rt_bytes, 8),
        read_f32_le(rt_bytes, 12),
    ];
    if rt.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let exp_sx = 2.0f32 / (dst_w as f32);
    let exp_sy = 2.0f32 / (dst_h as f32);
    if (rt[0] - exp_sx).abs() > 1e-4
        || (rt[1] + 1.0).abs() > 1e-4
        || (rt[2].abs() - exp_sy).abs() > 1e-4
        || (rt[3].abs() - 1.0).abs() > 1e-4
        || rt[2] * rt[3] >= 0.0
    {
        return None;
    }
    let is_aa_mesh = prim == PrimitiveType::Triangle && ib.is_some() && matches!(count, 18 | 24 | 30);
    let expected_n = match prim {
        PrimitiveType::TriangleStrip if count == 4 => 4usize,
        PrimitiveType::Triangle if count == 6 => 6usize,
        // Inv 172/174 (H1-A v2): Skia GrQuadPerEdgeAA indexed inset+skirt mesh (18/24/30 indices).
        // indices[0..6] form the cov==1.0 inner quad (which Skia insets by 0.5 px to exact pixel-center
        // bounds [0.5, dst_w-0.5] x [0.5, dst_h-0.5] with an outer skirt covering [-0.5, dst_w+0.5]).
        PrimitiveType::Triangle if is_aa_mesh => 6usize,
        _ => return None,
    };
    let mut vidxs = [0usize; 6];
    if let Some((ib_bytes, it, base_vertex)) = ib {
        let step = match it {
            IndexType::UInt16 => 2usize,
            IndexType::UInt32 => 4usize,
        };
        if ib_bytes.len() < expected_n * step {
            return None;
        }
        for (i, slot) in vidxs[..expected_n].iter_mut().enumerate() {
            let raw = match it {
                IndexType::UInt16 => {
                    u16::from_le_bytes(ib_bytes[i * 2..i * 2 + 2].try_into().ok()?) as i64
                }
                IndexType::UInt32 => {
                    u32::from_le_bytes(ib_bytes[i * 4..i * 4 + 4].try_into().ok()?) as i64
                }
            };
            let idx = raw.checked_add(base_vertex as i64)?;
            if idx < 0 {
                return None;
            }
            *slot = idx as usize;
        }
    } else {
        for (i, slot) in vidxs[..expected_n].iter_mut().enumerate() {
            *slot = (start as usize).checked_add(i)?;
        }
    }
    let stride = layout.stride as usize;
    let pos_off = layout.pos_offset as usize;
    let col_off = layout.color_offset as usize;
    let mut pts = [(0.0f64, 0.0f64); 6];
    let mut first_rgba: Option<[f64; 4]> = None;
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for i in 0..expected_n {
        let base = vidxs[i].checked_mul(stride)?;
        let po = base.checked_add(pos_off)?;
        let co = base.checked_add(col_off)?;
        if po.checked_add(8)? > vb_bytes.len() {
            return None;
        }
        let vx = read_f32_le(vb_bytes, po) as f64;
        let vy = read_f32_le(vb_bytes, po + 4) as f64;
        if !vx.is_finite() || !vy.is_finite() {
            return None;
        }
        let ndc_x = vx * (rt[0] as f64) + (rt[1] as f64);
        let ndc_y = vy * (rt[2] as f64) + (rt[3] as f64);
        let px = (ndc_x * 0.5 + 0.5) * vp.width + vp.origin_x;
        let py = (0.5 - ndc_y * 0.5) * vp.height + vp.origin_y;
        pts[i] = (px, py);
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);

        let rgba = match layout.color_format {
            SkiaColorFormat::UChar4Normalized => {
                if co.checked_add(4)? > vb_bytes.len() {
                    return None;
                }
                [
                    vb_bytes[co] as f64 / 255.0,
                    vb_bytes[co + 1] as f64 / 255.0,
                    vb_bytes[co + 2] as f64 / 255.0,
                    vb_bytes[co + 3] as f64 / 255.0,
                ]
            }
            SkiaColorFormat::UChar4NormalizedBGRA => {
                if co.checked_add(4)? > vb_bytes.len() {
                    return None;
                }
                [
                    vb_bytes[co + 2] as f64 / 255.0,
                    vb_bytes[co + 1] as f64 / 255.0,
                    vb_bytes[co] as f64 / 255.0,
                    vb_bytes[co + 3] as f64 / 255.0,
                ]
            }
            SkiaColorFormat::Half4 => {
                if co.checked_add(8)? > vb_bytes.len() {
                    return None;
                }
                let r = f16_to_f32(u16::from_le_bytes(vb_bytes[co..co + 2].try_into().ok()?)) as f64;
                let g = f16_to_f32(u16::from_le_bytes(vb_bytes[co + 2..co + 4].try_into().ok()?)) as f64;
                let b = f16_to_f32(u16::from_le_bytes(vb_bytes[co + 4..co + 6].try_into().ok()?)) as f64;
                let a = f16_to_f32(u16::from_le_bytes(vb_bytes[co + 6..co + 8].try_into().ok()?)) as f64;
                [r, g, b, a]
            }
            SkiaColorFormat::Float4 => {
                if co.checked_add(16)? > vb_bytes.len() {
                    return None;
                }
                [
                    read_f32_le(vb_bytes, co) as f64,
                    read_f32_le(vb_bytes, co + 4) as f64,
                    read_f32_le(vb_bytes, co + 8) as f64,
                    read_f32_le(vb_bytes, co + 12) as f64,
                ]
            }
        };
        if rgba.iter().any(|v| !v.is_finite()) {
            return None;
        }
        if let Some((cov_off, cov_fmt)) = layout.cov_attr {
            let co_cov = base.checked_add(cov_off as usize)?;
            let cov = match cov_fmt {
                SkiaScalarFormat::Float => {
                    if co_cov.checked_add(4)? > vb_bytes.len() {
                        return None;
                    }
                    read_f32_le(vb_bytes, co_cov) as f64
                }
                SkiaScalarFormat::Half => {
                    if co_cov.checked_add(2)? > vb_bytes.len() {
                        return None;
                    }
                    f16_to_f32(u16::from_le_bytes(vb_bytes[co_cov..co_cov + 2].try_into().ok()?)) as f64
                }
                SkiaScalarFormat::UCharNormalized => {
                    if co_cov.checked_add(1)? > vb_bytes.len() {
                        return None;
                    }
                    vb_bytes[co_cov] as f64 / 255.0
                }
            };
            if !cov.is_finite() || cov < 1.0 - 1e-4 {
                return None;
            }
        }
        if let Some(prev) = first_rgba {
            if prev != rgba {
                return None;
            }
        } else {
            first_rgba = Some(rgba);
        }
    }
    let rgba = first_rgba?;
    if blend == RpsBlendKind::PremulSrcOver && rgba[3] < 1.0 - 1e-6 {
        return None;
    }
    let inner_covers_full = min_x <= QUAD_PIXEL_EPS
        && min_y <= QUAD_PIXEL_EPS
        && max_x >= dst_w as f64 - QUAD_PIXEL_EPS
        && max_y >= dst_h as f64 - QUAD_PIXEL_EPS;
    if !inner_covers_full {
        // Inv 174 (J1): for Skia GrQuadPerEdgeAA (18/24/30-index meshes), accept the 0.5 px-inset
        // inner quad covering all pixel centers [0.5, dst_w-0.5] x [0.5, dst_h-0.5] provided all
        // outer-skirt vertices share the exact same color `rgba` and enclose [0, dst_w] x [0, dst_h].
        if !is_aa_mesh
            || min_x > 0.5 + QUAD_PIXEL_EPS
            || min_y > 0.5 + QUAD_PIXEL_EPS
            || max_x < dst_w as f64 - 0.5 - QUAD_PIXEL_EPS
            || max_y < dst_h as f64 - 0.5 - QUAD_PIXEL_EPS
        {
            return None;
        }
        let (ib_bytes, it, base_vertex) = ib?;
        let step = match it {
            IndexType::UInt16 => 2usize,
            IndexType::UInt32 => 4usize,
        };
        let total_n = count as usize;
        if ib_bytes.len() < total_n * step {
            return None;
        }
        let mut s_min_x = min_x;
        let mut s_min_y = min_y;
        let mut s_max_x = max_x;
        let mut s_max_y = max_y;
        for i in expected_n..total_n {
            let raw = match it {
                IndexType::UInt16 => u16::from_le_bytes(ib_bytes[i * 2..i * 2 + 2].try_into().ok()?) as i64,
                IndexType::UInt32 => u32::from_le_bytes(ib_bytes[i * 4..i * 4 + 4].try_into().ok()?) as i64,
            };
            let idx = raw.checked_add(base_vertex as i64)?;
            if idx < 0 {
                return None;
            }
            let base = (idx as usize).checked_mul(stride)?;
            let po = base.checked_add(pos_off)?;
            let co = base.checked_add(col_off)?;
            if po.checked_add(8)? > vb_bytes.len() {
                return None;
            }
            let vx = read_f32_le(vb_bytes, po) as f64;
            let vy = read_f32_le(vb_bytes, po + 4) as f64;
            if !vx.is_finite() || !vy.is_finite() {
                return None;
            }
            let ndc_x = vx * (rt[0] as f64) + (rt[1] as f64);
            let ndc_y = vy * (rt[2] as f64) + (rt[3] as f64);
            let px = (ndc_x * 0.5 + 0.5) * vp.width + vp.origin_x;
            let py = (0.5 - ndc_y * 0.5) * vp.height + vp.origin_y;
            s_min_x = s_min_x.min(px);
            s_min_y = s_min_y.min(py);
            s_max_x = s_max_x.max(px);
            s_max_y = s_max_y.max(py);
            let s_rgba = match layout.color_format {
                SkiaColorFormat::UChar4Normalized => {
                    if co.checked_add(4)? > vb_bytes.len() {
                        return None;
                    }
                    [
                        vb_bytes[co] as f64 / 255.0,
                        vb_bytes[co + 1] as f64 / 255.0,
                        vb_bytes[co + 2] as f64 / 255.0,
                        vb_bytes[co + 3] as f64 / 255.0,
                    ]
                }
                SkiaColorFormat::UChar4NormalizedBGRA => {
                    if co.checked_add(4)? > vb_bytes.len() {
                        return None;
                    }
                    [
                        vb_bytes[co + 2] as f64 / 255.0,
                        vb_bytes[co + 1] as f64 / 255.0,
                        vb_bytes[co] as f64 / 255.0,
                        vb_bytes[co + 3] as f64 / 255.0,
                    ]
                }
                SkiaColorFormat::Half4 => {
                    if co.checked_add(8)? > vb_bytes.len() {
                        return None;
                    }
                    [
                        f16_to_f32(u16::from_le_bytes(vb_bytes[co..co + 2].try_into().ok()?)) as f64,
                        f16_to_f32(u16::from_le_bytes(vb_bytes[co + 2..co + 4].try_into().ok()?)) as f64,
                        f16_to_f32(u16::from_le_bytes(vb_bytes[co + 4..co + 6].try_into().ok()?)) as f64,
                        f16_to_f32(u16::from_le_bytes(vb_bytes[co + 6..co + 8].try_into().ok()?)) as f64,
                    ]
                }
                SkiaColorFormat::Float4 => {
                    if co.checked_add(16)? > vb_bytes.len() {
                        return None;
                    }
                    [
                        read_f32_le(vb_bytes, co) as f64,
                        read_f32_le(vb_bytes, co + 4) as f64,
                        read_f32_le(vb_bytes, co + 8) as f64,
                        read_f32_le(vb_bytes, co + 12) as f64,
                    ]
                }
            };
            if s_rgba != rgba {
                return None;
            }
        }
        if s_min_x > QUAD_PIXEL_EPS
            || s_min_y > QUAD_PIXEL_EPS
            || s_max_x < dst_w as f64 - QUAD_PIXEL_EPS
            || s_max_y < dst_h as f64 - QUAD_PIXEL_EPS
        {
            return None;
        }
    }
    // Every vertex must lie at one of the 4 bounding-box corners, and all 4 corners must be hit.
    let mut corner_mask = 0u8;
    for &(px, py) in &pts[..expected_n] {
        let on_x0 = (px - min_x).abs() <= QUAD_PIXEL_EPS;
        let on_x1 = (px - max_x).abs() <= QUAD_PIXEL_EPS;
        let on_y0 = (py - min_y).abs() <= QUAD_PIXEL_EPS;
        let on_y1 = (py - max_y).abs() <= QUAD_PIXEL_EPS;
        if !(on_x0 || on_x1) || !(on_y0 || on_y1) {
            return None;
        }
        let bit = (u8::from(on_x1)) | (u8::from(on_y1) << 1);
        corner_mask |= 1u8 << bit;
    }
    if corner_mask != 0b1111 {
        return None;
    }
    // Prove the two triangles actually tile the full rectangle (sum of areas == rect area, each > 0).
    let tri_area = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| -> f64 {
        0.5 * ((b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)).abs()
    };
    let (a0, a1) = match prim {
        PrimitiveType::TriangleStrip => (
            tri_area(pts[0], pts[1], pts[2]),
            tri_area(pts[1], pts[2], pts[3]),
        ),
        PrimitiveType::Triangle => (
            tri_area(pts[0], pts[1], pts[2]),
            tri_area(pts[3], pts[4], pts[5]),
        ),
        _ => return None,
    };
    let rect_area = (max_x - min_x) * (max_y - min_y);
    if a0 <= 0.25 * rect_area || a1 <= 0.25 * rect_area || (a0 + a1 - rect_area).abs() > rect_area * 1e-3 {
        return None;
    }
    Some(ClearColor::new(
        rgba[0].clamp(0.0, 1.0),
        rgba[1].clamp(0.0, 1.0),
        rgba[2].clamp(0.0, 1.0),
        rgba[3].clamp(0.0, 1.0),
    ))
}

/// Decodes a small `TriangleStrip`/`Triangle` Skia pixel-space cutout (`count in 3..=6`) using
/// `sk_RTAdjust` in `s0[0]` and `Float2` vertices in `s0[vb_slot]`, returning a conservative
/// `±1 px` integer bounding rect clamped to `eff`.
#[allow(clippy::too_many_arguments)]
fn decode_skia_pixel_quad_hole(
    rt_bytes: &[u8],
    vb_bytes: &[u8],
    layout: SkiaPixelQuadLayout,
    start: u32,
    count: u32,
    vp: Viewport,
    pass_w: u32,
    pass_h: u32,
    eff: (u32, u32, u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    if rt_bytes.len() < 16 || !(3..=6).contains(&count) || pass_w == 0 || pass_h == 0 {
        return None;
    }
    if vp.origin_x.abs() > 1e-4
        || vp.origin_y.abs() > 1e-4
        || (vp.width - pass_w as f64).abs() > 1e-4
        || (vp.height - pass_h as f64).abs() > 1e-4
    {
        return None;
    }
    let rt = [
        read_f32_le(rt_bytes, 0),
        read_f32_le(rt_bytes, 4),
        read_f32_le(rt_bytes, 8),
        read_f32_le(rt_bytes, 12),
    ];
    if rt.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let exp_sx = 2.0f32 / (pass_w as f32);
    let exp_sy = 2.0f32 / (pass_h as f32);
    if (rt[0] - exp_sx).abs() > 1e-4
        || (rt[1] + 1.0).abs() > 1e-4
        || (rt[2].abs() - exp_sy).abs() > 1e-4
        || (rt[3].abs() - 1.0).abs() > 1e-4
        || rt[2] * rt[3] >= 0.0
    {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let stride = layout.stride as usize;
    let pos_off = layout.pos_offset as usize;
    for i in 0..count {
        let vidx = (start as usize).checked_add(i as usize)?;
        let off = vidx.checked_mul(stride)?.checked_add(pos_off)?;
        if off.checked_add(8)? > vb_bytes.len() {
            return None;
        }
        let vx = read_f32_le(vb_bytes, off) as f64;
        let vy = read_f32_le(vb_bytes, off + 4) as f64;
        if !vx.is_finite() || !vy.is_finite() {
            return None;
        }
        let ndc_x = vx * (rt[0] as f64) + (rt[1] as f64);
        let ndc_y = vy * (rt[2] as f64) + (rt[3] as f64);
        let px = (ndc_x * 0.5 + 0.5) * vp.width + vp.origin_x;
        let py = (0.5 - ndc_y * 0.5) * vp.height + vp.origin_y;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let x0 = ((min_x.floor() as i64) - 1).clamp(eff.0 as i64, eff.2 as i64) as u32;
    let y0 = ((min_y.floor() as i64) - 1).clamp(eff.1 as i64, eff.3 as i64) as u32;
    let x1 = ((max_x.ceil() as i64) + 1).clamp(eff.0 as i64, eff.2 as i64) as u32;
    let y1 = ((max_y.ceil() as i64) + 1).clamp(eff.1 as i64, eff.3 as i64) as u32;
    Some((x0, y0, x1, y1))
}

/// Partitions `dst \ hole` (`hole ⊆ dst`) into up to 4 strictly pixel-disjoint rectangles
/// (Top, Bottom, Left, Right) that together with `hole` cover 100% of `dst`.
fn compute_opaque_strips(
    dst: (u32, u32, u32, u32),
    hole: (u32, u32, u32, u32),
) -> ([Option<(u32, u32, u32, u32)>; 4], usize) {
    let (dx0, dy0, dx1, dy1) = dst;
    let hx0 = hole.0.clamp(dx0, dx1);
    let hy0 = hole.1.clamp(dy0, dy1);
    let hx1 = hole.2.clamp(dx0, dx1);
    let hy1 = hole.3.clamp(dy0, dy1);
    let mut out = [None; 4];
    let mut n = 0usize;
    if hx0 >= hx1 || hy0 >= hy1 {
        if dx0 < dx1 && dy0 < dy1 {
            out[0] = Some((dx0, dy0, dx1, dy1));
            return (out, 1);
        }
        return (out, 0);
    }
    if hy0 > dy0 {
        out[n] = Some((dx0, dy0, dx1, hy0));
        n += 1;
    }
    if dy1 > hy1 {
        out[n] = Some((dx0, hy1, dx1, dy1));
        n += 1;
    }
    if hx0 > dx0 {
        out[n] = Some((dx0, hy0, hx0, hy1));
        n += 1;
    }
    if dx1 > hx1 {
        out[n] = Some((hx1, hy0, dx1, hy1));
        n += 1;
    }
    (out, n)
}

/// Verifies that a QuartzCore `Vfx/*`, `VfxU10/*`, or `fixed_vert_lpf_spc/*` pipeline's vertex
/// stage reads only `Buffer[1]` (stride-48 vertices with `float4 pos` at offset 0) and `Buffer[2]`
/// (4x4 matrix) (plus optional `Buffer[3]` UV scale/matrix), allowing conservative screen-space
/// bbox computation for `Load`-only `VkRenderingInfo::renderArea` scoping.
fn verify_vfx_vertex_bounds_reflection(names: &str, desc: &RenderPipelineDescriptor) -> bool {
    let is_fixed_lpf = names.starts_with("fixed_vert_lpf_spc/");
    let max_buf = if names.starts_with("Vfx/") {
        2u32
    } else if names.starts_with("VfxU10/") || is_fixed_lpf {
        3u32
    } else {
        return false;
    };
    if is_fixed_lpf {
        let Some(vd) = &desc.vertex_descriptor else {
            return false;
        };
        let Some(l1) = vd.layouts.get(&1) else {
            return false;
        };
        if l1.stride != Some(48)
            || l1.step_function != VertexStepFunction::PerVertex
            || l1.step_rate != 1
        {
            return false;
        }
        let Some(a0) = vd.attributes.get(&0) else {
            return false;
        };
        if a0.format != VertexFormat::Float4 || a0.offset != 0 || a0.buffer_index != 1 {
            return false;
        }
    } else if let Some(vd) = &desc.vertex_descriptor {
        if let Some(l1) = vd.layouts.get(&1) {
            if l1.stride != Some(48) {
                return false;
            }
        }
    }
    let Ok(refl) = desc.reflection(&Budget::default()) else {
        return false;
    };
    let (mut saw_b1, mut saw_b2) = (false, false);
    for b in refl.vertex_bindings().iter().filter(|b| b.is_used()) {
        if b.binding_type() != BindingType::Buffer {
            return false;
        }
        let idx = b.index();
        if idx < 1 || idx > max_buf {
            return false;
        }
        if idx == 1 {
            if is_fixed_lpf && b.buffer().is_none_or(|bb| bb.buffer_data_size() != 48) {
                return false;
            }
            saw_b1 = true;
        } else if idx == 2 {
            if is_fixed_lpf
                && (b.name() != "mvp_matrix"
                    || b.buffer().is_none_or(|bb| {
                        bb.buffer_data_size() != 64 || bb.buffer_data_type() != DataType::Float4x4
                    }))
            {
                return false;
            }
            saw_b2 = true;
        }
    }
    saw_b1 && saw_b2
}

/// Fail-closed SPIR-V 1.5 SSA module view used at `rps_new` to mathematically prove that a
/// specialized QuartzCore `fixed_vert_lpf_spc/fixed_frag_lpf_cpf` pipeline is a pure solid-color
/// pass (`out0 = in_color`) or a pure 1-texture pass (`out0 = sample(tex3) * in_color` /
/// `out0 = sample(tex3)`), rejecting alpha-only glyph masks (`.aaaa`), force-opaque (`a=1.0`),
/// inline premultiply, sRGB curves, channel swizzles, discards, and framebuffer fetches.
struct SpirvView<'a> {
    locations: HashMap<u32, u32>,
    vars: HashMap<u32, u32>, // var_id -> storage_class
    struct_types: HashSet<u32>,
    vec_len: HashMap<u32, u32>, // OpTypeVector result_id -> component_count
    f16_types: HashSet<u32>,
    f32_types: HashSet<u32>,
    int_types: HashSet<u32>,
    f32_consts: HashMap<u32, f32>,
    int_consts: HashMap<u32, u32>,
    defs: HashMap<u32, (u16, &'a [u32])>, // result_id -> (opcode, full instruction words)
    stores: Vec<(u32, u32)>, // (ptr_id, val_id)
    fn_var_stores: HashMap<u32, Vec<u32>>,
    tainted_fn_vars: HashSet<u32>,
    ext_inst_glsl: Option<u32>,
    label_count: usize,
    return_count: usize,
    has_forbidden_op: bool,
    has_nonzero_uniform_member: bool,
}

impl<'a> SpirvView<'a> {
    const MAGIC: u32 = 0x0723_0203;
    const OP_EXT_INST_IMPORT: u16 = 11;
    const OP_EXT_INST: u16 = 12;
    const OP_TYPE_INT: u16 = 21;
    const OP_TYPE_FLOAT: u16 = 22;
    const OP_TYPE_VECTOR: u16 = 23;
    const OP_TYPE_STRUCT: u16 = 30;
    const OP_CONSTANT: u16 = 43;
    const OP_CONSTANT_NULL: u16 = 46;
    const OP_FUNCTION: u16 = 54;
    const OP_FUNCTION_END: u16 = 56;
    const OP_FUNCTION_CALL: u16 = 57;
    const OP_VARIABLE: u16 = 59;
    const OP_LOAD: u16 = 61;
    const OP_STORE: u16 = 62;
    const OP_ACCESS_CHAIN: u16 = 65;
    const OP_IN_BOUNDS_ACCESS_CHAIN: u16 = 66;
    const OP_DECORATE: u16 = 71;
    const OP_VECTOR_SHUFFLE: u16 = 79;
    const OP_COMPOSITE_CONSTRUCT: u16 = 80;
    const OP_COMPOSITE_EXTRACT: u16 = 81;
    const OP_COMPOSITE_INSERT: u16 = 82;
    const OP_COPY_OBJECT: u16 = 83;
    const OP_IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
    const OP_IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
    const OP_IMAGE_FETCH: u16 = 95;
    const OP_IMAGE_WRITE: u16 = 99;
    const OP_FCONVERT: u16 = 115;
    const OP_QUANTIZE_TO_F16: u16 = 116;
    const OP_BITCAST: u16 = 124;
    const OP_FNEGATE: u16 = 127;
    const OP_FADD: u16 = 129;
    const OP_FSUB: u16 = 131;
    const OP_FMUL: u16 = 133;
    const OP_FDIV: u16 = 136;
    const OP_VECTOR_TIMES_SCALAR: u16 = 142;
    const OP_SELECT: u16 = 169;
    const OP_FORD_LT: u16 = 184;
    const OP_FUNORD_LT: u16 = 185;
    const OP_FORD_GT: u16 = 186;
    const OP_FUNORD_GT: u16 = 187;
    const OP_FORD_LE: u16 = 188;
    const OP_FUNORD_LE: u16 = 189;
    const OP_FORD_GE: u16 = 190;
    const OP_FUNORD_GE: u16 = 191;
    const OP_DEMOTE_TO_HELPER: u16 = 238;
    const OP_PHI: u16 = 245;
    const OP_LABEL: u16 = 248;
    const OP_KILL: u16 = 252;
    const OP_RETURN: u16 = 253;
    const OP_TERMINATE_INVOCATION: u16 = 4416;

    const GLSL_FMIN: u32 = 37;
    const GLSL_FMAX: u32 = 40;
    const GLSL_FCLAMP: u32 = 43;
    const GLSL_PACK_HALF_2X16: u32 = 55;
    const GLSL_UNPACK_HALF_2X16: u32 = 62;
    const GLSL_NMIN: u32 = 79;
    const GLSL_NMAX: u32 = 80;
    const GLSL_NCLAMP: u32 = 81;

    const SC_INPUT: u32 = 1;
    const SC_UNIFORM: u32 = 2;
    const SC_OUTPUT: u32 = 3;
    const SC_FUNCTION: u32 = 7;
    const DEC_LOCATION: u32 = 30;

    fn decode_literal_str(words: &[u32]) -> String {
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for &w in words {
            for b in w.to_le_bytes() {
                if b == 0 {
                    return String::from_utf8_lossy(&bytes).into_owned();
                }
                bytes.push(b);
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn parse(words: &'a [u32]) -> Option<Self> {
        if words.len() < 5 || words[0] != Self::MAGIC {
            return None;
        }
        let mut view = Self {
            locations: HashMap::new(),
            vars: HashMap::new(),
            struct_types: HashSet::new(),
            vec_len: HashMap::new(),
            f16_types: HashSet::new(),
            f32_types: HashSet::new(),
            int_types: HashSet::new(),
            f32_consts: HashMap::new(),
            int_consts: HashMap::new(),
            defs: HashMap::new(),
            stores: Vec::new(),
            fn_var_stores: HashMap::new(),
            tainted_fn_vars: HashSet::new(),
            ext_inst_glsl: None,
            label_count: 0,
            return_count: 0,
            has_forbidden_op: false,
            has_nonzero_uniform_member: false,
        };
        let mut i = 5usize;
        let mut in_fn = false;
        let mut fn_count = 0usize;
        while i < words.len() {
            let head = words[i];
            let wc = (head >> 16) as usize;
            let op = (head & 0xffff) as u16;
            if wc == 0 || i + wc > words.len() {
                return None;
            }
            let inst = &words[i..i + wc];
            i += wc;
            match op {
                Self::OP_EXT_INST_IMPORT if wc >= 3 => {
                    if Self::decode_literal_str(&inst[2..]) == "GLSL.std.450" {
                        view.ext_inst_glsl = Some(inst[1]);
                    }
                }
                Self::OP_TYPE_INT if wc >= 4 && inst[2] <= 32 => {
                    view.int_types.insert(inst[1]);
                }
                Self::OP_TYPE_FLOAT if wc >= 3 && inst[2] == 16 => {
                    view.f16_types.insert(inst[1]);
                }
                Self::OP_TYPE_FLOAT if wc >= 3 && inst[2] == 32 => {
                    view.f32_types.insert(inst[1]);
                }
                Self::OP_TYPE_VECTOR if wc >= 4 => {
                    view.vec_len.insert(inst[1], inst[3]);
                }
                Self::OP_TYPE_STRUCT if wc >= 2 => {
                    view.struct_types.insert(inst[1]);
                }
                Self::OP_CONSTANT if wc == 4 && view.f32_types.contains(&inst[1]) => {
                    view.f32_consts.insert(inst[2], f32::from_bits(inst[3]));
                }
                Self::OP_CONSTANT if wc == 4 && view.f16_types.contains(&inst[1]) => {
                    view.f32_consts.insert(inst[2], f16_to_f32((inst[3] & 0xffff) as u16));
                }
                Self::OP_CONSTANT_NULL
                    if wc == 3 && (view.f32_types.contains(&inst[1]) || view.f16_types.contains(&inst[1])) =>
                {
                    view.f32_consts.insert(inst[2], 0.0);
                }
                Self::OP_CONSTANT if wc == 4 && view.int_types.contains(&inst[1]) => {
                    view.int_consts.insert(inst[2], inst[3]);
                }
                Self::OP_DECORATE if wc >= 4 && inst[2] == Self::DEC_LOCATION => {
                    view.locations.insert(inst[1], inst[3]);
                }
                Self::OP_VARIABLE if wc >= 4 => {
                    view.vars.insert(inst[2], inst[3]);
                    if inst[3] == Self::SC_FUNCTION && wc >= 5 {
                        // Initializer present on Function variable (e.g., constant vec4) -> fail-closed taint.
                        view.tainted_fn_vars.insert(inst[2]);
                    }
                }
                Self::OP_FUNCTION => {
                    fn_count += 1;
                    if fn_count > 1 {
                        return None;
                    }
                    in_fn = true;
                }
                Self::OP_FUNCTION_END => {
                    in_fn = false;
                }
                _ if in_fn => {
                    match op {
                        Self::OP_LABEL => view.label_count += 1,
                        Self::OP_RETURN => view.return_count += 1,
                        Self::OP_STORE if wc >= 3 => {
                            view.stores.push((inst[1], inst[2]));
                            if view.vars.get(&inst[1]) == Some(&Self::SC_FUNCTION) {
                                view.fn_var_stores.entry(inst[1]).or_default().push(inst[2]);
                            }
                            if view.vars.get(&inst[2]) == Some(&Self::SC_FUNCTION) {
                                view.tainted_fn_vars.insert(inst[2]);
                            }
                        }
                        Self::OP_ACCESS_CHAIN | Self::OP_IN_BOUNDS_ACCESS_CHAIN if wc >= 5 => {
                            if view.vars.get(&inst[3]) == Some(&Self::SC_UNIFORM)
                                && view.int_consts.get(&inst[4]).copied() != Some(0)
                            {
                                view.has_nonzero_uniform_member = true;
                            }
                            view.defs.insert(inst[2], (op, inst));
                        }
                        Self::OP_KILL
                        | Self::OP_DEMOTE_TO_HELPER
                        | Self::OP_TERMINATE_INVOCATION
                        | Self::OP_FUNCTION_CALL
                        | Self::OP_IMAGE_WRITE
                        | 227..=237
                        | 352..=353
                        | 6088..=6093 => {
                            view.has_forbidden_op = true;
                        }
                        _ => {}
                    }
                    // Any body instruction other than OpLoad or OpStore referencing a Function variable ID
                    // (OpAccessChain, OpCopyMemory, pointer OpSelect/OpPhi, atomics, etc.) taints it fail-closed.
                    if op != Self::OP_LOAD && op != Self::OP_STORE {
                        for &w in &inst[1..] {
                            if view.vars.get(&w) == Some(&Self::SC_FUNCTION) {
                                view.tainted_fn_vars.insert(w);
                            }
                        }
                    }
                    // Record SSA result definitions for instructions with `[head, res_ty, res_id, ...]`.
                    if matches!(
                        op,
                        Self::OP_EXT_INST
                            | Self::OP_LOAD
                            | Self::OP_VECTOR_SHUFFLE
                            | Self::OP_COMPOSITE_CONSTRUCT
                            | Self::OP_COMPOSITE_EXTRACT
                            | Self::OP_COMPOSITE_INSERT
                            | Self::OP_COPY_OBJECT
                            | Self::OP_IMAGE_SAMPLE_IMPLICIT_LOD
                            | Self::OP_IMAGE_SAMPLE_EXPLICIT_LOD
                            | Self::OP_IMAGE_FETCH
                            | Self::OP_FCONVERT
                            | Self::OP_QUANTIZE_TO_F16
                            | Self::OP_BITCAST
                            | Self::OP_FNEGATE
                            | Self::OP_FADD
                            | Self::OP_FSUB
                            | Self::OP_FMUL
                            | Self::OP_FDIV
                            | Self::OP_VECTOR_TIMES_SCALAR
                            | Self::OP_SELECT
                            | 180..=191
                            | Self::OP_PHI
                    ) && wc >= 3
                    {
                        view.defs.insert(inst[2], (op, inst));
                    }
                }
                _ => {}
            }
        }
        if fn_count != 1 {
            return None;
        }
        Some(view)
    }

    fn id_vec_len(&self, id: u32) -> Option<u32> {
        let &(_, inst) = self.defs.get(&id)?;
        self.vec_len.get(&inst[1]).copied()
    }

    fn untainted_fn_stores(&self, ptr: u32) -> Option<&[u32]> {
        if self.vars.get(&ptr) != Some(&Self::SC_FUNCTION) || self.tainted_fn_vars.contains(&ptr) {
            return None;
        }
        let vals = self.fn_var_stores.get(&ptr)?;
        (!vals.is_empty()).then_some(vals.as_slice())
    }

    fn dump_fixed_lpf_branch2(&self, words: &[u32], id: u32) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static DUMPS: AtomicU32 = AtomicU32::new(0);
        let peeled = self.peel_identity(id);
        let Some(&(Self::OP_LOAD, linst)) = self.defs.get(&peeled) else {
            return;
        };
        if linst.len() < 4 {
            return;
        }
        let ptr = linst[3];
        let Some(stores) = self.untainted_fn_stores(ptr) else {
            return;
        };
        if stores.len() != 2 {
            return;
        }
        let s1 = self.peel_identity(stores[0]);
        let s2 = self.peel_identity(stores[1]);
        let s1_is_sample = matches!(
            self.defs.get(&s1),
            Some(&(Self::OP_IMAGE_SAMPLE_IMPLICIT_LOD | Self::OP_IMAGE_SAMPLE_EXPLICIT_LOD, _))
        );
        let s2_is_rgb_a = matches!(
            self.defs.get(&s2),
            Some(&(Self::OP_VECTOR_SHUFFLE, sinst)) if sinst.len() == 9 && sinst[5..9] == [0, 1, 2, 7]
        );
        if !s1_is_sample || !s2_is_rgb_a {
            return;
        }
        let seq = DUMPS.fetch_add(1, Ordering::Relaxed);
        if seq >= 2 {
            return;
        }
        let lo = s1.saturating_sub(4);
        let hi = s2.saturating_add(6);
        let mut consts: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut body_ops: Vec<(u16, Vec<u32>)> = Vec::new();
        let mut ref_ids: HashSet<u32> = HashSet::new();
        let mut i = 5usize;
        let mut in_fn = false;
        while i < words.len() {
            let head = words[i];
            let wc = (head >> 16) as usize;
            let op = (head & 0xffff) as u16;
            if wc == 0 || i + wc > words.len() {
                break;
            }
            let inst = &words[i..i + wc];
            i += wc;
            match op {
                43 | 44 if wc >= 3 => {
                    consts.insert(inst[2], inst[1..wc.min(10)].to_vec());
                }
                Self::OP_FUNCTION => in_fn = true,
                Self::OP_FUNCTION_END => in_fn = false,
                _ if in_fn => {
                    let keep = matches!(op, 247 | 248 | 249 | 250)
                        || (op == Self::OP_STORE && wc >= 3 && inst[1] == ptr)
                        || (wc >= 3 && inst[2] >= lo && inst[2] <= hi);
                    if keep {
                        for &w in &inst[1..] {
                            ref_ids.insert(w);
                        }
                        body_ops.push((op, inst[1..wc.min(10)].to_vec()));
                    }
                }
                _ => {}
            }
        }
        eprintln!(
            "mtlvk: fixed_lpf_branch2[{seq}] ptr={ptr} s1={s1} s2={s2} n_ops={}",
            body_ops.len()
        );
        for (op, ops) in body_ops.iter().take(48) {
            eprintln!("mtlvk:   op={op} words={ops:?}");
        }
        let mut ckeys: Vec<u32> = ref_ids.into_iter().filter(|k| consts.contains_key(k)).collect();
        ckeys.sort_unstable();
        for ck in ckeys.into_iter().take(24) {
            if let Some(cw) = consts.get(&ck) {
                eprintln!("mtlvk:   const id={ck} words={cw:?}");
            }
        }
    }

    fn describe_def(&self, id: u32) -> String {
        match self.defs.get(&id) {
            Some(&(Self::OP_COMPOSITE_EXTRACT, inst)) if inst.len() >= 4 => {
                let agg_desc = match self.defs.get(&inst[3]) {
                    Some(&(aop, ainst)) => format!(
                        "id={} op={aop} struct={} words={:?}",
                        inst[3],
                        ainst.get(1).is_some_and(|t| self.struct_types.contains(t)),
                        &ainst[1..ainst.len().min(8)]
                    ),
                    None => format!("id={} op=<unrecorded>", inst[3]),
                };
                format!("id={id} op=81 words={:?} agg=({agg_desc})", &inst[1..inst.len().min(8)])
            }
            Some(&(Self::OP_LOAD, inst)) if inst.len() >= 4 => {
                let ptr = inst[3];
                let sc = self.vars.get(&ptr).copied();
                if sc == Some(Self::SC_FUNCTION) {
                    let tainted = self.tainted_fn_vars.contains(&ptr);
                    let stores: Vec<String> = self
                        .fn_var_stores
                        .get(&ptr)
                        .map(|v| {
                            v.iter()
                                .take(2)
                                .map(|&sv| {
                                    let p = self.peel_identity(sv);
                                    match self.defs.get(&p) {
                                        Some(&(Self::OP_VECTOR_SHUFFLE, sinst)) if sinst.len() >= 5 => {
                                            let v1 = sinst[3];
                                            let v2 = sinst[4];
                                            let v1_op = self.defs.get(&v1).map(|(o, _)| *o);
                                            let v2_op = self.defs.get(&v2).map(|(o, _)| *o);
                                            format!(
                                                "id={p} op=79 words={:?} v1=(op={v1_op:?},n={:?}) v2=(op={v2_op:?},n={:?})",
                                                &sinst[1..sinst.len().min(10)],
                                                self.id_vec_len(v1),
                                                self.id_vec_len(v2),
                                            )
                                        }
                                        Some(&(sop, sinst)) => {
                                            format!("id={p} op={sop} words={:?}", &sinst[1..sinst.len().min(10)])
                                        }
                                        None => format!("id={p} op=<unrecorded>"),
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    format!(
                        "id={id} op=61 words={:?} fn_var(tainted={tainted} n_stores={} first={stores:?})",
                        &inst[1..inst.len().min(8)],
                        self.fn_var_stores.get(&ptr).map_or(0, Vec::len),
                    )
                } else {
                    format!(
                        "id={id} op=61 words={:?} sc={sc:?} loc={:?}",
                        &inst[1..inst.len().min(8)],
                        self.locations.get(&ptr).copied(),
                    )
                }
            }
            Some(&(op, inst)) => format!("id={id} op={op} words={:?}", &inst[1..inst.len().min(12)]),
            None => {
                if let Some(&v) = self.f32_consts.get(&id) {
                    format!("id={id} f32={v}")
                } else if let Some(&v) = self.int_consts.get(&id) {
                    format!("id={id} int={v}")
                } else {
                    format!("id={id} op=<unrecorded>")
                }
            }
        }
    }

    /// Bounded recursive SSA DAG summary for self-diagnosing rejected shader patterns.
    fn describe_chain(&self, id: u32, max_depth: u8) -> String {
        let mut out = Vec::new();
        let mut seen = IdSet::default();
        self.describe_chain_rec(id, max_depth, &mut seen, &mut out);
        out.join(" -> ")
    }

    fn describe_chain_rec(&self, id: u32, depth: u8, seen: &mut IdSet, out: &mut Vec<String>) {
        if out.len() >= 14 || !seen.insert(id as u64) {
            return;
        }
        out.push(self.describe_def(id));
        if depth == 0 {
            return;
        }
        let Some(&(op, inst)) = self.defs.get(&id) else {
            return;
        };
        let child_start = match op {
            Self::OP_EXT_INST => 5,
            Self::OP_VECTOR_SHUFFLE => 3,
            _ => 3,
        };
        let child_end = match op {
            Self::OP_VECTOR_SHUFFLE => inst.len().min(5),
            Self::OP_COMPOSITE_INSERT => inst.len().min(5),
            Self::OP_COMPOSITE_EXTRACT => inst.len().min(4),
            Self::OP_LOAD => inst.len().min(4),
            _ => inst.len().min(8),
        };
        for &cid in &inst[child_start.min(inst.len())..child_end] {
            if self.defs.contains_key(&cid) || self.f32_consts.contains_key(&cid) {
                self.describe_chain_rec(cid, depth - 1, seen, out);
            }
        }
    }

    /// Peels `OpCompositeExtract(agg, field)` strictly when `agg`'s result type is a recorded
    /// `OpTypeStruct` (e.g. `metal2vulkan`'s `Returned::Struct` lowering for `struct FragOut`),
    /// never peeling `OpTypeVector` so A8 `.aaaa` swizzles remain fail-closed rejected.
    fn peel_struct_extract(&self, mut agg: u32, field: u32) -> Option<u32> {
        for _ in 0..8 {
            let &(op, inst) = self.defs.get(&agg)?;
            match op {
                Self::OP_COPY_OBJECT if inst.len() >= 4 => agg = inst[3],
                Self::OP_LOAD if inst.len() >= 4 => {
                    if let Some(&[only]) = self.untainted_fn_stores(inst[3]) {
                        agg = only;
                    } else {
                        return None;
                    }
                }
                // OpCompositeInsert: [head, res_ty, res_id, object, composite, idx0]
                Self::OP_COMPOSITE_INSERT if inst.len() == 6 && self.struct_types.contains(&inst[1]) => {
                    if inst[5] == field {
                        return Some(inst[3]);
                    }
                    agg = inst[4];
                }
                // OpCompositeConstruct: [head, res_ty, res_id, constituent0, ...]
                Self::OP_COMPOSITE_CONSTRUCT if self.struct_types.contains(&inst[1]) => {
                    let idx = 3usize.checked_add(field as usize)?;
                    return inst.get(idx).copied();
                }
                _ => return None,
            }
        }
        None
    }

    /// Peels `OpCopyObject`, `OpFConvert`, `OpQuantizeToF16`, single-store untainted `SC_FUNCTION`
    /// structurizer `OpLoad`, identity 4-lane `OpVectorShuffle`, `OpCompositeExtract` from
    /// `OpTypeStruct`, GLSL `UnpackHalf2x16(PackHalf2x16(x))`, and identity 4-lane
    /// `OpCompositeExtract(x, 0..3)` -> `OpCompositeConstruct(c0, c1, c2, c3)` wrappers without
    /// allowing swizzles or constants.
    fn peel_identity(&self, mut id: u32) -> u32 {
        for _ in 0..16 {
            let Some(&(op, inst)) = self.defs.get(&id) else {
                break;
            };
            match op {
                Self::OP_COPY_OBJECT | Self::OP_FCONVERT | Self::OP_QUANTIZE_TO_F16 if inst.len() >= 4 => {
                    id = inst[3];
                }
                Self::OP_LOAD if inst.len() >= 4 => {
                    if let Some(&[only]) = self.untainted_fn_stores(inst[3]) {
                        if only == id {
                            break;
                        }
                        id = only;
                    } else {
                        break;
                    }
                }
                Self::OP_COMPOSITE_EXTRACT if inst.len() == 5 => {
                    if let Some(val) = self.peel_struct_extract(inst[3], inst[4]) {
                        id = val;
                    } else {
                        break;
                    }
                }
                Self::OP_VECTOR_SHUFFLE if inst.len() == 9 => {
                    let n1 = self.id_vec_len(inst[3]);
                    let n2 = self.id_vec_len(inst[4]);
                    if n1 == Some(4) && inst[5..9] == [0, 1, 2, 3] {
                        id = inst[3];
                    } else if n1 == Some(4) && n2 == Some(4) && inst[5..9] == [4, 5, 6, 7] {
                        id = inst[4];
                    } else if n1 == Some(4)
                        && inst[3] == inst[4]
                        && (0..4).all(|k| inst[5 + k] == k as u32 || inst[5 + k] == (k + 4) as u32)
                    {
                        id = inst[3];
                    } else {
                        break;
                    }
                }
                Self::OP_EXT_INST
                    if inst.len() == 6
                        && self.ext_inst_glsl == Some(inst[3])
                        && inst[4] == Self::GLSL_UNPACK_HALF_2X16 =>
                {
                    if let Some(&(Self::OP_EXT_INST, pack)) = self.defs.get(&inst[5]) {
                        if pack.len() == 6
                            && self.ext_inst_glsl == Some(pack[3])
                            && pack[4] == Self::GLSL_PACK_HALF_2X16
                        {
                            id = pack[5];
                            continue;
                        }
                    }
                    break;
                }
                Self::OP_COMPOSITE_CONSTRUCT if inst.len() == 7 => {
                    let mut base: Option<u32> = None;
                    let mut ok = true;
                    for lane in 0..4usize {
                        let cid = self.peel_scalar_identity(inst[3 + lane]);
                        let Some(&(Self::OP_COMPOSITE_EXTRACT, ei)) = self.defs.get(&cid) else {
                            ok = false;
                            break;
                        };
                        if ei.len() != 5 || ei[4] != lane as u32 {
                            ok = false;
                            break;
                        }
                        let src = self.peel_identity(ei[3]);
                        match base {
                            None => base = Some(src),
                            Some(b) if b == src => {}
                            Some(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if let (true, Some(b)) = (ok, base) {
                        id = b;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        id
    }

    fn peel_scalar_identity(&self, mut id: u32) -> u32 {
        for _ in 0..8 {
            let Some(&(op, inst)) = self.defs.get(&id) else {
                break;
            };
            match op {
                Self::OP_COPY_OBJECT | Self::OP_FCONVERT | Self::OP_QUANTIZE_TO_F16 if inst.len() >= 4 => {
                    id = inst[3]
                }
                Self::OP_LOAD if inst.len() >= 4 => {
                    if let Some(&[only]) = self.untainted_fn_stores(inst[3]) {
                        id = only;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        id
    }

    /// Inv 174 (`J1`) + Inv 176 (`L1`): peels scalar identity wrappers plus unit-interval clamps
    /// (`FClamp`/`NClamp(x,0,1)`, `FMin`/`NMin(x,1)`, `FMax`/`NMax(x,0)`, `OpSelect` unit-clamps,
    /// and `FMul(x,x)`), all of which are exact identities at `cov == 1.0`.
    fn peel_unit_clamped_scalar(&self, mut id: u32) -> u32 {
        let is_const = |cid: u32, want: f32| -> bool {
            let cid = self.peel_scalar_identity(cid);
            self.f32_consts.get(&cid).is_some_and(|&v| v == want)
        };
        for _ in 0..12 {
            id = self.peel_scalar_identity(id);
            let Some(&(op, inst)) = self.defs.get(&id) else {
                break;
            };
            if op == Self::OP_EXT_INST && self.ext_inst_glsl == Some(inst[3]) {
                if inst.len() == 8
                    && matches!(inst[4], Self::GLSL_FCLAMP | Self::GLSL_NCLAMP)
                    && is_const(inst[6], 0.0)
                    && is_const(inst[7], 1.0)
                {
                    id = inst[5];
                    continue;
                }
                if inst.len() == 7 && matches!(inst[4], Self::GLSL_FMIN | Self::GLSL_NMIN) {
                    if is_const(inst[6], 1.0) {
                        id = inst[5];
                        continue;
                    }
                    if is_const(inst[5], 1.0) {
                        id = inst[6];
                        continue;
                    }
                }
                if inst.len() == 7 && matches!(inst[4], Self::GLSL_FMAX | Self::GLSL_NMAX) {
                    if is_const(inst[6], 0.0) {
                        id = inst[5];
                        continue;
                    }
                    if is_const(inst[5], 0.0) {
                        id = inst[6];
                        continue;
                    }
                }
            } else if op == Self::OP_SELECT && inst.len() == 6 {
                // OpSelect(cond, obj1=true_val, obj2=false_val) unit-interval clamp idioms.
                let cond_id = inst[3];
                let t_val = self.peel_scalar_identity(inst[4]);
                let f_val = self.peel_scalar_identity(inst[5]);
                if let Some(&(cop, cinst)) = self.defs.get(&cond_id) {
                    if cinst.len() == 5 {
                        let cl = self.peel_scalar_identity(cinst[3]);
                        let cr = self.peel_scalar_identity(cinst[4]);
                        let x_cand = match cop {
                            // x < 0.0 ? 0.0 : x  or  x <= 0.0 ? 0.0 : x
                            Self::OP_FORD_LT | Self::OP_FUNORD_LT | Self::OP_FORD_LE | Self::OP_FUNORD_LE
                                if is_const(cr, 0.0) && is_const(t_val, 0.0) && f_val == cl =>
                            {
                                Some(cl)
                            }
                            // 0.0 < x ? x : 0.0  or  0.0 <= x ? x : 0.0
                            Self::OP_FORD_LT | Self::OP_FUNORD_LT | Self::OP_FORD_LE | Self::OP_FUNORD_LE
                                if is_const(cl, 0.0) && is_const(f_val, 0.0) && t_val == cr =>
                            {
                                Some(cr)
                            }
                            // x > 0.0 ? x : 0.0  or  x >= 0.0 ? x : 0.0
                            Self::OP_FORD_GT | Self::OP_FUNORD_GT | Self::OP_FORD_GE | Self::OP_FUNORD_GE
                                if is_const(cr, 0.0) && is_const(f_val, 0.0) && t_val == cl =>
                            {
                                Some(cl)
                            }
                            // x > 1.0 ? 1.0 : x  or  x >= 1.0 ? 1.0 : x
                            Self::OP_FORD_GT | Self::OP_FUNORD_GT | Self::OP_FORD_GE | Self::OP_FUNORD_GE
                                if is_const(cr, 1.0) && is_const(t_val, 1.0) && f_val == cl =>
                            {
                                Some(cl)
                            }
                            // x < 1.0 ? x : 1.0  or  x <= 1.0 ? x : 1.0
                            Self::OP_FORD_LT | Self::OP_FUNORD_LT | Self::OP_FORD_LE | Self::OP_FUNORD_LE
                                if is_const(cr, 1.0) && is_const(f_val, 1.0) && t_val == cl =>
                            {
                                Some(cl)
                            }
                            // 1.0 < x ? 1.0 : x  or  1.0 <= x ? 1.0 : x
                            Self::OP_FORD_LT | Self::OP_FUNORD_LT | Self::OP_FORD_LE | Self::OP_FUNORD_LE
                                if is_const(cl, 1.0) && is_const(t_val, 1.0) && f_val == cr =>
                            {
                                Some(cr)
                            }
                            _ => None,
                        };
                        if let Some(x) = x_cand {
                            id = x;
                            continue;
                        }
                    }
                }
            } else if op == Self::OP_FMUL && inst.len() == 5 {
                let a = self.peel_scalar_identity(inst[3]);
                let b = self.peel_scalar_identity(inst[4]);
                if a == b {
                    id = a;
                    continue;
                }
            }
            break;
        }
        self.peel_scalar_identity(id)
    }

    /// Returns `Some(location)` iff `id` is an unmodified load of an `Input` variable at `location`,
    /// optionally carried through `OpPhi` or untainted `SC_FUNCTION` structurizer variables.
    fn trace_input_location(&self, id: u32) -> Option<u32> {
        let mut in_stack = IdSet::default();
        self.trace_input_location_rec(id, &mut in_stack, 0)
    }

    fn trace_input_location_rec(&self, id: u32, in_stack: &mut IdSet, depth: u8) -> Option<u32> {
        if depth > 24 {
            return None;
        }
        let id = self.peel_identity(id);
        if !in_stack.insert(id as u64) {
            return None;
        }
        let res = match self.defs.get(&id) {
            Some(&(Self::OP_LOAD, inst)) if inst.len() >= 4 => {
                let ptr = inst[3];
                match self.vars.get(&ptr).copied() {
                    Some(Self::SC_INPUT) => self.locations.get(&ptr).copied(),
                    Some(Self::SC_FUNCTION) => {
                        if let Some(vals) = self.untainted_fn_stores(ptr) {
                            let mut loc: Option<u32> = None;
                            let mut ok = true;
                            for &sv in vals {
                                match self.trace_input_location_rec(sv, in_stack, depth + 1) {
                                    Some(l) if loc.is_none() || loc == Some(l) => loc = Some(l),
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if ok { loc } else { None }
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            Some(&(Self::OP_PHI, inst)) if inst.len() >= 5 && (inst.len() - 3) % 2 == 0 => {
                let mut loc: Option<u32> = None;
                let mut ok = true;
                let mut i = 3usize;
                while i + 1 < inst.len() {
                    match self.trace_input_location_rec(inst[i], in_stack, depth + 1) {
                        Some(l) if loc.is_none() || loc == Some(l) => loc = Some(l),
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                    i += 2;
                }
                if ok { loc } else { None }
            }
            _ => None,
        };
        in_stack.remove(&(id as u64));
        res
    }

    /// Investigation 158: recognizes CoreAnimation's LPF unpremultiply -> no-op -> repremultiply
    /// roundtrip emitted on `fixed_frag_lpf_cpf` branch 2:
    ///   `vec4((s.rgb / NMax|FMax(s.a, eps)) * s.a, s.a)` with finite `0 < eps <= 1.0`.
    /// For every pixel with `s.a == 1.0` (`Opaque` or strictly outside an `OpaqueWithHole` hole),
    /// `max(1.0, eps) == 1.0`, so `(s.rgb / 1.0) * 1.0 == s.rgb` is a bit-for-bit IEEE-754 identity.
    /// Callers MUST set `opaque_only_sample = true` so non-opaque pixels always run the real shader.
    fn peel_opaque_repremul(&self, id: u32) -> Option<u32> {
        let id = self.peel_identity(id);
        // Step 1: `vec4(rgb_pad.rgb, s.a)` via `OpVectorShuffle(rgb_pad, s_a, [0, 1, 2, 7])`.
        let &(Self::OP_VECTOR_SHUFFLE, inst) = self.defs.get(&id)? else {
            return None;
        };
        if inst.len() != 9
            || inst[5..9] != [0, 1, 2, 7]
            || self.id_vec_len(inst[3]) != Some(4)
            || self.id_vec_len(inst[4]) != Some(4)
        {
            return None;
        }
        let s_base = self.peel_identity(inst[4]);

        // Step 2: `rgb_pad` pads vec3 `rgb_mul` to vec4 via `OpVectorShuffle(rgb_mul, _, [0, 1, 2, _])`.
        let rgb_pad = self.peel_identity(inst[3]);
        let &(Self::OP_VECTOR_SHUFFLE, pad_inst) = self.defs.get(&rgb_pad)? else {
            return None;
        };
        if pad_inst.len() != 9
            || pad_inst[5..8] != [0, 1, 2]
            || self.id_vec_len(pad_inst[3]) != Some(3)
        {
            return None;
        }

        // Step 3: `rgb_mul` is `OpFMul(unpremul_rgb, alpha_vec3)` (vec3, commutative).
        let rgb_mul = self.peel_identity(pad_inst[3]);
        let &(Self::OP_FMUL, mul_inst) = self.defs.get(&rgb_mul)? else {
            return None;
        };
        if mul_inst.len() != 5 || self.id_vec_len(rgb_mul) != Some(3) {
            return None;
        }
        let is_vec3_alpha_splat = |v: u32| -> bool {
            let v = self.peel_identity(v);
            match self.defs.get(&v) {
                Some(&(Self::OP_VECTOR_SHUFFLE, si))
                    if si.len() == 8
                        && self.id_vec_len(si[3]) == Some(4)
                        && si[5..8] == [3, 3, 3] =>
                {
                    self.peel_identity(si[3]) == s_base
                }
                Some(&(Self::OP_COMPOSITE_CONSTRUCT, ci)) if ci.len() == 6 => {
                    ci[3..6].iter().all(|&c| {
                        let c = self.peel_scalar_identity(c);
                        matches!(
                            self.defs.get(&c),
                            Some(&(Self::OP_COMPOSITE_EXTRACT, ei))
                                if ei.len() == 5
                                    && ei[4] == 3
                                    && self.peel_identity(ei[3]) == s_base
                        )
                    })
                }
                _ => false,
            }
        };
        let extract_rgb3 = |v: u32| -> Option<u32> {
            let v = self.peel_identity(v);
            let &(Self::OP_VECTOR_SHUFFLE, si) = self.defs.get(&v)? else {
                return None;
            };
            (si.len() == 8
                && self.id_vec_len(si[3]) == Some(4)
                && si[5..8] == [0, 1, 2])
            .then_some(self.peel_identity(si[3]))
        };
        let div_id = if is_vec3_alpha_splat(mul_inst[4]) {
            extract_rgb3(mul_inst[3])?
        } else if is_vec3_alpha_splat(mul_inst[3]) {
            extract_rgb3(mul_inst[4])?
        } else {
            return None;
        };

        // Step 4: `div_id` is `OpFDiv(s, vec4(clamped_a))` (vec4).
        let &(Self::OP_FDIV, div_inst) = self.defs.get(&div_id)? else {
            return None;
        };
        if div_inst.len() != 5
            || self.id_vec_len(div_id) != Some(4)
            || self.peel_identity(div_inst[3]) != s_base
        {
            return None;
        }
        let den = self.peel_identity(div_inst[4]);
        let clamped_a = match self.defs.get(&den) {
            Some(&(Self::OP_VECTOR_SHUFFLE, si))
                if si.len() == 9
                    && self.id_vec_len(si[3]) == Some(4)
                    && si[5..9] == [0, 0, 0, 0] =>
            {
                let ins = self.peel_identity(si[3]);
                let &(Self::OP_COMPOSITE_INSERT, ii) = self.defs.get(&ins)? else {
                    return None;
                };
                if ii.len() != 6 || ii[5] != 0 {
                    return None;
                }
                self.peel_scalar_identity(ii[3])
            }
            Some(&(Self::OP_COMPOSITE_CONSTRUCT, ci)) if ci.len() == 7 => {
                let c0 = self.peel_scalar_identity(ci[3]);
                if ci[4..7].iter().all(|&c| self.peel_scalar_identity(c) == c0) {
                    c0
                } else {
                    return None;
                }
            }
            _ => return None,
        };

        // Step 5: `clamped_a` is `GLSL.{NMax,FMax}(s.a, eps)` with finite `0 < eps <= 1.0`.
        let &(Self::OP_EXT_INST, ext_inst) = self.defs.get(&clamped_a)? else {
            return None;
        };
        if ext_inst.len() != 7
            || self.ext_inst_glsl != Some(ext_inst[3])
            || !matches!(ext_inst[4], Self::GLSL_NMAX | Self::GLSL_FMAX)
        {
            return None;
        }
        let is_scalar_alpha = |sid: u32| -> bool {
            let sid = self.peel_scalar_identity(sid);
            matches!(
                self.defs.get(&sid),
                Some(&(Self::OP_COMPOSITE_EXTRACT, ei))
                    if ei.len() == 5
                        && ei[4] == 3
                        && self.peel_identity(ei[3]) == s_base
            )
        };
        let is_valid_eps = |cid: u32| -> bool {
            let cid = self.peel_scalar_identity(cid);
            self.f32_consts
                .get(&cid)
                .is_some_and(|&v| v.is_finite() && v > 0.0 && v <= 1.0)
        };
        if (is_scalar_alpha(ext_inst[5]) && is_valid_eps(ext_inst[6]))
            || (is_scalar_alpha(ext_inst[6]) && is_valid_eps(ext_inst[5]))
        {
            Some(s_base)
        } else {
            None
        }
    }

    /// Returns `true` iff `id` traces strictly through identity wrappers, `OpPhi`, untainted
    /// `SC_FUNCTION` structurizer variables, or opaque-exact `(s.rgb / max(s.a, eps)) * s.a`
    /// repremultiply roundtrips directly to `OpImageSample*` / `OpImageFetch`.
    /// Sets `*used_opaque_repremul = true` if any branch relied on `peel_opaque_repremul`.
    /// Rejects swizzles (`.aaaa`), `a=1.0` inserts, premultiply, sRGB curves, and loop accumulators.
    fn trace_pure_sample(&self, id: u32, in_stack: &mut IdSet, used_opaque_repremul: &mut bool) -> bool {
        self.trace_pure_sample_rec(id, in_stack, 0, used_opaque_repremul)
    }

    fn trace_pure_sample_rec(
        &self,
        id: u32,
        in_stack: &mut IdSet,
        depth: u8,
        used_opaque_repremul: &mut bool,
    ) -> bool {
        if depth > 24 {
            return false;
        }
        let id = self.peel_identity(id);
        if !in_stack.insert(id as u64) {
            return false;
        }
        let ok = match self.defs.get(&id) {
            Some(&(
                Self::OP_IMAGE_SAMPLE_IMPLICIT_LOD
                | Self::OP_IMAGE_SAMPLE_EXPLICIT_LOD
                | Self::OP_IMAGE_FETCH,
                _,
            )) => true,
            Some(&(Self::OP_LOAD, inst)) if inst.len() >= 4 => {
                if let Some(vals) = self.untainted_fn_stores(inst[3]) {
                    vals.iter()
                        .all(|&sv| self.trace_pure_sample_rec(sv, in_stack, depth + 1, used_opaque_repremul))
                } else {
                    false
                }
            }
            Some(&(Self::OP_PHI, inst)) if inst.len() >= 5 && (inst.len() - 3) % 2 == 0 => {
                let mut i = 3usize;
                let mut all_ok = true;
                while i + 1 < inst.len() {
                    if !self.trace_pure_sample_rec(inst[i], in_stack, depth + 1, used_opaque_repremul) {
                        all_ok = false;
                        break;
                    }
                    i += 2;
                }
                all_ok
            }
            _ => {
                if let Some(s_base) = self.peel_opaque_repremul(id) {
                    let mut inner_repremul = true;
                    if self.trace_pure_sample_rec(s_base, in_stack, depth + 1, &mut inner_repremul) {
                        *used_opaque_repremul = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        in_stack.remove(&(id as u64));
        ok
    }

    /// Traces a scalar or splatted-vec4 expression (including unit-clamped `[0,1]` coverage)
    /// back to a single unmodified `Input` location.
    fn trace_splat_input_location(&self, id: u32) -> Option<u32> {
        let p = self.peel_identity(id);
        if let Some(loc) = self.trace_input_location(self.peel_unit_clamped_scalar(p)) {
            return Some(loc);
        }
        match self.defs.get(&p) {
            Some(&(Self::OP_COMPOSITE_CONSTRUCT, inst)) if inst.len() == 7 => {
                let first = self.trace_input_location(self.peel_unit_clamped_scalar(inst[3]))?;
                if inst[4..7]
                    .iter()
                    .all(|&c| self.trace_input_location(self.peel_unit_clamped_scalar(c)) == Some(first))
                {
                    Some(first)
                } else {
                    None
                }
            }
            Some(&(Self::OP_VECTOR_SHUFFLE, inst))
                if inst.len() == 9
                    && inst[5] < 8
                    && inst[6] == inst[5]
                    && inst[7] == inst[5]
                    && inst[8] == inst[5] =>
            {
                let raw_lane = inst[5];
                let (v_raw, lane) = if raw_lane < 4 {
                    (inst[3], raw_lane)
                } else {
                    (inst[4], raw_lane - 4)
                };
                let v = self.peel_identity(v_raw);
                match self.defs.get(&v) {
                    Some(&(Self::OP_COMPOSITE_INSERT, ci)) if ci.len() == 6 && ci[5] == lane => {
                        self.trace_input_location(self.peel_unit_clamped_scalar(ci[3]))
                    }
                    Some(&(Self::OP_COMPOSITE_CONSTRUCT, ci)) if (3 + lane as usize) < ci.len() => {
                        self.trace_input_location(self.peel_unit_clamped_scalar(ci[3 + lane as usize]))
                    }
                    _ if lane == 0 => self.trace_input_location(self.peel_unit_clamped_scalar(v)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Finds the unique `Output` variable store at `target_loc`, or `None` if 0 or >1 stores.
    fn unique_output_store(&self, target_loc: u32, single_output_only: bool) -> Option<u32> {
        let mut found: Option<u32> = None;
        for &(ptr, val) in &self.stores {
            if self.vars.get(&ptr).copied() != Some(Self::SC_OUTPUT) {
                continue;
            }
            let loc = self.locations.get(&ptr).copied();
            if loc == Some(target_loc) {
                if found.is_some() {
                    return None;
                }
                found = Some(val);
            } else if single_output_only {
                return None;
            }
        }
        found
    }
}

/// Inv 172 (`H1-A`): proves a Skia solid/AA-quad PSO writes either:
/// - `Output(0) = Input(color)` (2..4 attrs where extra attrs are dead in frag), or
/// - `Output(0) = Input(color) * splat(Input(cov))` (`OpVectorTimesScalar` or `OpFMul`, e.g.
///   Skia `GrQuadPerEdgeAA` 3/4-attr fills),
/// and traces both inputs unmodified through the vertex shader back to vertex `Input` locations.
fn verify_skia_solid_spirv(
    vert_words: &[u32],
    frag_words: &[u32],
    has_vbuf0_extra: bool,
) -> Result<(u32, Option<u32>), String> {
    let frag = SpirvView::parse(frag_words).ok_or_else(|| "frag spirv parse failed".to_string())?;
    if frag.has_forbidden_op || frag.label_count != 1 || frag.return_count != 1 {
        return Err(format!(
            "frag skia_solid rejected: forbidden={} labels={} returns={}",
            frag.has_forbidden_op, frag.label_count, frag.return_count
        ));
    }
    let out0 = frag
        .unique_output_store(0, true)
        .ok_or_else(|| "frag skia_solid missing unique Output Location(0) store".to_string())?;
    let (frag_color_loc, frag_cov_loc) = if let Some(col_loc) = frag.trace_input_location(out0) {
        (col_loc, None)
    } else {
        let peeled = frag.peel_identity(out0);
        match frag.defs.get(&peeled) {
            Some(&(SpirvView::OP_VECTOR_TIMES_SCALAR, inst)) if inst.len() == 5 => {
                let col_loc = frag
                    .trace_input_location(inst[3])
                    .ok_or_else(|| format!("frag VectorTimesScalar color not Input ({})", frag.describe_def(frag.peel_identity(inst[3]))))?;
                let cov_loc = frag
                    .trace_input_location(frag.peel_unit_clamped_scalar(inst[4]))
                    .ok_or_else(|| format!("frag VectorTimesScalar cov not Input ({})", frag.describe_def(frag.peel_unit_clamped_scalar(inst[4]))))?;
                (col_loc, Some(cov_loc))
            }
            Some(&(SpirvView::OP_FMUL, inst)) if inst.len() == 5 => {
                if let (Some(col_loc), Some(cov_loc)) = (
                    frag.trace_input_location(inst[3]),
                    frag.trace_splat_input_location(inst[4]),
                ) {
                    (col_loc, Some(cov_loc))
                } else if let (Some(col_loc), Some(cov_loc)) = (
                    frag.trace_input_location(inst[4]),
                    frag.trace_splat_input_location(inst[3]),
                ) {
                    (col_loc, Some(cov_loc))
                } else {
                    return Err(format!(
                        "frag skia_solid OpFMul not color*cov ({}; lhs=[{}]; rhs=[{}])",
                        frag.describe_def(peeled),
                        frag.describe_chain(frag.peel_identity(inst[3]), 6),
                        frag.describe_chain(frag.peel_identity(inst[4]), 3),
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "frag skia_solid Output(0) is neither Input nor Input*cov ({})",
                    frag.describe_def(peeled)
                ));
            }
        }
    };
    let vert = SpirvView::parse(vert_words).ok_or_else(|| "vert spirv parse failed".to_string())?;
    if vert.has_forbidden_op {
        return Err("vert skia_solid has forbidden op".into());
    }
    if has_vbuf0_extra && vert.has_nonzero_uniform_member {
        return Err("vert skia_solid reads V:Buf0 member != 0".into());
    }
    let vout_col = vert
        .unique_output_store(frag_color_loc, false)
        .ok_or_else(|| format!("vert skia_solid missing Output Location({frag_color_loc}) store"))?;
    let vert_color_loc = vert
        .trace_input_location(vout_col)
        .ok_or_else(|| format!("vert Output Location({frag_color_loc}) not unmodified Input ({})", vert.describe_def(vert.peel_identity(vout_col))))?;
    let vert_cov_loc = if let Some(cov_loc) = frag_cov_loc {
        let vout_cov = vert
            .unique_output_store(cov_loc, false)
            .ok_or_else(|| format!("vert skia_solid missing cov Output Location({cov_loc}) store"))?;
        let vc = vert
            .trace_input_location(vert.peel_scalar_identity(vout_cov))
            .ok_or_else(|| format!("vert cov Output Location({cov_loc}) not unmodified Input ({})", vert.describe_def(vert.peel_scalar_identity(vout_cov))))?;
        Some(vc)
    } else {
        None
    };
    Ok((vert_color_loc, vert_cov_loc))
}

/// Proves a specialized `fixed_vert_lpf_spc/fixed_frag_lpf_cpf` solid-color pass writes
/// `Output Location(0) = Input(color)` unmodified from vertex `Input Location(expected_color_loc)`
/// (`Half4@32` in `rp.vertex_input`).
fn verify_fixed_lpf_spirv_solid(
    vert_words: &[u32],
    frag_words: &[u32],
    expected_color_loc: u32,
) -> Result<(), String> {
    let frag = SpirvView::parse(frag_words).ok_or_else(|| "frag spirv parse failed".to_string())?;
    if frag.has_forbidden_op || frag.label_count != 1 || frag.return_count != 1 {
        return Err(format!(
            "frag solid rejected: forbidden={} labels={} returns={}",
            frag.has_forbidden_op, frag.label_count, frag.return_count
        ));
    }
    let out0 = frag
        .unique_output_store(0, true)
        .ok_or_else(|| "frag solid missing unique Output Location(0) store".to_string())?;
    let color_loc = frag
        .trace_input_location(out0)
        .ok_or_else(|| {
            let peeled = frag.peel_identity(out0);
            format!(
                "frag solid Output(0) is not an unmodified Input load ({})",
                frag.describe_def(peeled)
            )
        })?;
    let vert = SpirvView::parse(vert_words).ok_or_else(|| "vert spirv parse failed".to_string())?;
    if vert.has_forbidden_op {
        return Err("vert solid has forbidden op".into());
    }
    let vout = vert
        .unique_output_store(color_loc, false)
        .ok_or_else(|| format!("vert solid missing Output Location({color_loc}) store"))?;
    let got = vert.trace_input_location(vout);
    if got != Some(expected_color_loc) {
        return Err(format!(
            "vert Output Location({color_loc}) traced to {got:?} != attr[3] loc {expected_color_loc} ({})",
            vert.describe_def(vert.peel_identity(vout))
        ));
    }
    Ok(())
}

/// Proves a specialized `fixed_vert_lpf_spc/fixed_frag_lpf_cpf` 1-texture pass writes
/// `Output Location(0) = sample(Tex3) * in_color` (or `sample(Tex3)` alone), where `in_color`
/// comes unmodified from vertex `Input Location(color_attr_loc)` (`Half4@32` in `rp.vertex_input`)
/// and `sample(Tex3)` has zero post-sample swizzles (`.aaaa`), force-opaque (`a=1.0`), premultiply,
/// or transfer-curve ops. Returns `Ok(opaque_only_sample)` where `true` indicates a branch relied
/// on `peel_opaque_repremul` (bit-exact only for `src.a == 1.0`).
fn verify_fixed_lpf_spirv_tex1(
    vert_words: &[u32],
    frag_words: &[u32],
    color_attr_loc: Option<u32>,
) -> Result<bool, String> {
    let frag = SpirvView::parse(frag_words).ok_or_else(|| "frag spirv parse failed".to_string())?;
    if frag.has_forbidden_op || frag.return_count == 0 {
        return Err(format!(
            "frag tex1 rejected: forbidden={} returns={}",
            frag.has_forbidden_op, frag.return_count
        ));
    }
    let out0 = frag
        .unique_output_store(0, true)
        .ok_or_else(|| "frag tex1 missing unique Output Location(0) store".to_string())?;
    let peeled = frag.peel_identity(out0);
    let mut visited = IdSet::default();
    let mut opaque_only_sample = false;
    let color_loc: Option<u32> = if frag.trace_pure_sample(peeled, &mut visited, &mut opaque_only_sample) {
        None
    } else if let Some(&(SpirvView::OP_FMUL, inst)) = frag.defs.get(&peeled) {
        if inst.len() < 5 {
            return Err("frag tex1 malformed OpFMul".into());
        }
        let (a, b) = (inst[3], inst[4]);
        let mut va = IdSet::default();
        let mut vb = IdSet::default();
        let mut ra = false;
        let mut rb = false;
        if frag.trace_pure_sample(a, &mut va, &mut ra) {
            opaque_only_sample |= ra;
            Some(
                frag.trace_input_location(b)
                    .ok_or_else(|| "frag tex1 OpFMul rhs is not unmodified Input".to_string())?,
            )
        } else if frag.trace_pure_sample(b, &mut vb, &mut rb) {
            opaque_only_sample |= rb;
            Some(
                frag.trace_input_location(a)
                    .ok_or_else(|| "frag tex1 OpFMul lhs is not unmodified Input".to_string())?,
            )
        } else {
            frag.dump_fixed_lpf_branch2(frag_words, a);
            frag.dump_fixed_lpf_branch2(frag_words, b);
            return Err(format!(
                "frag tex1 OpFMul does not multiply pure sample * Input (lhs=({}) rhs=({}))",
                frag.describe_def(frag.peel_identity(a)),
                frag.describe_def(frag.peel_identity(b)),
            ));
        }
    } else if let Some(&(SpirvView::OP_COMPOSITE_CONSTRUCT, inst)) = frag.defs.get(&peeled) {
        // Component-wise `vec4(s.0*c.0, s.1*c.1, s.2*c.2, s.3*c.3)` in exact [0, 1, 2, 3] order.
        if inst.len() != 7 {
            return Err("frag tex1 CompositeConstruct is not 4-lane".into());
        }
        let mut s_base: Option<u32> = None;
        let mut c_base: Option<u32> = None;
        for lane in 0..4usize {
            let cid = frag.peel_scalar_identity(inst[3 + lane]);
            let Some(&(SpirvView::OP_FMUL, mi)) = frag.defs.get(&cid) else {
                return Err(format!("frag tex1 lane {lane} is not OpFMul"));
            };
            if mi.len() < 5 {
                return Err("frag tex1 malformed lane OpFMul".into());
            }
            let extract_lane = |id: u32| -> Option<u32> {
                let id = frag.peel_scalar_identity(id);
                let &(SpirvView::OP_COMPOSITE_EXTRACT, ei) = frag.defs.get(&id)? else {
                    return None;
                };
                (ei.len() == 5 && ei[4] == lane as u32).then_some(frag.peel_identity(ei[3]))
            };
            let (Some(ea), Some(eb)) = (extract_lane(mi[3]), extract_lane(mi[4])) else {
                return Err(format!("frag tex1 lane {lane} non-identity extract (swizzle/const)"));
            };
            let mut va = IdSet::default();
            let mut vb = IdSet::default();
            let mut ra = false;
            let mut rb = false;
            let (s_id, c_id) = if frag.trace_pure_sample(ea, &mut va, &mut ra) && frag.trace_input_location(eb).is_some() {
                opaque_only_sample |= ra;
                (ea, eb)
            } else if frag.trace_pure_sample(eb, &mut vb, &mut rb) && frag.trace_input_location(ea).is_some() {
                opaque_only_sample |= rb;
                (eb, ea)
            } else {
                return Err(format!("frag tex1 lane {lane} not pure sample * Input"));
            };
            if *s_base.get_or_insert(s_id) != s_id || *c_base.get_or_insert(c_id) != c_id {
                return Err(format!("frag tex1 lane {lane} inconsistent sample/color base"));
            }
        }
        Some(
            frag.trace_input_location(c_base.unwrap())
                .ok_or_else(|| "frag tex1 color base not Input".to_string())?,
        )
    } else {
        frag.dump_fixed_lpf_branch2(frag_words, peeled);
        return Err(format!(
            "frag tex1 Output(0) is neither pure sample nor sample*Input ({})",
            frag.describe_def(peeled)
        ));
    };
    if let Some(cloc) = color_loc {
        let expected_color_loc = color_attr_loc
            .ok_or_else(|| "missing Vulkan vertex attribute for tex1 attr[3] (Half4@32)".to_string())?;
        let vert = SpirvView::parse(vert_words).ok_or_else(|| "vert spirv parse failed".to_string())?;
        if vert.has_forbidden_op {
            return Err("vert tex1 has forbidden op".into());
        }
        let vout = vert
            .unique_output_store(cloc, false)
            .ok_or_else(|| format!("vert tex1 missing Output Location({cloc}) store"))?;
        let got = vert.trace_input_location(vout);
        if got != Some(expected_color_loc) {
            return Err(format!(
                "vert Output Location({cloc}) traced to {got:?} != attr[3] loc {expected_color_loc} ({})",
                vert.describe_def(vert.peel_identity(vout))
            ));
        }
    }
    Ok(opaque_only_sample)
}

/// Investigation 147: classifies and mathematically verifies QuartzCore
/// `fixed_vert_lpf_spc/fixed_frag_lpf_cpf` PSOs at `rps_new` via live `PipelineInterface` +
/// post-DCE SPIR-V 1.5 SSA dataflow proof. Returns `(QuadFastKind, frag_buf2_used, opaque_only_sample)`.
fn verify_fixed_lpf_quad_rps(
    desc: &RenderPipelineDescriptor,
    compiled: Result<&metal2vulkan::pipeline::RenderPipeline, &str>,
    blend: RpsBlendKind,
) -> Result<(QuadFastKind, bool, bool), String> {
    if !matches!(blend, RpsBlendKind::OpaqueOverwrite | RpsBlendKind::PremulSrcOver) {
        return Err(format!("unsupported blend {blend:?}"));
    }
    let Some(vd) = &desc.vertex_descriptor else {
        return Err("missing vertex_descriptor".into());
    };
    let Some(l1) = vd.layouts.get(&1) else {
        return Err("missing layout[1]".into());
    };
    if l1.stride != Some(48) || l1.step_function != VertexStepFunction::PerVertex || l1.step_rate != 1 {
        return Err(format!("invalid layout[1]: stride={:?} step={:?} rate={}", l1.stride, l1.step_function, l1.step_rate));
    }
    let check_attr = |idx: u32, fmt: VertexFormat, off: u32| -> Result<(), String> {
        let Some(a) = vd.attributes.get(&idx) else {
            return Err(format!("missing attr[{idx}]"));
        };
        if a.format != fmt || a.offset != off || a.buffer_index != 1 {
            return Err(format!("attr[{idx}]={:?}@{}/buf{}", a.format, a.offset, a.buffer_index));
        }
        Ok(())
    };
    check_attr(0, VertexFormat::Float4, 0)?;
    check_attr(3, VertexFormat::Half4, 32)?;

    let rp = compiled.map_err(|e| format!("compile_render_pipeline failed: {e}"))?;
    let iface = &rp.interface;
    if iface.reads_unbound_resources
        || iface.writes_unbound_resources
        || iface.writes_memory
        || !iface.texture_writing_stages.is_empty()
        || iface.reaches_unbound_handles
        || iface.handle_image_writes
        || iface.unbound_storage_textures
        || iface.reaches_command_buffers
    {
        return Err("unsafe live interface".into());
    }
    if rp.stages.len() != 2
        || rp.stages[0].stage != metal2vulkan::vk::ShaderStage::VERTEX
        || rp.stages[1].stage != metal2vulkan::vk::ShaderStage::FRAGMENT
    {
        return Err("non-standard render stages".into());
    }
    let (vstage, fstage) = (&rp.stages[0], &rp.stages[1]);
    if !rp.vertex_input.pulled.is_empty() {
        return Err("pulled vertex attributes present".into());
    }
    let Some(b1) = rp.vertex_input.bindings.iter().find(|b| b.buffer_index == 1) else {
        return Err("missing Vulkan vertex binding for buf 1".into());
    };
    let color_attr_loc = rp
        .vertex_input
        .attributes
        .iter()
        .find(|a| {
            a.binding == b1.binding
                && a.offset == 32
                && a.format == metal2vulkan::vk::Format::R16G16B16A16_SFLOAT
        })
        .map(|a| a.location);
    if !fstage.rounded_colors.is_empty() {
        return Err("rounded_colors present".into());
    }

    let mut has_vbuf2 = false;
    let mut has_vbuf3_16 = false;
    let mut has_fbuf2_4 = false;
    let mut has_ftex3 = false;
    let mut has_fsam0 = false;
    let mut frag_slot_count = 0usize;
    for (slot, si) in &iface.slots {
        match (slot.stage, slot.class, slot.index) {
            (Stage::Vertex, SlotClass::Buffer, 1) => {}
            (Stage::Vertex, SlotClass::Buffer, 2) => {
                let SlotInterface::Buffer(bs) = si else { return Err("V:Buf2 not buffer".into()); };
                if !matches!(bs.window, Window::Bounded { start: 0, len: 64 }) || bs.access.write {
                    return Err(format!("V:Buf2 window={:?}", bs.window));
                }
                has_vbuf2 = true;
            }
            (Stage::Vertex, SlotClass::Buffer, 3) => {
                let SlotInterface::Buffer(bs) = si else { return Err("V:Buf3 not buffer".into()); };
                if !matches!(bs.window, Window::Bounded { start: 0, len: 16 | 32 }) || bs.access.write {
                    return Err(format!("V:Buf3 window={:?}", bs.window));
                }
                has_vbuf3_16 = true;
            }
            (Stage::Fragment, SlotClass::Buffer, 2) => {
                let SlotInterface::Buffer(bs) = si else { return Err("F:Buf2 not buffer".into()); };
                if !matches!(bs.window, Window::Bounded { start: 0, len: 4 }) || bs.access.write {
                    return Err(format!("F:Buf2 window={:?}", bs.window));
                }
                has_fbuf2_4 = true;
                frag_slot_count += 1;
            }
            (Stage::Fragment, SlotClass::Texture, 3) => {
                let SlotInterface::Texture(ts) = si else { return Err("F:Tex3 not texture".into()); };
                if ts.texture_type != TextureType::Type2D
                    || ts.depth_compare
                    || ts.storage
                    || !ts.access.sample
                    || ts.access.read
                    || ts.access.write
                {
                    return Err(format!("F:Tex3 unsupported {ts:?}"));
                }
                has_ftex3 = true;
                frag_slot_count += 1;
            }
            (Stage::Fragment, SlotClass::Sampler, 0) => {
                has_fsam0 = true;
                frag_slot_count += 1;
            }
            _ => return Err(format!("unexpected live slot {slot:?}")),
        }
    }
    if !has_vbuf2 {
        return Err("missing V:Buf2(0..64)".into());
    }
    if frag_slot_count == 0 && !has_vbuf3_16 {
        if blend != RpsBlendKind::OpaqueOverwrite {
            return Err("solid non-opaque".into());
        }
        let expected_color_loc = color_attr_loc
            .ok_or_else(|| "missing Vulkan vertex attribute for solid attr[3] (Half4@32)".to_string())?;
        verify_fixed_lpf_spirv_solid(&vstage.spirv, &fstage.spirv, expected_color_loc)?;
        return Ok((QuadFastKind::VfxXc, false, false));
    }
    if frag_slot_count == 3 && has_vbuf3_16 && has_fbuf2_4 && has_ftex3 && has_fsam0 {
        check_attr(1, VertexFormat::Float2, 16)?;
        let opaque_only_sample = verify_fixed_lpf_spirv_tex1(&vstage.spirv, &fstage.spirv, color_attr_loc)?;
        return Ok((QuadFastKind::TimgXcIsrc, true, opaque_only_sample));
    }
    Err(format!(
        "slot mismatch: frag_slots={frag_slot_count} v3={has_vbuf3_16} f2={has_fbuf2_4} t3={has_ftex3} s0={has_fsam0}"
    ))
}

/// Static shader reflection + compiler-proven live `PipelineInterface` guard executed once at
/// `rps_new` for QuartzCore `Vfx/Xc` and `VfxU10/TimgXc_Isrc` pipelines. Returns
/// `(frag_buf1_check, frag_buf2_used)` from the post-lowering live slot table.
fn verify_quad_rps_reflection(
    kind: QuadFastKind,
    desc: &RenderPipelineDescriptor,
    compiled: Result<&metal2vulkan::pipeline::RenderPipeline, &str>,
) -> Result<(QuadFragBufCheck, bool), String> {
    if let Some(vd) = &desc.vertex_descriptor {
        if let Some(l1) = vd.layouts.get(&1) {
            if l1.stride != Some(48) {
                return Err(format!("vertex layout 1 stride={:?} != Some(48)", l1.stride));
            }
        }
    }
    let refl = desc
        .reflection(&Budget::default())
        .map_err(|e| format!("reflection failed: {e}"))?;
    for b in refl.vertex_bindings().iter().filter(|b| b.is_used()) {
        if b.binding_type() != BindingType::Buffer {
            return Err(format!("unexpected used vertex binding {:?}[{}]", b.binding_type(), b.index()));
        }
        let ok = match kind {
            QuadFastKind::VfxXc => matches!(b.index(), 1 | 2),
            QuadFastKind::TimgXcIsrc => matches!(b.index(), 1 | 2 | 3),
            QuadFastKind::None => false,
        };
        if !ok {
            return Err(format!("unexpected used vertex buffer index {}", b.index()));
        }
    }
    match kind {
        QuadFastKind::VfxXc => {
            for b in refl.fragment_bindings().iter().filter(|b| b.is_used()) {
                match (b.binding_type(), b.index()) {
                    (BindingType::Buffer, 1) => verify_ca_uniforms_binding(b)?,
                    (ty, idx) => {
                        return Err(format!(
                            "unexpected used fragment binding {ty:?}[{idx}] (frag_bindings: {})",
                            format_reflection_bindings(refl.fragment_bindings()),
                        ));
                    }
                }
            }
        }
        QuadFastKind::TimgXcIsrc => {
            let mut saw_tex3 = false;
            for b in refl.fragment_bindings().iter().filter(|b| b.is_used()) {
                match (b.binding_type(), b.index()) {
                    (BindingType::Texture, 3) => saw_tex3 = true,
                    (BindingType::Sampler, 0) => {}
                    (BindingType::Buffer, 1) => verify_ca_uniforms_binding(b)?,
                    (BindingType::Buffer, 2) => {
                        let Some(bb) = b.buffer() else {
                            return Err("fragment Buffer[2] missing buffer reflection".into());
                        };
                        if b.name() != "lod_bias"
                            || bb.buffer_data_size() != 4
                            || bb.buffer_data_type() != DataType::Float
                        {
                            return Err(format!(
                                "unexpected fragment Buffer[2] name={:?} size={} type={:?}",
                                b.name(),
                                bb.buffer_data_size(),
                                bb.buffer_data_type()
                            ));
                        }
                    }
                    (ty, idx) => {
                        return Err(format!(
                            "unexpected used fragment binding {ty:?}[{idx}] (frag_bindings: {})",
                            format_reflection_bindings(refl.fragment_bindings()),
                        ));
                    }
                }
            }
            if !saw_tex3 {
                return Err("missing used fragment texture[3]".into());
            }
        }
        QuadFastKind::None => return Err("QuadFastKind::None".into()),
    }

    // Compile once to obtain the post-lowering compiler-proven live slot table and byte windows.
    let rp = compiled.map_err(|e| format!("compile_render_pipeline failed: {e}"))?;
    let iface = &rp.interface;
    if iface.reads_unbound_resources
        || iface.writes_unbound_resources
        || !iface.texture_writing_stages.is_empty()
        || iface.writes_memory
    {
        return Err(format!(
            "unsafe live interface: reads_unbound={} writes_unbound={} tex_writes={:?} writes_mem={}",
            iface.reads_unbound_resources,
            iface.writes_unbound_resources,
            iface.texture_writing_stages,
            iface.writes_memory
        ));
    }
    for slot in iface.slots.keys() {
        let allowed = match (kind, slot.stage, slot.class, slot.index) {
            (QuadFastKind::VfxXc, Stage::Vertex, SlotClass::Buffer, 1 | 2) => true,
            (QuadFastKind::VfxXc, Stage::Fragment, SlotClass::Buffer, 1) => true,
            (QuadFastKind::TimgXcIsrc, Stage::Vertex, SlotClass::Buffer, 1 | 2 | 3) => true,
            (QuadFastKind::TimgXcIsrc, Stage::Fragment, SlotClass::Buffer, 1 | 2) => true,
            (QuadFastKind::TimgXcIsrc, Stage::Fragment, SlotClass::Texture, 3) => true,
            (QuadFastKind::TimgXcIsrc, Stage::Fragment, SlotClass::Sampler, 0) => true,
            _ => false,
        };
        if !allowed {
            return Err(format!("unexpected live slot {slot:?}"));
        }
    }
    let frag_buf1 = match iface.slots.get(&SlotRef {
        stage: Stage::Fragment,
        class: SlotClass::Buffer,
        index: 1,
    }) {
        None => QuadFragBufCheck::Unused,
        Some(SlotInterface::Buffer(bs)) => match bs.window {
            Window::Bounded { len: 0, .. } => QuadFragBufCheck::Unused,
            Window::Bounded { start, len } if start >= 0 => match (start as u64).checked_add(len) {
                Some(end) if end <= u32::MAX as u64 => QuadFragBufCheck::Window(start as u32, end as u32),
                _ => QuadFragBufCheck::Whole,
            },
            _ => QuadFragBufCheck::Whole,
        },
        Some(other) => return Err(format!("unexpected frag Buffer[1] slot interface {other:?}")),
    };
    let frag_buf2_used = iface.slots.contains_key(&SlotRef {
        stage: Stage::Fragment,
        class: SlotClass::Buffer,
        index: 2,
    });
    Ok((frag_buf1, frag_buf2_used))
}

/// Converts an IEEE-754 binary16 (`half`) bit pattern to `f32`.
#[inline]
fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) as u32) << 31;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let mant = (bits & 0x3ff) as u32;
    if exp == 0 {
        if mant == 0 {
            f32::from_bits(sign)
        } else {
            let mut m = mant;
            let mut e: u32 = 127 - 14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            f32::from_bits(sign | (e << 23) | ((m & 0x3ff) << 13))
        }
    } else if exp == 31 {
        f32::from_bits(sign | 0x7f80_0000 | (mant << 13))
    } else {
        f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13))
    }
}

/// One decoded 48-byte QuartzCore quad vertex (`pos.xyzw` @ 0..16, `uv0.xy` @ 16..24, `half4` @ 32..40).
#[derive(Clone, Copy, Debug)]
struct QuadVert {
    pos: [f32; 4],
    uv0: [f32; 2],
    color_u32: [u32; 2],
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_f32_le(b: &[u8], off: usize) -> f32 {
    f32::from_bits(read_u32_le(b, off))
}

/// Decodes a 6-index 2-triangle quad from `vb` (48-byte stride) and `ib`, returning the 4 distinct
/// vertices `[a, b, c, d]` where `(a, c)` is the shared diagonal.
fn decode_quad_verts(vb: &[u8], ib: &[u8], index_type: IndexType) -> Option<[QuadVert; 4]> {
    let idx: [u32; 6] = match index_type {
        IndexType::UInt16 => {
            if ib.len() < 12 {
                return None;
            }
            let mut out = [0u32; 6];
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = u16::from_le_bytes([ib[i * 2], ib[i * 2 + 1]]) as u32;
            }
            out
        }
        IndexType::UInt32 => {
            if ib.len() < 24 {
                return None;
            }
            let mut out = [0u32; 6];
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = read_u32_le(ib, i * 4);
            }
            out
        }
    };
    // Accept standard 2-triangle quad index layouts `[a,b,c, c,d,a]` or `[a,b,c, a,c,d]`, both
    // sharing diagonal `(a, c)` and opposite corners `(b, d)`.
    let quad = if idx[0] == idx[5] && idx[2] == idx[3] {
        [idx[0], idx[1], idx[2], idx[4]]
    } else if idx[0] == idx[3] && idx[2] == idx[4] {
        [idx[0], idx[1], idx[2], idx[5]]
    } else {
        return None;
    };
    if quad[0] == quad[1]
        || quad[0] == quad[2]
        || quad[0] == quad[3]
        || quad[1] == quad[2]
        || quad[1] == quad[3]
        || quad[2] == quad[3]
    {
        return None;
    }
    let mut verts = [QuadVert { pos: [0.0; 4], uv0: [0.0; 2], color_u32: [0; 2] }; 4];
    for (i, &vi) in quad.iter().enumerate() {
        let off = (vi as usize).checked_mul(48)?;
        if off.checked_add(48)? > vb.len() {
            return None;
        }
        verts[i] = QuadVert {
            pos: [
                read_f32_le(vb, off),
                read_f32_le(vb, off + 4),
                read_f32_le(vb, off + 8),
                read_f32_le(vb, off + 12),
            ],
            uv0: [read_f32_le(vb, off + 16), read_f32_le(vb, off + 20)],
            color_u32: [read_u32_le(vb, off + 32), read_u32_le(vb, off + 36)],
        };
    }
    Some(verts)
}

/// Decodes a pure 2D orthographic column-major 4x4 matrix from `s0[2]`, returning
/// `(m0, m5, m10, m12, m13, m14)`.
fn decode_ortho_matrix(mat_bytes: &[u8]) -> Option<[f64; 6]> {
    if mat_bytes.len() < 64 {
        return None;
    }
    let mut m = [0.0f32; 16];
    for (i, slot) in m.iter_mut().enumerate() {
        let v = read_f32_le(mat_bytes, i * 4);
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    if m[1] != 0.0
        || m[2] != 0.0
        || m[3] != 0.0
        || m[4] != 0.0
        || m[6] != 0.0
        || m[7] != 0.0
        || m[8] != 0.0
        || m[9] != 0.0
        || m[11] != 0.0
        || m[15] != 1.0
        || m[0] == 0.0
        || m[5] == 0.0
    {
        return None;
    }
    Some([m[0] as f64, m[5] as f64, m[10] as f64, m[12] as f64, m[13] as f64, m[14] as f64])
}

const QUAD_PIXEL_EPS: f64 = 1e-2;
const IDENTITY_HALF4: [u32; 2] = [0x3c00_3c00, 0x3c00_3c00];

/// Transforms 4 quad vertices through pure 2D ortho matrix `m` and viewport `vp`, verifying that
/// they form a non-degenerate axis-aligned rectangle `[x0, x1] x [y0, y1]` partitioned by diagonal
/// `(0, 2)` and within `z_ndc in [0, 1]`. Returns `(pixels, [x0, y0, x1, y1])`.
fn transform_quad_pixels(verts: &[QuadVert; 4], m: [f64; 6], vp: Viewport) -> Option<([(f64, f64); 4], [f64; 4])> {
    if !vp.origin_x.is_finite()
        || !vp.origin_y.is_finite()
        || !vp.width.is_finite()
        || !vp.height.is_finite()
        || vp.width <= 0.0
        || vp.height <= 0.0
    {
        return None;
    }
    let mut pts = [(0.0f64, 0.0f64); 4];
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for (i, v) in verts.iter().enumerate() {
        if v.pos[3] != 1.0 || !v.pos[0].is_finite() || !v.pos[1].is_finite() || !v.pos[2].is_finite() {
            return None;
        }
        let z_ndc = m[2] * (v.pos[2] as f64) + m[5];
        if !(-1e-4..=1.0 + 1e-4).contains(&z_ndc) {
            return None;
        }
        let ndc_x = m[0] * (v.pos[0] as f64) + m[3];
        let ndc_y = m[1] * (v.pos[1] as f64) + m[4];
        let px = vp.origin_x + (ndc_x * 0.5 + 0.5) * vp.width;
        let py = vp.origin_y + (0.5 - ndc_y * 0.5) * vp.height;
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        pts[i] = (px, py);
        min_x = min_x.min(px);
        max_x = max_x.max(px);
        min_y = min_y.min(py);
        max_y = max_y.max(py);
    }
    if max_x - min_x < 0.5 || max_y - min_y < 0.5 {
        return None;
    }
    // Every vertex must sit on one of the 4 exact corners of `[min_x, max_x] x [min_y, max_y]`,
    // and opposite diagonal pairs `(0, 2)` and `(1, 3)` must span both axes so the two triangles
    // cover the full rectangle without folding over each other.
    let mut corner_mask = 0u8;
    for &(px, py) in &pts {
        let on_left = (px - min_x).abs() <= QUAD_PIXEL_EPS;
        let on_right = (px - max_x).abs() <= QUAD_PIXEL_EPS;
        let on_top = (py - min_y).abs() <= QUAD_PIXEL_EPS;
        let on_bot = (py - max_y).abs() <= QUAD_PIXEL_EPS;
        let bit = match (on_left, on_right, on_top, on_bot) {
            (true, false, true, false) => 1u8,
            (false, true, true, false) => 2u8,
            (false, true, false, true) => 4u8,
            (true, false, false, true) => 8u8,
            _ => return None,
        };
        corner_mask |= bit;
    }
    if corner_mask != 0b1111 {
        return None;
    }
    if (pts[0].0 - pts[2].0).abs() <= QUAD_PIXEL_EPS
        || (pts[0].1 - pts[2].1).abs() <= QUAD_PIXEL_EPS
        || (pts[1].0 - pts[3].0).abs() <= QUAD_PIXEL_EPS
        || (pts[1].1 - pts[3].1).abs() <= QUAD_PIXEL_EPS
    {
        return None;
    }
    Some((pts, [min_x, min_y, max_x, max_y]))
}

/// Decodes a full-target opaque `Vfx/Xc` draw into an equivalent `ClearColor`, or `None` if any
/// geometric, scissor, or color condition is not satisfied.
#[allow(clippy::too_many_arguments)]
fn decode_fullscreen_clear_quad(
    vb: &[u8],
    ib: &[u8],
    index_type: IndexType,
    mat_bytes: &[u8],
    vp: Viewport,
    scissor: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
) -> Option<ClearColor> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    if let Some((sx0, sy0, sx1, sy1)) = scissor {
        if sx0 != 0 || sy0 != 0 || sx1 < dst_w || sy1 < dst_h {
            return None;
        }
    }
    let verts = decode_quad_verts(vb, ib, index_type)?;
    let c0 = verts[0].color_u32;
    if verts[1].color_u32 != c0 || verts[2].color_u32 != c0 || verts[3].color_u32 != c0 {
        return None;
    }
    let m = decode_ortho_matrix(mat_bytes)?;
    let (_pts, [x0, y0, x1, y1]) = transform_quad_pixels(&verts, m, vp)?;
    if x0 > QUAD_PIXEL_EPS
        || y0 > QUAD_PIXEL_EPS
        || x1 < dst_w as f64 - QUAD_PIXEL_EPS
        || y1 < dst_h as f64 - QUAD_PIXEL_EPS
    {
        return None;
    }
    let r = f16_to_f32((c0[0] & 0xffff) as u16);
    let g = f16_to_f32((c0[0] >> 16) as u16);
    let b = f16_to_f32((c0[1] & 0xffff) as u16);
    let a = f16_to_f32((c0[1] >> 16) as u16);
    if !r.is_finite() || !g.is_finite() || !b.is_finite() || !a.is_finite() {
        return None;
    }
    Some(ClearColor::new(
        (r as f64).clamp(0.0, 1.0),
        (g as f64).clamp(0.0, 1.0),
        (b as f64).clamp(0.0, 1.0),
        (a as f64).clamp(0.0, 1.0),
    ))
}

/// Decodes a 1:1 non-scaled, non-flipped, untinted `VfxU10/TimgXc_Isrc` quad into exact integer
/// `(src_origin, dst_origin, extent, is_full_target)` parameters for `copy_from_texture`.
#[allow(clippy::too_many_arguments)]
fn decode_1to1_blit_quad(
    vb: &[u8],
    ib: &[u8],
    index_type: IndexType,
    mat_bytes: &[u8],
    uv_scale_bytes: &[u8],
    require_float4_zero_offset: bool,
    vp: Viewport,
    scissor: Option<(u32, u32, u32, u32)>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    min_pixels: u64,
) -> Option<([u32; 3], [u32; 3], [u32; 3], bool)> {
    let min_uv_bytes = if require_float4_zero_offset { 16 } else { 8 };
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || uv_scale_bytes.len() < min_uv_bytes {
        return None;
    }
    let uv_sx = read_f32_le(uv_scale_bytes, 0) as f64;
    let uv_sy = read_f32_le(uv_scale_bytes, 4) as f64;
    if !uv_sx.is_finite() || !uv_sy.is_finite() || uv_sx <= 0.0 || uv_sy <= 0.0 {
        return None;
    }
    if require_float4_zero_offset {
        let uv_ox = read_f32_le(uv_scale_bytes, 8);
        let uv_oy = read_f32_le(uv_scale_bytes, 12);
        if uv_ox != 0.0 || uv_oy != 0.0 {
            return None;
        }
    }
    let verts = decode_quad_verts(vb, ib, index_type)?;
    // `TimgXc_Isrc` multiplies sampled color by vertex `half4`; require exact identity white
    // `(1, 1, 1, 1)` on all 4 corners (rejects Dynamic Island black pill & AA-feathered edges).
    if verts.iter().any(|v| v.color_u32 != IDENTITY_HALF4) {
        return None;
    }
    let m = decode_ortho_matrix(mat_bytes)?;
    let (pts, [x0, y0, x1, y1]) = transform_quad_pixels(&verts, m, vp)?;
    let (rx0, ry0, rx1, ry1) = (x0.round(), y0.round(), x1.round(), y1.round());
    if (x0 - rx0).abs() > QUAD_PIXEL_EPS
        || (y0 - ry0).abs() > QUAD_PIXEL_EPS
        || (x1 - rx1).abs() > QUAD_PIXEL_EPS
        || (y1 - ry1).abs() > QUAD_PIXEL_EPS
    {
        return None;
    }
    // Verify exact 1:1 non-flipped, non-scaled integer texel translation `tx = px + dx, ty = py + dy`.
    let mut dx_ref: Option<f64> = None;
    let mut dy_ref: Option<f64> = None;
    for (i, v) in verts.iter().enumerate() {
        if !v.uv0[0].is_finite() || !v.uv0[1].is_finite() {
            return None;
        }
        let tx = (v.uv0[0] as f64) * uv_sx * (src_w as f64);
        let ty = (v.uv0[1] as f64) * uv_sy * (src_h as f64);
        let dx = tx - pts[i].0;
        let dy = ty - pts[i].1;
        match (dx_ref, dy_ref) {
            (None, None) => {
                dx_ref = Some(dx);
                dy_ref = Some(dy);
            }
            (Some(dx0), Some(dy0)) => {
                if (dx - dx0).abs() > QUAD_PIXEL_EPS || (dy - dy0).abs() > QUAD_PIXEL_EPS {
                    return None;
                }
            }
            _ => unreachable!(),
        }
    }
    let (dx, dy) = (dx_ref?, dy_ref?);
    let (rdx, rdy) = (dx.round(), dy.round());
    if (dx - rdx).abs() > QUAD_PIXEL_EPS || (dy - rdy).abs() > QUAD_PIXEL_EPS {
        return None;
    }
    // Clip destination rectangle to attachment bounds and active scissor.
    let (clip_x0, clip_y0, clip_x1, clip_y1) = match scissor {
        Some((sx0, sy0, sx1, sy1)) => (
            sx0.min(dst_w) as i64,
            sy0.min(dst_h) as i64,
            sx1.min(dst_w) as i64,
            sy1.min(dst_h) as i64,
        ),
        None => (0i64, 0i64, dst_w as i64, dst_h as i64),
    };
    let cx0 = (rx0 as i64).max(clip_x0);
    let cy0 = (ry0 as i64).max(clip_y0);
    let cx1 = (rx1 as i64).min(clip_x1);
    let cy1 = (ry1 as i64).min(clip_y1);
    if cx0 >= cx1 || cy0 >= cy1 {
        return None;
    }
    let copy_w = (cx1 - cx0) as u64;
    let copy_h = (cy1 - cy0) as u64;
    if copy_w.saturating_mul(copy_h) < min_pixels {
        return None;
    }
    let src_x0 = cx0 + (rdx as i64);
    let src_y0 = cy0 + (rdy as i64);
    let src_x1 = src_x0 + (copy_w as i64);
    let src_y1 = src_y0 + (copy_h as i64);
    if src_x0 < 0 || src_y0 < 0 || src_x1 > src_w as i64 || src_y1 > src_h as i64 {
        return None;
    }
    let is_full_target = cx0 == 0 && cy0 == 0 && cx1 == dst_w as i64 && cy1 == dst_h as i64;
    Some((
        [src_x0 as u32, src_y0 as u32, 0],
        [cx0 as u32, cy0 as u32, 0],
        [copy_w as u32, copy_h as u32, 1],
        is_full_target,
    ))
}

/// Computes a conservative screen-space pixel bounding box `[x0, y0, x1, y1]` (clipped to
/// `[0..dst_w, 0..dst_h]` and optional `scissor`) for a verified QuartzCore `Vfx`/`VfxU10` draw
/// (`Buffer[1]` stride-48 vertices with `float4 pos` at offset 0, `Buffer[2]` column-major 4x4
/// matrix). Returns `None` if any vertex has non-unit `w`, `w_clip <= 1e-6`, out-of-bounds buffer,
/// or non-finite coordinate.
#[allow(clippy::too_many_arguments)]
fn decode_vfx_draw_dst_rect(
    vb: &[u8],
    ib: Option<(&[u8], IndexType)>,
    first_vertex: u32,
    count: u32,
    mat_bytes: &[u8],
    vp: Viewport,
    scissor: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    if count == 0
        || count > 1024
        || dst_w == 0
        || dst_h == 0
        || mat_bytes.len() < 64
        || !vp.origin_x.is_finite()
        || !vp.origin_y.is_finite()
        || !vp.width.is_finite()
        || !vp.height.is_finite()
        || vp.width <= 0.0
        || vp.height <= 0.0
    {
        return None;
    }
    let mut m = [0.0f64; 16];
    for (i, slot) in m.iter_mut().enumerate() {
        let v = read_f32_le(mat_bytes, i * 4) as f64;
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for i in 0..count {
        let vi = match ib {
            Some((ib_bytes, IndexType::UInt16)) => {
                let off = (i as usize) * 2;
                if off + 2 > ib_bytes.len() {
                    return None;
                }
                u16::from_le_bytes([ib_bytes[off], ib_bytes[off + 1]]) as usize
            }
            Some((ib_bytes, IndexType::UInt32)) => {
                let off = (i as usize) * 4;
                if off + 4 > ib_bytes.len() {
                    return None;
                }
                u32::from_le_bytes([
                    ib_bytes[off],
                    ib_bytes[off + 1],
                    ib_bytes[off + 2],
                    ib_bytes[off + 3],
                ]) as usize
            }
            None => (first_vertex as usize).checked_add(i as usize)?,
        };
        let off = vi.checked_mul(48)?;
        if off.checked_add(16)? > vb.len() {
            return None;
        }
        let x = read_f32_le(vb, off) as f64;
        let y = read_f32_le(vb, off + 4) as f64;
        let z = read_f32_le(vb, off + 8) as f64;
        let w = read_f32_le(vb, off + 12) as f64;
        if !x.is_finite() || !y.is_finite() || !z.is_finite() || w != 1.0 {
            return None;
        }
        let cx = m[0] * x + m[4] * y + m[8] * z + m[12];
        let cy = m[1] * x + m[5] * y + m[9] * z + m[13];
        let cw = m[3] * x + m[7] * y + m[11] * z + m[15];
        if !cx.is_finite() || !cy.is_finite() || !cw.is_finite() || cw <= 1e-6 {
            return None;
        }
        let px = vp.origin_x + ((cx / cw) * 0.5 + 0.5) * vp.width;
        let py = vp.origin_y + (0.5 - (cy / cw) * 0.5) * vp.height;
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        min_x = min_x.min(px);
        max_x = max_x.max(px);
        min_y = min_y.min(py);
        max_y = max_y.max(py);
    }
    let (clip_x0, clip_y0, clip_x1, clip_y1) = match scissor {
        Some((sx0, sy0, sx1, sy1)) => (
            sx0.min(dst_w) as i64,
            sy0.min(dst_h) as i64,
            sx1.min(dst_w) as i64,
            sy1.min(dst_h) as i64,
        ),
        None => (0i64, 0i64, dst_w as i64, dst_h as i64),
    };
    // 1-pixel conservative safety pad covers tie-breaking / subpixel AA edge rasterisation.
    let x0 = ((min_x.floor() - 1.0) as i64).clamp(clip_x0, clip_x1);
    let y0 = ((min_y.floor() - 1.0) as i64).clamp(clip_y0, clip_y1);
    let x1 = ((max_x.ceil() + 1.0) as i64).clamp(clip_x0, clip_x1);
    let y1 = ((max_y.ceil() + 1.0) as i64).clamp(clip_y0, clip_y1);
    Some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
}

#[inline]
fn is_draw_cmd(kind: u32) -> bool {
    matches!(
        kind,
        C_RE_DRAW | C_RE_DRAW_INDEXED | C_RE_DRAW_INDIRECT | C_RE_DRAW_INDEXED_INDIRECT
    )
}

/// Scans forward from `cmds[pass_idx]` (`C_RENDER_PASS`) and returns `Some(end_idx)` iff a matching
/// `C_RE_END` closes the pass with only render-encoder commands in between.
fn find_render_pass_end(cmds: &[(u32, &[u8])], pass_idx: usize) -> Option<usize> {
    let mut j = pass_idx + 1;
    while j < cmds.len() {
        let kind = cmds[j].0;
        if kind == C_RE_END {
            return Some(j);
        }
        if !(C_RE_PIPELINE..=C_RE_LAST).contains(&kind) {
            return None;
        }
        j += 1;
    }
    None
}

#[inline]
fn has_remaining_draws(cmds: &[(u32, &[u8])], start: usize, end_idx: usize) -> bool {
    cmds[start..end_idx].iter().any(|&(k, _)| is_draw_cmd(k))
}

/// Vertex-stage buffer slot tracked during a Stage B quad-eligible render pass.
#[derive(Clone, Copy, Default)]
enum BufSlot<'a> {
    #[default]
    None,
    Buf(u64, u64),
    Bytes(&'a [u8]),
}

/// Lightweight per-pass render state tracked for Stage B `Vfx/Xc` clear-fold and
/// `VfxU10/TimgXc_Isrc` 1:1 blit bypass without heap allocation.
#[derive(Clone, Copy, Default)]
struct PassQuadState<'a> {
    rps_id: u64,
    rps_failed: bool,
    viewport: Option<Viewport>,
    multi_viewport: bool,
    scissor: Option<(u32, u32, u32, u32)>,
    multi_scissor: bool,
    cull: u32,
    fill: u32,
    dss: u64,
    s1_tex3: u64,
    s0_bufs: [BufSlot<'a>; 4],
    s1_buf1: BufSlot<'a>,
    s1_buf2: BufSlot<'a>,
}

struct QuadBlitPlan {
    src_id: u64,
    src_origin: [u32; 3],
    dst_origin: [u32; 3],
    extent: [u32; 3],
    is_full_target: bool,
    src_alpha: TexAlphaState,
    hole_dst: Option<(u32, u32, u32, u32)>,
    /// True iff this draw is a `NonOpaque` `PremulSrcOver` quad eligible ONLY for direct CPU SIMD
    /// blending on quiescent in-place linear `BrokerPlane`s (never Vulkan `copy_from_texture`).
    cpu_premul_only: bool,
    /// True iff the PSO's fragment shader is bit-exact identity ONLY for `src.a == 1.0` pixels
    /// (`peel_opaque_repremul`), so any `hole_dst` MUST execute the real Vulkan shader (never CPU
    /// premul) and `NonOpaque` draws are never bypassed.
    opaque_only_sample: bool,
    /// True iff `meta.blend == RpsBlendKind::PremulSrcOver` (preserves `prior_pass_alpha == Opaque`
    /// across a scissored `hole_dst` draw; `OpaqueOverwrite` can replace `dst.a` with `src.a < 1.0`).
    preserves_prior_opaque: bool,
}

fn cpu_premul_format_supported(pf: PixelFormat) -> bool {
    matches!(pf, PixelFormat::BGRA8Unorm | PixelFormat::RGBA8Unorm)
}

/// Bit-exact scalar UNORM8 `PremulSrcOver` (`src + dst * (1 - src.a)`) over tightly packed
/// 4-byte pixels (`BGRA8Unorm` or `RGBA8Unorm`; strictly never sRGB).
/// Formula `t = dst * (255 - sa) + 128; out = min(255, src + ((t + (t >> 8)) >> 8))` has 0 LSB
/// diffs across all 65,536 `(dst, sa)` pairs vs IEEE-754 float32 GPU math.
#[inline]
fn premul_src_over_row_scalar(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), src.len());
    debug_assert_eq!(dst.len() % 4, 0);
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let sa = s[3];
        if sa == 0 {
            if (s[0] | s[1] | s[2]) != 0 {
                d[0] = d[0].saturating_add(s[0]);
                d[1] = d[1].saturating_add(s[1]);
                d[2] = d[2].saturating_add(s[2]);
            }
            continue;
        }
        if sa == 255 {
            d.copy_from_slice(s);
            continue;
        }
        let inv_a = (255u16) - (sa as u16);
        for c in 0..4 {
            let t = (d[c] as u16) * inv_a + 128;
            let scaled = ((t + (t >> 8)) >> 8) as u8;
            d[c] = s[c].saturating_add(scaled);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn premul_src_over_row_avx2(dst: &mut [u8], src: &[u8]) {
    use std::arch::x86_64::*;
    let len = dst.len().min(src.len());
    let mut off = 0usize;
    let zero = _mm256_setzero_si256();
    let c255 = _mm256_set1_epi16(255);
    let c128 = _mm256_set1_epi16(128);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    // Single-uop vpshufb per unpacked half replaces 4 pshufhw/pshuflw port-5 shuffles.
    let alpha_shuf = _mm256_setr_epi8(
        6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15,
        6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15,
    );
    while off + 32 <= len {
        let sp = src.as_ptr().add(off) as *const __m256i;
        let dp = dst.as_mut_ptr().add(off) as *mut __m256i;
        let s = _mm256_loadu_si256(sp);
        if _mm256_testz_si256(s, s) != 0 {
            off += 32;
            continue;
        }
        if _mm256_testc_si256(s, alpha_mask) != 0 {
            _mm256_storeu_si256(dp, s);
            off += 32;
            continue;
        }
        let d = _mm256_loadu_si256(dp);
        let s_lo = _mm256_unpacklo_epi8(s, zero);
        let s_hi = _mm256_unpackhi_epi8(s, zero);
        let d_lo = _mm256_unpacklo_epi8(d, zero);
        let d_hi = _mm256_unpackhi_epi8(d, zero);
        let a_lo = _mm256_shuffle_epi8(s_lo, alpha_shuf);
        let a_hi = _mm256_shuffle_epi8(s_hi, alpha_shuf);
        let inv_lo = _mm256_sub_epi16(c255, a_lo);
        let inv_hi = _mm256_sub_epi16(c255, a_hi);
        let t_lo = _mm256_add_epi16(_mm256_mullo_epi16(d_lo, inv_lo), c128);
        let t_hi = _mm256_add_epi16(_mm256_mullo_epi16(d_hi, inv_hi), c128);
        let out_lo = _mm256_srli_epi16(_mm256_add_epi16(t_lo, _mm256_srli_epi16(t_lo, 8)), 8);
        let out_hi = _mm256_srli_epi16(_mm256_add_epi16(t_hi, _mm256_srli_epi16(t_hi, 8)), 8);
        let scaled_d = _mm256_packus_epi16(out_lo, out_hi);
        let res = _mm256_adds_epu8(s, scaled_d);
        _mm256_storeu_si256(dp, res);
        off += 32;
    }
    if off < len {
        premul_src_over_row_scalar(&mut dst[off..len], &src[off..len]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512bw,avx2")]
unsafe fn premul_src_over_row_avx512bw(dst: &mut [u8], src: &[u8]) {
    use std::arch::x86_64::*;
    let len = dst.len().min(src.len());
    let mut off = 0usize;
    let zero = _mm512_setzero_si512();
    let c255 = _mm512_set1_epi16(255);
    let c128 = _mm512_set1_epi16(128);
    let alpha_mask = _mm512_set1_epi32(0xff00_0000u32 as i32);
    let alpha_shuf = _mm512_broadcast_i32x4(_mm_setr_epi8(
        6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15,
    ));
    while off + 64 <= len {
        let sp = src.as_ptr().add(off) as *const __m512i;
        let dp = dst.as_mut_ptr().add(off) as *mut __m512i;
        let s = _mm512_loadu_si512(sp);
        if _mm512_test_epi8_mask(s, s) == 0 {
            off += 64;
            continue;
        }
        if _mm512_test_epi32_mask(_mm512_andnot_si512(s, alpha_mask), alpha_mask) == 0 {
            _mm512_storeu_si512(dp, s);
            off += 64;
            continue;
        }
        let d = _mm512_loadu_si512(dp);
        let s_lo = _mm512_unpacklo_epi8(s, zero);
        let s_hi = _mm512_unpackhi_epi8(s, zero);
        let d_lo = _mm512_unpacklo_epi8(d, zero);
        let d_hi = _mm512_unpackhi_epi8(d, zero);
        let a_lo = _mm512_shuffle_epi8(s_lo, alpha_shuf);
        let a_hi = _mm512_shuffle_epi8(s_hi, alpha_shuf);
        let inv_lo = _mm512_sub_epi16(c255, a_lo);
        let inv_hi = _mm512_sub_epi16(c255, a_hi);
        let t_lo = _mm512_add_epi16(_mm512_mullo_epi16(d_lo, inv_lo), c128);
        let t_hi = _mm512_add_epi16(_mm512_mullo_epi16(d_hi, inv_hi), c128);
        let out_lo = _mm512_srli_epi16(_mm512_add_epi16(t_lo, _mm512_srli_epi16(t_lo, 8)), 8);
        let out_hi = _mm512_srli_epi16(_mm512_add_epi16(t_hi, _mm512_srli_epi16(t_hi, 8)), 8);
        let scaled_d = _mm512_packus_epi16(out_lo, out_hi);
        let res = _mm512_adds_epu8(s, scaled_d);
        _mm512_storeu_si512(dp, res);
        off += 64;
    }
    if off < len {
        premul_src_over_row_avx2(&mut dst[off..len], &src[off..len]);
    }
}

#[derive(Clone, Copy)]
enum PremulKernel {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "x86_64")]
    Avx512Bw,
}

#[inline]
fn select_premul_kernel() -> PremulKernel {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx512bw") && std::is_x86_feature_detected!("avx2") {
            return PremulKernel::Avx512Bw;
        }
        if std::is_x86_feature_detected!("avx2") {
            return PremulKernel::Avx2;
        }
    }
    PremulKernel::Scalar
}

#[inline]
fn premul_src_over_row_with(kernel: PremulKernel, dst: &mut [u8], src: &[u8]) {
    match kernel {
        PremulKernel::Scalar => premul_src_over_row_scalar(dst, src),
        #[cfg(target_arch = "x86_64")]
        PremulKernel::Avx2 => unsafe { premul_src_over_row_avx2(dst, src) },
        #[cfg(target_arch = "x86_64")]
        PremulKernel::Avx512Bw => unsafe { premul_src_over_row_avx512bw(dst, src) },
    }
}

#[inline]
fn premul_src_over_row(dst: &mut [u8], src: &[u8]) {
    premul_src_over_row_with(select_premul_kernel(), dst, src);
}

/// Blends or copies a 1:1 UNORM8 4-bpp rect between non-aliasing host-mapped linear buffers.
/// Caller must guarantee non-aliasing pointers and exact bounds (`y + h` rows within buffer len).
#[allow(clippy::too_many_arguments)]
unsafe fn linear_rect_blit(
    dst_base: *mut u8,
    dst_pitch: usize,
    dst_x: u32,
    dst_y: u32,
    src_base: *const u8,
    src_pitch: usize,
    src_x: u32,
    src_y: u32,
    width: u32,
    height: u32,
    premul_blend: bool,
) {
    let row_bytes = (width as usize) * 4;
    if row_bytes == 0 || height == 0 {
        return;
    }
    let dx_bytes = (dst_x as usize) * 4;
    let sx_bytes = (src_x as usize) * 4;
    // Full-width tight contiguous fast path: single flat pass avoids row loop overhead and
    // unlocks single-call memcpy / full-buffer SIMD prefetching.
    if dst_pitch == row_bytes && src_pitch == row_bytes && dx_bytes == 0 && sx_bytes == 0 {
        let total_bytes = row_bytes * (height as usize);
        let dptr = dst_base.add((dst_y as usize) * dst_pitch);
        let sptr = src_base.add((src_y as usize) * src_pitch);
        let dslice = std::slice::from_raw_parts_mut(dptr, total_bytes);
        let sslice = std::slice::from_raw_parts(sptr, total_bytes);
        if premul_blend {
            premul_src_over_row(dslice, sslice);
        } else {
            dslice.copy_from_slice(sslice);
        }
        return;
    }
    if premul_blend {
        let kernel = select_premul_kernel();
        for row in 0..(height as usize) {
            let dptr = dst_base.add((dst_y as usize + row) * dst_pitch + dx_bytes);
            let sptr = src_base.add((src_y as usize + row) * src_pitch + sx_bytes);
            let dslice = std::slice::from_raw_parts_mut(dptr, row_bytes);
            let sslice = std::slice::from_raw_parts(sptr, row_bytes);
            premul_src_over_row_with(kernel, dslice, sslice);
        }
    } else {
        for row in 0..(height as usize) {
            let dptr = dst_base.add((dst_y as usize + row) * dst_pitch + dx_bytes);
            let sptr = src_base.add((src_y as usize + row) * src_pitch + sx_bytes);
            std::ptr::copy_nonoverlapping(sptr, dptr, row_bytes);
        }
    }
}

/// Scans forward from `cmds[pass_idx]` (`C_RENDER_PASS`) and returns `Some(end_idx)` iff a matching
/// `C_RE_END` closes the pass with zero draw commands in between and only render-encoder commands.
fn find_empty_render_pass_end(cmds: &[(u32, &[u8])], pass_idx: usize) -> Option<usize> {
    let mut j = pass_idx + 1;
    while j < cmds.len() {
        let kind = cmds[j].0;
        if kind == C_RE_END {
            return Some(j);
        }
        if is_draw_cmd(kind) || !(C_RE_PIPELINE..=C_RE_LAST).contains(&kind) {
            return None;
        }
        j += 1;
    }
    None
}

#[inline]
fn att_is_elidable_empty_load(has_tex: bool, load: LoadAction, store: StoreAction, has_resolve: bool) -> bool {
    if !has_tex {
        return true;
    }
    load == LoadAction::Load
        && !has_resolve
        && !matches!(
            store,
            StoreAction::MultisampleResolve | StoreAction::StoreAndMultisampleResolve
        )
}

/// Returns true iff executing `pass` with zero draws is a guaranteed no-op: every present
/// attachment uses `LoadAction::Load`, has no resolve target, and does not perform a resolve store.
fn is_elidable_empty_load_pass(pass: &RenderPassDescriptor) -> bool {
    let colors_ok = pass.color_attachments.iter().all(|a| {
        att_is_elidable_empty_load(
            a.texture.is_some(),
            a.load_action,
            a.store_action,
            a.resolve_texture.is_some(),
        )
    });
    let depth_ok = att_is_elidable_empty_load(
        pass.depth_attachment.texture.is_some(),
        pass.depth_attachment.load_action,
        pass.depth_attachment.store_action,
        pass.depth_attachment.resolve_texture.is_some(),
    );
    let stencil_ok = att_is_elidable_empty_load(
        pass.stencil_attachment.texture.is_some(),
        pass.stencil_attachment.load_action,
        pass.stencil_attachment.store_action,
        pass.stencil_attachment.resolve_texture.is_some(),
    );
    colors_ok && depth_ok && stencil_ok
}

/// Optional per-pass diagnostic state allocated ONLY when `MTLVK_QUAD_DIAG` is set.
#[derive(Default)]
struct QuadDiagState {
    viewport: Option<Viewport>,
    cull: u32,
    dss: u64,
    s1_tex3: u64,
    /// Bound fragment textures `0..8` for `fixed_vert_lpf_*` diagnostic dumps.
    s1_tex: [u64; 8],
    /// Bound buffers for `(stage in 0..2, index in 0..5)` -> `(buf_id, offset)`.
    bufs: [(u64, u64); 10],
    /// Inline `set_*_bytes` for `(stage in 0..2, index in 0..5)` (capped to 96 bytes).
    inline_bytes: [Option<Vec<u8>>; 10],
    pass_load0: u32,
    pass_clear0_a: f64,
    color0_is_broker: bool,
}

/// Active render pass metadata for P5-1a scissor-bounded dirty-rect tracking on `LoadAction::Load`
/// VRAM proxy attachments and cross-queue `opaque_alpha` tracking on `color_attachments[0]`.
#[derive(Clone, Debug)]
struct ElisionBufSlot {
    index: u8,
    start: u32,
    len: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct ElisionVertexInput {
    index: u8,
    stride: u32,
    step_function: VertexStepFunction,
    step_rate: u32,
}

/// Compiler-proven pure resource footprint for unchanged offscreen sub-pass elision.
/// Populated at `rps_new` ONLY when the shader has zero unbound/bindless/pointer-translated/
/// writable resources and uses only standard vertex+fragment stages.
#[derive(Clone, Debug)]
struct ElisionPsoInfo {
    pso_gen: u64,
    vert_bufs: Vec<ElisionBufSlot>,
    frag_bufs: Vec<ElisionBufSlot>,
    vertex_inputs: Vec<ElisionVertexInput>,
    vert_texs: Vec<u8>,
    frag_texs: Vec<u8>,
    vert_samps: Vec<u8>,
    frag_samps: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct CachedSubpass {
    dst_gen: u64,
    digest: [u64; 2],
}

#[derive(Default)]
struct TexGenState {
    seq: u64,
    roots: IdMap<u64>,
    external: IdSet,
    gens: IdMap<u64>,
    view_gens: IdMap<u64>,
    obj_gens: IdMap<u64>,
    subpass_cache: HashMap<(u64, u32, u32), CachedSubpass>,
}

impl TexGenState {
    fn next_gen(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq
    }

    fn root_of(&self, id: u64) -> u64 {
        *self.roots.get(&id).unwrap_or(&id)
    }

    fn gen_of_root(&self, root: u64) -> u64 {
        self.gens.get(&root).copied().unwrap_or(0)
    }

    fn view_gen(&self, id: u64) -> u64 {
        self.view_gens.get(&id).copied().unwrap_or(0)
    }

    fn obj_gen(&self, id: u64) -> u64 {
        self.obj_gens.get(&id).copied().unwrap_or(0)
    }

    fn on_obj_new(&mut self, id: u64) -> u64 {
        let g = self.next_gen();
        self.obj_gens.insert(id, g);
        g
    }

    fn on_new(&mut self, id: u64, external: bool) {
        self.roots.insert(id, id);
        self.view_gens.remove(&id);
        if external {
            self.external.insert(id);
        } else {
            self.external.remove(&id);
        }
        let g = self.next_gen();
        self.gens.insert(id, g);
        self.subpass_cache.retain(|&(r, _, _), _| r != id);
    }

    fn on_view(&mut self, id: u64, parent: u64) {
        let root = self.root_of(parent);
        self.roots.insert(id, root);
        let g = self.next_gen();
        self.view_gens.insert(id, g);
    }

    fn on_del(&mut self, id: u64, was_view: bool) {
        self.roots.remove(&id);
        self.view_gens.remove(&id);
        self.obj_gens.remove(&id);
        if !was_view {
            self.external.remove(&id);
            self.gens.remove(&id);
            self.subpass_cache.retain(|&(r, _, _), _| r != id);
        }
    }

    fn bump(&mut self, id: u64) {
        if id == 0 {
            return;
        }
        let root = self.root_of(id);
        let g = self.next_gen();
        self.gens.insert(root, g);
    }
}

struct Hash128 {
    h1: u64,
    h2: u64,
}

impl Hash128 {
    fn new() -> Self {
        Self {
            h1: 0xcbf2_9ce4_8422_2325,
            h2: 0x9e37_79b9_7f4a_7c15,
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.h1 ^= v;
        self.h1 = self.h1.wrapping_mul(0x1000_0000_01b3);
        self.h2 = self
            .h2
            .wrapping_add(v ^ 0x517c_c1b7_2722_0a95)
            .rotate_left(27)
            .wrapping_mul(0x94d0_49bb_1331_11eb);
    }

    fn write_bytes(&mut self, b: &[u8]) {
        self.write_u64(b.len() as u64);
        let mut chunks = b.chunks_exact(8);
        for c in &mut chunks {
            self.write_u64(u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            self.write_u64(u64::from_le_bytes(tail));
        }
    }

    fn finish(self) -> [u64; 2] {
        [self.h1 ^ (self.h1 >> 33), self.h2 ^ (self.h2 >> 31)]
    }
}

fn build_elision_pso_info(
    desc: &RenderPipelineDescriptor,
    compiled: Option<&metal2vulkan::pipeline::RenderPipeline>,
    pso_gen: u64,
) -> Option<ElisionPsoInfo> {
    if desc.fragment.is_none() {
        return None;
    }
    let rp = compiled?;
    let iface = &rp.interface;
    if iface.reads_unbound_resources
        || iface.writes_unbound_resources
        || iface.writes_memory
        || !iface.texture_writing_stages.is_empty()
        || iface.reaches_unbound_handles
        || iface.handle_image_writes
        || iface.unbound_storage_textures
        || iface.reaches_command_buffers
    {
        return None;
    }
    // Fixed-function `[[stage_in]]` vertex buffers appear in `rp.interface.slots` as
    // `Window::Unbounded` because vertex count is only known at draw time, but they are
    // already hashed with exact `[0 .. n_elems * stride)` bounds via `info.vertex_inputs`.
    // Skip any slot that is purely a fixed-function vertex input (not pulled, and not also
    // bound as a vertex shader `[[buffer(N)]]` argument) so multi-MB vertex ring buffers do
    // not get double-hashed to EOF and blow `MAX_HASH_BYTES`.
    let mut fixed_vb_only: HashSet<u32> = HashSet::new();
    if rp.vertex_input.pulled.is_empty() && !rp.vertex_input.bindings.is_empty() {
        if let Ok(refl) = desc.reflection(&Budget::default()) {
            let vert_arg_bufs: HashSet<u32> = refl
                .vertex_bindings()
                .iter()
                .filter(|b| b.is_argument() && b.binding_type() == BindingType::Buffer)
                .map(|b| b.index())
                .collect();
            for vb in &rp.vertex_input.bindings {
                if !vert_arg_bufs.contains(&vb.buffer_index) {
                    fixed_vb_only.insert(vb.buffer_index);
                }
            }
        }
    }
    let mut info = ElisionPsoInfo {
        pso_gen,
        vert_bufs: Vec::new(),
        frag_bufs: Vec::new(),
        vertex_inputs: Vec::new(),
        vert_texs: Vec::new(),
        frag_texs: Vec::new(),
        vert_samps: Vec::new(),
        frag_samps: Vec::new(),
    };
    for (slot, si) in &iface.slots {
        if slot.index >= 16 {
            return None;
        }
        let idx = slot.index as u8;
        match (slot.stage, slot.class) {
            (Stage::Vertex, SlotClass::Buffer) | (Stage::Fragment, SlotClass::Buffer) => {
                if slot.stage == Stage::Vertex && fixed_vb_only.contains(&slot.index) {
                    continue;
                }
                let (start, len) = match si {
                    SlotInterface::Buffer(bs) => {
                        if bs.access.write || bs.kind != BufferKind::Buffer {
                            return None;
                        }
                        match bs.window {
                            Window::Bounded { len: 0, .. } => continue,
                            Window::Bounded { start, len }
                                if start >= 0 && start <= u32::MAX as i64 && len <= u32::MAX as u64 =>
                            {
                                (start as u32, Some(len as u32))
                            }
                            _ => (0, None),
                        }
                    }
                    _ => return None,
                };
                let entry = ElisionBufSlot { index: idx, start, len };
                if slot.stage == Stage::Vertex {
                    info.vert_bufs.push(entry);
                } else {
                    info.frag_bufs.push(entry);
                }
            }
            (Stage::Vertex, SlotClass::Texture) => {
                let SlotInterface::Texture(ts) = si else { return None };
                if ts.storage || ts.access.write {
                    return None;
                }
                info.vert_texs.push(idx);
            }
            (Stage::Fragment, SlotClass::Texture) => {
                let SlotInterface::Texture(ts) = si else { return None };
                if ts.storage || ts.access.write {
                    return None;
                }
                info.frag_texs.push(idx);
            }
            (Stage::Vertex, SlotClass::Sampler) => info.vert_samps.push(idx),
            (Stage::Fragment, SlotClass::Sampler) => info.frag_samps.push(idx),
            _ => return None,
        }
    }
    if let Some(vd) = &desc.vertex_descriptor {
        let mut seen_bufs = BTreeSet::new();
        for attr in vd.attributes.values() {
            if attr.format == VertexFormat::Invalid {
                continue;
            }
            if attr.buffer_index >= 16 {
                return None;
            }
            seen_bufs.insert(attr.buffer_index);
        }
        for buf_idx in seen_bufs {
            let layout = vd.layouts.get(&buf_idx)?;
            let stride = layout.stride?;
            if stride == 0 {
                return None;
            }
            match layout.step_function {
                VertexStepFunction::PerVertex if layout.step_rate == 1 => {}
                VertexStepFunction::Constant => {}
                VertexStepFunction::PerInstance if layout.step_rate >= 1 => {}
                _ => return None,
            }
            info.vertex_inputs.push(ElisionVertexInput {
                index: buf_idx as u8,
                stride,
                step_function: layout.step_function,
                step_rate: layout.step_rate,
            });
        }
    }
    info.vert_bufs.sort_by_key(|b| b.index);
    info.frag_bufs.sort_by_key(|b| b.index);
    info.vertex_inputs.sort_by_key(|v| v.index);
    info.vert_texs.sort_unstable();
    info.frag_texs.sort_unstable();
    info.vert_samps.sort_unstable();
    info.frag_samps.sort_unstable();
    Some(info)
}

struct ActivePass {
    load_proxies: Vec<u64>,
    pass_w: u32,
    pass_h: u32,
    scissor: Option<(u32, u32, u32, u32)>,
    multi_scissor: bool,
    viewport: Option<Viewport>,
    multi_viewport: bool,
    s0_bufs: [(u64, u64); 4],
    s0_inline0: Option<[u8; 16]>,
    cur_rps: u64,
    color0_id: u64,
    color0_writes: bool,
    color0_resolve_id: u64,
    color0_resolve_writes: bool,
    color0_resolve_unorm8: bool,
    secondary_written_colors: Vec<u64>,
    /// All written attachment IDs (color, resolve, depth, stencil) for `tex_gen` invalidation.
    all_written_attachments: Vec<u64>,
    /// If set, stores `((dst_root, level, slice), digest)` into `subpass_cache` after execution.
    pending_subpass_cache: Option<((u64, u32, u32), [u64; 2])>,
    /// Inv 155: if set, captures the finished external render pass's color0 into a private shadow texture.
    pending_shadow_capture: Option<(PassShadowKey, u64)>,
    /// Writable textures bound via `C_RE_TEXTURE` in this pass; `alpha_state` is invalidated
    /// lazily on `C_RE_DRAW*` only when the active RPS has `may_write_texture == true`.
    writable_bound_tex: Vec<u64>,
    pass_alpha: TexAlphaState,
    diag: Option<Box<QuadDiagState>>,
}

impl Default for ActivePass {
    fn default() -> Self {
        Self {
            load_proxies: Vec::new(),
            pass_w: 0,
            pass_h: 0,
            scissor: None,
            multi_scissor: false,
            viewport: None,
            multi_viewport: false,
            s0_bufs: [(0, 0); 4],
            s0_inline0: None,
            cur_rps: 0,
            color0_id: 0,
            color0_writes: false,
            color0_resolve_id: 0,
            color0_resolve_writes: false,
            color0_resolve_unorm8: false,
            secondary_written_colors: Vec::new(),
            all_written_attachments: Vec::new(),
            pending_subpass_cache: None,
            pending_shadow_capture: None,
            writable_bound_tex: Vec::new(),
            pass_alpha: TexAlphaState::NonOpaque,
            diag: None,
        }
    }
}

impl ActivePass {
    fn effective_rect(&self) -> (u32, u32, u32, u32) {
        if self.multi_scissor {
            return (0, 0, self.pass_w, self.pass_h);
        }
        match self.scissor {
            Some((x0, y0, x1, y1)) => (x0.min(self.pass_w), y0.min(self.pass_h), x1.min(self.pass_w), y1.min(self.pass_h)),
            None => (0, 0, self.pass_w, self.pass_h),
        }
    }

    /// Conservatively unions a non-alpha-preserving cutout `cand` into `pass_alpha`, downgrading
    /// to `NonOpaque` whenever the union exceeds 15% of the pass area or `u16::MAX` bounds.
    fn record_alpha_hole(&mut self, cand: (u32, u32, u32, u32)) {
        if self.pass_alpha == TexAlphaState::NonOpaque {
            return;
        }
        let (cx0, cy0, cx1, cy1) = cand;
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }
        let (ux0, uy0, ux1, uy1) = match self.pass_alpha {
            TexAlphaState::Opaque => (cx0, cy0, cx1, cy1),
            TexAlphaState::OpaqueWithHole(ox0, oy0, ox1, oy1) => {
                (ox0.min(cx0), oy0.min(cy0), ox1.max(cx1), oy1.max(cy1))
            }
            TexAlphaState::NonOpaque => return,
        };
        let pass_area = (self.pass_w as u64).saturating_mul(self.pass_h as u64);
        let hole_area = (ux1 - ux0) as u64 * (uy1 - uy0) as u64;
        if pass_area > 0
            && hole_area.saturating_mul(100) <= pass_area.saturating_mul(15)
            && ux1 <= u16::MAX as u32
            && uy1 <= u16::MAX as u32
        {
            self.pass_alpha = TexAlphaState::OpaqueWithHole(ux0, uy0, ux1, uy1);
        } else {
            self.pass_alpha = TexAlphaState::NonOpaque;
        }
    }
}

/// Stack-encodes an `EV_CB_DONE` 32-byte payload without heap allocation.
#[inline]
fn encode_cb_done(id: u64, status: u32, err: u32, start: f64, end: f64) -> [u8; 32] {
    let mut buf = [0u8; 32];
    buf[0..8].copy_from_slice(&id.to_le_bytes());
    buf[8..12].copy_from_slice(&status.to_le_bytes());
    buf[12..16].copy_from_slice(&err.to_le_bytes());
    buf[16..24].copy_from_slice(&start.to_le_bytes());
    buf[24..32].copy_from_slice(&end.to_le_bytes());
    buf
}

/// P6-3b: iterate all packed u64 object IDs in an `OBJ_DEL` frame (1 ID for legacy single-delete
/// frames, or up to `VK_DEL_BATCH_MAX` IDs for batched frames).
struct ObjDelIds<'a, 'b>(&'a mut Rd<'b>);

impl Iterator for ObjDelIds<'_, '_> {
    type Item = u64;
    fn next(&mut self) -> Option<u64> {
        if self.0.b.len().saturating_sub(self.0.at) >= 8 {
            Some(self.0.u64())
        } else {
            None
        }
    }
}

fn obj_del_ids<'a, 'b>(r: &'a mut Rd<'b>) -> ObjDelIds<'a, 'b> {
    ObjDelIds(r)
}

pub type Sink = Arc<dyn Fn(u32, u64, &[u8]) + Send + Sync>;

#[derive(Default)]
struct SurfaceDiag {
    tex_new_buf_calls: u64,
    over_buffer_textures: u64,
    proxy_eligible: u64,
    proxy_textures: u64,
    proxy_reuses: u64,
    seed: ProxyBlits,
    writeback: ProxyBlits,
    udmabuf_imports: u64,
    host_pointer_imports: u64,
    mirror_buffers: u64,
    getbytes_calls: u64,
    getbytes_bytes: u64,
    broker_layout_queries: u64,
    broker_layout_hits: u64,
    broker_layout_miss_decode: u64,
    broker_layout_miss_no_layout: u64,
    broker_layout_miss_driver_pitch: u64,
    broker_layout_miss_pitch_mismatch: u64,
    broker_layout_miss_pitch_larger: u64,
    broker_layout_miss_pitch_align256: u64,
    broker_layout_miss_logical_under: u64,
    broker_layout_miss_logical_tail: u64,
    broker_layout_miss_mapped: u64,
    broker_bind_calls: u64,
    broker_bind_hits: u64,
    broker_lookup_hits: u64,
    broker_lookup_misses: u64,
    broker_lookup_miss_not_found: u64,
    broker_lookup_miss_len: u64,
    broker_views_created: u64,
    broker_views_bgra8: u64,
    broker_views_bgr10a2: u64,
    broker_views_rgba16f: u64,
    broker_view_miss_no_plane: u64,
    broker_view_miss_unsynced: u64,
    broker_view_miss_desc: u64,
    broker_view_miss_create: u64,
    proxy_fmt_bgra8: u64,
    proxy_fmt_bgr10a2: u64,
    proxy_fmt_rgba16f: u64,
    proxy_fmt_other: u64,
    proxy_pitch_aligned64: u64,
    proxy_pitch_unaligned64: u64,
    proxy_offset_nonzero: u64,
}

#[derive(Default)]
struct ProxyBlits {
    count: u64,
    bytes: u64,
    unknown_bytes: u64,
}

impl ProxyBlits {
    fn record(&mut self, texture: &Texture) {
        self.count += 1;
        let desc = texture.descriptor();
        let bpp = uncompressed_bpp(desc.pixel_format);
        if bpp > 0 {
            self.bytes += u64::from(desc.width)
                .saturating_mul(u64::from(desc.height))
                .saturating_mul(u64::from(desc.depth.max(1)))
                .saturating_mul(bpp);
        } else {
            self.unknown_bytes += 1;
        }
    }
}

impl SurfaceDiag {
    fn report(&self, conn: usize, final_report: bool) {
        eprintln!(
            concat!(
                "{{\"event\":\"mtlvk_surface_bridge\",\"pid\":{},\"conn\":{},\"final\":{},",
                "\"tex_new_buf_calls\":{},\"over_buffer_textures\":{},\"proxy_eligible\":{},",
                "\"proxy_textures\":{},\"proxy_reuses\":{},",
                "\"proxy_seed_calls\":{},\"proxy_seed_bytes\":{},\"proxy_seed_unknown_bytes_calls\":{},",
                "\"proxy_writeback_calls\":{},\"proxy_writeback_bytes\":{},",
                "\"proxy_writeback_unknown_bytes_calls\":{},",
                "\"udmabuf_imports\":{},\"host_pointer_imports\":{},\"mirror_buffers\":{},",
                "\"tex_getbytes_calls\":{},\"tex_getbytes_bytes\":{},",
                "\"broker_layout_queries\":{},\"broker_layout_hits\":{},",
                "\"broker_layout_miss_decode\":{},\"broker_layout_miss_no_layout\":{},",
                "\"broker_layout_miss_driver_pitch\":{},\"broker_layout_miss_pitch_mismatch\":{},",
                "\"broker_layout_miss_pitch_larger\":{},\"broker_layout_miss_pitch_align256\":{},",
                "\"broker_layout_miss_logical_under\":{},\"broker_layout_miss_logical_tail\":{},",
                "\"broker_layout_miss_mapped\":{},",
                "\"broker_bind_calls\":{},\"broker_bind_hits\":{},",
                "\"broker_lookup_hits\":{},\"broker_lookup_misses\":{},",
                "\"broker_lookup_miss_not_found\":{},\"broker_lookup_miss_len\":{},",
                "\"broker_views_created\":{},\"broker_views_bgra8\":{},",
                "\"broker_views_bgr10a2\":{},\"broker_views_rgba16f\":{},",
                "\"broker_view_miss_no_plane\":{},",
                "\"broker_view_miss_unsynced\":{},\"broker_view_miss_desc\":{},",
                "\"broker_view_miss_create\":{},",
                "\"proxy_fmt_bgra8\":{},\"proxy_fmt_bgr10a2\":{},",
                "\"proxy_fmt_rgba16f\":{},\"proxy_fmt_other\":{},",
                "\"proxy_pitch_aligned64\":{},\"proxy_pitch_unaligned64\":{},",
                "\"proxy_offset_nonzero\":{}}}"
            ),
            std::process::id(), conn, final_report,
            self.tex_new_buf_calls, self.over_buffer_textures, self.proxy_eligible,
            self.proxy_textures, self.proxy_reuses,
            self.seed.count, self.seed.bytes, self.seed.unknown_bytes,
            self.writeback.count, self.writeback.bytes, self.writeback.unknown_bytes,
            self.udmabuf_imports, self.host_pointer_imports, self.mirror_buffers,
            self.getbytes_calls, self.getbytes_bytes,
            self.broker_layout_queries, self.broker_layout_hits,
            self.broker_layout_miss_decode, self.broker_layout_miss_no_layout,
            self.broker_layout_miss_driver_pitch, self.broker_layout_miss_pitch_mismatch,
            self.broker_layout_miss_pitch_larger, self.broker_layout_miss_pitch_align256,
            self.broker_layout_miss_logical_under, self.broker_layout_miss_logical_tail,
            self.broker_layout_miss_mapped,
            self.broker_bind_calls, self.broker_bind_hits,
            self.broker_lookup_hits, self.broker_lookup_misses,
            self.broker_lookup_miss_not_found, self.broker_lookup_miss_len,
            self.broker_views_created, self.broker_views_bgra8,
            self.broker_views_bgr10a2, self.broker_views_rgba16f,
            self.broker_view_miss_no_plane,
            self.broker_view_miss_unsynced, self.broker_view_miss_desc,
            self.broker_view_miss_create,
            self.proxy_fmt_bgra8, self.proxy_fmt_bgr10a2,
            self.proxy_fmt_rgba16f, self.proxy_fmt_other,
            self.proxy_pitch_aligned64, self.proxy_pitch_unaligned64,
            self.proxy_offset_nonzero,
        );
    }
}

const MAX_HELPER_OPS: usize = 32;
const MAX_HELPER_BYTES: u64 = 16 * 1024 * 1024;

/// RAII drop guard releasing per-`BrokerPlane` in-flight GPU operation refcounts on CB completion
/// (or unwind/early return for synchronous helper blits).
struct PlaneRefGuard(Vec<Arc<surface::BrokerPlane>>);

impl Drop for PlaneRefGuard {
    fn drop(&mut self) {
        for plane in &self.0 {
            plane.dec_in_flight_gpu_ops();
        }
    }
}

struct PendingHelper {
    // Drop `enc` before `cb` so an abandoned pending encoder cleanly ends before the command buffer drops.
    enc: BlitCommandEncoder,
    cb: CommandBuffer,
    ops: usize,
    bytes: u64,
    planes: Vec<Arc<surface::BrokerPlane>>,
}

/// Tracks in-flight GPU command buffers + their completion-handler host readback phase.
/// `count()` is lock-free (`AtomicUsize`) for hot-path checks, while `wait_zero()` blocks until
/// every submitted CB has finished GPU execution AND its completion handler has finished reading
/// host-visible `buf.contents()` (`dumps`, `to_host_mirrors`, `push_readbacks`).
struct InFlightTracker {
    atomic: std::sync::atomic::AtomicUsize,
    lock: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}

impl InFlightTracker {
    fn new() -> Self {
        Self {
            atomic: std::sync::atomic::AtomicUsize::new(0),
            lock: std::sync::Mutex::new(0),
            cv: std::sync::Condvar::new(),
        }
    }

    fn count(&self) -> usize {
        self.atomic.load(std::sync::atomic::Ordering::Acquire)
    }

    fn inc(&self) {
        let mut g = self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *g += 1;
        self.atomic.store(*g, std::sync::atomic::Ordering::Release);
    }

    fn dec(&self) {
        let mut g = self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *g = g.saturating_sub(1);
        self.atomic.store(*g, std::sync::atomic::Ordering::Release);
        if *g == 0 {
            self.cv.notify_all();
        }
    }

    fn wait_zero(&self) {
        if self.count() == 0 {
            return;
        }
        let mut g = self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *g > 0 {
            g = self.cv.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

struct InFlightGuard(Arc<InFlightTracker>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// Unified Wave S / M3.2 + `TexShared` command-buffer retirement tracker.
///
/// Tracks exact in-flight monotonic CB sequence numbers across all queues on a connection and
/// advances `safe_retired_seq` inside the existing GPU completion callback (zero duplicate fence
/// polling, out-of-order multi-queue safe). Both deferred `TexShared` pooling and M3.2 CPU
/// broker strip safety query `safe_retired_seq` with a single lock-free `Acquire` load.
struct CbRetirementState {
    next_seq: std::sync::atomic::AtomicU64,
    safe_retired_seq: std::sync::atomic::AtomicU64,
    in_flight_seqs: Mutex<BTreeSet<u64>>,
}

impl CbRetirementState {
    fn new() -> Self {
        Self {
            next_seq: std::sync::atomic::AtomicU64::new(0),
            safe_retired_seq: std::sync::atomic::AtomicU64::new(0),
            in_flight_seqs: Mutex::new(BTreeSet::new()),
        }
    }

    fn begin_cb(&self) -> u64 {
        let mut active = self
            .in_flight_seqs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = self
            .next_seq
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        active.insert(seq);
        seq
    }

    fn finish_cb(&self, seq: u64) {
        let mut active = self
            .in_flight_seqs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&seq);
        let safe = match active.iter().next().copied() {
            Some(min_active) => min_active.saturating_sub(1),
            None => self.next_seq.load(std::sync::atomic::Ordering::Acquire),
        };
        self.safe_retired_seq
            .fetch_max(safe, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    fn safe_retired_seq(&self) -> u64 {
        self.safe_retired_seq
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    fn is_seq_retired(&self, seq: u64) -> bool {
        seq == 0 || seq <= self.safe_retired_seq()
    }
}

struct CbRetirementGuard {
    state: Arc<CbRetirementState>,
    seq: u64,
}

impl Drop for CbRetirementGuard {
    fn drop(&mut self) {
        self.state.finish_cb(self.seq);
    }
}

struct PendingTexRetirement {
    retire_after_seq: u64,
    key: TexPoolKey,
    // Drop `tex` before `index` so the set-1 descriptor slot stays valid until VkImageView dies.
    tex: Texture,
    index: Option<Arc<HeldIndex>>,
    bytes: u64,
}

pub struct State {
    device: Device,
    diag_mode: crate::diag::MtlvkDiagMode,
    surface_diag: Option<Box<SurfaceDiag>>,
    objs: IdMap<Obj>,
    /// The current encoder's pipeline is an Obj::RpsFailed / PsoFailed: its draws / dispatches are skipped
    skip_draws: Cell<bool>,
    mirrors: IdMap<Mirror>,
    /// Live `_copied` non-private buffers tracked for proactive `EV_BUF_DATA` readback.
    copied_bufs: IdMap<Buffer>,
    /// True when the peer negotiated `CAP_PUSH_READBACK` in `HELLO`.
    push_readback: bool,
    /// True when the peer negotiated `CAP_SHADER_WRITE_MASKS` in `HELLO`.
    shader_write_masks: bool,
    /// True when the peer negotiated `CAP_TOUCH` in `HELLO`; peers without it conservatively
    /// advance `last_unbound_cb_seq` on every GPU CB so bindless/unlisted textures never recycle early.
    client_has_touch: bool,
    /// x86Sim: selective mirror synchronization metadata (tex_backing + addr_exposed) and reusable per-CB sets.
    sync: BufferSyncTracker,
    cb_access: CbBufferAccess,
    helper: CommandQueue,
    /// P4-4a: orders guest queues after async write-only helper blits without CPU wait_until_completed() stalls.
    helper_event: Event,
    helper_epoch: u64,
    queue_helper_epoch: IdMap<u64>,
    last_helper_cb: Option<CommandBuffer>,
    /// Coalesced pending async helper blit encoder, flushed before guest `cb_commit` waits,
    /// `drain_helper*`, `helper_blit`, `SYNC`, `OBJ_DEL` of referenced IDs, or cap reached.
    pending_helper: Option<PendingHelper>,
    /// Mirror-backed guest buffer IDs read by in-flight async `tex_new_buf` seeds (cleared when helper drains).
    helper_read_bufs: Vec<u64>,
    /// P5-2: texture IDs (and proxy roots) written by un-awaited async helper blits.
    helper_written_tex: Vec<u64>,
    /// P5-2: shared VRAM keys written by un-awaited async helper blits (`tex_new_buf` seeds / `tex_replace`).
    helper_written_vram: Vec<VramKey>,
    /// P5-2: backing buffer IDs whose textures were written by un-awaited async helper blits.
    helper_written_bufs: Vec<u64>,
    out: Sink,
    pub log: bool,
    /// x86Sim: library bytes (by library id) and (library id, name) by function id, kept so that a refused
    /// render pipeline can be written to var/metal/failed/ and replayed with the metal2vulkan CLI.
    lib_bytes: IdMap<Vec<u8>>,
    func_src: IdMap<(u64, String)>,
    /// x86Sim: VRAM render targets (default; MTLVK_VRAM_TARGETS=0 turns them off). A render-target texture over an IOSurface's host pages
    /// is drawn through a device-local texture (`proxies`: texture id -> the host texture), and the texels its
    /// command buffer wrote are copied to the host pages once, at the end of that command buffer. Drawing straight
    /// into host pages makes every blended layer cross PCIe twice (8-12 ms of GPU time for a home-screen frame).
    /// Textures over the same surface pages (`buf_keys`: buffer -> memfd dev/inode/offset) share one VRAM texture;
    /// views of a proxied texture count as it (`proxy_views`).
    vram_targets: bool,
    is_cpu: bool,
    conn_closed: Arc<std::sync::atomic::AtomicBool>,
    in_flight_gpu_cbs: Arc<InFlightTracker>,
    proxies: IdMap<Proxy>,
    /// the set-1 index each texture object holds (given back when the last handle referencing it drops)
    idx: IdMap<Arc<HeldIndex>>,
    /// Descriptor keys for live sampler IDs shared via `SAMPLERS`.
    sampler_keys: IdMap<SamplerKey>,
    proxy_views: IdMap<u64>,
    shared_vram: HashMap<VramKey, (Texture, Option<Arc<HeldIndex>>)>,
    /// x86Sim RAM 2: the `shared_vram` key of each proxied texture: the VRAM texture goes with the last proxy of its
    /// surface (it was kept for good: 8 full-screen surfaces, ~100 MB of VRAM, after Settings and Maps).
    proxy_keys: IdMap<VramKey>,
    broker_views_created: u64,
    broker_planes: IdMap<Arc<surface::BrokerPlane>>,
    /// Objects sharing a `BrokerPlane`'s backing memfd (e.g. `TexOverBuf` fallback, offset/length
    /// mismatched `buf_new`, VRAM proxy over a broker memfd, or derived views thereof) that are NOT
    /// eligible for `pair_eligible_for_cpu_broker_blit` but must still participate in per-surface
    /// `in_flight_gpu_ops` tracking across connections.
    broker_plane_aliases: IdMap<Arc<surface::BrokerPlane>>,
    buf_keys: IdMap<(u64, u64, u64)>,
    written: RefCell<std::collections::BTreeMap<u64, DirtyRegion>>,
    stats_seen: u32,
    /// x86Sim RAM 2: what each buffer/texture id is and roughly how many bytes of its own memory it holds
    /// ([`Kind`]), for the `mtlvk stats:` line.
    kinds: IdMap<(Kind, u64)>,
    /// x86Sim (issue #37): this connection's number, and the function names of each pipeline state, for the
    /// watchdog's summary of a command buffer not complete in time (`crate::hang`).
    pub conn: usize,
    /// the client process (SO_PEERCRED: host pid and its program) and the command buffers it committed, for the
    /// SIGUSR1 stats: which process keeps the GPU busy
    pub peer: String,
    commits: u64,
    queue_stats: HashMap<u64, Arc<QueueStat>>,
    /// Inv 148: tail in-flight GPU CB per queue so zero-work CBs can chain `EV_CB_DONE` in FIFO order without `vkQueueSubmit`.
    queue_tails: HashMap<u64, Arc<std::sync::Mutex<Option<Vec<u64>>>>>,
    /// Tail committed GPU `CommandBuffer` per queue so `BUF_WRITE` can serialize before overwriting an in-flight buffer.
    queue_last_cb: HashMap<u64, CommandBuffer>,
    /// Tail CBs detached from queues deleted via `OBJ_DEL` while still in flight.
    orphaned_in_flight_cbs: Vec<CommandBuffer>,
    /// Per-buffer reference counts for currently in-flight GPU command buffers (direct/non-wait
    /// blocking references vs conservative `sync.exposed` references on unsignaled `C_WAIT` CBs).
    /// Decremented on each CB's completion after GPU work and host readbacks finish.
    in_flight_buf_counts: Arc<Mutex<IdMap<InFlightBufCount>>>,
    /// Lock-free hint avoiding `in_flight_buf_counts.lock().clear()` when already empty.
    in_flight_buf_counts_nonempty: Arc<std::sync::atomic::AtomicBool>,
    /// Per-event count of in-flight GPU CBs that encoded `C_SIGNAL` on that event.
    in_flight_event_signals: Arc<Mutex<IdMap<u32>>>,
    /// SharedEvents removed via `OBJ_DEL` while an in-flight CB still had a pending `C_SIGNAL` on them;
    /// force-signaled to `u64::MAX` in `State::drop` so client disconnects can never freeze global `INDICES`.
    deleted_events: Vec<SharedEvent>,
    /// Reusable command-index scratch vector across `cb_commit` calls (always kept empty between calls).
    cmds_scratch: Vec<(u32, &'static [u8])>,
    empty_cbs_elided: u64,
    pso_names: IdMap<Arc<str>>,
    rps_meta: IdMap<RpsMeta>,
    rps_has_stencil: IdMap<bool>,
    rps_has_depth: IdMap<bool>,
    dss_uses_stencil: IdMap<bool>,
    dss_uses_depth: IdMap<bool>,
    elision_pso: IdMap<ElisionPsoInfo>,
    tex_gen_state: RefCell<TexGenState>,
    pending_gpu_written_bufs: IdSet,
    unchanged_subpasses_elided: Cell<u64>,
    pass_content_shadows: Vec<PassContentShadow>,
    /// Inv 157: 4-entry hash-only repeat detector so animated streams never waste `vkCmdCopyImage`
    /// or shadow texture RSS on single-occurrence frames; capture occurs only on the 2nd identical key.
    seen_shadow_keys: Vec<PassShadowKey>,
    scratch_stencils_stripped: Cell<u64>,
    scratch_stencil_clears_elided: Cell<u64>,
    shadow_passes_copied: Cell<u64>,
    /// Rejection histogram for external >=64x64 passes:
    /// [0]=load_action, [1]=depth, [2]=stencil_store, [3]=no_pso,
    /// [4]=buf_budget, [5]=ext_src, [6]=dirty_buf, [7]=other
    elision_rej: [Cell<u64>; 8],
    skia_quad_logs: Cell<u32>,
    opaque_tex: RefCell<IdMap<TexAlphaState>>,
    empty_passes_elided: Cell<u64>,
    quad_clears_folded: Cell<u64>,
    quad_blits_bypassed: Cell<u64>,
    quad_hole_blits_bypassed: Cell<u64>,
    quad_uniforms_rejected: Cell<u64>,
    scoped_render_areas: Cell<u64>,
    scoped_render_area_saved_px: Cell<u64>,
    coalesced_load_passes: Cell<u64>,
    /// Rejection histogram for same-target Load pass coalescing:
    /// [0]=shadow_capture, [1]=first_hazard, [2]=not_adjacent_rp,
    /// [3]=peek_mismatch, [4]=next_hazard, [5]=ra_budget
    coalesce_rej: [Cell<u64>; 8],
    /// Sub-buckets for coalesce hazard rejections: [0]=rps_write, [1]=self_sample, [2]=use_write, [3]=indirect
    coalesce_haz: [Cell<u64>; 4],
    /// Sub-buckets for coalesce peek rejections: [0]=diff_tex, [1]=non_load, [2]=ds, [3]=other
    coalesce_peek: [Cell<u64>; 4],
    cpu_premul_blits: Cell<u64>,
    cpu_copy_blits: Cell<u64>,
    /// Investigation 145: immediate per-connection LRU reuse pool for retired `Kind::TexPrivate`
    /// non-IOSurface/non-view textures so transient offscreen targets avoid Lavapipe
    /// `lvp_CreateImageView` queue-lock contention.
    tex_pool: HashMap<TexPoolKey, Vec<PooledTex>>,
    tex_pool_bytes: u64,
    tex_pool_count: usize,
    tex_pool_seq: u64,
    tex_pool_hits: u64,
    tex_pool_parks: u64,
    cb_retirement: Arc<CbRetirementState>,
    tex_last_cb_seq: IdMap<u64>,
    /// Highest CB sequence that may access unlisted/bindless/unbound resources (`cb_gpu_touched_all`,
    /// `!client_has_touch`, or any pipeline with `reads_unbound_resources || writes_unbound_resources`).
    last_unbound_cb_seq: u64,
    /// Pipeline IDs whose interface may read or write unbound resources (bindless/argument buffers).
    pipe_reads_unbound: IdSet,
    pending_tex_retirements: VecDeque<PendingTexRetirement>,
    pending_tex_retirement_bytes: u64,
    /// Active direct-SPIR-V `DKSV` pass bindings for real Vulkan execution without `skip_draws`.
    dksv_pass: RefCell<DksvPassBindings>,
    tex_view_parent: IdMap<u64>,
    tex_child_views: IdMap<u32>,
}

const MAX_TEX_POOL_SINGLE_BYTES: u64 = 16 << 20;
const MAX_TEX_POOL_TOTAL_BYTES: u64 = 192 << 20;
const MAX_TEX_POOL_ENTRIES: usize = 384;
const MAX_PENDING_TEX_RETIREMENT_BYTES: u64 = 128 << 20;

const MAX_PASS_SHADOW_SLOTS: usize = 2;
const MAX_SEEN_SHADOW_KEYS: usize = 4;
const MIN_PASS_SHADOW_DIM: u32 = 64;
const MAX_PASS_SHADOW_BYTES: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PassShadowKey {
    queue: u64,
    digest: [u64; 2],
    width: u32,
    height: u32,
    format_raw: u32,
}

struct PassContentShadow {
    key: PassShadowKey,
    alpha_state: TexAlphaState,
    // Drop `tex` before `_index` so the descriptor index is released only after VkImageView dies.
    tex: Texture,
    _index: Option<Arc<HeldIndex>>,
}

enum SubpassElisionPlan {
    SameTarget {
        cache_key: (u64, u32, u32),
        digest: [u64; 2],
    },
    ShadowCopy {
        key: PassShadowKey,
        dst_id: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TexPoolKey {
    storage_mode: StorageMode,
    pixel_format: PixelFormat,
    texture_type: TextureType,
    width: u32,
    height: u32,
    depth: u32,
    mipmap_level_count: u32,
    array_length: u32,
    sample_count: u32,
    usage: TextureUsage,
}

impl TexPoolKey {
    fn from_desc(desc: &TextureDescriptor) -> Option<Self> {
        if !matches!(desc.storage_mode, StorageMode::Private | StorageMode::Shared)
            || desc.swizzle != TextureSwizzleChannels::DEFAULT
            || tex_bytes(desc) > MAX_TEX_POOL_SINGLE_BYTES
        {
            return None;
        }
        Some(Self {
            storage_mode: desc.storage_mode,
            pixel_format: desc.pixel_format,
            texture_type: desc.texture_type,
            width: desc.width,
            height: desc.height,
            depth: desc.depth,
            mipmap_level_count: desc.mipmap_level_count,
            array_length: desc.array_length,
            sample_count: desc.sample_count,
            usage: desc.usage,
        })
    }
}

struct PooledTex {
    tex: Texture,
    index: Option<Arc<HeldIndex>>,
    bytes: u64,
    last_used_seq: u64,
}

#[derive(Default)]
struct QueueStat {
    cbs: std::sync::atomic::AtomicU64,
    passes: std::sync::atomic::AtomicU64,
    wall_ns: std::sync::atomic::AtomicU64,
}

/// x86Sim RAM 2: where a buffer's or texture's bytes live.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// a buffer the runtime allocated (no fd): host-visible system memory
    BufOwn,
    /// a guest memfd imported without a copy (VK_EXT_external_memory_host): the guest's pages
    BufImported,
    /// a guest memfd the runtime mirrors in its own memory (import refused)
    BufMirror,
    /// a snapshot copy metalhostd syncs with BUF_WRITE/BUF_READ
    BufCopy,
    /// a texture with memory of its own, Private (VRAM)
    TexPrivate,
    /// a texture with memory of its own, host-visible
    TexShared,
    /// a texture over a buffer's bytes (an IOSurface plane): no memory of its own
    TexOverBuf,
    /// a texture view
    TexView,
    /// a VRAM proxy of an IOSurface render target
    TexProxy,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct InFlightBufCount {
    /// Count of in-flight CBs that MUST drain on `BUF_WRITE` / mirror sync: any non-wait CB
    /// referencing the buffer (directly or via `sync.exposed`), or any `C_WAIT` CB directly
    /// referencing the buffer (`cb_access.reads`, `writes`, `gpu_written`, `proxy_ranges`).
    blocking: u32,
    /// Count of in-flight CBs with an unsignaled `C_WAIT` that ONLY include this buffer
    /// conservatively via `self.sync.exposed`. Does NOT trigger `drain_in_flight_guest_cbs()`
    /// in `BUF_WRITE` (preventing cross-queue `C_SIGNAL` deadlocks), while still marking the
    /// buffer non-idle for `pre_snapshot` diff elision.
    wait_exposed: u32,
}

/// Classifies buffers tracked by a GPU CB into `(blocking_bufs, wait_exposed_bufs)`:
/// - Direct references (`reads`, `writes`, `gpu_written`, `proxy_bufs`) ALWAYS go into `blocking`.
/// - Conservatively `exposed` buffers go into `blocking` on non-wait CBs, and into `wait_exposed`
///   when `cb_has_unsignaled_wait` is true so `BUF_WRITE` ahead of a cross-queue signaling CB
///   never deadlocks draining the waiting CB.
fn classify_cb_tracked_bufs<'a>(
    track_sync: bool,
    cb_has_unsignaled_wait: bool,
    reads: impl IntoIterator<Item = &'a u64>,
    writes: impl IntoIterator<Item = &'a u64>,
    exposed: impl IntoIterator<Item = &'a u64>,
    gpu_written: impl IntoIterator<Item = &'a u64>,
    proxy_bufs: impl IntoIterator<Item = &'a u64>,
) -> (Vec<u64>, Vec<u64>) {
    let mut blocking = Vec::new();
    let mut wait_exposed = Vec::new();
    let mut seen = IdSet::default();
    if track_sync {
        for &b in reads.into_iter().chain(writes) {
            if seen.insert(b) {
                blocking.push(b);
            }
        }
    }
    for &b in gpu_written.into_iter().chain(proxy_bufs) {
        if seen.insert(b) {
            blocking.push(b);
        }
    }
    if track_sync {
        for &b in exposed {
            if seen.insert(b) {
                if cb_has_unsignaled_wait {
                    wait_exposed.push(b);
                } else {
                    blocking.push(b);
                }
            }
        }
    }
    (blocking, wait_exposed)
}

fn inc_in_flight_bufs(map: &mut IdMap<InFlightBufCount>, blocking: &[u64], wait_exposed: &[u64]) {
    for &b in blocking {
        map.entry(b).or_default().blocking += 1;
    }
    for &b in wait_exposed {
        map.entry(b).or_default().wait_exposed += 1;
    }
}

fn dec_in_flight_bufs(map: &mut IdMap<InFlightBufCount>, blocking: &[u64], wait_exposed: &[u64]) {
    for &b in blocking {
        if let Some(c) = map.get_mut(&b) {
            c.blocking = c.blocking.saturating_sub(1);
            if c.blocking == 0 && c.wait_exposed == 0 {
                map.remove(&b);
            }
        }
    }
    for &b in wait_exposed {
        if let Some(c) = map.get_mut(&b) {
            c.wait_exposed = c.wait_exposed.saturating_sub(1);
            if c.blocking == 0 && c.wait_exposed == 0 {
                map.remove(&b);
            }
        }
    }
}

fn buf_has_blocking_in_flight(map: &IdMap<InFlightBufCount>, buf_id: u64) -> bool {
    map.get(&buf_id).is_some_and(|c| c.blocking > 0)
}

fn buf_has_any_in_flight(map: &IdMap<InFlightBufCount>, buf_id: u64) -> bool {
    map.get(&buf_id).is_some_and(|c| c.blocking > 0 || c.wait_exposed > 0)
}

fn check_func_new_const_count(nconst: u32, remaining_bytes: usize) -> Res<()> {
    if (nconst as u64)
        .checked_mul(16)
        .is_none_or(|need| need > remaining_bytes as u64)
    {
        return Err("truncated FUNC_NEW".into());
    }
    Ok(())
}

/// Validates a client-supplied buffer fd before `mmap` so truncated/undersized files or
/// non-regular fds (e.g. `/dev/null`, pipes, directories) are rejected cleanly instead of
/// triggering `SIGBUS` inside `mtlvk`.
#[cfg(unix)]
fn validate_buf_fd_bounds(fd: std::os::unix::io::RawFd, off: u64, length: u64) -> Res<libc::stat> {
    // SAFETY: `fstat` on a valid open file descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(format!("buf_new fstat: {}", std::io::Error::last_os_error()));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("buf_new fd is not a regular file".into());
    }
    if st.st_size < 0 {
        return Err(format!("buf_new negative file size {}", st.st_size));
    }
    let file_size = st.st_size as u64;
    // Non-private mmap maps `length.max(1)` bytes starting at `off`; require at least `length.max(1)`
    // bytes of backing file so a 0-length / EOF-offset mmap can never fault with SIGBUS.
    let need_len = length.max(1);
    let end = off
        .checked_add(need_len)
        .ok_or_else(|| format!("buf_new offset+length overflow: off={off} length={length}"))?;
    if end > file_size {
        return Err(format!(
            "buf_new backing too small: need {end} bytes (off={off} len={length}), file is {file_size} bytes"
        ));
    }
    Ok(st)
}

/// CPU broker-blit clear-elision predicate: when a pass has an un-emitted `pending_clear`,
/// a `PremulSrcOver` draw with a non-opaque cutout (`has_hole_dst`) MUST NOT bypass the clear
/// because `try_execute_cpu_broker_blit` blends the hole directly over stale destination pixels.
fn cpu_broker_clear_ok(
    has_pending_clear: bool,
    is_full_target: bool,
    has_hole_dst: bool,
    cpu_premul_only: bool,
    dst_is_clear_zero: bool,
) -> bool {
    !has_pending_clear || (is_full_target && !has_hole_dst && (!cpu_premul_only || dst_is_clear_zero))
}

/// Emitting the 4 opaque strips `D \ H` BEFORE opening the Hole render pass is only safe when
/// the Hole render pass will either preserve `D \ H` via `LoadAction::Load` or restrict
/// `LOAD_OP_CLEAR`/`LOAD_OP_DONT_CARE` strictly to `H` via `KNOBS.scoped_render_area`.
fn should_strip_first(
    pass_opened: bool,
    is_full_target: bool,
    scoped_render_area: bool,
    load_action: LoadAction,
) -> bool {
    !pass_opened && is_full_target && (scoped_render_area || load_action == LoadAction::Load)
}

/// Intervening subpass elision during Load-pass coalescing lookahead: Pass 0 (targeting
/// `target_root`) has NOT yet bumped `tex_gen_state`, so any candidate pass that reads
/// `target_root` (or any root written by a hoisted pass) MUST NOT be elided against stale gens.
fn subpass_elide_between_safe(
    target_root: u64,
    hoisted_written_roots: &IdSet,
    cand_reads: &IdSet,
) -> bool {
    !cand_reads.contains(&target_root)
        && (hoisted_written_roots.is_empty()
            || cand_reads.iter().all(|r| !hoisted_written_roots.contains(r)))
}

fn tex_bytes(d: &TextureDescriptor) -> u64 {
    let bpp = uncompressed_bpp(d.pixel_format).max(4);
    let base = u64::from(d.width)
        .saturating_mul(u64::from(d.height))
        .saturating_mul(u64::from(d.depth))
        .saturating_mul(u64::from(d.array_length))
        .saturating_mul(u64::from(d.sample_count))
        .saturating_mul(bpp);
    if d.mipmap_level_count > 1 {
        base.saturating_mul(4) / 3
    } else {
        base
    }
}

/// Handles `OBJ_DEL` of a `SharedEvent` while command buffers may be in flight.
/// If no in-flight CB will signal this event, nobody can ever signal it again once removed from `objs`,
/// so force-signal it immediately to `u64::MAX` so waiting CBs retire their `FlightGuard`s and global
/// `INDICES` never freezes. Otherwise retain it in `deleted_events` so `State::drop` guarantees wakeup
/// if the client disconnects before the signaling CB finishes.
fn handle_deleted_event<E: SignalableEvent>(
    ev: E,
    has_in_flight_cbs: bool,
    has_in_flight_signal: bool,
    deleted_events: &mut Vec<E>,
) -> bool {
    if !has_in_flight_cbs || ev.signaled_value() == u64::MAX {
        return false;
    }
    if has_in_flight_signal {
        deleted_events.push(ev);
        false
    } else {
        ev.set_signaled_value(u64::MAX);
        true
    }
}

fn force_signal_deleted_events<E: SignalableEvent>(deleted_events: &mut Vec<E>) {
    for ev in deleted_events.drain(..) {
        if ev.signaled_value() < u64::MAX {
            ev.set_signaled_value(u64::MAX);
        }
    }
}

/// Inserts or reuses a refcounted `shared_vram` entry, cloning its `Arc<H>` into `idx[id]`
/// so identity `TEX_VIEW`s over any proxy keep the set-1 descriptor slot alive until all views drop.
fn shared_vram_attach<K: Eq + std::hash::Hash + Copy, T, H>(
    shared_vram: &mut HashMap<K, (T, Option<Arc<H>>)>,
    proxy_keys: &mut IdMap<K>,
    idx: &mut IdMap<Arc<H>>,
    id: u64,
    key: K,
    tex: T,
) {
    let held = if let Some((_, existing_held)) = shared_vram.get(&key) {
        existing_held.clone()
    } else {
        let h = idx.get(&id).cloned();
        shared_vram.insert(key, (tex, h.clone()));
        h
    };
    if let Some(h) = held {
        idx.entry(id).or_insert(h);
    }
    proxy_keys.insert(id, key);
}

fn shared_vram_detach<K: Eq + std::hash::Hash + Copy, T, H>(
    shared_vram: &mut HashMap<K, (T, Option<Arc<H>>)>,
    proxy_keys: &IdMap<K>,
    key: K,
) {
    if !proxy_keys.values().any(|o| *o == key) {
        shared_vram.remove(&key);
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.conn_closed.store(true, std::sync::atomic::Ordering::Release);
        // Unblock any in-flight CB waiting on a live or previously-OBJ_DEL'd SharedEvent so its
        // FlightGuard retires from global INDICES and its resource clones drop cleanly on disconnect.
        for obj in self.objs.values() {
            if let Obj::Event(ev) = obj {
                if ev.signaled_value() < u64::MAX {
                    ev.set_signaled_value(u64::MAX);
                }
            }
        }
        force_signal_deleted_events(&mut self.deleted_events);
        notify_wait_timeout_monitor();
        if let Some(diag) = &self.surface_diag {
            diag.report(self.conn, true);
        }
        self.dksv_pass.borrow_mut().clear_compute();
        self.dksv_pass.borrow_mut().clear_render();
        self.pending_tex_retirements.clear();
        self.pending_tex_retirement_bytes = 0;
        self.objs.clear();
        for (_, key) in self.sampler_keys.drain() {
            give_sampler(&key);
        }
        self.proxies.clear();
        self.shared_vram.clear();
        self.idx.clear();
    }
}

/// x86Sim Speed 7: SIGUSR1 bumps this; each connection prints its object counts on its next request.
pub static STATS_REQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl State {
    fn print_stats(&self) {
        let mut n = [0usize; 10];
        let mut buf_bytes = 0u64;
        for o in self.objs.values() {
            let k = match o {
                Obj::Buf(b) => {
                    buf_bytes += b.length();
                    0
                }
                Obj::Tex(_) => 1,
                Obj::Queue(_) => 2,
                Obj::Event(_) => 3,
                Obj::Lib(_) | Obj::DksvLib(_) => 4,
                Obj::Func(_) | Obj::DksvFunc(_) => 5,
                Obj::Pso(_) | Obj::DksvPso(_) | Obj::PsoFailed => 6,
                Obj::Sampler(_) => 7,
                Obj::Rps(_) | Obj::DksvRps(_) | Obj::RpsFailed => 8,
                Obj::Dss(_) => 9,
            };
            n[k] += 1;
        }
        let lib: usize = self.lib_bytes.values().map(|v| v.len()).sum();
        let mirror: usize = self.mirrors.values().map(|m| m.len).sum();
        let mut by: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
        for (k, b) in self.kinds.values() {
            let e = by.entry(format!("{k:?}")).or_default();
            e.0 += 1;
            e.1 += b;
        }
        let shared_vram: u64 = self.shared_vram.values().map(|(t, _)| tex_bytes(t.descriptor())).sum();
        let kinds: Vec<String> = by.iter().map(|(k, (n, b))| format!("{k} {n}/{}MB", b >> 20)).collect();
        eprintln!("mtlvk stats: kinds [{}] shared_vram {} MB", kinds.join(", "), shared_vram >> 20);
        eprintln!(
            "mtlvk stats: buf {} ({} MB) tex {} queue {} event {} lib {} func {} pso {} sampler {} rps {} dss {} | lib_bytes {} ({} MB) func_src {} mirrors {} ({} MB) proxies {} shared_vram {}",
            n[0],
            buf_bytes >> 20,
            n[1],
            n[2],
            n[3],
            n[4],
            n[5],
            n[6],
            n[7],
            n[8],
            n[9],
            self.lib_bytes.len(),
            lib >> 20,
            self.func_src.len(),
            self.mirrors.len(),
            mirror >> 20,
            self.proxies.len(),
            self.shared_vram.len()
        );
        // the runtime's cumulative counts (pipelines made and the waits for them, translations, GPU time, ...): two
        // dumps' difference is what happened between them (SIGUSR1 before and after a lag)
        eprintln!("mtlvk stats: conn{} {}: {} command buffers committed", self.conn, self.peer, self.commits);
        eprintln!(
            "mtlvk stats: conn{} broker_views_created={} empty_passes_elided={} unchanged_subpasses_elided={} quad_clears_folded={} quad_blits_bypassed={} quad_hole_blits_bypassed={} quad_uniforms_rejected={} scoped_ra={} scoped_ra_saved_mpx={:.1} coalesced_load_passes={} coalesce_rej={}/{}/{}/{}/{}/{}/{}/{} coalesce_haz={}/{}/{}/{} coalesce_peek={}/{}/{}/{} tex_pool_hits={} tex_pool_parks={} cpu_premul_blits={} cpu_copy_blits={} empty_cbs_elided={} scratch_stencils_stripped={} scratch_stencil_clears_elided={} shadow_passes_copied={} elision_rej={}/{}/{}/{}/{}/{}/{}/{}",
            self.conn,
            self.broker_views_created,
            self.empty_passes_elided.get(),
            self.unchanged_subpasses_elided.get(),
            self.quad_clears_folded.get(),
            self.quad_blits_bypassed.get(),
            self.quad_hole_blits_bypassed.get(),
            self.quad_uniforms_rejected.get(),
            self.scoped_render_areas.get(),
            self.scoped_render_area_saved_px.get() as f64 / 1_000_000.0,
            self.coalesced_load_passes.get(),
            self.coalesce_rej[0].get(),
            self.coalesce_rej[1].get(),
            self.coalesce_rej[2].get(),
            self.coalesce_rej[3].get(),
            self.coalesce_rej[4].get(),
            self.coalesce_rej[5].get(),
            self.coalesce_rej[6].get(),
            self.coalesce_rej[7].get(),
            self.coalesce_haz[0].get(),
            self.coalesce_haz[1].get(),
            self.coalesce_haz[2].get(),
            self.coalesce_haz[3].get(),
            self.coalesce_peek[0].get(),
            self.coalesce_peek[1].get(),
            self.coalesce_peek[2].get(),
            self.coalesce_peek[3].get(),
            self.tex_pool_hits,
            self.tex_pool_parks,
            self.cpu_premul_blits.get(),
            self.cpu_copy_blits.get(),
            self.empty_cbs_elided,
            self.scratch_stencils_stripped.get(),
            self.scratch_stencil_clears_elided.get(),
            self.shadow_passes_copied.get(),
            self.elision_rej[0].get(),
            self.elision_rej[1].get(),
            self.elision_rej[2].get(),
            self.elision_rej[3].get(),
            self.elision_rej[4].get(),
            self.elision_rej[5].get(),
            self.elision_rej[6].get(),
            self.elision_rej[7].get(),
        );
        let mut qrows: Vec<(u64, u64, u64, u64)> = self
            .queue_stats
            .iter()
            .map(|(&qid, s)| {
                (
                    qid,
                    s.cbs.load(std::sync::atomic::Ordering::Relaxed),
                    s.passes.load(std::sync::atomic::Ordering::Relaxed),
                    s.wall_ns.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
            .collect();
        qrows.sort_by_key(|r| r.0);
        for (qid, cbs, passes, wall_ns) in qrows {
            eprintln!(
                "mtlvk stats: conn{} queue {} cbs={} passes={} wall_ms={:.1}",
                self.conn,
                qid,
                cbs,
                passes,
                wall_ns as f64 / 1e6
            );
        }
        let m = self.device.counters().metrics();
        eprintln!("mtlvk metrics: {m:?}");
        if let Some(diag) = &self.surface_diag {
            diag.report(self.conn, false);
            eprintln!(
                concat!(
                    "{{\"event\":\"mtlvk_surface_zero_copy\",\"pid\":{},\"conn\":{},\"final\":false,",
                    "\"fresh_host_textures\":{},\"unpublished_textures_staged\":{},",
                    "\"over_copies_imported\":{},\"over_copy_bytes_imported\":{}}}"
                ),
                std::process::id(), self.conn, m.fresh_host_textures, m.unpublished_textures_staged,
                m.over_copies_imported, m.over_copy_bytes_imported
            );
        }
    }
}

#[cfg(unix)]
const PAGE: u64 = 4096;
static DUMPED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// x86Sim: smallest render target (in pixels) drawn in VRAM (MTLVK_VRAM_MIN_PIXELS, default 200,000: covers
/// 1x/2x/3x iPhone & iPad full-screen surfaces and compositor passes including 1x 402x874 = 351,348 px).
/// Smaller surfaces stay in their host pages: iconservicesagent's icons (<= 192x192 = 36,864 px, CPU-written
/// surfaces it later draws into) came out gray when proxied, as the proxy missed the CPU's writes.
const DEFAULT_VRAM_MIN_PIXELS: u64 = 200_000;

fn vram_min_pixels_for(env_val: Option<&str>) -> u64 {
    env_val.and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_VRAM_MIN_PIXELS)
}

static VRAM_MIN_PIXELS: std::sync::LazyLock<u64> =
    std::sync::LazyLock::new(|| vram_min_pixels_for(std::env::var("MTLVK_VRAM_MIN_PIXELS").ok().as_deref()));

/// x86Sim: MTLVK_TIMING=1: per command buffer, the time to encode it (CB_COMMIT received -> committed), from commit
/// to the completed handler, and the GPU's own time; a summary (avg/p50/p95/max in ms) every 300 command buffers.
static TIMING: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("MTLVK_TIMING").is_some());
static TIMES: Mutex<Vec<(f64, f64, f64)>> = Mutex::new(Vec::new());
fn timing_add(enc: f64, done: f64, gpu: f64) {
    let mut t = TIMES.lock().unwrap();
    t.push((enc, done, gpu));
    if t.len() < 300 {
        return;
    }
    let col = |f: &dyn Fn(&(f64, f64, f64)) -> f64| {
        let mut v: Vec<f64> = t.iter().map(f).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let avg = v.iter().sum::<f64>() / v.len() as f64;
        format!("avg {:.2} p50 {:.2} p95 {:.2} max {:.2}", avg, v[v.len() / 2], v[v.len() * 95 / 100], v[v.len() - 1])
    };
    eprintln!("mtlvk timing ({} cbs, ms): encode {} | commit->done {} | gpu {}", t.len(), col(&|x| x.0), col(&|x| x.1), col(&|x| x.2));
    t.clear();
}

fn vram_targets_for(_is_cpu: bool, env_val: Option<&str>) -> bool {
    // Keep VRAM render-target proxies enabled by default on Lavapipe too: disabling them
    // routes non-broker HostMemory IOSurfaces through OverCause::HostMemory OverCopy
    // (9,192 buffer<->image copies / 51.67 GB per 150s ABBA v8 leg).
    env_val.map(|v| v != "0").unwrap_or(true)
}

fn should_reuse_broker_root(root: &TextureDescriptor, desc: &TextureDescriptor) -> bool {
    desc.pixel_format == root.pixel_format
        && desc.texture_type == root.texture_type
        && desc.swizzle == root.swizzle
        && root.mipmap_level_count == 1
        && root.array_length == 1
}

/// Returns true when a `newTextureViewWithPixelFormat:...` call requests an exact identity view
/// over `parent` (same pixel format, texture type, full mip/slice range, and identity/no swizzle).
#[allow(clippy::too_many_arguments)]
fn is_identity_texture_view(
    parent: &TextureDescriptor,
    pf: PixelFormat,
    tt: TextureType,
    l0: u64,
    ln: u64,
    s0: u64,
    sn: u64,
    swz: Option<TextureSwizzleChannels>,
) -> bool {
    let total_slices = match parent.texture_type {
        TextureType::Cube | TextureType::CubeArray => u64::from(parent.array_length) * 6,
        _ => u64::from(parent.array_length),
    };
    let swz_ok = match swz {
        None => true,
        Some(s) => s == TextureSwizzleChannels::DEFAULT,
    };
    pf == parent.pixel_format
        && tt == parent.texture_type
        && l0 == 0
        && ln == u64::from(parent.mipmap_level_count)
        && s0 == 0
        && sn == total_slices
        && swz_ok
}

/// Pure check for whether `queue` needs to wait on `helper_epoch` without mutating `queue_epochs`
/// (callers commit the epoch only after `cb.commit()` succeeds so a failed CB never drops the wait).
fn pending_helper_wait_epoch(queue_epochs: &IdMap<u64>, queue: u64, helper_epoch: u64) -> Option<u64> {
    if helper_epoch == 0 {
        return None;
    }
    (queue_epochs.get(&queue).copied().unwrap_or(0) < helper_epoch).then_some(helper_epoch)
}

/// Returns `Some(helper_epoch)` when `queue` has not yet waited on the latest async helper blit epoch,
/// recording the updated epoch for `queue` so subsequent commits on the same queue skip redundant waits.
#[cfg(all(test, unix))]
fn helper_wait_epoch(queue_epochs: &mut IdMap<u64>, queue: u64, helper_epoch: u64) -> Option<u64> {
    let ep = pending_helper_wait_epoch(queue_epochs, queue, helper_epoch)?;
    queue_epochs.insert(queue, ep);
    Some(ep)
}

impl State {
    pub fn new(device: Device, out: Sink) -> Res<State> {
        Self::new_for_gpu(device, out, false)
    }

    pub fn new_for_gpu(device: Device, out: Sink, is_cpu: bool) -> Res<State> {
        let helper = device.new_command_queue(64).map_err(err("helper queue"))?;
        let helper_event = device.new_event().map_err(err("helper event"))?;
        let vram_targets = vram_targets_for(is_cpu, std::env::var("MTLVK_VRAM_TARGETS").ok().as_deref());
        if vram_targets {
            eprintln!("mtlvk: render targets over IOSurfaces are drawn in VRAM (MTLVK_VRAM_TARGETS)");
        }
        Ok(State {
            device,
            diag_mode: crate::diag::MtlvkDiagMode::None,
            surface_diag: None,
            objs: IdMap::default(),
            skip_draws: Cell::new(false),
            mirrors: IdMap::default(),
            copied_bufs: IdMap::default(),
            push_readback: false,
            shader_write_masks: false,
            client_has_touch: false,
            sync: BufferSyncTracker::default(),
            cb_access: CbBufferAccess::default(),
            helper,
            helper_event,
            helper_epoch: 0,
            queue_helper_epoch: IdMap::default(),
            last_helper_cb: None,
            pending_helper: None,
            helper_read_bufs: Vec::new(),
            helper_written_tex: Vec::new(),
            helper_written_vram: Vec::new(),
            helper_written_bufs: Vec::new(),
            out,
            log: std::env::var_os("MTLVK_LOG").is_some(),
            lib_bytes: IdMap::default(),
            func_src: IdMap::default(),
            vram_targets,
            is_cpu,
            conn_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            in_flight_gpu_cbs: Arc::new(InFlightTracker::new()),
            proxies: IdMap::default(),
            idx: IdMap::default(),
            sampler_keys: IdMap::default(),
            proxy_views: IdMap::default(),
            shared_vram: HashMap::new(),
            proxy_keys: IdMap::default(),
            broker_views_created: 0,
            broker_planes: IdMap::default(),
            broker_plane_aliases: IdMap::default(),
            buf_keys: IdMap::default(),
            written: Default::default(),
            stats_seen: 0,
            kinds: IdMap::default(),
            conn: 0,
            peer: String::new(),
            commits: 0,
            queue_stats: HashMap::new(),
            queue_tails: HashMap::new(),
            queue_last_cb: HashMap::new(),
            orphaned_in_flight_cbs: Vec::new(),
            in_flight_buf_counts: Arc::new(Mutex::new(IdMap::default())),
            in_flight_buf_counts_nonempty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            in_flight_event_signals: Arc::new(Mutex::new(IdMap::default())),
            deleted_events: Vec::new(),
            cmds_scratch: Vec::new(),
            empty_cbs_elided: 0,
            pso_names: IdMap::default(),
            rps_meta: IdMap::default(),
            rps_has_stencil: IdMap::default(),
            rps_has_depth: IdMap::default(),
            dss_uses_stencil: IdMap::default(),
            dss_uses_depth: IdMap::default(),
            elision_pso: IdMap::default(),
            tex_gen_state: RefCell::new(TexGenState::default()),
            pending_gpu_written_bufs: IdSet::default(),
            unchanged_subpasses_elided: Cell::new(0),
            pass_content_shadows: Vec::new(),
            seen_shadow_keys: Vec::new(),
            scratch_stencils_stripped: Cell::new(0),
            scratch_stencil_clears_elided: Cell::new(0),
            shadow_passes_copied: Cell::new(0),
            elision_rej: std::array::from_fn(|_| Cell::new(0)),
            skia_quad_logs: Cell::new(0),
            opaque_tex: RefCell::new(IdMap::default()),
            empty_passes_elided: Cell::new(0),
            quad_clears_folded: Cell::new(0),
            quad_blits_bypassed: Cell::new(0),
            quad_hole_blits_bypassed: Cell::new(0),
            quad_uniforms_rejected: Cell::new(0),
            scoped_render_areas: Cell::new(0),
            scoped_render_area_saved_px: Cell::new(0),
            coalesced_load_passes: Cell::new(0),
            coalesce_rej: std::array::from_fn(|_| Cell::new(0)),
            coalesce_haz: std::array::from_fn(|_| Cell::new(0)),
            coalesce_peek: std::array::from_fn(|_| Cell::new(0)),
            cpu_premul_blits: Cell::new(0),
            cpu_copy_blits: Cell::new(0),
            tex_pool: HashMap::new(),
            tex_pool_bytes: 0,
            tex_pool_count: 0,
            tex_pool_seq: 0,
            tex_pool_hits: 0,
            tex_pool_parks: 0,
            cb_retirement: Arc::new(CbRetirementState::new()),
            tex_last_cb_seq: IdMap::default(),
            last_unbound_cb_seq: 0,
            pipe_reads_unbound: IdSet::default(),
            pending_tex_retirements: VecDeque::new(),
            pending_tex_retirement_bytes: 0,
            dksv_pass: RefCell::new(DksvPassBindings::default()),
            tex_view_parent: IdMap::default(),
            tex_child_views: IdMap::default(),
        })
    }

    #[inline]
    fn is_tex_gpu_idle(&self, tex_id: u64) -> bool {
        let last_seq = self
            .tex_last_cb_seq
            .get(&tex_id)
            .copied()
            .unwrap_or(0)
            .max(self.last_unbound_cb_seq);
        self.cb_retirement.is_seq_retired(last_seq)
    }

    /// Unified M3.2 broker strip retirement check: verifies neither `src_root` nor `dst_root`
    /// is referenced by any in-flight GPU CB (explicit or unbound/bindless) on this connection.
    #[inline]
    fn is_surface_pair_idle_for_cpu_broker(&self, src_root: u64, dst_root: u64) -> bool {
        self.is_tex_gpu_idle(src_root) && self.is_tex_gpu_idle(dst_root)
    }

    /// Promotes deferred `TexShared` retirements whose last GPU CB has completed into `tex_pool`
    /// using a single lock-free `Acquire` load (zero duplicate Vulkan fence polling).
    fn reap_retired_textures(&mut self) {
        if self.pending_tex_retirements.is_empty() {
            return;
        }
        let safe = self.cb_retirement.safe_retired_seq();
        let mut remaining = VecDeque::with_capacity(self.pending_tex_retirements.len());
        let mut remaining_bytes = 0u64;
        while let Some(entry) = self.pending_tex_retirements.pop_front() {
            if entry.retire_after_seq <= safe {
                self.tex_pool_park(entry.key, entry.tex, entry.index, entry.bytes);
            } else {
                remaining_bytes = remaining_bytes.saturating_add(entry.bytes);
                remaining.push_back(entry);
            }
        }
        self.pending_tex_retirements = remaining;
        self.pending_tex_retirement_bytes = remaining_bytes;
    }

    /// Returns the lock-free cross-connection `TexAlphaState` for mip 0 / slice 0 of texture `id`.
    /// Conservatively returns `NonOpaque` for non-default swizzle or unknown writes.
    fn tex_alpha_state(&self, id: u64) -> TexAlphaState {
        if let Ok(t) = self.tex(id) {
            if t.descriptor().swizzle != TextureSwizzleChannels::DEFAULT {
                return TexAlphaState::NonOpaque;
            }
        }
        let root = *self.proxy_views.get(&id).unwrap_or(&id);
        if let Some(plane) = self.broker_planes.get(&id).or_else(|| self.broker_planes.get(&root)) {
            return TexAlphaState::decode_u64(plane.alpha_state.load(std::sync::atomic::Ordering::Acquire));
        }
        self.opaque_tex.borrow().get(&root).copied().unwrap_or(TexAlphaState::NonOpaque)
    }

    fn is_tex_opaque_alpha(&self, id: u64) -> bool {
        self.tex_alpha_state(id) == TexAlphaState::Opaque
    }

    /// Updates the `TexAlphaState` invariant for texture `id` (and its shared `BrokerPlane`, if any).
    fn set_tex_alpha_state(&self, id: u64, state: TexAlphaState) {
        if id == 0 {
            return;
        }
        let root = *self.proxy_views.get(&id).unwrap_or(&id);
        if let Some(plane) = self.broker_planes.get(&id).or_else(|| self.broker_planes.get(&root)) {
            plane.alpha_state.store(state.encode_u64(), std::sync::atomic::Ordering::Release);
        }
        let mut map = self.opaque_tex.borrow_mut();
        if state != TexAlphaState::NonOpaque {
            map.insert(root, state);
            if id != root {
                map.insert(id, state);
            }
        } else {
            map.remove(&root);
            if id != root {
                map.remove(&id);
            }
        }
    }

    fn set_tex_opaque_alpha(&self, id: u64, val: bool) {
        self.set_tex_alpha_state(id, if val { TexAlphaState::Opaque } else { TexAlphaState::NonOpaque });
    }

    /// Conservatively invalidates `alpha_state` and `tex_gen_state` for every texture backed by
    /// `buf_id` — both Linux `BrokerPlane` shared surfaces and Windows `caps=0` `TexProxy`/`TexOverBuf`
    /// textures (including `< 200k px` glass pills, badges, and Skia layers) so `quad_fast` and subpass
    /// elision never observe stale opaque alpha or stale texture generations after `BUF_WRITE`.
    fn invalidate_buf_opaque_alpha(&self, buf_id: u64) {
        if let Some(plane) = self.broker_planes.get(&buf_id) {
            plane.alpha_state.store(0, std::sync::atomic::Ordering::Release);
        }
        let backed = self.sync.textures_backed_by(buf_id);
        if !backed.is_empty() {
            let mut tg = self.tex_gen_state.borrow_mut();
            for tid in backed {
                self.set_tex_opaque_alpha(tid, false);
                tg.bump(tid);
            }
        }
    }

    /// Waits for all in-flight guest GPU command buffers on every queue (including deleted queues)
    /// AND their completion-handler host readbacks (`to_host_mirrors` / `push_readbacks`) to finish.
    /// Called only when a host `BUF_WRITE` targets a buffer still referenced by an in-flight CB,
    /// guaranteeing strict GPU -> readback -> CPU -> helper-blit ordering with zero races on `caps=0`.
    fn drain_in_flight_guest_cbs(&mut self) {
        if self.in_flight_gpu_cbs.count() == 0 {
            self.queue_last_cb.clear();
            self.orphaned_in_flight_cbs.clear();
            if self
                .in_flight_buf_counts_nonempty
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                self.in_flight_buf_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
            }
            self.pending_gpu_written_bufs.clear();
            self.reap_retired_textures();
            return;
        }
        let cbs: Vec<CommandBuffer> = self
            .queue_last_cb
            .drain()
            .map(|(_, cb)| cb)
            .chain(self.orphaned_in_flight_cbs.drain(..))
            .collect();
        for cb in cbs {
            let _ = cb.wait_until_completed();
        }
        // Also wait for every completion handler to finish reading `buf.contents()` (`to_host_mirrors`
        // and `push_readbacks`), because `wait_until_completed()` returns on GPU fence signal before
        // the completion-handler thread finishes its CPU readback slice.
        self.in_flight_gpu_cbs.wait_zero();
        if self
            .in_flight_buf_counts_nonempty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.in_flight_buf_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        self.pending_gpu_written_bufs.clear();
        self.reap_retired_textures();
    }

    /// Invalidates `alpha_state` on any writable texture bound in `active_pass` when the active
    /// render pipeline may perform shader texture writes (`may_write_texture == true` or unknown).
    fn invalidate_pass_writable_textures(&self, active_pass: &ActivePass) {
        if active_pass.writable_bound_tex.is_empty() {
            return;
        }
        let may_write = self
            .rps_meta
            .get(&active_pass.cur_rps)
            .is_none_or(|m| m.may_write_texture);
        if may_write {
            let mut tg = self.tex_gen_state.borrow_mut();
            for &tid in &active_pass.writable_bound_tex {
                self.set_tex_opaque_alpha(tid, false);
                tg.bump(tid);
            }
        }
    }

    /// Verifies runtime QuartzCore fragment `uniforms` (`s1[1]`) and `lod_bias` (`s1[2]`) over
    /// ONLY the compiler-proven live byte window (`meta.frag_buf1`, `meta.frag_buf2_used`).
    /// Increments `quad_uniforms_rejected` and logs up to 4 rejection dumps (always active even
    /// with `MTLVK_QUAD_DIAG=0`) if any draw fails the guard.
    fn check_quad_frag_uniforms<'a>(
        &self,
        meta: &RpsMeta,
        qstate: &PassQuadState<'a>,
        alpha_is_one: bool,
        dirty_bufs: &IdSet,
    ) -> bool {
        static REJECT_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if meta.frag_buf1 != QuadFragBufCheck::Unused && !matches!(qstate.s1_buf1, BufSlot::None) {
            let Some(u) = self.slot_bytes(qstate.s1_buf1, dirty_bufs) else {
                self.quad_uniforms_rejected.set(self.quad_uniforms_rejected.get() + 1);
                return false;
            };
            if let Err(why) = quad_frag_uniforms_identity_window(u, alpha_is_one, meta.frag_buf1) {
                self.quad_uniforms_rejected.set(self.quad_uniforms_rejected.get() + 1);
                if REJECT_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    let slice = &u[192.min(u.len())..224.min(u.len())];
                    let hex: Vec<String> = slice.iter().map(|b| format!("{b:02x}")).collect();
                    let f32s: Vec<String> = slice
                        .chunks_exact(4)
                        .map(|c| format!("{:.3}", f32::from_le_bytes([c[0], c[1], c[2], c[3]])))
                        .collect();
                    eprintln!(
                        "mtlvk: quad_fast uniforms rejected ({:?}, {why}, window={:?}, alpha1={alpha_is_one}): u[192..224]={} f32=[{}]",
                        meta.quad_kind,
                        meta.frag_buf1,
                        hex.join(""),
                        f32s.join(", ")
                    );
                }
                return false;
            }
        }
        if meta.quad_kind == QuadFastKind::TimgXcIsrc
            && meta.frag_buf2_used
            && !matches!(qstate.s1_buf2, BufSlot::None)
        {
            let Some(lb) = self.slot_bytes(qstate.s1_buf2, dirty_bufs) else {
                self.quad_uniforms_rejected.set(self.quad_uniforms_rejected.get() + 1);
                return false;
            };
            if lb.len() < 4 || !read_f32_le(lb, 0).is_finite() {
                self.quad_uniforms_rejected.set(self.quad_uniforms_rejected.get() + 1);
                return false;
            }
        }
        true
    }

    /// Commits `active_pass`'s `pass_alpha` outcome to its written color attachment(s) and clears
    /// per-pass tracking fields.
    fn finalize_active_pass(&self, active_pass: &mut ActivePass) {
        if active_pass.color0_writes && active_pass.color0_id != 0 {
            self.set_tex_alpha_state(active_pass.color0_id, active_pass.pass_alpha);
        }
        if active_pass.color0_resolve_writes && active_pass.color0_resolve_id != 0 {
            let resolve_state = if active_pass.color0_resolve_unorm8 && active_pass.pass_alpha == TexAlphaState::Opaque {
                TexAlphaState::Opaque
            } else {
                TexAlphaState::NonOpaque
            };
            self.set_tex_alpha_state(active_pass.color0_resolve_id, resolve_state);
        }
        for &cid in &active_pass.secondary_written_colors {
            self.set_tex_alpha_state(cid, TexAlphaState::NonOpaque);
        }
        {
            let mut tg = self.tex_gen_state.borrow_mut();
            for &aid in &active_pass.all_written_attachments {
                tg.bump(aid);
            }
            if let Some((key, digest)) = active_pass.pending_subpass_cache.take() {
                let dst_gen = tg.gen_of_root(key.0);
                tg.subpass_cache.insert(key, CachedSubpass { dst_gen, digest });
            }
        }
        active_pass.load_proxies.clear();
        active_pass.color0_id = 0;
        active_pass.color0_writes = false;
        active_pass.color0_resolve_id = 0;
        active_pass.color0_resolve_writes = false;
        active_pass.color0_resolve_unorm8 = false;
        active_pass.secondary_written_colors.clear();
        active_pass.all_written_attachments.clear();
        active_pass.pending_shadow_capture = None;
        active_pass.writable_bound_tex.clear();
        active_pass.pass_alpha = TexAlphaState::NonOpaque;
        active_pass.viewport = None;
        active_pass.multi_viewport = false;
        active_pass.s0_bufs = [(0, 0); 4];
        active_pass.s0_inline0 = None;
        active_pass.cur_rps = 0;
        active_pass.diag = None;
    }

    /// One-shot diagnostic for `MTLVK_QUAD_DIAG=1`: logs when a draw in a large BrokerPlane pass
    /// flips `pass_opaque_alpha` from `true` to `false` (capped at 6 total lines), including scissor,
    /// viewport, draw shape, and stage-0 vertex/uniform bytes to lock down Stage C cutout extraction.
    fn quad_diag_log_alpha_flip(&self, active_pass: &ActivePass, pso_id: u64, draw_desc: &str) {
        static FLIPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let Some(diag) = active_pass.diag.as_deref() else { return };
        if !diag.color0_is_broker || active_pass.pass_w < 400 {
            return;
        }
        if FLIPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 6 {
            return;
        }
        let name = self.pso_names.get(&pso_id).map_or("?", |s| s.as_ref());
        let meta = self.rps_meta.get(&pso_id);
        eprintln!(
            "mtlvk quad_diag alpha_flip: conn{} color0={:#x} {}x{} load0={} clear0_a={:.3} pso={:#x} ({name}) meta={meta:?} vp={:?} sc={:?} multi_sc={} eff={:?} {draw_desc}",
            self.conn,
            active_pass.color0_id,
            active_pass.pass_w,
            active_pass.pass_h,
            diag.pass_load0,
            diag.pass_clear0_a,
            pso_id,
            diag.viewport,
            active_pass.scissor,
            active_pass.multi_scissor,
            active_pass.effective_rect(),
        );
        for index in 0..3usize {
            let (bid, off) = diag.bufs[index];
            if bid == 0 {
                continue;
            }
            if let Ok(b) = self.buf(bid) {
                if let (Some(p), true) = (b.contents(), off < b.length()) {
                    let n = 64usize.min((b.length() - off) as usize);
                    // SAFETY: `off < b.length()` and `n <= b.length() - off`.
                    let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), n) };
                    let u32s: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                    let f32s: Vec<String> = u32s.iter().map(|&w| format!("{:.3}", f32::from_bits(w))).collect();
                    eprintln!("mtlvk quad_diag   alpha_flip s0[{index}] buf={bid:#x}+{off}: f32=[{}]", f32s.join(", "));
                }
            }
        }
    }

    /// One-shot diagnostic for `MTLVK_QUAD_DIAG=1`: dumps exact geometry/viewport/scissor/index
    /// and first 64 bytes of bound stage 0/1 buffers for `VfxU10/TimgXc_Isrc` and `Vfx/Xc` draws.
    fn quad_diag_log_draw(
        &self,
        active_pass: &ActivePass,
        meta: RpsMeta,
        draw_desc: &str,
        idx_info: Option<(u64, u64, IndexType, u32)>,
    ) {
        let Some(diag) = active_pass.diag.as_deref() else { return };
        match meta.quad_kind {
            QuadFastKind::TimgXcIsrc => {
                static SEEN: std::sync::Mutex<Option<(u32, HashMap<(u8, bool, u32, u32), u32>)>> = std::sync::Mutex::new(None);
                let src_tex = if diag.s1_tex3 != 0 { self.tex(diag.s1_tex3).ok() } else { None };
                let (sw, sh, spf) = src_tex
                    .map(|t| (t.descriptor().width, t.descriptor().height, t.descriptor().pixel_format.as_raw()))
                    .unwrap_or((0, 0, 0));
                let src_opaque = diag.s1_tex3 != 0 && self.is_tex_opaque_alpha(diag.s1_tex3);
                let src_broker = diag.s1_tex3 != 0 && self.broker_planes.contains_key(&diag.s1_tex3);
                let btag = match meta.blend {
                    RpsBlendKind::OpaqueOverwrite => 0u8,
                    RpsBlendKind::PremulSrcOver => 1u8,
                    RpsBlendKind::Other => 2u8,
                };
                let allow = {
                    let mut g = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (total, map) = g.get_or_insert_with(Default::default);
                    let entry = map.entry((btag, src_opaque, sw, sh)).or_insert(0);
                    if *total < 16 && *entry < 2 {
                        *total += 1;
                        *entry += 1;
                        true
                    } else {
                        false
                    }
                };
                if !allow {
                    return;
                }
                eprintln!(
                    "mtlvk quad_diag TimgXcIsrc: conn{} pso={:#x} blend={:?} dst={:#x} ({}x{}) src={:#x} ({}x{} f{} broker={} opaque_alpha={}) vp={:?} sc={:?} cull={} dss={:#x} {draw_desc}",
                    self.conn,
                    active_pass.cur_rps,
                    meta.blend,
                    active_pass.color0_id,
                    active_pass.pass_w,
                    active_pass.pass_h,
                    diag.s1_tex3,
                    sw,
                    sh,
                    spf,
                    src_broker,
                    src_opaque,
                    diag.viewport,
                    active_pass.scissor,
                    diag.cull,
                    diag.dss
                );
            }
            QuadFastKind::VfxXc => {
                static VFX_SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if active_pass.pass_w < 400 {
                    return;
                }
                if VFX_SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 6 {
                    return;
                }
                eprintln!(
                    "mtlvk quad_diag VfxXc: conn{} pso={:#x} blend={:?} dst={:#x} ({}x{}) load0={} vp={:?} sc={:?} cull={} dss={:#x} {draw_desc}",
                    self.conn,
                    active_pass.cur_rps,
                    meta.blend,
                    active_pass.color0_id,
                    active_pass.pass_w,
                    active_pass.pass_h,
                    diag.pass_load0,
                    diag.viewport,
                    active_pass.scissor,
                    diag.cull,
                    diag.dss
                );
            }
            QuadFastKind::None => {
                if !meta.fixed_lpf_diag {
                    return;
                }
                static FIXED_SEEN: std::sync::Mutex<Option<(u32, HashMap<u64, u32>)>> = std::sync::Mutex::new(None);
                let allow = {
                    let mut g = FIXED_SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (total, map) = g.get_or_insert_with(Default::default);
                    let entry = map.entry(active_pass.cur_rps).or_insert(0);
                    if *total < 24 && *entry < 4 {
                        *total += 1;
                        *entry += 1;
                        true
                    } else {
                        false
                    }
                };
                if !allow {
                    return;
                }
                let mut tex_desc = Vec::new();
                for (ti, &tid) in diag.s1_tex.iter().enumerate() {
                    if tid == 0 {
                        continue;
                    }
                    let (sw, sh, spf) = self
                        .tex(tid)
                        .ok()
                        .map(|t| (t.descriptor().width, t.descriptor().height, t.descriptor().pixel_format.as_raw()))
                        .unwrap_or((0, 0, 0));
                    let opaque = self.is_tex_opaque_alpha(tid);
                    let broker = self.broker_planes.contains_key(&tid);
                    tex_desc.push(format!("t{ti}={tid:#x}({sw}x{sh} f{spf} b={broker} oa={opaque})"));
                }
                eprintln!(
                    "mtlvk quad_diag FixedLpf: conn{} pso={:#x} blend={:?} dst={:#x} ({}x{}) load0={} tex=[{}] vp={:?} sc={:?} cull={} dss={:#x} {draw_desc}",
                    self.conn,
                    active_pass.cur_rps,
                    meta.blend,
                    active_pass.color0_id,
                    active_pass.pass_w,
                    active_pass.pass_h,
                    diag.pass_load0,
                    tex_desc.join(", "),
                    diag.viewport,
                    active_pass.scissor,
                    diag.cull,
                    diag.dss
                );
            }
        }
        if let Some((ib, off, it, count)) = idx_info {
            if let Ok(b) = self.buf(ib) {
                if let (Some(p), true) = (b.contents(), off < b.length()) {
                    let elem = match it {
                        IndexType::UInt16 => 2usize,
                        _ => 4usize,
                    };
                    let n = ((count as usize).saturating_mul(elem)).min(32).min((b.length() - off) as usize);
                    // SAFETY: `off < b.length()` and `n <= b.length() - off`.
                    let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), n) };
                    if elem == 2 {
                        let idxs: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                        eprintln!("mtlvk quad_diag   indices(u16) ib={:#x}+{off}: {idxs:?}", ib);
                    } else {
                        let idxs: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                        eprintln!("mtlvk quad_diag   indices(u32) ib={:#x}+{off}: {idxs:?}", ib);
                    }
                }
            }
        }
        for stage in 0..2usize {
            for index in 0..5usize {
                let slot = stage * 5 + index;
                if let Some(bytes) = diag.inline_bytes[slot].as_deref() {
                    let u32s: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                    let f32s: Vec<String> = u32s.iter().map(|&w| format!("{:.4}", f32::from_bits(w))).collect();
                    let hexs: Vec<String> = u32s.iter().map(|&w| format!("{w:08x}")).collect();
                    eprintln!(
                        "mtlvk quad_diag   s{stage}[{index}] inline({}B): u32=[{}] f32=[{}]",
                        bytes.len(),
                        hexs.join(" "),
                        f32s.join(", ")
                    );
                    continue;
                }
                let (bid, off) = diag.bufs[slot];
                if bid == 0 {
                    continue;
                }
                if let Ok(b) = self.buf(bid) {
                    if let (Some(p), true) = (b.contents(), off < b.length()) {
                        let cap = if meta.fixed_lpf_diag { 96usize } else { 64usize };
                        let n = cap.min((b.length() - off) as usize);
                        // SAFETY: `off < b.length()` and `n <= b.length() - off`.
                        let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), n) };
                        let u32s: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                        let f32s: Vec<String> = u32s.iter().map(|&w| format!("{:.4}", f32::from_bits(w))).collect();
                        let hexs: Vec<String> = u32s.iter().map(|&w| format!("{w:08x}")).collect();
                        eprintln!(
                            "mtlvk quad_diag   s{stage}[{index}] buf={bid:#x}+{off}: u32=[{}] f32=[{}]",
                            hexs.join(" "),
                            f32s.join(", ")
                        );
                        if stage == 1 && index == 1 {
                            let full_n = 512usize.min((b.length() - off) as usize);
                            if full_n > 64 {
                                // SAFETY: `off < b.length()` and `full_n <= b.length() - off`.
                                let full_bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), full_n) };
                                let nz: Vec<String> = full_bytes[64..]
                                    .chunks_exact(4)
                                    .enumerate()
                                    .filter_map(|(i, c)| {
                                        let w = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                                        (w != 0).then(|| format!("+{}={w:08x}({:.4})", 64 + i * 4, f32::from_bits(w)))
                                    })
                                    .take(32)
                                    .collect();
                                eprintln!(
                                    "mtlvk quad_diag   s1[1] tail[64..{full_n}] nonzero({}): [{}]",
                                    nz.len(),
                                    nz.join(", ")
                                );
                            }
                        }
                    } else {
                        eprintln!("mtlvk quad_diag   s{stage}[{index}] buf={bid:#x}+{off}: not host-visible");
                    }
                }
            }
        }
    }

    /// x86Sim: note that a command writes texture `id` (full extent; copied back at CB end).
    fn mark(&self, id: u64) {
        let id = *self.proxy_views.get(&id).unwrap_or(&id);
        if self.proxies.contains_key(&id) {
            self.written.borrow_mut().insert(id, DirtyRegion::Full);
        }
    }

    /// P5-1a: note that a command writes `[x0, x1) x [y0, y1)` of texture `id` (clamped to extent).
    fn mark_rect(&self, id: u64, x0: u32, y0: u32, x1: u32, y1: u32) {
        let id = *self.proxy_views.get(&id).unwrap_or(&id);
        if !self.proxies.contains_key(&id) {
            return;
        }
        let Ok(t) = self.tex(id) else { return };
        let (w, h) = (t.descriptor().width, t.descriptor().height);
        let mut written = self.written.borrow_mut();
        let existing = written.get(&id).copied();
        if let Some(merged) = DirtyRegion::union_rect(existing, x0, y0, x1, y1, w, h) {
            written.insert(id, merged);
        }
    }

    /// `C_TOUCH`: a buffer or texture reached indirectly (argument buffer or heap).
    /// Writable proxy textures are marked dirty for copy-back at CB end; deleted IDs are ignored.
    fn touch(&self, id: u64) {
        match self.objs.get(&id) {
            Some(Obj::Buf(_)) => {
                let _ = self.buf(id);
            }
            Some(Obj::Tex(t)) => {
                if texture_shader_writable(t.descriptor().usage) {
                    self.mark(id);
                }
                let _ = self.tex(id);
            }
            _ => {}
        }
    }

    fn buf(&self, id: u64) -> Res<&Buffer> {
        match self.objs.get(&id) {
            Some(Obj::Buf(b)) => Ok(b),
            _ => Err(format!("no buffer {id:#x}")),
        }
    }
    fn tex(&self, id: u64) -> Res<&Texture> {
        match self.objs.get(&id) {
            Some(Obj::Tex(t)) => Ok(t),
            _ => Err(format!("no texture {id:#x}")),
        }
    }
    fn lib(&self, id: u64) -> Res<&Library> {
        match self.objs.get(&id) {
            Some(Obj::Lib(l)) => Ok(l),
            _ => Err(format!("no library {id:#x}")),
        }
    }
    fn func(&self, id: u64) -> Res<&FunctionDescriptor> {
        match self.objs.get(&id) {
            Some(Obj::Func(f)) => Ok(f),
            _ => Err(format!("no function {id:#x}")),
        }
    }
    fn pso(&self, id: u64) -> Res<&ComputePipelineState> {
        match self.objs.get(&id) {
            Some(Obj::Pso(p)) => Ok(p),
            _ => Err(format!("no compute pipeline state {id:#x}")),
        }
    }
    fn sampler(&self, id: u64) -> Res<&SamplerState> {
        match self.objs.get(&id) {
            Some(Obj::Sampler(p)) => Ok(p),
            _ => Err(format!("no sampler {id:#x}")),
        }
    }
    fn rps(&self, id: u64) -> Res<&RenderPipelineState> {
        match self.objs.get(&id) {
            Some(Obj::Rps(p)) => Ok(p),
            _ => Err(format!("no render pipeline state {id:#x}")),
        }
    }
    fn dss(&self, id: u64) -> Res<&DepthStencilState> {
        match self.objs.get(&id) {
            Some(Obj::Dss(p)) => Ok(p),
            _ => Err(format!("no depth-stencil state {id:#x}")),
        }
    }
    fn event(&self, id: u64) -> Res<&SharedEvent> {
        match self.objs.get(&id) {
            Some(Obj::Event(e)) => Ok(e),
            _ => Err(format!("no event {id:#x}")),
        }
    }

    /// Handles one request. Returns the reply payload for requests that have one. `fd` (the SCM_RIGHTS fd that
    /// came with the message) is closed when the request is done with it.
    pub fn handle(&mut self, op: u32, p: &[u8], fd: Option<OwnedFd>) -> Option<Vec<u8>> {
        let mut r = Rd::new(p);
        let mut w = Wr::default();
        match op {
            HELLO => {
                let (_ver, _pid, client_caps) = (r.u32(), r.u32(), r.u32());
                self.push_readback = (client_caps & CAP_PUSH_READBACK) != 0;
                self.shader_write_masks = (client_caps & CAP_SHADER_WRITE_MASKS) != 0;
                self.client_has_touch = (client_caps & CAP_TOUCH) != 0;
                // Keep CAP_PUSH_READBACK peers in strict agreement from CB #1: legacy push-readback
                // clients without CAP_SHADER_WRITE_MASKS stay conservative, while negotiated peers
                // and non-push Linux mirror peers use exact per-slot shader write masks immediately.
                self.sync.set_use_pipe_masks(self.shader_write_masks || !self.push_readback);
                let (dev_name, registry) = device_identity(&self.device);
                let name = format!("{dev_name} (Vulkan, x86Sim)");
                let linear_align = [
                    PixelFormat::BGRA8Unorm,
                    PixelFormat::RGBA8Unorm,
                    PixelFormat::BGR10A2Unorm,
                    PixelFormat::RGBA16Float,
                ]
                .into_iter()
                .filter_map(|pf| self.device.minimum_linear_texture_alignment(pf).ok())
                .max()
                .unwrap_or(256)
                .clamp(16, 4096) as u32;
                #[cfg(unix)]
                let caps = CAP_ALLOC_SURFACE
                    | CAP_BROKER_SURFACE
                    | CAP_SURFACE_PITCH
                    | CAP_BROKER_SURFACE_FD
                    | CAP_BROKER_SURFACE_RESET
                    | CAP_PUSH_READBACK
                    | CAP_SHADER_WRITE_MASKS
                    | CAP_TOUCH;
                #[cfg(windows)]
                let caps = CAP_PUSH_READBACK | CAP_SHADER_WRITE_MASKS | CAP_TOUCH;
                w.u64(registry)
                    .u64(4 << 30)
                    .u64(metal2vulkan_runtime::MAX_BUFFER_LENGTH)
                    .u32(self.device.has_unified_memory() as u32)
                    .u32(name.len() as u32)
                    .bytes(name.as_bytes())
                    .u32(caps)
                    .u32(linear_align);
                Some(w.0)
            }
            BUF_NEW => {
                let (id, length, options, off, has_fd, shared) = (r.u64(), r.u64(), r.u64(), r.u64(), r.u32(), r.u32());
                let (status, copied) = match self.buf_new(id, length, options, off, if has_fd != 0 { fd } else { None }, shared != 0) {
                    Ok(c) => (0, c as u32),
                    Err(e) => {
                        eprintln!("mtlvk: BUF_NEW {id:#x} len {length}: {e}");
                        (-1, 0)
                    }
                };
                let gpu = self.buf(id).map(|b| b.gpu_address()).unwrap_or(0);
                if status == 0 && copied != 0 {
                    if let Ok(b) = self.buf(id) {
                        self.copied_bufs.insert(id, b.clone());
                    }
                }
                w.i32(status).u32(copied).u64(gpu);
                if status == 0 && self.broker_planes.contains_key(&id) {
                    w.u32(1);
                }
                Some(w.0)
            }
            OBJ_DEL => {
                self.reap_completed_helper();
                if self.in_flight_gpu_cbs.count() == 0 {
                    self.deleted_events.clear();
                }
                let mut flush_helper = false;
                for id in obj_del_ids(&mut r) {
                    if !flush_helper && self.pending_helper.is_some() {
                        let proxy_id = *self.proxy_views.get(&id).unwrap_or(&id);
                        let vram_hit = self
                            .proxy_keys
                            .get(&proxy_id)
                            .is_some_and(|k| self.helper_written_vram.contains(k));
                        if self.helper_read_bufs.contains(&id)
                            || self.helper_written_tex.contains(&id)
                            || self.helper_written_tex.contains(&proxy_id)
                            || self.helper_written_bufs.contains(&id)
                            || vram_hit
                        {
                            flush_helper = true;
                        }
                    }
                    let removed_obj = self.objs.remove(&id);
                    if let Some(Obj::Event(ref ev)) = removed_obj {
                        let has_sig = self
                            .in_flight_event_signals
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains_key(&id);
                        if handle_deleted_event(
                            ev.clone(),
                            self.in_flight_gpu_cbs.count() > 0,
                            has_sig,
                            &mut self.deleted_events,
                        ) {
                            notify_wait_timeout_monitor();
                        }
                    }
                    if let Some(key) = self.sampler_keys.remove(&id) {
                        give_sampler(&key);
                    }
                    self.queue_helper_epoch.remove(&id);
                    self.queue_stats.remove(&id);
                    self.queue_tails.remove(&id);
                    if let Some(cb) = self.queue_last_cb.remove(&id) {
                        if !matches!(cb.status(), CommandBufferStatus::Completed) {
                            self.orphaned_in_flight_cbs.push(cb);
                        }
                    }
                    if !self.orphaned_in_flight_cbs.is_empty() {
                        self.orphaned_in_flight_cbs
                            .retain(|cb| !matches!(cb.status(), CommandBufferStatus::Completed));
                    }
                    self.pass_content_shadows.retain(|s| s.key.queue != id);
                    self.seen_shadow_keys.retain(|k| k.queue != id);
                    self.mirrors.remove(&id);
                    self.copied_bufs.remove(&id);
                    let was_proxy = self.proxies.remove(&id).is_some();
                    let was_proxy_view = self.proxy_views.remove(&id).is_some();
                    self.buf_keys.remove(&id);
                    let was_broker = self.broker_planes.remove(&id).is_some();
                    self.broker_plane_aliases.remove(&id);
                    // x86Sim Speed 7: these were never dropped (a released library kept its bytes for good)
                    self.lib_bytes.remove(&id);
                    self.func_src.remove(&id);
                    let removed_kind = self.kinds.remove(&id);
                    self.pso_names.remove(&id);
                    self.rps_meta.remove(&id);
                    self.rps_has_stencil.remove(&id);
                    self.rps_has_depth.remove(&id);
                    self.dss_uses_stencil.remove(&id);
                    self.dss_uses_depth.remove(&id);
                    self.elision_pso.remove(&id);
                    self.pending_gpu_written_bufs.remove(&id);
                    self.opaque_tex.borrow_mut().remove(&id);
                    let was_backing_buf = self.sync.backing_buf(id).is_some();
                    self.sync.on_obj_del(id);
                    let was_view = if let Some(view_root) = self.tex_view_parent.remove(&id) {
                        if let Some(cnt) = self.tex_child_views.get_mut(&view_root) {
                            *cnt = cnt.saturating_sub(1);
                            if *cnt == 0 {
                                self.tex_child_views.remove(&view_root);
                            }
                        }
                        true
                    } else {
                        false
                    };
                    self.tex_gen_state.borrow_mut().on_del(id, was_view);
                    let has_children = self.tex_child_views.get(&id).copied().unwrap_or(0) > 0;
                    let mut held = self.idx.remove(&id);
                    let removed_proxy_key = self.proxy_keys.remove(&id);
                    let was_helper_written = self.helper_written_tex.contains(&id);
                    self.reap_retired_textures();
                    let last_tex_seq = self.tex_last_cb_seq.remove(&id).unwrap_or(0);
                    let effective_seq = last_tex_seq.max(self.last_unbound_cb_seq);
                    self.pipe_reads_unbound.remove(&id);
                    if let Some(k) = removed_proxy_key {
                        // Each proxy and any identity TEX_VIEW holds its own refcounted Arc<HeldIndex>
                        // in `self.idx`, so dropping `shared_vram[k]` once the last proxy disappears
                        // keeps the descriptor index alive until every surviving view also drops.
                        shared_vram_detach(&mut self.shared_vram, &self.proxy_keys, k);
                    } else if KNOBS.tex_pool
                        && !was_proxy
                        && !was_proxy_view
                        && !was_broker
                        && !was_view
                        && !has_children
                        && !was_helper_written
                        && !was_backing_buf
                    {
                        // Unified M3.2 / TexShared CB retirement: park immediately ONLY if BOTH
                        // explicit per-texture AND bindless/unbound CB sequences have retired;
                        // otherwise defer in `pending_tex_retirements` (capped by count & bytes)
                        // keeping both `Texture` and its `Arc<HeldIndex>` alive until retirement.
                        if let (Some(Obj::Tex(tex)), Some((Kind::TexShared, bytes))) = (removed_obj, removed_kind) {
                            if let Some(key) = TexPoolKey::from_desc(tex.descriptor()) {
                                if self.cb_retirement.is_seq_retired(effective_seq) {
                                    self.tex_pool_park(key, tex, held.take(), bytes);
                                } else if self.pending_tex_retirements.len() < MAX_TEX_POOL_ENTRIES / 2
                                    && bytes <= MAX_TEX_POOL_SINGLE_BYTES
                                    && self
                                        .pending_tex_retirement_bytes
                                        .saturating_add(bytes)
                                        <= MAX_PENDING_TEX_RETIREMENT_BYTES
                                {
                                    self.pending_tex_retirement_bytes =
                                        self.pending_tex_retirement_bytes.saturating_add(bytes);
                                    self.pending_tex_retirements.push_back(PendingTexRetirement {
                                        retire_after_seq: effective_seq,
                                        key,
                                        tex,
                                        index: held.take(),
                                        bytes,
                                    });
                                }
                            }
                        }
                    }
                    drop(held);
                }
                if flush_helper {
                    if let Err(e) = self.flush_helper() {
                        eprintln!("mtlvk: OBJ_DEL flush_helper: {e}");
                    }
                }
                None
            }
            TEX_NEW => {
                let id = r.u64();
                let (status, rid) = match self.tex_new(id, &mut r) {
                    Ok(rid) => (0, rid),
                    Err(e) => {
                        eprintln!("mtlvk: TEX_NEW {id:#x}: {e}");
                        (-1, 0)
                    }
                };
                w.i32(status).u32(0).u64(rid);
                Some(w.0)
            }
            TEX_REPLACE => {
                if let Err(e) = self.tex_replace(&mut r) {
                    eprintln!("mtlvk: TEX_REPLACE: {e}");
                }
                None
            }
            TEX_GETBYTES => {
                if let Some(diag) = &mut self.surface_diag {
                    diag.getbytes_calls += 1;
                }
                match self.tex_getbytes(&mut r) {
                    Ok(data) => {
                        if let Some(diag) = &mut self.surface_diag {
                            diag.getbytes_bytes += data.len() as u64;
                        }
                        w.i32(0).u32(0).u64(data.len() as u64).bytes(&data);
                    }
                    Err(e) => {
                        eprintln!("mtlvk: TEX_GETBYTES: {e}");
                        w.i32(-1).u32(0).u64(0);
                    }
                }
                Some(w.0)
            }
            QUEUE_NEW => {
                let id = r.u64();
                match self.device.new_command_queue(64) {
                    Ok(q) => {
                        self.objs.insert(id, Obj::Queue(q));
                    }
                    Err(e) => eprintln!("mtlvk: QUEUE_NEW: {e}"),
                }
                None
            }
            CB_COMMIT => {
                self.commits += 1;
                let (queue, cb) = (r.u64(), r.u64());
                if let Err(e) = self.cb_commit(queue, cb, &mut r) {
                    self.written.borrow_mut().clear();
                    eprintln!("mtlvk: command buffer {cb:#x}: {e}");
                    let ev = encode_cb_done(cb, 5, 1, 0.0, 0.0);
                    (self.out)(EV_CB_DONE, 0, &ev);
                }
                None
            }
            EVENT_NEW => {
                let id = r.u64();
                match self.device.new_shared_event() {
                    Ok(e) => {
                        self.objs.insert(id, Obj::Event(e));
                    }
                    Err(e) => eprintln!("mtlvk: EVENT_NEW: {e}"),
                }
                None
            }
            EVENT_SET => {
                let (id, v) = (r.u64(), r.u64());
                match self.event(id) {
                    Ok(e) => {
                        if v > e.signaled_value() {
                            e.set_signaled_value(v);
                        }
                        notify_wait_timeout_monitor();
                    }
                    Err(e) => eprintln!("mtlvk: EVENT_SET: {e}"),
                }
                None
            }
            EVENT_GET => {
                let id = r.u64();
                w.u64(self.event(id).map(|e| e.signaled_value()).unwrap_or(0));
                Some(w.0)
            }
            BUF_WRITE => {
                let (id, off, len) = (r.u64(), r.u64(), r.u64());
                let data = r.rest();
                self.invalidate_buf_opaque_alpha(id);
                if self.helper_read_bufs.contains(&id) || self.helper_written_bufs.contains(&id) {
                    if let Err(e) = self.drain_helper() {
                        eprintln!("mtlvk: BUF_WRITE drain_helper: {e}");
                    }
                }
                // Serialize before overwriting a buffer still referenced by an in-flight guest GPU CB
                // (prevents CPU memcpy & async VRAM proxy re-seed from racing with in-flight draws/readbacks).
                // When neither push-readback nor mirror tracking is active (`!push_readback && mirrors.is_empty()`),
                // `in_flight_bufs` does not record buffer reads, so conservatively drain whenever any CB is in flight.
                if self.in_flight_gpu_cbs.count() > 0
                    && (self.buf_needs_drain_in_flight(id)
                        || self.pending_gpu_written_bufs.contains(&id)
                        || (!(self.push_readback && !self.copied_bufs.is_empty()) && self.mirrors.is_empty()))
                {
                    self.drain_in_flight_guest_cbs();
                }
                if let Ok(b) = self.buf(id) {
                    if let (Some(c), true) = (b.contents(), off < b.length()) {
                        let n = (len as usize).min(data.len()).min((b.length() - off) as usize);
                        // SAFETY: n bytes inside the buffer's contents.
                        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), c.as_ptr().add(off as usize), n) };
                    }
                    // On Windows (caps = 0 / copied buffers), BUF_WRITE updates backing buffer bytes
                    // after tex_new_buf created VRAM proxy textures. Re-seed each unique VRAM proxy
                    // backed by this buffer so LoadAction::Load / shader reads never see stale zeros.
                    let mut seen_vram: HashSet<VramKey> = HashSet::new();
                    let proxies_for_buf: Vec<(u64, Texture, Buffer, u64, u64, [u32; 3], Option<VramKey>)> = self
                        .proxies
                        .iter()
                        .filter_map(|(&tid, p)| {
                            if self.sync.backing_buf(tid) != Some(id) {
                                return None;
                            }
                            let key = self.proxy_keys.get(&tid).copied();
                            if let Some(k) = key {
                                if !seen_vram.insert(k) {
                                    return None;
                                }
                            }
                            let t = self.tex(tid).ok()?.clone();
                            let size = {
                                let d = t.descriptor();
                                [d.width, d.height, 1]
                            };
                            Some((tid, t, p.buf.clone(), p.offset, p.bpr, size, key))
                        })
                        .collect();
                    for (tid, t, pbuf, poff, pbpr, size, key) in proxies_for_buf {
                        let layout = BufferLayout {
                            offset: poff,
                            bytes_per_row: pbpr,
                            bytes_per_image: pbpr.saturating_mul(size[1] as u64),
                        };
                        if let Err(e) = self.helper_blit_async(Some(id), &[id, tid], pbpr.saturating_mul(size[1] as u64), |e| {
                            e.copy_from_buffer(&pbuf, layout, size, &t, place(0, 0, [0; 3]))
                        }) {
                            eprintln!("mtlvk: BUF_WRITE proxy re-seed {tid:#x}: {e}");
                        } else {
                            self.note_helper_tex_write(tid, key, Some(id));
                            self.tex_gen_state.borrow_mut().bump(tid);
                        }
                    }
                }
                None
            }
            BUF_READ => {
                let (id, off, len) = (r.u64(), r.u64(), r.u64());
                if self.helper_written_bufs.contains(&id) {
                    if let Err(e) = self.drain_helper() {
                        eprintln!("mtlvk: BUF_READ drain_helper: {e}");
                    }
                }
                match self.buf(id).ok().and_then(|b| b.contents().map(|c| (c, b.length()))) {
                    Some((c, blen)) if off.checked_add(len).is_some_and(|end| end <= blen) => {
                        w.i32(0).u32(0);
                        // SAFETY: inside the buffer.
                        w.bytes(unsafe { std::slice::from_raw_parts(c.as_ptr().add(off as usize), len as usize) });
                    }
                    _ => {
                        w.i32(-1).u32(0);
                    }
                }
                Some(w.0)
            }
            SYNC => {
                self.reap_retired_textures();
                if let Err(e) = self.flush_helper() {
                    eprintln!("mtlvk: SYNC flush_helper: {e}");
                }
                Some(Vec::new())
            }
            LIB_NEW => {
                let (id, len) = (r.u64(), r.u64());
                let data = r.bytes(len as usize);
                // Wave S / E13 Seam A: check for precompiled `DKSV` SPIR-V inside `MTLB` or standalone
                // `DKSV` stream before invoking `metal2vulkan::library::Library::parse` AIR lowering.
                match crate::spirv_cache::try_extract_dksv_library(data) {
                    Ok(Some(dksv_lib)) => {
                        let spv_cache = crate::spirv_cache::global_spirv_cache();
                        let lib_hash = crate::spirv_cache::sha256(data);
                        let empty_consts_hash = crate::spirv_cache::sha256(&[]);
                        let funcs: Vec<(u32, String)> = dksv_lib
                            .modules
                            .iter()
                            .map(|m| {
                                let key = crate::spirv_cache::SpirvCacheKey::from_hashes(
                                    lib_hash,
                                    &m.entry_name,
                                    m.stage as u8,
                                    empty_consts_hash,
                                );
                                if spv_cache.get(&key).is_none() {
                                    let _ = spv_cache.put_bytes(&key, &m.spirv_bytes);
                                }
                                spv_cache.note_dksv_direct_load();
                                (m.stage.to_metal_function_type(), m.entry_name.clone())
                            })
                            .collect();
                        let names: Vec<&str> = funcs.iter().map(|f| f.1.as_str()).collect();
                        w.i32(0).u32(funcs.len() as u32);
                        for (ty, n) in &funcs {
                            w.u32(*ty).text(n);
                        }
                        self.diag_mode.emit_verbose("mtlvk_dksv_lib_new", || {
                            let st = spv_cache.stats();
                            format!(
                                "\"lib_id\":{},\"bytes\":{},\"functions\":{},\"spv_mem_hits\":{},\"spv_disk_hits\":{},\"dksv_loads\":{}",
                                id,
                                len,
                                funcs.len(),
                                st.mem_hits,
                                st.disk_hits,
                                st.dksv_direct_loads,
                            )
                        });
                        if self.log {
                            eprintln!("mtlvk: DKSV library {id:#x}: {len} bytes, direct SPIR-V functions {names:?}");
                        }
                        self.objs.insert(id, Obj::DksvLib(Arc::new(dksv_lib)));
                        self.lib_bytes.insert(id, data.to_vec());
                    }
                    Err(e) => {
                        eprintln!("mtlvk: LIB_NEW {id:#x} DKSV ({len} bytes): {e}");
                        w.i32(-1).u32(0).text(&e);
                    }
                    Ok(None) => match Library::parse(data) {
                        Ok(l) => {
                            // Metal's functionNames omits a Core Image library's extern functions
                            let funcs: Vec<(u32, String)> = l.functions().filter(|f| !matches!(f.stage, FunctionStage::Extern)).map(|f| (function_type(f.stage), f.name.to_string())).collect();
                            let names: Vec<&str> = funcs.iter().map(|f| f.1.as_str()).collect();
                            w.i32(0).u32(funcs.len() as u32);
                            for (ty, n) in &funcs {
                                w.u32(*ty).text(n);
                            }
                            if self.log {
                                eprintln!("mtlvk: library {id:#x}: {len} bytes, functions {names:?}");
                            }
                            self.objs.insert(id, Obj::Lib(l));
                            self.lib_bytes.insert(id, data.to_vec());
                        }
                        Err(e) => {
                            eprintln!("mtlvk: LIB_NEW {id:#x} ({len} bytes): {e}");
                            w.i32(-1).u32(0).text(&e.to_string());
                        }
                    },
                }
                Some(w.0)
            }
            FUNC_NEW => {
                let id = r.u64();
                match self.func_new(id, &mut r) {
                    Ok(ty) => {
                        w.i32(0).u32(ty);
                    }
                    Err(e) => {
                        eprintln!("mtlvk: FUNC_NEW {id:#x}: {e}");
                        w.i32(-1).u32(0).text(&e);
                    }
                }
                Some(w.0)
            }
            CPS_NEW => {
                let (id, f, max_total, multiple) = (r.u64(), r.u64(), r.u32(), r.u32());
                // x86Sim: an optional stage input descriptor follows (older metalhostd sends none)
                let stage_input = if r.at < r.b.len() { stage_input_desc(&mut r) } else { Ok(None) };
                match stage_input.and_then(|si| self.cps_new(id, f, max_total, multiple != 0, si)) {
                    Ok((tew, max, stat, mask)) => {
                        w.i32(0).u32(tew).u32(max).u32(stat);
                        if self.shader_write_masks {
                            w.u32(mask.cs).u32(u32::from(mask.writes_unbound));
                        }
                    }
                    Err(e) => {
                        eprintln!("mtlvk: CPS_NEW {id:#x}: {e} (its dispatches are skipped)");
                        self.objs.insert(id, Obj::PsoFailed);
                        self.sync.on_pipe_new(id, PipeBufWriteMask::NONE);
                        let max = if max_total == 0 { 1024 } else { max_total.min(1024) };
                        w.i32(0).u32(32).u32(max).u32(0);
                        if self.shader_write_masks {
                            w.u32(0).u32(0);
                        }
                    }
                }
                Some(w.0)
            }
            SAMPLER_NEW => {
                let id = r.u64();
                match self.sampler_new(id, &mut r) {
                    Ok(rid) => {
                        w.i32(0).u32(0).u64(rid);
                    }
                    Err(e) => {
                        eprintln!("mtlvk: SAMPLER_NEW {id:#x}: {e}");
                        w.i32(-1).u32(0).u64(0);
                    }
                }
                Some(w.0)
            }
            RPS_NEW => {
                let id = r.u64();
                match self.rps_new(id, &mut r) {
                    Ok(mask) => {
                        w.i32(0).u32(0);
                        if self.shader_write_masks {
                            w.u32(mask.vtx).u32(mask.frag).u32(u32::from(mask.writes_unbound));
                        }
                    }
                    Err(e) => {
                        eprintln!("mtlvk: RPS_NEW {id:#x}: {e} (its draws are skipped)");
                        self.objs.insert(id, Obj::RpsFailed);
                        self.sync.on_pipe_new(id, PipeBufWriteMask::NONE);
                        w.i32(0).u32(0);
                        if self.shader_write_masks {
                            w.u32(0).u32(0).u32(0);
                        }
                    }
                }
                Some(w.0)
            }
            DSS_NEW => {
                let id = r.u64();
                match self.dss_new(id, &mut r) {
                    Ok(()) => {
                        w.i32(0).u32(0);
                    }
                    Err(e) => {
                        eprintln!("mtlvk: DSS_NEW {id:#x}: {e}");
                        w.i32(-1).u32(0);
                    }
                }
                Some(w.0)
            }
            TEX_NEW_BUF => {
                if let Some(diag) = &mut self.surface_diag {
                    diag.tex_new_buf_calls += 1;
                }
                let (id, buf) = (r.u64(), r.u64());
                let (status, rid) = match self.tex_new_buf(id, buf, &mut r) {
                    Ok(rid) => (0, rid),
                    Err(e) => {
                        eprintln!("mtlvk: TEX_NEW_BUF {id:#x}: {e}");
                        (-1, 0)
                    }
                };
                w.i32(status).u32(0).u64(rid);
                Some(w.0)
            }
            TEX_VIEW => {
                let (id, parent) = (r.u64(), r.u64());
                let (status, rid) = match self.tex_view(id, parent, &mut r) {
                    Ok(rid) => (0, rid),
                    Err(e) => {
                        eprintln!("mtlvk: TEX_VIEW {id:#x} of {parent:#x}: {e}");
                        (-1, 0)
                    }
                };
                w.i32(status).u32(0).u64(rid);
                Some(w.0)
            }
            BUF_ADDR_EXPOSED => {
                self.sync.mark_addr_exposed(r.u64());
                None
            }
            TEX_SURFACE_LAYOUT => {
                if let Some(diag) = &mut self.surface_diag {
                    diag.broker_layout_queries += 1;
                }
                let result = if fd.is_some() {
                    Err(surface::LayoutQueryError::new(
                        surface::LayoutMissKind::Decode,
                        "surface layout query accepts no backing fd",
                    ))
                } else {
                    self.query_surface_layout(p)
                };
                match result {
                    Ok(layout) => {
                        if let Some(diag) = &mut self.surface_diag {
                            diag.broker_layout_hits += 1;
                        }
                        w.i32(0).u32(layout.pitch).u64(layout.logical).u64(layout.mapped);
                    }
                    Err(e) => {
                        if let Some(diag) = &mut self.surface_diag {
                            match e.kind {
                                surface::LayoutMissKind::Decode => diag.broker_layout_miss_decode += 1,
                                surface::LayoutMissKind::NoLayout => diag.broker_layout_miss_no_layout += 1,
                                surface::LayoutMissKind::DriverPitch => diag.broker_layout_miss_driver_pitch += 1,
                                surface::LayoutMissKind::PitchMismatch { larger, align256 } => {
                                    diag.broker_layout_miss_pitch_mismatch += 1;
                                    if larger {
                                        diag.broker_layout_miss_pitch_larger += 1;
                                    }
                                    if align256 {
                                        diag.broker_layout_miss_pitch_align256 += 1;
                                    }
                                }
                                surface::LayoutMissKind::LogicalUnder => diag.broker_layout_miss_logical_under += 1,
                                surface::LayoutMissKind::LogicalTail => diag.broker_layout_miss_logical_tail += 1,
                                surface::LayoutMissKind::Mapped => diag.broker_layout_miss_mapped += 1,
                            }
                        }
                        if self.log {
                            eprintln!("mtlvk: TEX_SURFACE_LAYOUT: {}", e.message);
                        }
                        w.i32(-1).u32(0).u64(0).u64(0);
                    }
                }
                Some(w.0)
            }
            TEX_BIND_SURFACE => {
                if let Some(diag) = &mut self.surface_diag {
                    diag.broker_bind_calls += 1;
                }
                match self.bind_surface(p, fd) {
                    Ok((rid, pitch)) => {
                        if let Some(diag) = &mut self.surface_diag {
                            diag.broker_bind_hits += 1;
                        }
                        w.i32(0).u32(pitch).u64(rid);
                    }
                    Err(e) => {
                        eprintln!("mtlvk: TEX_BIND_SURFACE: {e}");
                        w.i32(-1).u32(0).u64(0);
                    }
                }
                Some(w.0)
            }
            TEX_RESET_SURFACE => {
                let id = r.u64();
                if let Some(plane) = self.broker_planes.get(&id) {
                    plane.alpha_state.store(0, std::sync::atomic::Ordering::Release);
                }
                None
            }
            _ => {
                eprintln!("mtlvk: unknown op {op}");
                None
            }
        }
    }

    /// Returns whether the buffer is a copy (metalhostd must BUF_WRITE/BUF_READ it).
    fn buf_new(&mut self, id: u64, length: u64, options: u64, off: u64, fd: Option<OwnedFd>, shared: bool) -> Res<bool> {
        self.sync.on_buf_new(id);
        let is_private = is_storage_mode_private(options);
        #[cfg(windows)]
        {
            let _ = (off, fd, shared);
            let b = own_buffer(&self.device, length)?;
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (if is_private { Kind::BufOwn } else { Kind::BufCopy }, length));
            if !is_private {
                self.buf_keys.insert(id, (0, id, 0));
            }
            return Ok(!is_private);
        }
        #[cfg(unix)]
        {
        let Some(fd) = fd else {
            let b = own_buffer(&self.device, length)?;
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (Kind::BufOwn, length));
            return Ok(false);
        };
        if length == 0 {
            let b = own_buffer(&self.device, 0)?;
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (Kind::BufOwn, 0));
            return Ok(false);
        }
        let st = validate_buf_fd_bounds(fd.as_raw_fd(), off, length)?;
        if is_private {
            // MTLStorageModePrivate buffers have no legal CPU access: never import, mirror, or mark copied.
            // If a peer still supplied an initial-contents fd, seed once and drop the mapping.
            let b = own_buffer(&self.device, length)?;
            if length > 0 {
                let map_off = off & !(PAGE - 1);
                let delta = off - map_off;
                let map_len_u64 = delta
                    .checked_add(length)
                    .and_then(|v| v.checked_add(PAGE - 1))
                    .ok_or_else(|| format!("buf_new map_len overflow: off={off} length={length}"))?
                    & !(PAGE - 1);
                let map_len = usize::try_from(map_len_u64).map_err(|_| "buf_new map_len too large".to_string())?;
                // SAFETY: mapping a validated regular file fd (st_size >= off + length); unmapped when `map` drops.
                let base = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), map_off as libc::off_t) };
                if base != libc::MAP_FAILED {
                    let map = Arc::new(Mapping { base: base.cast(), len: map_len });
                    // SAFETY: inside the mapping and within validated file bounds.
                    let ptr = unsafe { map.base.add(delta as usize) };
                    if let Some(c) = b.contents() {
                        // SAFETY: both ranges are `length` bytes of live mappings.
                        unsafe { std::ptr::copy_nonoverlapping(ptr, c.as_ptr(), length as usize) };
                    }
                }
            }
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (Kind::BufOwn, length));
            return Ok(false);
        }
        let mut alias_plane: Option<Arc<surface::BrokerPlane>> = None;
        if self.vram_targets || shared {
            let key = (st.st_dev as u64, st.st_ino as u64);
            if shared {
                if let Some(plane) = surface::BrokerPlane::lookup(key) {
                    if off == 0 && plane.buffer.length() == length {
                        if let Some(diag) = &mut self.surface_diag {
                            diag.broker_lookup_hits += 1;
                        }
                        self.objs.insert(id, Obj::Buf(plane.buffer.clone()));
                        self.kinds.insert(id, (Kind::BufImported, length));
                        self.broker_planes.insert(id, plane);
                        return Ok(false);
                    }
                    if off == 0 {
                        if let Some(diag) = &mut self.surface_diag {
                            diag.broker_lookup_misses += 1;
                            diag.broker_lookup_miss_len += 1;
                        }
                    }
                    alias_plane = Some(plane);
                } else if off == 0 {
                    if let Some(diag) = &mut self.surface_diag {
                        diag.broker_lookup_misses += 1;
                        diag.broker_lookup_miss_not_found += 1;
                    }
                }
            }
            if self.vram_targets {
                self.buf_keys.insert(id, (key.0, key.1, off));
            }
        }
        let map_off = off & !(PAGE - 1);
        let delta = off - map_off;
        let map_len_u64 = delta
            .checked_add(length.max(1))
            .and_then(|v| v.checked_add(PAGE - 1))
            .ok_or_else(|| format!("buf_new map_len overflow: off={off} length={length}"))?
            & !(PAGE - 1);
        let map_len = usize::try_from(map_len_u64).map_err(|_| "buf_new map_len too large".to_string())?;
        // SAFETY: mapping a memfd we were given.
        let base = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), map_off as libc::off_t) };
        if base == libc::MAP_FAILED {
            return Err(format!("mmap {map_len} at {map_off}: {}", std::io::Error::last_os_error()));
        }
        let map = Arc::new(Mapping { base: base.cast(), len: map_len });
        // SAFETY: inside the mapping.
        let ptr = unsafe { map.base.add(delta as usize) };
        if shared {
            // The whole mapping (page-aligned, whole pages: NVIDIA's and RADV's minImportedHostPointerAlignment is the
            // page) is imported as one block, the buffer placed at the plane's offset in it. By its address first
            // (VK_EXT_external_memory_host); where that is refused (amdgpu: libdrm asks USERPTR_ANONONLY, and these
            // pages are shmem), as a udmabuf of the same memfd range (issue #39). Once udmabuf took a buffer whose
            // address import was refused, udmabuf goes first.
            let host = |this: &Self| {
                let keep = map.clone();
                // SAFETY: the pages stay mapped (and writable) until the release drops `keep`, which the runtime runs
                // once the block and every command buffer that used it are gone.
                unsafe { this.device.import_host_memory(NonNull::new(map.base).unwrap(), map_len as u64, Some(Box::new(move || drop(keep)))) }
                    .and_then(|(block, _)| this.device.new_buffer(block.id, delta, length.max(1), None))
                    .map_err(|e| e.to_string())
            };
            let dmabuf = |this: &Self| {
                let dfd = crate::udmabuf::create(fd.as_raw_fd(), map_off, map_len as u64)?;
                // The guest reaches the bytes through its own mapping of the memfd; ours is kept for the life of the
                // block as for an address import. Such a block has no `contents` (only debug logs read it here).
                let keep = map.clone();
                this.device
                    .import_dma_buf(dfd, map_len as u64, Some(Box::new(move || drop(keep))))
                    .and_then(|(block, _)| this.device.new_buffer(block.id, delta, length.max(1), None))
                    .map_err(|e| format!("import_dma_buf: {e}"))
            };
            use std::sync::atomic::Ordering::Relaxed;
            let r = if crate::udmabuf::FIRST.load(Relaxed) {
                dmabuf(self).map(|b| (b, "a udmabuf")).or_else(|e1| host(self).map(|b| (b, "its address")).map_err(|e2| format!("{e1}; {e2}")))
            } else {
                host(self).map(|b| (b, "its address")).or_else(|e1| {
                    let r = dmabuf(self).map(|b| (b, "a udmabuf"));
                    if r.is_ok() {
                        eprintln!("mtlvk: buffer {id:#x}: address import refused ({e1}); imported as a udmabuf, as are the buffers after it");
                        crate::udmabuf::FIRST.store(true, Relaxed);
                    }
                    r.map_err(|e2| format!("{e1}; udmabuf: {e2}"))
                })
            };
            drop(fd);
            match r {
                Ok((b, how)) => {
                    let is_udmabuf = how == "a udmabuf";
                    crate::bufstate::imported(is_udmabuf);
                    if let Some(diag) = &mut self.surface_diag {
                        if is_udmabuf {
                            diag.udmabuf_imports += 1;
                        } else {
                            diag.host_pointer_imports += 1;
                        }
                    }
                    if self.log {
                        eprintln!("mtlvk: buffer {id:#x}: {length} bytes imported without a copy, as {how}");
                    }
                    if let Some(plane) = alias_plane {
                        self.broker_plane_aliases.insert(id, plane);
                    }
                    self.objs.insert(id, Obj::Buf(b));
                    self.kinds.insert(id, (Kind::BufImported, length));
                    return Ok(false);
                }
                // the reason in full the first time it comes up; later ones only count (mtlvk stats, <socket>.state)
                Err(e) => {
                    if crate::bufstate::mirrored(&e) {
                        eprintln!("mtlvk: buffer {id:#x}: import refused ({e}); mirroring it (further buffers refused for the same reason are mirrored without a line)");
                    }
                }
            }
        }
        let b = own_buffer(&self.device, length)?;
        if shared {
            let m = Mirror {
                buffer: b.clone(),
                _map: map,
                ptr: ptr as usize,
                len: length as usize,
                sent: Arc::new(Mutex::new(Vec::new())),
                in_flight_snapshots: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            };
            m.to_gpu();
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (Kind::BufMirror, length));
            if let Some(plane) = alias_plane {
                self.broker_plane_aliases.insert(id, plane);
            }
            if let Some(diag) = &mut self.surface_diag {
                diag.mirror_buffers += 1;
            }
            self.mirrors.insert(id, m);
            Ok(false)
        } else {
            if let Some(c) = b.contents() {
                // SAFETY: both ranges are `length` bytes of live mappings.
                unsafe { std::ptr::copy_nonoverlapping(ptr, c.as_ptr(), length as usize) };
            }
            self.objs.insert(id, Obj::Buf(b));
            self.kinds.insert(id, (Kind::BufCopy, length));
            // a snapshot: metalhostd's pages are not these; it copies with BUF_WRITE/BUF_READ
            Ok(true)
        }
        }
    }

    /// A function of a library, specialized with the constant values that come with it.
    fn func_new(&mut self, id: u64, r: &mut Rd) -> Res<u32> {
        let lib = r.u64();
        let (name_len, nconst) = (r.u32(), r.u32());
        let name_bytes = r.bytes(name_len as usize);
        if r.short {
            return Err("truncated FUNC_NEW".into());
        }
        check_func_new_const_count(nconst, r.b.len().saturating_sub(r.at))?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let mut consts = FunctionConstantValues::defaults();
        let mut dksv_spec_entries: Vec<ash::vk::SpecializationMapEntry> = Vec::new();
        let mut dksv_spec_data: Vec<u8> = Vec::new();
        let mut dksv_named_const: Option<String> = None;
        for _ in 0..nconst {
            let (index, ty, size, nl) = (r.u32(), r.u32(), r.u32(), r.u32());
            let cname_bytes = r.bytes(nl as usize);
            let val_bytes = r.bytes(size as usize);
            if r.short {
                return Err("truncated FUNC_NEW".into());
            }
            let cname = String::from_utf8_lossy(cname_bytes).into_owned();
            if index == u32::MAX {
                if dksv_named_const.is_none() {
                    dksv_named_const = Some(cname.clone());
                }
            } else {
                let off = u32::try_from(dksv_spec_data.len())
                    .map_err(|_| "DKSV specialization data overflow".to_string())?;
                dksv_spec_entries.push(
                    ash::vk::SpecializationMapEntry::default()
                        .constant_id(index)
                        .offset(off)
                        .size(val_bytes.len()),
                );
                dksv_spec_data.extend_from_slice(val_bytes);
            }
            let v = FunctionConstantValue::new(DataType::try_from(ty).map_err(err("constant type"))?, val_bytes.to_vec());
            consts = if index == u32::MAX { consts.with_name(cname, v) } else { consts.with_index(index, v) };
        }
        if r.short {
            return Err("truncated FUNC_NEW".into());
        }
        if let Some(Obj::DksvLib(dksv)) = self.objs.get(&lib).cloned() {
            if let Some(bad_name) = dksv_named_const {
                return Err(format!(
                    "DKSV function '{name}' does not support named-only specialization constant '{bad_name}'; use constant_id index"
                ));
            }
            let module = dksv
                .function(&name)
                .cloned()
                .ok_or_else(|| format!("DKSV library {lib:#x} has no function '{name}'"))?;
            let ty = module.stage.to_metal_function_type();
            if self.log {
                eprintln!(
                    "mtlvk: DKSV function {id:#x}: {name} type {ty} ({} spec constants, direct SPIR-V)",
                    dksv_spec_entries.len()
                );
            }
            self.objs.insert(
                id,
                Obj::DksvFunc(DksvFuncObj {
                    module,
                    spec_entries: dksv_spec_entries,
                    spec_data: dksv_spec_data,
                }),
            );
            self.func_src.insert(id, (lib, name));
            return Ok(ty);
        }
        let l = self.lib(lib)?;
        let func = l.function(&name).map_err(err("new_function"))?;
        let ty = function_type(func.info().stage);
        let mut f = FunctionDescriptor::new(func).with_specialized(nconst != 0);
        f.constants = consts;
        if self.log {
            eprintln!("mtlvk: function {id:#x}: {name} type {ty} ({nconst} constants)");
        }
        self.objs.insert(id, Obj::Func(f));
        self.func_src.insert(id, (lib, name));
        Ok(ty)
    }

    fn cps_new(&mut self, id: u64, f: u64, max_total: u32, multiple: bool, stage_input: Option<StageInputDescriptor>) -> Res<(u32, u32, u32, PipeBufWriteMask)> {
        if let Some((_, name)) = self.func_src.get(&f) {
            self.pso_names.insert(id, Arc::from(name.as_str()));
        }
        if let Some(Obj::DksvFunc(dksv_func)) = self.objs.get(&f).cloned() {
            let pso = build_dksv_compute_pipeline(&self.device, &dksv_func)?;
            let mask = PipeBufWriteMask::FAIL_CLOSED;
            let max = if max_total == 0 { 1024 } else { max_total.min(1024) };
            self.pipe_reads_unbound.insert(id);
            self.sync.on_pipe_new(id, mask);
            self.objs.insert(id, Obj::DksvPso(pso));
            return Ok((32, max, 0, mask));
        }
        let f_id = f;
        let f = self.func(f_id)?;
        let mut desc = ComputePipelineDescriptor::new(StageSource::Function(f.clone()));
        desc.max_total_threads_per_threadgroup = if max_total == 0 { None } else { Some(max_total) };
        desc.threadgroup_size_is_multiple_of_execution_width = multiple;
        if self.log {
            if let Some(si) = &stage_input {
                eprintln!("mtlvk: compute pipeline {id:#x}: stage input {si:?}");
            }
        }
        desc.stage_input = stage_input;
        let t0 = std::time::Instant::now();
        let p = self.device.new_compute_pipeline_state(&desc, sampler_ids).map_err(err("new_compute_pipeline_state"))?;
        let cps_key = self.device.translator().compute_pipeline_key(&desc);
        let spv_key = self.func_src.get(&f_id).and_then(|(lib_id, fn_name)| {
            self.lib_bytes.get(lib_id).map(|lb| {
                crate::spirv_cache::SpirvCacheKey::new(lb, fn_name, 2, &cps_key.digest()[..])
            })
        });
        let spv_cache = crate::spirv_cache::global_spirv_cache();
        if let Some(ref k) = spv_key {
            let _ = spv_cache.get(k);
        }
        let mask = cps_write_mask_cache_get_or_insert(cps_write_mask_cache(), cps_key, || {
            match self.device.translator().compile_compute_pipeline(&desc, &Budget::default()) {
                Ok(cp) => {
                    if let Some(ref k) = spv_key {
                        let _ = spv_cache.put_words(k, &cp.stage.spirv);
                    }
                    let unbound = cp.interface.reads_unbound_resources
                        || cp.interface.writes_unbound_resources
                        || cp.interface.reaches_unbound_handles;
                    {
                        let mut rc = cps_reads_unbound_cache()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if rc.len() >= CPS_WRITE_MASK_CACHE_CAP {
                            rc.clear();
                        }
                        rc.insert(cps_key, unbound);
                    }
                    pipeline_buf_write_masks_from_interface(&cp.interface)
                }
                Err(_) => {
                    let mut rc = cps_reads_unbound_cache()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if rc.len() >= CPS_WRITE_MASK_CACHE_CAP {
                        rc.clear();
                    }
                    rc.insert(cps_key, true);
                    PipeBufWriteMask::FAIL_CLOSED
                }
            }
        });
        let cached_reads_unbound = cps_reads_unbound_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&cps_key)
            .copied()
            .unwrap_or(false);
        if cached_reads_unbound || mask.writes_unbound {
            self.pipe_reads_unbound.insert(id);
        } else {
            self.pipe_reads_unbound.remove(&id);
        }
        enqueue_pipeline_precompile(PrecompileJob::Compute(p.clone()));
        let r = (p.thread_execution_width(), p.max_total_threads_per_threadgroup(), p.static_threadgroup_memory_length(), mask);
        if self.log {
            eprintln!("mtlvk: compute pipeline {id:#x}: width {} max {} static tg {} write_mask={:#x} unbound={} ({:.1} ms)", r.0, r.1, r.2, mask.cs, mask.writes_unbound, t0.elapsed().as_secs_f64() * 1e3);
        }
        self.sync.on_pipe_new(id, mask);
        self.objs.insert(id, Obj::Pso(p));
        Ok(r)
    }

    fn sampler_new(&mut self, id: u64, r: &mut Rd) -> Res<u64> {
        let mut d = SamplerDescriptor::new();
        let w0 = r.u32();
        let w1 = r.u32();
        let w2 = r.u32();
        let w3 = r.u32();
        let w4 = r.u32();
        let w5 = r.u32();
        let w6 = r.u32();
        let w7 = r.u32();
        let w8 = r.f32();
        let w9 = r.f32();
        let w10 = r.u32();
        let w11 = r.u32();
        let w12 = r.u32();
        if r.short {
            return Err("truncated SAMPLER_NEW".into());
        }
        d.min_filter = SamplerMinMagFilter::try_from(w0).map_err(err("min filter"))?;
        d.mag_filter = SamplerMinMagFilter::try_from(w1).map_err(err("mag filter"))?;
        d.mip_filter = SamplerMipFilter::try_from(w2).map_err(err("mip filter"))?;
        d.s_address_mode = SamplerAddressMode::try_from(w3).map_err(err("s address"))?;
        d.t_address_mode = SamplerAddressMode::try_from(w4).map_err(err("t address"))?;
        d.r_address_mode = SamplerAddressMode::try_from(w5).map_err(err("r address"))?;
        d.border_color = SamplerBorderColor::try_from(w6).map_err(err("border colour"))?;
        d.normalized_coordinates = w7 != 0;
        d.lod_min_clamp = w8;
        d.lod_max_clamp = w9;
        d.lod_average = w10 != 0;
        d.max_anisotropy = w11.max(1);
        d.compare_function = CompareFunction::try_from(w12).map_err(err("compare function"))?;
        let key: SamplerKey = (
            self.device.raw().device.handle(),
            [
                w0,
                w1,
                w2,
                w3,
                w4,
                w5,
                w6,
                u32::from(d.normalized_coordinates),
                d.lod_min_clamp.to_bits(),
                d.lod_max_clamp.to_bits(),
                u32::from(d.lod_average),
                d.max_anisotropy,
                w12,
            ],
        );
        let s = take_sampler(key, |index| {
            self.device
                .new_sampler_state(&d, index)
                .map_err(|e| format!("new_sampler_state: {e}"))
        })?;
        let rid = s.gpu_resource_id().to_bits();
        self.objs.insert(id, Obj::Sampler(s));
        self.tex_gen_state.borrow_mut().on_obj_new(id);
        if let Some(old) = self.sampler_keys.insert(id, key) {
            give_sampler(&old);
        }
        Ok(rid)
    }

    /// Notes the index object `id` holds now (an earlier one of the same id goes back when its last owner drops).
    fn hold_index(&mut self, id: u64, class: IndexClass, index: Option<u32>) {
        match index {
            Some(i) => {
                self.idx.insert(id, Arc::new(HeldIndex(class, i)));
            }
            None => {
                self.idx.remove(&id);
            }
        }
    }

    /// Makes a texture through `make` with an index taken where shaders reach a texture of `pf` and `usage`; the
    /// index goes back if the make fails.
    fn indexed<T>(&mut self, id: u64, pf: PixelFormat, usage: TextureUsage, make: impl FnOnce(&mut Self, Option<u32>) -> Res<T>) -> Res<T> {
        let index = if texture_reached(pf, usage) { Some(take_index(IndexClass::Texture)?) } else { None };
        match make(self, index) {
            Ok(t) => {
                self.hold_index(id, IndexClass::Texture, index);
                Ok(t)
            }
            Err(e) => {
                if let Some(i) = index {
                    release_unused_index(IndexClass::Texture, i);
                }
                Err(e)
            }
        }
    }

    fn tex_pool_park(&mut self, key: TexPoolKey, tex: Texture, index: Option<Arc<HeldIndex>>, bytes: u64) {
        if bytes > MAX_TEX_POOL_SINGLE_BYTES {
            return;
        }
        while self.tex_pool_count >= MAX_TEX_POOL_ENTRIES
            || self.tex_pool_bytes.saturating_add(bytes) > MAX_TEX_POOL_TOTAL_BYTES
        {
            let oldest = self
                .tex_pool
                .iter()
                .filter_map(|(k, v)| {
                    v.iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.last_used_seq)
                        .map(|(i, e)| (*k, i, e.last_used_seq))
                })
                .min_by_key(|(_, _, seq)| *seq);
            let Some((ek, ei, _)) = oldest else { break };
            if let Some(vec) = self.tex_pool.get_mut(&ek) {
                let evicted = vec.swap_remove(ei);
                self.tex_pool_bytes = self.tex_pool_bytes.saturating_sub(evicted.bytes);
                self.tex_pool_count = self.tex_pool_count.saturating_sub(1);
                if vec.is_empty() {
                    self.tex_pool.remove(&ek);
                }
            }
        }
        if self.tex_pool_count >= MAX_TEX_POOL_ENTRIES
            || self.tex_pool_bytes.saturating_add(bytes) > MAX_TEX_POOL_TOTAL_BYTES
        {
            return;
        }
        self.tex_pool_seq = self.tex_pool_seq.wrapping_add(1);
        let seq = self.tex_pool_seq;
        self.tex_pool.entry(key).or_default().push(PooledTex {
            tex,
            index,
            bytes,
            last_used_seq: seq,
        });
        self.tex_pool_bytes = self.tex_pool_bytes.saturating_add(bytes);
        self.tex_pool_count += 1;
        self.tex_pool_parks += 1;
    }

    fn tex_new(&mut self, id: u64, r: &mut Rd) -> Res<u64> {
        let desc = Self::texdesc(r)?;
        if KNOBS.tex_pool {
            self.reap_retired_textures();
            if let Some(key) = TexPoolKey::from_desc(&desc) {
                if let Some(entry) = self.tex_pool.get_mut(&key).and_then(Vec::pop) {
                    if self.tex_pool.get(&key).is_some_and(Vec::is_empty) {
                        self.tex_pool.remove(&key);
                    }
                    self.tex_pool_bytes = self.tex_pool_bytes.saturating_sub(entry.bytes);
                    self.tex_pool_count = self.tex_pool_count.saturating_sub(1);
                    self.tex_pool_hits += 1;
                    if let Some(held) = entry.index {
                        self.idx.insert(id, held);
                    } else {
                        self.idx.remove(&id);
                    }
                    let k = if key.storage_mode == StorageMode::Private {
                        Kind::TexPrivate
                    } else {
                        Kind::TexShared
                    };
                    self.kinds.insert(id, (k, entry.bytes));
                    let rid = entry.tex.gpu_resource_id().to_bits();
                    self.objs.insert(id, Obj::Tex(entry.tex));
                    self.set_tex_opaque_alpha(id, false);
                    self.sync.on_tex_new(id);
                    self.tex_gen_state.borrow_mut().on_new(id, false);
                    return Ok(rid);
                }
            }
        }
        let t = self.indexed(id, desc.pixel_format, desc.usage, |s, i| s.device.new_texture(&desc, i).map_err(err("new_texture")))?;
        if self.log {
            eprintln!(
                "mtlvk: texture {id:#x}: {:?} {}x{}x{} mips {} usage {:?} sample count {}",
                desc.pixel_format, desc.width, desc.height, desc.depth, desc.mipmap_level_count, desc.usage, desc.sample_count
            );
        }
        let k = if desc.storage_mode == StorageMode::Private { Kind::TexPrivate } else { Kind::TexShared };
        self.kinds.insert(id, (k, tex_bytes(&desc)));
        let rid = t.gpu_resource_id().to_bits();
        self.objs.insert(id, Obj::Tex(t));
        self.sync.on_tex_new(id);
        self.tex_gen_state.borrow_mut().on_new(id, false);
        Ok(rid)
    }

    /// A texture over a buffer's bytes: an IOSurface plane (the surface's memfd pages, imported as the buffer) or
    /// `newTextureWithDescriptor:offset:bytesPerRow:`.
    fn tex_new_buf(&mut self, id: u64, buf: u64, r: &mut Rd) -> Res<u64> {
        let desc = Self::texdesc(r)?;
        let (offset, bpr, iosurface, planar) = (r.u64(), r.u64(), r.u32(), r.u32());
        let b = self.buf(buf)?.clone();
        let shader_writable = texture_shader_writable(desc.usage);
        // The old runtime's IOSurface plane (IoSurfacePlane) is a texture over the buffer here: the new runtime takes a
        // texture over a buffer in place where the device's linear image fits, and otherwise copies the bytes into an
        // image of its own and back (over a host-memory import, always: over_copies_host_memory).
        let _ = planar;
        if self.log {
            eprintln!(
                "mtlvk: texture {id:#x} over buffer {buf:#x} (+{offset}, row {bpr}{}): {:?} {}x{} usage {:?}",
                if iosurface != 0 { ", IOSurface" } else { "" },
                desc.pixel_format,
                desc.width,
                desc.height,
                desc.usage
            );
        }
        // x86Sim: a large IOSurface render target is drawn in a device-local texture and its texels copied to the
        // surface's buffer once, at the end of each command buffer that wrote it. The runtime's own copy form of a
        // texture over a host import copies the whole surface in before every submission that uses it as well.
        if iosurface != 0 && (planar == 0 || self.broker_planes.contains_key(&buf)) {
            if let Some(plane) = self.broker_planes.get(&buf).cloned() {
                if offset == 0 && r.rest() == 1u32.to_le_bytes() {
                    if let Some(root) = plane.view_source(desc, bpr) {
                        let view = if should_reuse_broker_root(root.descriptor(), &desc) {
                            self.idx.remove(&id);
                            Ok(root.clone())
                        } else {
                            match plane.cached_derived_view(desc) {
                                Ok(Some(cached)) => {
                                    self.idx.remove(&id);
                                    Ok(cached)
                                }
                                Ok(None) => self.indexed(id, desc.pixel_format, root.descriptor().usage, |_, index| {
                                    root.new_texture_view_with_swizzle(desc.pixel_format, desc.texture_type, 0..1, 0..1, desc.swizzle, index)
                                        .map_err(err("broker surface view"))
                                }),
                                Err(e) => Err(e),
                            }
                        };
                        if let Ok(t) = view {
                            let rid = t.gpu_resource_id().to_bits();
                            self.objs.insert(id, Obj::Tex(t));
                            self.kinds.insert(id, (Kind::TexView, 0));
                            self.broker_planes.insert(id, plane);
                            self.broker_views_created += 1;
                            if let Some(diag) = &mut self.surface_diag {
                                diag.broker_views_created += 1;
                                match desc.pixel_format {
                                    PixelFormat::BGRA8Unorm
                                    | PixelFormat::BGRA8UnormSRGB
                                    | PixelFormat::RGBA8Unorm
                                    | PixelFormat::RGBA8UnormSRGB => diag.broker_views_bgra8 += 1,
                                    PixelFormat::BGR10A2Unorm | PixelFormat::RGB10A2Unorm => {
                                        diag.broker_views_bgr10a2 += 1
                                    }
                                    PixelFormat::RGBA16Float => diag.broker_views_rgba16f += 1,
                                    _ => {}
                                }
                            }
                            self.sync.on_tex_new_buf(id, buf, shader_writable);
                            self.tex_gen_state.borrow_mut().on_new(id, true);
                            if self.log {
                                eprintln!("mtlvk: IOSurface texture {id:#x} uses broker allocation");
                            }
                            return Ok(rid);
                        }
                        if let Some(diag) = &mut self.surface_diag {
                            diag.broker_view_miss_create += 1;
                        }
                    } else if let Some(diag) = &mut self.surface_diag {
                        diag.broker_view_miss_desc += 1;
                    }
                } else if let Some(diag) = &mut self.surface_diag {
                    diag.broker_view_miss_unsynced += 1;
                }
            } else if let Some(diag) = &mut self.surface_diag {
                diag.broker_view_miss_no_plane += 1;
            }
        }
        if self.vram_targets
            && !self.broker_planes.contains_key(&buf)
            && iosurface != 0
            && planar == 0
            && desc.usage.contains(TextureUsage::RENDER_TARGET)
            && desc.texture_type == TextureType::Type2D
            && desc.mipmap_level_count == 1
            && desc.sample_count == 1
            && desc.array_length == 1
            && desc.width as u64 * desc.height as u64 >= *VRAM_MIN_PIXELS
        {
            let key = self.buf_keys.get(&buf).map(|k| (k.0, k.1, k.2 + offset, bpr, desc.width as u64, desc.height as u64, desc.pixel_format.as_raw()));
            if let Some(diag) = &mut self.surface_diag {
                diag.proxy_eligible += 1;
            }
            let shared = key.and_then(|k| self.shared_vram.get(&k).map(|(v, _)| v.clone()));
            let reused = shared.is_some();
            let vram = match shared {
                Some(v) => {
                    // Refcounted HeldIndex is cloned into `self.idx[id]` by `shared_vram_attach` below.
                    Ok(v)
                }
                None => {
                    // x86Sim (issue #197): every texture over the surface shares this one, whichever was made first.
                    // An app's drawable is a render target only; one made over the same surface later may be
                    // sampled, and the runtime refuses a draw that samples a texture made without ShaderRead.
                    let mut d2 = desc;
                    d2.storage_mode = StorageMode::Private;
                    d2.usage = desc.usage | TextureUsage::SHADER_READ;
                    let (w, h) = (desc.width, desc.height);
                    self.indexed(id, desc.pixel_format, d2.usage, |s, i| {
                        let v = s.device.new_texture(&d2, i).map_err(err("new_texture"))?;
                        let has_mirror = s.mirrors.contains_key(&buf);
                        if has_mirror {
                            s.drain_helper_if_reading(buf)?;
                            if let Some(m) = s.mirrors.get(&buf) {
                                m.to_gpu();
                            }
                        }
                        let layout = BufferLayout { offset, bytes_per_row: bpr, bytes_per_image: bpr * h as u64 };
                        s.helper_blit_async(Some(buf), &[buf, id], bpr.saturating_mul(h as u64), |e| {
                            e.copy_from_buffer(&b, layout, [w, h, 1], &v, place(0, 0, [0; 3]))
                        })?;
                        s.note_helper_tex_write(id, key, None);
                        Ok(v)
                    })
                }
            };
            match vram {
                Ok(v) => {
                    if let Some(diag) = &mut self.surface_diag {
                        diag.proxy_textures += 1;
                        match desc.pixel_format {
                            PixelFormat::BGRA8Unorm
                            | PixelFormat::BGRA8UnormSRGB
                            | PixelFormat::RGBA8Unorm
                            | PixelFormat::RGBA8UnormSRGB => diag.proxy_fmt_bgra8 += 1,
                            PixelFormat::BGR10A2Unorm | PixelFormat::RGB10A2Unorm => {
                                diag.proxy_fmt_bgr10a2 += 1
                            }
                            PixelFormat::RGBA16Float => diag.proxy_fmt_rgba16f += 1,
                            _ => diag.proxy_fmt_other += 1,
                        }
                        if bpr % 64 == 0 {
                            diag.proxy_pitch_aligned64 += 1;
                        } else {
                            diag.proxy_pitch_unaligned64 += 1;
                        }
                        if offset != 0 {
                            diag.proxy_offset_nonzero += 1;
                        }
                        if reused {
                            diag.proxy_reuses += 1;
                        } else {
                            diag.seed.record(&v);
                        }
                    }
                    if let Some(k) = key {
                        shared_vram_attach(&mut self.shared_vram, &mut self.proxy_keys, &mut self.idx, id, k, v.clone());
                    }
                    if self.log {
                        eprintln!("mtlvk: texture {id:#x}: drawn in VRAM, copied to the surface after each command buffer");
                    }
                    if let Some(plane) = self.broker_plane_for(buf).cloned() {
                        self.broker_plane_aliases.insert(id, plane);
                    }
                    self.proxies.insert(id, Proxy { buf_id: buf, buf: b, offset, bpr });
                    let rid = v.gpu_resource_id().to_bits();
                    self.objs.insert(id, Obj::Tex(v));
                    self.kinds.insert(id, (Kind::TexProxy, 0));
                    self.sync.on_tex_new_buf(id, buf, shader_writable);
                    self.tex_gen_state.borrow_mut().on_new(id, true);
                    return Ok(rid);
                }
                Err(e) => eprintln!("mtlvk: texture {id:#x}: no VRAM proxy ({e}); drawing into the surface"),
            }
        }
        let t = self.indexed(id, desc.pixel_format, desc.usage, |_, i| b.new_texture(&desc, i, offset, bpr).map_err(err("buffer new_texture")))?;
        let rid = t.gpu_resource_id().to_bits();
        if let Some(plane) = self.broker_plane_for(buf).cloned() {
            self.broker_plane_aliases.insert(id, plane);
        }
        self.objs.insert(id, Obj::Tex(t));
        self.kinds.insert(id, (Kind::TexOverBuf, 0));
        self.sync.on_tex_new_buf(id, buf, shader_writable);
        self.tex_gen_state.borrow_mut().on_new(id, true);
        if let Some(diag) = &mut self.surface_diag {
            diag.over_buffer_textures += 1;
        }
        Ok(rid)
    }

    /// x86Sim: newTextureViewWithPixelFormat:[textureType:levels:slices:[swizzle:]]
    fn tex_view(&mut self, id: u64, parent: u64, r: &mut Rd) -> Res<u64> {
        let (pf, ttype) = (r.u32(), r.u32());
        let (l0, ln, s0, sn) = (r.u64(), r.u64(), r.u64(), r.u64());
        let (has_swizzle, sw) = (r.u32(), r.u32());
        let t = match self.objs.get(&parent) {
            Some(Obj::Tex(t)) => t.clone(),
            _ => return Err(format!("no texture {parent:#x}")),
        };
        let root = *self.proxy_views.get(&parent).unwrap_or(&parent);
        let view_root = *self.tex_view_parent.get(&parent).unwrap_or(&parent);
        let pf = PixelFormat::try_from(pf).map_err(err("pixel format"))?;
        let tt = TextureType::try_from(ttype).map_err(err("texture type"))?;
        let l_end = l0.checked_add(ln).ok_or_else(|| "tex_view level range overflow".to_string())?;
        let s_end = s0.checked_add(sn).ok_or_else(|| "tex_view slice range overflow".to_string())?;
        let l0_u32 = u32::try_from(l0).map_err(|_| "tex_view level out of range".to_string())?;
        let l_end_u32 = u32::try_from(l_end).map_err(|_| "tex_view level end out of range".to_string())?;
        let s0_u32 = u32::try_from(s0).map_err(|_| "tex_view slice out of range".to_string())?;
        let s_end_u32 = u32::try_from(s_end).map_err(|_| "tex_view slice end out of range".to_string())?;
        let (levels, slices) = (l0_u32..l_end_u32, s0_u32..s_end_u32);
        let swz = if has_swizzle != 0 { Some(swizzle_channels(sw)?) } else { None };
        let parent_plane = self.broker_planes.get(&parent).cloned();
        let parent_alias = if parent_plane.is_none() {
            self.broker_plane_aliases.get(&parent).cloned()
        } else {
            None
        };
        let v = if is_identity_texture_view(t.descriptor(), pf, tt, l0, ln, s0, sn, swz) {
            if let Some(held) = self.idx.get(&parent).cloned() {
                self.idx.insert(id, held);
            } else {
                self.idx.remove(&id);
            }
            t.clone()
        } else if let Some(plane) = parent_plane.as_ref().filter(|p| {
            l0 == 0 && ln == 1 && s0 == 0 && sn == 1 && t.descriptor() == p.root_descriptor()
        }) {
            let mut derived_desc = *t.descriptor();
            derived_desc.pixel_format = pf;
            derived_desc.texture_type = tt;
            if let Some(s) = swz {
                derived_desc.swizzle = s;
            }
            match plane.cached_derived_view(derived_desc)? {
                Some(cached) => {
                    self.idx.remove(&id);
                    cached
                }
                None => {
                    let usage = t.descriptor().usage;
                    self.indexed(id, pf, usage, |_, i| match swz {
                        Some(swz) => t.new_texture_view_with_swizzle(pf, tt, levels, slices, swz, i).map_err(err("new_texture_view_with_swizzle")),
                        None => t.new_texture_view(pf, tt, levels, slices, i).map_err(err("new_texture_view")),
                    })?
                }
            }
        } else {
            let usage = t.descriptor().usage;
            self.indexed(id, pf, usage, |_, i| match swz {
                Some(swz) => t.new_texture_view_with_swizzle(pf, tt, levels, slices, swz, i).map_err(err("new_texture_view_with_swizzle")),
                None => t.new_texture_view(pf, tt, levels, slices, i).map_err(err("new_texture_view")),
            })?
        };
        if self.proxies.contains_key(&root) {
            self.proxy_views.insert(id, root);
        }
        if self.helper_written_tex.contains(&parent) || self.helper_written_tex.contains(&root) {
            if !self.helper_written_tex.contains(&id) {
                self.helper_written_tex.push(id);
            }
        }
        if self.log {
            eprintln!("mtlvk: texture view {id:#x} of {parent:#x}: {pf:?} {tt:?} levels {l0}+{ln} slices {s0}+{sn}");
        }
        let rid = v.gpu_resource_id().to_bits();
        if let Some(plane) = parent_plane {
            self.broker_planes.insert(id, plane);
        } else if let Some(plane) = parent_alias {
            self.broker_plane_aliases.insert(id, plane);
        }
        self.objs.insert(id, Obj::Tex(v));
        self.kinds.insert(id, (Kind::TexView, 0));
        self.tex_view_parent.insert(id, view_root);
        *self.tex_child_views.entry(view_root).or_insert(0) += 1;
        self.sync.on_tex_view(id, parent);
        self.tex_gen_state.borrow_mut().on_view(id, parent);
        Ok(rid)
    }

    fn texdesc(r: &mut Rd) -> Res<TextureDescriptor> {
        let (ttype, pf) = (r.u32(), r.u32());
        let (w, h, d) = (r.u64(), r.u64(), r.u64());
        let (mips, samples) = (r.u32(), r.u32());
        let array = r.u64();
        let mut options = r.u64();
        let usage = r.u64();
        let swizzle = r.u32();
        let _allow_opt = r.u32();
        if (options >> 4) & 0xf == 3 {
            // memoryless: no tile memory here
            options = (options & !0xf0) | 0x20;
        }
        let pf = PixelFormat::try_from(pf).map_err(err("pixel format"))?;
        let tt = TextureType::try_from(ttype).map_err(err("texture type"))?;
        let mut desc = TextureDescriptor::new(tt, pf, w.max(1) as u32, h.max(1) as u32);
        desc.depth = d.max(1) as u32;
        desc.mipmap_level_count = mips.max(1);
        desc.sample_count = samples.max(1);
        desc.array_length = array.max(1) as u32;
        desc.usage = TextureUsage::try_from(usage as u32).map_err(err("usage"))?;
        // x86Sim (issue #197): the descriptor's swizzle. Metal defines one for a texture shaders only read, and the
        // runtime refuses it with any other usage (no usage is every usage): there it stays unread, as it always
        // was here.
        if !desc.usage.is_empty() && !desc.usage.intersects(TextureUsage::SHADER_WRITE | TextureUsage::RENDER_TARGET) {
            desc.swizzle = swizzle_channels(swizzle)?;
        }
        // Managed textures are Shared here: the runtime's Managed texture names bytes of the consumer's, which
        // metalhostd does not hand over (its replaceRegion goes through TEX_REPLACE)
        desc.storage_mode = match (options >> 4) & 0xf {
            2 => StorageMode::Private,
            _ => StorageMode::Shared,
        };
        Ok(desc)
    }

    /// x86Sim: write a refused pipeline's libraries and descriptor to var/metal/failed/<id>-*.
    fn dump_failed(&self, id: u64, funcs: &[(&str, u64)], text: &str) {
        let dir = std::env::var("MTLVK_FAILED_DIR").unwrap_or_else(|_| "var/metal/failed".into());
        let _ = std::fs::create_dir_all(&dir);
        let mut t = String::from(text);
        for (stage, f) in funcs {
            if let Some((lib, name)) = self.func_src.get(f) {
                if let Some(b) = self.lib_bytes.get(lib) {
                    let _ = std::fs::write(format!("{dir}/{id:x}-{stage}.metallib"), b);
                }
                t += &format!("{stage}: {name}\n");
            }
        }
        let _ = std::fs::write(format!("{dir}/{id:x}.txt"), t);
    }

    fn rps_new(&mut self, id: u64, r: &mut Rd) -> Res<PipeBufWriteMask> {
        let (vf, ff) = (r.u64(), r.u64());
        let fname = |f: u64| self.func_src.get(&f).map_or("?", |(_, n)| n.as_str());
        let names: Arc<str> = if ff == 0 { Arc::from(fname(vf)) } else { Arc::from(format!("{}/{}", fname(vf), fname(ff))) };
        self.pso_names.insert(id, names.clone());
        if let Some(Obj::DksvFunc(v_func)) = self.objs.get(&vf).cloned() {
            let f_func = if ff != 0 {
                match self.objs.get(&ff).cloned() {
                    Some(Obj::DksvFunc(m)) => Some(m),
                    _ => return Err(format!("DKSV vertex {vf:#x} paired with non-DKSV fragment {ff:#x}")),
                }
            } else {
                None
            };
            // Parse color attachment 0 format if present in the RPS_NEW body.
            let raw_pf0 = if r.b.len().saturating_sub(r.at) >= 4 {
                u32::from_le_bytes(r.b[r.at..r.at + 4].try_into().unwrap())
            } else {
                80 // BGRA8Unorm
            };
            let vk_fmt = metal_pixel_format_to_vk(raw_pf0);
            let rps = build_dksv_render_pipeline(&self.device, &v_func, f_func.as_ref(), vk_fmt)?;
            let mask = PipeBufWriteMask::FAIL_CLOSED;
            self.pipe_reads_unbound.insert(id);
            self.rps_has_stencil.insert(id, false);
            self.rps_has_depth.insert(id, false);
            self.sync.on_pipe_new(id, mask);
            self.objs.insert(id, Obj::DksvRps(rps));
            return Ok(mask);
        }
        let mut desc = RenderPipelineDescriptor::new(StageSource::Function(self.func(vf)?.clone()));
        if ff != 0 {
            desc.fragment = Some(StageSource::Function(self.func(ff)?.clone()));
        }
        let mut formats = Vec::new();
        for i in 0..8 {
            let v: Vec<u32> = (0..10).map(|_| r.u32()).collect();
            if v[0] == 0 {
                continue;
            }
            let pf = PixelFormat::try_from(v[0]).map_err(err("color format"))?;
            let mut a = ColorAttachmentDescriptor::new(pf);
            a.blending_enabled = v[1] != 0;
            a.source_rgb_blend_factor = BlendFactor::try_from(v[2]).map_err(err("blend factor"))?;
            a.destination_rgb_blend_factor = BlendFactor::try_from(v[3]).map_err(err("blend factor"))?;
            a.rgb_blend_operation = BlendOperation::try_from(v[4]).map_err(err("blend op"))?;
            a.source_alpha_blend_factor = BlendFactor::try_from(v[5]).map_err(err("blend factor"))?;
            a.destination_alpha_blend_factor = BlendFactor::try_from(v[6]).map_err(err("blend factor"))?;
            a.alpha_blend_operation = BlendOperation::try_from(v[7]).map_err(err("blend op"))?;
            a.write_mask = ColorWriteMask::try_from(v[8]).map_err(err("write mask"))?;
            // TEST (Platforms 2): RealityKit's fsOcclusion writes no color (only a sample mask): Apple GPUs keep the
            // attachment, Vulkan leaves it undefined (NVIDIA: opaque black over visionOS's whole UI layer)
            if (ff == 0 || self.func_src.get(&ff).is_some_and(|(_, n)| n == "fsOcclusion" || n == "fragmentShaderClearAll")) && KNOBS.occlusion_hack {
                a.write_mask = ColorWriteMask::try_from(0u32).map_err(err("write mask"))?;
            }
            formats.push(format!("{i}:{pf:?}{}", if a.blending_enabled { "+blend" } else { "" }));
            desc.color_attachments[i] = Some(a);
        }
        let (df, sf, samples, a2c, a2o, raster) = (r.u32(), r.u32(), r.u32(), r.u32(), r.u32(), r.u32());
        let (topo, has_vd, nl, na) = (r.u32(), r.u32(), r.u32(), r.u32());
        if df != 0 {
            desc.depth_format = Some(PixelFormat::try_from(df).map_err(err("depth format"))?);
        }
        if sf != 0 {
            desc.stencil_format = Some(PixelFormat::try_from(sf).map_err(err("stencil format"))?);
        }
        desc.raster_sample_count = samples.max(1);
        desc.alpha_to_coverage = a2c != 0;
        desc.alpha_to_one = a2o != 0;
        desc.rasterization_enabled = raster != 0;
        desc.input_primitive_topology = PrimitiveTopologyClass::try_from(topo).map_err(err("topology"))?;
        if has_vd != 0 {
            let mut vd = VertexDescriptor::new();
            for _ in 0..nl {
                let (index, stride, step, rate) = (r.u32(), r.u32(), r.u32(), r.u32());
                if r.short {
                    return Err("truncated RPS_NEW vertex layouts".into());
                }
                let mut l = VertexBufferLayoutDescriptor::new(Some(stride));
                l.step_function = VertexStepFunction::try_from(step).map_err(err("step function"))?;
                l.step_rate = rate;
                vd.layouts.insert(index, l);
            }
            for _ in 0..na {
                let (index, format, offset, bi) = (r.u32(), r.u32(), r.u32(), r.u32());
                if r.short {
                    return Err("truncated RPS_NEW vertex attributes".into());
                }
                let f = VertexFormat::try_from(format).map_err(err("vertex format"))?;
                vd.attributes.insert(index, VertexAttributeDescriptor::new(f, offset, bi));
            }
            desc.vertex_descriptor = Some(vd);
        }
        if r.short {
            return Err("truncated RPS_NEW".into());
        }
        let cache_key: RpsCacheKey = (
            self.device.translator().queried_render_descriptor_key(&desc),
            names.clone(),
            KNOBS.elide_unchanged_subpass,
        );
        let cached_analysis = rps_analysis_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&cache_key)
            .cloned();
        let (mut meta, cached_elision, compiled_once, rps_reads_unbound) = if let Some(hit) = cached_analysis {
            (hit.meta, hit.elision, None, hit.reads_unbound)
        } else {
            let compiled_res = self.device.translator().compile_render_pipeline(&desc, &Budget::default());
            let compiled_ref = compiled_res.as_ref().map_err(|e| e.to_string());
            let mut meta = classify_rps_meta(&desc, &names);
            (meta.may_write_texture, meta.may_write_any_slot, meta.buf_write_mask) =
                rps_interface_write_flags_from_compiled(compiled_ref.as_ref().ok().copied());
            if meta.quad_kind != QuadFastKind::None {
                match verify_quad_rps_reflection(
                    meta.quad_kind,
                    &desc,
                    compiled_ref.as_ref().copied().map_err(|s| s.as_str()),
                ) {
                    Ok((frag_buf1, frag_buf2_used)) => {
                        meta.frag_buf1 = frag_buf1;
                        meta.frag_buf2_used = frag_buf2_used;
                        meta.vfx_pos_stride48 = true;
                        eprintln!(
                            "mtlvk: quad_fast verified conn{} pso={:#x} ({names}): frag_buf1={frag_buf1:?} frag_buf2_used={frag_buf2_used} may_write_tex={}",
                            self.conn, id, meta.may_write_texture
                        );
                    }
                    Err(reason) => {
                        eprintln!(
                            "mtlvk: quad_fast reflection rejected conn{} pso={:#x} ({names}): {reason}",
                            self.conn, id
                        );
                        meta.quad_kind = QuadFastKind::None;
                    }
                }
            } else {
                if meta.single_color_only {
                    meta.vfx_pos_stride48 = verify_vfx_vertex_bounds_reflection(&names, &desc);
                }
                if meta.single_color_only
                    && !meta.may_write_texture
                    && &*names == "fixed_vert_lpf_spc/fixed_frag_lpf_cpf"
                {
                    static FIXED_LPF_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    match verify_fixed_lpf_quad_rps(
                        &desc,
                        compiled_ref.as_ref().copied().map_err(|s| s.as_str()),
                        meta.blend,
                    ) {
                        Ok((qk, frag_buf2_used, opaque_only_sample)) => {
                            meta.quad_kind = qk;
                            meta.frag_buf1 = QuadFragBufCheck::Unused;
                            meta.frag_buf2_used = frag_buf2_used;
                            meta.vfx_pos_stride48 = true;
                            meta.uv_matrix_is_float4 = true;
                            meta.opaque_only_sample = opaque_only_sample;
                            if FIXED_LPF_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                                eprintln!(
                                    "mtlvk: fixed_lpf quad_fast verified conn{} pso={:#x} ({names}): kind={qk:?} blend={:?} frag_buf2_used={frag_buf2_used} opaque_only_sample={opaque_only_sample}",
                                    self.conn, id, meta.blend
                                );
                            }
                        }
                        Err(reason) => {
                            if FIXED_LPF_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32 {
                                eprintln!(
                                    "mtlvk: fixed_lpf quad_fast rejected conn{} pso={:#x} ({names}): {reason}",
                                    self.conn, id
                                );
                            }
                        }
                    }
                }
                if meta.single_color_only
                    && meta.quad_kind == QuadFastKind::None
                    && (!meta.preserves_opaque_alpha
                        || (!meta.may_write_texture
                            && matches!(
                                meta.blend,
                                RpsBlendKind::OpaqueOverwrite | RpsBlendKind::PremulSrcOver
                            )
                            && desc.vertex_descriptor.is_some()
                            && !names.starts_with("fixed_vert_lpf_")
                            && !names.starts_with("Vfx")))
                {
                    match classify_skia_pixel_quad(&desc) {
                        Ok(sq) => {
                            if !meta.preserves_opaque_alpha {
                                meta.skia_quad = Some(sq);
                                let n = self.skia_quad_logs.get();
                                if n < 4 {
                                    self.skia_quad_logs.set(n + 1);
                                    eprintln!(
                                        "mtlvk: skia_quad classified conn{} pso={:#x} ({names}): {sq:?}",
                                        self.conn, id
                                    );
                                }
                            }
                            if !meta.may_write_texture
                                && matches!(
                                    meta.blend,
                                    RpsBlendKind::OpaqueOverwrite | RpsBlendKind::PremulSrcOver
                                )
                            {
                                static SKIA_SOLID_LOGS: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                match verify_skia_solid_quad_rps(
                                    &desc,
                                    compiled_ref.as_ref().copied().map_err(|s| s.as_str()),
                                    meta.blend,
                                    sq,
                                ) {
                                    Ok(ss) => {
                                        meta.skia_solid = Some(ss);
                                        if SKIA_SOLID_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            < 16
                                        {
                                            eprintln!(
                                                "mtlvk: skia_solid verified conn{} pso={:#x} ({names}): blend={:?} {ss:?}",
                                                self.conn, id, meta.blend
                                            );
                                        }
                                    }
                                    Err(reason) => {
                                        if SKIA_SOLID_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            < 16
                                        {
                                            eprintln!(
                                                "mtlvk: skia_solid rejected conn{} pso={:#x} ({names}): blend={:?} {reason}",
                                                self.conn, id, meta.blend
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(reason) => {
                            if !meta.preserves_opaque_alpha {
                                let n = self.skia_quad_logs.get();
                                if desc.vertex_descriptor.is_some() && n < 4 {
                                    self.skia_quad_logs.set(n + 1);
                                    eprintln!(
                                        "mtlvk: skia_quad rejected conn{} pso={:#x} ({names}): {reason}",
                                        self.conn, id
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let elision_template = if KNOBS.elide_unchanged_subpass && meta.single_color_only && !meta.may_write_texture {
                build_elision_pso_info(&desc, compiled_ref.as_ref().ok().copied(), 0)
            } else {
                None
            };
            let rps_reads_unbound = match compiled_ref.as_ref() {
                Ok(rp) => {
                    rp.interface.reads_unbound_resources
                        || rp.interface.writes_unbound_resources
                        || rp.interface.reaches_unbound_handles
                }
                Err(_) => true,
            };
            {
                let mut cache = rps_analysis_cache().lock().unwrap();
                if cache.len() >= RPS_ANALYSIS_CACHE_CAP {
                    cache.clear();
                }
                cache.insert(
                    cache_key,
                    CachedRpsAnalysis {
                        meta,
                        elision: elision_template.clone(),
                        reads_unbound: rps_reads_unbound,
                    },
                );
            }
            (meta, elision_template, compiled_res.ok(), rps_reads_unbound)
        };
        if let Some(ref rp) = compiled_once {
            let spv_cache = crate::spirv_cache::global_spirv_cache();
            for (idx, st) in rp.stages.iter().enumerate() {
                let stage_tag = (idx as u8).min(1);
                let fid = if idx == 0 { vf } else { ff };
                if let Some((lib_id, fn_name)) = self.func_src.get(&fid) {
                    if let Some(lb) = self.lib_bytes.get(lib_id) {
                        let k = crate::spirv_cache::SpirvCacheKey::new(
                            lb,
                            fn_name,
                            stage_tag,
                            &cache_key.0.digest()[..],
                        );
                        if spv_cache.get(&k).is_none() {
                            let _ = spv_cache.put_words(&k, &st.spirv);
                        }
                    }
                }
            }
        }
        if rps_reads_unbound || meta.buf_write_mask.writes_unbound {
            self.pipe_reads_unbound.insert(id);
        } else {
            self.pipe_reads_unbound.remove(&id);
        }
        meta.fixed_lpf_diag = KNOBS.quad_diag && names.starts_with("fixed_vert_lpf_");
        if KNOBS.quad_diag && (meta.quad_kind != QuadFastKind::None || meta.fixed_lpf_diag) {
            if let Some(a) = &desc.color_attachments[0] {
                eprintln!(
                    "mtlvk quad_diag rps_new: conn{} pso={:#x} ({names}) fmt={:?} blend_en={} rgb=({:?},{:?},{:?}) a=({:?},{:?},{:?}) mask={:?} meta={meta:?}",
                    self.conn,
                    id,
                    a.pixel_format,
                    a.blending_enabled,
                    a.rgb_blend_operation,
                    a.source_rgb_blend_factor,
                    a.destination_rgb_blend_factor,
                    a.alpha_blend_operation,
                    a.source_alpha_blend_factor,
                    a.destination_alpha_blend_factor,
                    a.write_mask
                );
            }
            if meta.fixed_lpf_diag {
                if let Some(vd) = &desc.vertex_descriptor {
                    let layouts: Vec<String> = vd
                        .layouts
                        .iter()
                        .map(|(k, l)| format!("{k}:stride={:?},step={:?},rate={}", l.stride, l.step_function, l.step_rate))
                        .collect();
                    let attrs: Vec<String> = vd
                        .attributes
                        .iter()
                        .map(|(k, a)| format!("{k}:fmt={:?},off={},buf={}", a.format, a.offset, a.buffer_index))
                        .collect();
                    eprintln!(
                        "mtlvk quad_diag fixed_vd: conn{} pso={:#x} layouts=[{}] attrs=[{}]",
                        self.conn,
                        id,
                        layouts.join("; "),
                        attrs.join("; ")
                    );
                }
                if let Ok(refl) = desc.reflection(&Budget::default()) {
                    eprintln!(
                        "mtlvk quad_diag fixed_refl: conn{} pso={:#x} vert=[{}] frag=[{}]",
                        self.conn,
                        id,
                        format_reflection_bindings(refl.vertex_bindings()),
                        format_reflection_bindings(refl.fragment_bindings())
                    );
                }
                if let Ok(rp) = self.device.translator().compile_render_pipeline(&desc, &Budget::default()) {
                    let iface = &rp.interface;
                    let slots: Vec<String> = iface.slots.iter().map(|(k, v)| format!("{k:?}=>{v:?}")).collect();
                    eprintln!(
                        "mtlvk quad_diag fixed_iface: conn{} pso={:#x} reads_unbound={} writes_unbound={} writes_mem={} tex_writes={:?} slots=[{}]",
                        self.conn,
                        id,
                        iface.reads_unbound_resources,
                        iface.writes_unbound_resources,
                        iface.writes_memory,
                        iface.texture_writing_stages,
                        slots.join("; ")
                    );
                }
            }
        }
        let t0 = std::time::Instant::now();
        let p = match self.device.new_render_pipeline_state(&desc, sampler_ids) {
            Ok(p) => p,
            Err(e) => {
                self.dump_failed(id, &[("vert", vf), ("frag", ff)], &format!("{e}\ncolors [{}] depth {df} stencil {sf} samples {samples}\n", formats.join(" ")));
                return Err(format!("new_render_pipeline_state: {e}"));
            }
        };
        if self.log || KNOBS.log_passes {
            let name = |f: u64| self.func_src.get(&f).map(|(_, n)| n.clone()).unwrap_or_default();
            PIPE_NAMES.with(|m| m.borrow_mut().insert(id, name(ff)));
            eprintln!(
                "mtlvk: render pipeline {id:#x} {}/{}: colors [{}] depth {df} stencil {sf} samples {samples} ({:.1} ms)",
                name(vf),
                name(ff),
                formats.join(" "),
                t0.elapsed().as_secs_f64() * 1e3
            );
        }
        let pso_gen = self.tex_gen_state.borrow_mut().on_obj_new(id);
        if let Some(mut ei) = cached_elision {
            ei.pso_gen = pso_gen;
            self.elision_pso.insert(id, ei);
        }
        enqueue_pipeline_precompile(PrecompileJob::Render(p.clone()));
        let mask = meta.buf_write_mask;
        self.rps_has_stencil.insert(id, desc.stencil_format.is_some());
        self.rps_has_depth.insert(id, desc.depth_format.is_some());
        self.rps_meta.insert(id, meta);
        self.sync.on_pipe_new(id, mask);
        self.objs.insert(id, Obj::Rps(p));
        Ok(mask)
    }

    fn dss_new(&mut self, id: u64, r: &mut Rd) -> Res<()> {
        let mut d = DepthStencilDescriptor::default();
        d.depth_compare_function = CompareFunction::try_from(r.u32()).map_err(err("depth compare"))?;
        d.depth_write_enabled = r.u32() != 0;
        let face = |r: &mut Rd| -> Res<StencilDescriptor> {
            let v: Vec<u32> = (0..8).map(|_| r.u32()).collect();
            let mut s = StencilDescriptor::default();
            if v[0] != 0 {
                s.stencil_compare_function = CompareFunction::try_from(v[1]).map_err(err("stencil compare"))?;
                s.stencil_failure_operation = StencilOperation::try_from(v[2]).map_err(err("stencil op"))?;
                s.depth_failure_operation = StencilOperation::try_from(v[3]).map_err(err("stencil op"))?;
                s.depth_stencil_pass_operation = StencilOperation::try_from(v[4]).map_err(err("stencil op"))?;
                s.read_mask = v[5];
                s.write_mask = v[6];
            }
            Ok(s)
        };
        d.front_face_stencil = face(r)?;
        d.back_face_stencil = face(r)?;
        let stencil_active = |s: &StencilDescriptor| -> bool {
            (s.read_mask != 0 && s.stencil_compare_function != CompareFunction::Always)
                || (s.write_mask != 0
                    && (s.stencil_failure_operation != StencilOperation::Keep
                        || s.depth_failure_operation != StencilOperation::Keep
                        || s.depth_stencil_pass_operation != StencilOperation::Keep))
        };
        let uses_stencil = stencil_active(&d.front_face_stencil) || stencil_active(&d.back_face_stencil);
        let uses_depth = d.depth_write_enabled || d.depth_compare_function != CompareFunction::Always;
        let s = self.device.new_depth_stencil_state(&d);
        self.dss_uses_stencil.insert(id, uses_stencil);
        self.dss_uses_depth.insert(id, uses_depth);
        self.objs.insert(id, Obj::Dss(s));
        self.tex_gen_state.borrow_mut().on_obj_new(id);
        Ok(())
    }

    fn region(r: &mut Rd) -> Region {
        let (x, y, z, w, h, d) = (r.u64(), r.u64(), r.u64(), r.u64(), r.u64(), r.u64());
        Region { origin: origin3(x, y, z), size: origin3(w, h, d) }
    }

    /// Drains any pending async helper blit so direct CPU texture/mirror reads or writes see completed GPU work.
    fn drain_helper(&mut self) -> Res<()> {
        self.flush_helper()?;
        if let Some(cb) = self.last_helper_cb.take() {
            if !matches!(cb.status(), CommandBufferStatus::Completed) {
                cb.wait_until_completed().map_err(err("helper wait"))?;
            }
        }
        self.helper_read_bufs.clear();
        self.helper_written_tex.clear();
        self.helper_written_vram.clear();
        self.helper_written_bufs.clear();
        Ok(())
    }

    /// Drains pending async helper blits only if `buf_id` was read by an un-awaited `tex_new_buf` seed.
    fn drain_helper_if_reading(&mut self, buf_id: u64) -> Res<()> {
        if self.helper_read_bufs.contains(&buf_id) {
            self.drain_helper()?;
        }
        Ok(())
    }

    /// P5-2: notes that an un-awaited async helper blit wrote texture `id` (and any shared VRAM
    /// key or backing buffer aliases).
    fn note_helper_tex_write(&mut self, id: u64, vram_key: Option<VramKey>, backing_buf: Option<u64>) {
        let proxy_id = *self.proxy_views.get(&id).unwrap_or(&id);
        if !self.helper_written_tex.contains(&id) {
            self.helper_written_tex.push(id);
        }
        if proxy_id != id && !self.helper_written_tex.contains(&proxy_id) {
            self.helper_written_tex.push(proxy_id);
        }
        if let Some(k) = vram_key.or_else(|| self.proxy_keys.get(&proxy_id).copied()) {
            if !self.helper_written_vram.contains(&k) {
                self.helper_written_vram.push(k);
            }
        }
        if let Some(b) = backing_buf {
            if !self.helper_written_bufs.contains(&b) {
                self.helper_written_bufs.push(b);
            }
        }
    }

    /// P5-2: drains pending async helper blits only when texture `id` (or a proxy/view/shared-VRAM/
    /// backing-buffer alias) has an un-awaited helper write in flight.
    fn drain_helper_if_tex(&mut self, id: u64) -> Res<()> {
        if self.last_helper_cb.is_none() && self.pending_helper.is_none() {
            return Ok(());
        }
        let proxy_id = *self.proxy_views.get(&id).unwrap_or(&id);
        let vram_hit = self.proxy_keys.get(&proxy_id).is_some_and(|k| self.helper_written_vram.contains(k));
        let buf_hit = self.sync.backing_buf(id).is_some_and(|b| self.helper_written_bufs.contains(&b));
        if self.helper_written_tex.contains(&id)
            || self.helper_written_tex.contains(&proxy_id)
            || vram_hit
            || buf_hit
        {
            self.drain_helper()?;
        }
        Ok(())
    }

    /// Returns true when `buf_id` has a direct or non-wait in-flight GPU CB reference that must
    /// be drained before CPU `BUF_WRITE` / mirror sync (excludes conservative `sync.exposed`-only
    /// references on unsignaled `C_WAIT` CBs to prevent cross-queue `SharedEvent` deadlocks).
    fn buf_needs_drain_in_flight(&self, buf_id: u64) -> bool {
        if self.in_flight_gpu_cbs.count() == 0
            || !self
                .in_flight_buf_counts_nonempty
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        let m = self
            .in_flight_buf_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buf_has_blocking_in_flight(&m, buf_id)
    }

    /// Returns true when `buf_id` is referenced (directly or conservatively) by any unretired GPU CB.
    fn buf_is_in_flight(&self, buf_id: u64) -> bool {
        if self.in_flight_gpu_cbs.count() == 0
            || !self
                .in_flight_buf_counts_nonempty
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        let m = self
            .in_flight_buf_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buf_has_any_in_flight(&m, buf_id)
    }

    /// Reaps completed async helper tracking vectors so long soaks do not grow `helper_written_*`
    /// or `helper_read_bufs` without bound.
    fn reap_completed_helper(&mut self) {
        if self.pending_helper.is_none()
            && self
                .last_helper_cb
                .as_ref()
                .is_some_and(|cb| matches!(cb.status(), CommandBufferStatus::Completed))
        {
            self.last_helper_cb = None;
            self.helper_read_bufs.clear();
            self.helper_written_tex.clear();
            self.helper_written_vram.clear();
            self.helper_written_bufs.clear();
        }
    }

    /// Returns the `BrokerPlane` whose backing memfd is referenced by `id` (either direct or alias).
    fn broker_plane_for(&self, id: u64) -> Option<&Arc<surface::BrokerPlane>> {
        self.broker_planes.get(&id).or_else(|| self.broker_plane_aliases.get(&id))
    }

    /// Commits any coalesced async helper blit encoder without waiting on the CPU, advancing
    /// `helper_epoch` so subsequent guest-queue `cb_commit`s wait in GPU order.
    fn flush_helper(&mut self) -> Res<()> {
        self.reap_completed_helper();
        let Some(PendingHelper { enc, cb, planes, .. }) = self.pending_helper.take() else {
            return Ok(());
        };
        let flight = begin_flight();
        enc.end_encoding();
        let next_epoch = self.helper_epoch + 1;
        cb.encode_signal_event(&self.helper_event, next_epoch).map_err(err("helper signal"))?;
        for plane in &planes {
            plane.inc_in_flight_gpu_ops();
        }
        let planes_err = planes.clone();
        cb.add_completed_handler(move |_| {
            let _plane_guard = PlaneRefGuard(planes);
            drop(flight);
        })
        .inspect_err(|_| {
            for plane in &planes_err {
                plane.dec_in_flight_gpu_ops();
            }
        })
        .map_err(err("helper completed handler"))?;
        cb.commit()
            .inspect_err(|_| {
                for plane in &planes_err {
                    plane.dec_in_flight_gpu_ops();
                }
            })
            .map_err(err("commit"))?;
        self.helper_epoch = next_epoch;
        self.last_helper_cb = Some(cb);
        Ok(())
    }

    /// Appends one write-only blit into the coalesced async helper encoder, flushing when op/byte
    /// bounds are reached or before any dependent guest commit / CPU drain.
    fn helper_blit_async(
        &mut self,
        read_buf: Option<u64>,
        touched_ids: &[u64],
        est_bytes: u64,
        f: impl FnOnce(&mut BlitCommandEncoder) -> Result<(), metal2vulkan_runtime::Error>,
    ) -> Res<()> {
        self.reap_completed_helper();
        let mut op_planes: Vec<Arc<surface::BrokerPlane>> = Vec::new();
        for &tid in touched_ids {
            if let Some(plane) = self.broker_plane_for(tid) {
                if !op_planes.iter().any(|p| p.key == plane.key) {
                    op_planes.push(plane.clone());
                }
            }
        }
        if self.pending_helper.is_none() {
            let cb = self.helper.command_buffer().map_err(err("command buffer"))?;
            let enc = cb.blit_command_encoder().map_err(err("blit encoder"))?;
            self.pending_helper = Some(PendingHelper { enc, cb, ops: 0, bytes: 0, planes: Vec::new() });
        }
        let pending = self.pending_helper.as_mut().expect("pending_helper initialized");
        let r = f(&mut pending.enc).map_err(err("blit"));
        if r.is_err() {
            if pending.ops == 0 {
                self.pending_helper = None;
            } else {
                let _ = self.flush_helper();
            }
            return r;
        }
        pending.ops += 1;
        pending.bytes = pending.bytes.saturating_add(est_bytes);
        for plane in op_planes {
            if !pending.planes.iter().any(|p| p.key == plane.key) {
                pending.planes.push(plane);
            }
        }
        let should_flush = pending.ops >= MAX_HELPER_OPS || pending.bytes >= MAX_HELPER_BYTES;
        if let Some(b) = read_buf {
            if !self.helper_read_bufs.contains(&b) {
                self.helper_read_bufs.push(b);
            }
        }
        if should_flush {
            self.flush_helper()?;
        }
        Ok(())
    }

    /// Runs one blit on the helper queue and waits (CPU-side texture readback or synchronous mirror update).
    fn helper_blit(
        &mut self,
        touched_ids: &[u64],
        f: impl FnOnce(&mut BlitCommandEncoder) -> Result<(), metal2vulkan_runtime::Error>,
    ) -> Res<()> {
        self.flush_helper()?;
        let mut planes: Vec<Arc<surface::BrokerPlane>> = Vec::new();
        for &tid in touched_ids {
            if let Some(plane) = self.broker_plane_for(tid) {
                if !planes.iter().any(|p| p.key == plane.key) {
                    planes.push(plane.clone());
                }
            }
        }
        let _flight = begin_flight();
        let cb = self.helper.command_buffer().map_err(err("command buffer"))?;
        let mut enc = cb.blit_command_encoder().map_err(err("blit encoder"))?;
        let r = f(&mut enc).map_err(err("blit"));
        enc.end_encoding();
        r?;
        for plane in &planes {
            plane.inc_in_flight_gpu_ops();
        }
        let _plane_guard = PlaneRefGuard(planes);
        cb.commit().map_err(err("commit"))?;
        cb.wait_until_completed().map_err(err("wait"))?;
        // FIFO on `self.helper` guarantees every earlier async helper blit has also completed.
        self.last_helper_cb = None;
        self.helper_read_bufs.clear();
        self.helper_written_tex.clear();
        self.helper_written_vram.clear();
        self.helper_written_bufs.clear();
        Ok(())
    }

    fn tex_replace(&mut self, r: &mut Rd) -> Res<()> {
        let id = r.u64();
        let region = Self::region(r);
        let (level, slice) = (r.u32(), r.u32());
        let (bpr, bpi, len) = (r.u64(), r.u64(), r.u64());
        let data = r.bytes(len as usize);
        if r.short {
            return Err("truncated TEX_REPLACE".into());
        }
        self.set_tex_opaque_alpha(id, false);
        self.tex_gen_state.borrow_mut().bump(id);
        let backing_buf = self.sync.backing_buf(id);
        let backed_mirror = backing_buf.and_then(|b| self.mirrors.get(&b)).cloned();
        let backed_snapshot = if let (Some(b), Some(m)) = (backing_buf, &backed_mirror) {
            self.drain_helper_if_reading(b)?;
            Some(m.to_gpu_snapshot())
        } else {
            None
        };
        let t = self.tex(id)?.clone();
        if t.descriptor().storage_mode != StorageMode::Private {
            self.drain_helper_if_tex(id)?;
        }
        if let Some(dir) = &KNOBS.dump_replace {
            let n = format!("{}/{id:x}-f{}-{}x{}-bpr{bpr}-l{level}.raw", dir.to_string_lossy(), t.descriptor().pixel_format.as_raw(), region.size[0], region.size[1]);
            let _ = std::fs::write(n, data);
        }
        let proxy_id = *self.proxy_views.get(&id).unwrap_or(&id);
        let needs_sync = backed_mirror.is_some() && !self.proxies.contains_key(&proxy_id);
        let res = match t.replace_region(region, level, slice, HostBytes::from(data), bpr, bpi) {
            Ok(()) => Ok(()),
            Err(e) => {
                if self.log {
                    eprintln!("mtlvk: replace_region direct: {e}; staging");
                }
                let staging = own_buffer(&self.device, data.len() as u64)?;
                if let Some(c) = staging.contents() {
                    // SAFETY: the staging buffer holds data.len() bytes.
                    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), c.as_ptr(), data.len()) };
                }
                let bpi = if bpi == 0 { bpr * region.size[1] as u64 } else { bpi };
                let layout = BufferLayout { offset: 0, bytes_per_row: bpr, bytes_per_image: bpi };
                if needs_sync {
                    self.helper_blit(&[id], |enc| enc.copy_from_buffer(&staging, layout, region.size, &t, place(slice as u64, level as u64, region.origin)))
                } else {
                    let r = self.helper_blit_async(None, &[id], data.len() as u64, |enc| {
                        enc.copy_from_buffer(&staging, layout, region.size, &t, place(slice as u64, level as u64, region.origin))
                    });
                    if r.is_ok() {
                        self.note_helper_tex_write(id, None, backing_buf);
                    }
                    r
                }
            }
        };
        if res.is_ok() {
            if let Some(p) = self.proxies.get(&proxy_id) {
                let mut copied_direct = false;
                let bpp = uncompressed_bpp(t.descriptor().pixel_format);
                if level == 0
                    && slice == 0
                    && region.origin[2] == 0
                    && region.size[2] == 1
                    && bpp > 0
                {
                    if let Some(dst_ptr) = p.buf.contents() {
                        let w = u64::from(region.size[0]);
                        let h = u64::from(region.size[1]);
                        let ox = u64::from(region.origin[0]);
                        let oy = u64::from(region.origin[1]);
                        let row_bytes = w.saturating_mul(bpp);
                        let src_bpr = if bpr == 0 { row_bytes } else { bpr };
                        let src_needed = if h == 0 {
                            0
                        } else {
                            (h - 1).saturating_mul(src_bpr).saturating_add(row_bytes)
                        };
                        let dst_row_end = ox.saturating_mul(bpp).saturating_add(row_bytes);
                        let dst_end = if h == 0 {
                            p.offset
                        } else {
                            p.offset
                                .saturating_add((oy + h - 1).saturating_mul(p.bpr))
                                .saturating_add(dst_row_end)
                        };
                        if src_bpr >= row_bytes
                            && p.bpr >= dst_row_end
                            && src_needed <= data.len() as u64
                            && dst_end <= p.buf.length()
                        {
                            for row in 0..h {
                                let src_off = (row * src_bpr) as usize;
                                let dst_off = (p.offset + (oy + row) * p.bpr + ox * bpp) as usize;
                                // SAFETY: bounds checked above against `data.len()` and `p.buf.length()`.
                                unsafe {
                                    std::ptr::copy_nonoverlapping(
                                        data.as_ptr().add(src_off),
                                        dst_ptr.as_ptr().add(dst_off),
                                        row_bytes as usize,
                                    );
                                }
                            }
                            copied_direct = true;
                        }
                    }
                }
                if !copied_direct {
                    self.mark(id);
                }
            }
            if let Some(snap) = backed_snapshot {
                snap.to_host();
            }
        }
        res
    }

    fn tex_getbytes(&mut self, r: &mut Rd) -> Res<Vec<u8>> {
        const MAX_GETBYTES_LEN: u64 = 256 * 1024 * 1024;
        let id = r.u64();
        let region = Self::region(r);
        let (level, slice) = (r.u32(), r.u32());
        let (bpr, bpi, len) = (r.u64(), r.u64(), r.u64());
        if r.short || len > MAX_GETBYTES_LEN {
            return Err(format!("invalid TEX_GETBYTES len {len}"));
        }
        if let Some(b) = self.sync.backing_buf(id) {
            self.drain_helper_if_reading(b)?;
            if let Some(m) = self.mirrors.get(&b) {
                m.to_gpu();
            }
        }
        self.drain_helper_if_tex(id)?;
        let t = self.tex(id)?.clone();
        let mut out = vec![0u8; len as usize];
        match t.get_bytes(&mut out, bpr, bpi, region, level, slice) {
            Ok(()) => Ok(out),
            Err(e) => {
                if self.log {
                    eprintln!("mtlvk: get_bytes direct: {e}; staging");
                }
                let bpi = if bpi == 0 {
                    bpr.checked_mul(region.size[1] as u64).ok_or_else(|| "tex_getbytes bpi overflow".to_string())?
                } else {
                    bpi
                };
                let staging = own_buffer(&self.device, len)?;
                let layout = BufferLayout { offset: 0, bytes_per_row: bpr, bytes_per_image: bpi };
                self.helper_blit(&[id], |enc| enc.copy_from_texture_to_buffer(&t, place(slice as u64, level as u64, region.origin), region.size, &staging, layout))?;
                let c = staging.contents().ok_or("staging has no contents")?;
                // SAFETY: len bytes of the staging buffer.
                out.copy_from_slice(unsafe { std::slice::from_raw_parts(c.as_ptr(), len as usize) });
                Ok(out)
            }
        }
    }

    /// Returns host-readable bytes of buffer `id` starting at `off`, using guest shared memory for
    /// mirrored buffers (whose `to_gpu()` runs at CB commit time) and skipping buffers written on
    /// the GPU earlier in the same command buffer.
    fn host_buf_bytes(&self, id: u64, off: u64, dirty_bufs: &IdSet) -> Option<&[u8]> {
        if id == 0 || dirty_bufs.contains(&id) {
            return None;
        }
        if let Some(m) = self.mirrors.get(&id) {
            let off_u = usize::try_from(off).ok()?;
            if off_u >= m.len {
                return None;
            }
            // SAFETY: `m._map` keeps `m.ptr..m.ptr + m.len` mapped for `&self`.
            return Some(unsafe {
                std::slice::from_raw_parts((m.ptr as *const u8).add(off_u), m.len - off_u)
            });
        }
        let b = self.buf(id).ok()?;
        let p = b.contents()?;
        let blen = b.length();
        if off >= blen {
            return None;
        }
        let avail = usize::try_from(blen - off).ok()?;
        // SAFETY: `off..blen` lies inside the buffer's live host-visible mapping.
        Some(unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), avail) })
    }

    fn slot_bytes<'a>(&'a self, slot: BufSlot<'a>, dirty_bufs: &IdSet) -> Option<&'a [u8]> {
        match slot {
            BufSlot::None => None,
            BufSlot::Bytes(b) => Some(b),
            BufSlot::Buf(id, off) => self.host_buf_bytes(id, off, dirty_bufs),
        }
    }

    fn elision_buf_bytes(&self, id: u64, off: u64, dirty_bufs: &IdSet) -> Option<&[u8]> {
        if self.pending_gpu_written_bufs.contains(&id) {
            return None;
        }
        self.host_buf_bytes(id, off, dirty_bufs)
    }

    fn elision_slot_bytes<'a>(&'a self, slot: BufSlot<'a>, dirty_bufs: &IdSet) -> Option<&'a [u8]> {
        match slot {
            BufSlot::None => None,
            BufSlot::Bytes(b) => Some(b),
            BufSlot::Buf(id, off) => self.elision_buf_bytes(id, off, dirty_bufs),
        }
    }

    /// Inv 155/156 Patch C1: inspects scratch-only (`StoreAction::DontCare`, no resolve) depth and
    /// stencil attachments independently before opening a render pass. When no draw uses depth or
    /// stencil test/write:
    /// - strips the attachment if no bound RPS declares that attachment format (100% Vulkan legal),
    /// - or downgrades `LoadAction::Clear -> DontCare` when any bound RPS declares the format,
    ///   eliminating unused clear bandwidth without violating Vulkan attachment format rules.
    /// Returns `(depth_used, stencil_used)` conservatively.
    fn optimize_scratch_depth_stencil(
        &self,
        pass: &mut RenderPassDescriptor,
        cmds: &[(u32, &[u8])],
        pass_idx: usize,
        end_idx: usize,
    ) -> (bool, bool) {
        let has_depth = pass.depth_attachment.texture.is_some();
        let has_stencil = pass.stencil_attachment.texture.is_some();
        if !has_depth && !has_stencil {
            return (false, false);
        }
        let depth_scratch = has_depth
            && pass.depth_attachment.resolve_texture.is_none()
            && pass.depth_attachment.store_action == StoreAction::DontCare;
        let stencil_scratch = has_stencil
            && pass.stencil_attachment.resolve_texture.is_none()
            && pass.stencil_attachment.store_action == StoreAction::DontCare;
        if !depth_scratch && !stencil_scratch {
            return (has_depth, has_stencil);
        }
        let mut cur_dss: u64 = 0;
        let mut cur_rps: u64 = 0;
        let mut any_dss_depth = !depth_scratch && has_depth;
        let mut any_rps_depth = false;
        let mut any_dss_stencil = !stencil_scratch && has_stencil;
        let mut any_rps_stencil = false;
        for &(kind, body) in &cmds[pass_idx + 1..end_idx] {
            let mut c = Rd::new(body);
            match kind {
                C_RE_DSS => {
                    let id = c.u64();
                    if c.short {
                        return (has_depth, has_stencil);
                    }
                    cur_dss = id;
                }
                C_RE_PIPELINE => {
                    let id = c.u64();
                    if c.short {
                        any_rps_depth = true;
                        any_rps_stencil = true;
                    } else {
                        cur_rps = id;
                    }
                }
                C_RE_DRAW | C_RE_DRAW_INDEXED | C_RE_DRAW_INDIRECT | C_RE_DRAW_INDEXED_INDIRECT => {
                    if depth_scratch && cur_dss != 0 && self.dss_uses_depth.get(&cur_dss).copied().unwrap_or(true) {
                        any_dss_depth = true;
                    }
                    if depth_scratch && (cur_rps == 0 || self.rps_has_depth.get(&cur_rps).copied().unwrap_or(true)) {
                        any_rps_depth = true;
                    }
                    if stencil_scratch && cur_dss != 0 && self.dss_uses_stencil.get(&cur_dss).copied().unwrap_or(true) {
                        any_dss_stencil = true;
                    }
                    if stencil_scratch && (cur_rps == 0 || self.rps_has_stencil.get(&cur_rps).copied().unwrap_or(true)) {
                        any_rps_stencil = true;
                    }
                    if (!depth_scratch || any_dss_depth) && (!stencil_scratch || any_dss_stencil) {
                        return (has_depth && any_dss_depth, has_stencil && any_dss_stencil);
                    }
                }
                C_RE_BUFFER
                | C_RE_BUFFER_OFFSET
                | C_RE_BYTES
                | C_RE_TEXTURE
                | C_RE_SAMPLER
                | C_RE_VIEWPORT
                | C_RE_VIEWPORTS
                | C_RE_SCISSOR
                | C_RE_SCISSORS
                | C_RE_CULL
                | C_RE_WINDING
                | C_RE_FILL
                | C_RE_DEPTH_CLIP
                | C_RE_DEPTH_BIAS
                | C_RE_STENCIL_REF
                | C_RE_BLEND_COLOR
                | C_RE_USE => {}
                _ => return (has_depth, has_stencil),
            }
        }
        if depth_scratch && !any_dss_depth {
            if !any_rps_depth {
                pass.depth_attachment = Default::default();
                self.scratch_stencils_stripped
                    .set(self.scratch_stencils_stripped.get() + 1);
            } else if pass.depth_attachment.load_action == LoadAction::Clear {
                pass.depth_attachment.load_action = LoadAction::DontCare;
                self.scratch_stencil_clears_elided
                    .set(self.scratch_stencil_clears_elided.get() + 1);
            }
        }
        if stencil_scratch && !any_dss_stencil {
            if !any_rps_stencil {
                pass.stencil_attachment = Default::default();
                self.scratch_stencils_stripped
                    .set(self.scratch_stencils_stripped.get() + 1);
            } else if pass.stencil_attachment.load_action == LoadAction::Clear {
                pass.stencil_attachment.load_action = LoadAction::DontCare;
                self.scratch_stencil_clears_elided
                    .set(self.scratch_stencil_clears_elided.get() + 1);
            }
        }
        (has_depth && any_dss_depth, has_stencil && any_dss_stencil)
    }

    /// Inv 155 Patch C2: snapshots a freshly rendered external single-color framebuffer into a
    /// connection-private `TexPrivate` shadow texture (2-entry LRU per connection, scoped to one
    /// queue) so subsequent identical passes on any swapchain drawable can copy instead of shading.
    fn capture_pass_shadow(
        &mut self,
        cb: &CommandBuffer,
        dst_id: u64,
        key: PassShadowKey,
        alpha_state: TexAlphaState,
    ) -> bool {
        let Ok(dst_tex) = self.tex(dst_id).cloned() else {
            return false;
        };
        let td = *dst_tex.descriptor();
        let reuse_pos = self
            .pass_content_shadows
            .iter()
            .rposition(|s| {
                s.key.queue == key.queue
                    && s.key.width == key.width
                    && s.key.height == key.height
                    && s.key.format_raw == key.format_raw
            })
            .filter(|_| self.pass_content_shadows.len() >= MAX_PASS_SHADOW_SLOTS);
        let (tex, index_guard) = if let Some(pos) = reuse_pos {
            let old = self.pass_content_shadows.remove(pos);
            (old.tex, old._index)
        } else {
            if self.pass_content_shadows.len() >= MAX_PASS_SHADOW_SLOTS {
                self.pass_content_shadows.pop();
            }
            let mut sd = td;
            sd.texture_type = TextureType::Type2D;
            sd.depth = 1;
            sd.mipmap_level_count = 1;
            sd.sample_count = 1;
            sd.array_length = 1;
            sd.storage_mode = StorageMode::Private;
            sd.usage = TextureUsage::RENDER_TARGET;
            sd.swizzle = TextureSwizzleChannels::DEFAULT;
            let idx = if texture_reached(sd.pixel_format, sd.usage) {
                match take_index(IndexClass::Texture) {
                    Ok(i) => Some(i),
                    Err(_) => return false,
                }
            } else {
                None
            };
            let tex = match self.device.new_texture(&sd, idx) {
                Ok(t) => t,
                Err(_) => {
                    if let Some(i) = idx {
                        release_unused_index(IndexClass::Texture, i);
                    }
                    return false;
                }
            };
            (tex, idx.map(|i| Arc::new(HeldIndex(IndexClass::Texture, i))))
        };
        let Ok(mut be) = cb.blit_command_encoder() else {
            return false;
        };
        let copy_res = be.copy_from_texture(
            &dst_tex,
            place(0, 0, [0; 3]),
            [key.width, key.height, 1],
            &tex,
            place(0, 0, [0; 3]),
        );
        be.end_encoding();
        if copy_res.is_ok() {
            self.pass_content_shadows.insert(
                0,
                PassContentShadow {
                    key,
                    alpha_state,
                    tex,
                    _index: index_guard,
                },
            );
            true
        } else {
            false
        }
    }

    /// Computes a deterministic 128-bit digest of a pure single-color render pass (`LoadAction::Clear`
    /// or `DontCare`, `StoreAction::Store`, optional scratch-only `Stencil8` with `StoreAction::DontCare`)
    /// when every read input (buffers, vertex inputs, samplers, and non-external private textures) is
    /// provably captured. Returns:
    /// - `SameTarget` for private/shared non-external targets (zero-copy pass elision), or
    /// - `ShadowCopy` for large (`>= 64x64`) external `CAMetalLayer` drawables (private-shadow copy).
    /// Returns `None` conservatively if any resource, command, or size limit cannot be proven pure.
    fn compute_subpass_elision_digest(
        &self,
        queue: u64,
        pass: &RenderPassDescriptor,
        ap: &ActivePass,
        cmds: &[(u32, &[u8])],
        pass_idx: usize,
        end_idx: usize,
        dirty_bufs: &IdSet,
        depth_used_by_draws: bool,
        stencil_used_by_draws: bool,
    ) -> Option<SubpassElisionPlan> {
        const MAX_HASH_BYTES: usize = 64 * 1024;
        let tg = self.tex_gen_state.borrow();
        let dst_root = if ap.color0_id != 0 { tg.root_of(ap.color0_id) } else { 0 };
        let is_external = dst_root != 0 && tg.external.contains(&dst_root);
        let track_rej = is_external && ap.pass_w >= MIN_PASS_SHADOW_DIM && ap.pass_h >= MIN_PASS_SHADOW_DIM;
        let rej = |bucket: usize| -> Option<SubpassElisionPlan> {
            if track_rej {
                self.elision_rej[bucket].set(self.elision_rej[bucket].get() + 1);
            }
            None
        };
        let att0 = &pass.color_attachments[0];
        let has_scratch_depth = pass.depth_attachment.texture.is_some();
        if has_scratch_depth {
            let da = &pass.depth_attachment;
            let load_ok = da.load_action == LoadAction::Clear
                || (!depth_used_by_draws && da.load_action == LoadAction::DontCare);
            if da.resolve_texture.is_some() || da.store_action != StoreAction::DontCare || !load_ok {
                return rej(1);
            }
        }
        let has_scratch_stencil = pass.stencil_attachment.texture.is_some();
        if has_scratch_stencil {
            let sa = &pass.stencil_attachment;
            let load_ok = sa.load_action == LoadAction::Clear
                || (!stencil_used_by_draws && sa.load_action == LoadAction::DontCare);
            if sa.resolve_texture.is_some() || sa.store_action != StoreAction::DontCare || !load_ok {
                return rej(2);
            }
        }
        if !matches!(att0.load_action, LoadAction::Clear | LoadAction::DontCare) {
            return rej(0);
        }
        if att0.texture.is_none()
            || att0.resolve_texture.is_some()
            || att0.depth_plane != 0
            || !matches!(att0.store_action, StoreAction::Store)
            || pass.color_attachments[1..].iter().any(|a| a.texture.is_some())
            || pass.render_target_array_length > 1
            || pass.default_raster_sample_count > 1
            || ap.color0_id == 0
            || !ap.color0_writes
            || ap.all_written_attachments.len() != 1
            || ap.all_written_attachments[0] != ap.color0_id
        {
            return rej(7);
        }
        let mut h = Hash128::new();
        let shadow_meta = if !is_external {
            if !matches!(self.kinds.get(&dst_root), Some((Kind::TexPrivate | Kind::TexShared, _)))
                || tg.gen_of_root(dst_root) == 0
            {
                return None;
            }
            h.write_u64(0x5355_4250_4153_5331); // "SUBPASS1"
            h.write_u64(dst_root);
            h.write_u64(tg.view_gen(ap.color0_id));
            h.write_u64(((att0.level as u64) << 32) | (att0.slice as u64));
            None
        } else {
            if att0.level != 0 || att0.slice != 0 {
                return rej(7);
            }
            let Some(dst_tex) = att0.texture.as_ref() else {
                return rej(7);
            };
            let td = dst_tex.descriptor();
            if td.texture_type != TextureType::Type2D
                || td.sample_count != 1
                || td.swizzle != TextureSwizzleChannels::DEFAULT
                || ap.pass_w != td.width
                || ap.pass_h != td.height
                || ap.pass_w < MIN_PASS_SHADOW_DIM
                || ap.pass_h < MIN_PASS_SHADOW_DIM
                || tex_bytes(td) > MAX_PASS_SHADOW_BYTES
            {
                return rej(7);
            }
            let fmt_raw = td.pixel_format.as_raw();
            h.write_u64(0x5348_4144_4f57_3031); // "SHADOW01"
            h.write_u64(fmt_raw as u64);
            Some(fmt_raw)
        };
        h.write_u64(((ap.pass_w as u64) << 32) | (ap.pass_h as u64));
        if has_scratch_depth {
            let d_load = match pass.depth_attachment.load_action {
                LoadAction::Clear => 2u64,
                LoadAction::DontCare => 0u64,
                _ => return rej(1),
            };
            h.write_u64((1u64 << 48) | (d_load << 32));
            h.write_u64(pass.depth_attachment.clear_depth.to_bits());
        } else {
            h.write_u64(0);
        }
        h.write_u64(if has_scratch_stencil {
            let st_load = match pass.stencil_attachment.load_action {
                LoadAction::Clear => 2u64,
                LoadAction::DontCare => 0u64,
                _ => return rej(2),
            };
            (1u64 << 48) | (st_load << 32) | (pass.stencil_attachment.clear_stencil as u64)
        } else {
            0
        });
        match att0.load_action {
            LoadAction::Clear => {
                h.write_u64(2);
                h.write_u64(att0.clear_color.red.to_bits());
                h.write_u64(att0.clear_color.green.to_bits());
                h.write_u64(att0.clear_color.blue.to_bits());
                h.write_u64(att0.clear_color.alpha.to_bits());
            }
            LoadAction::DontCare => h.write_u64(0),
            _ => return None,
        }

        let mut cur_rps: u64 = 0;
        let mut draw_count: u32 = 0;
        let mut vert_bufs = [BufSlot::None; 16];
        let mut frag_bufs = [BufSlot::None; 16];
        let mut vert_texs = [0u64; 16];
        let mut frag_texs = [0u64; 16];
        let mut vert_samps = [(0u64, 0u32, 0u32, 0u32); 16];
        let mut frag_samps = [(0u64, 0u32, 0u32, 0u32); 16];
        let mut budget = MAX_HASH_BYTES;

        for &(kind, body) in &cmds[pass_idx + 1..end_idx] {
            let mut c = Rd::new(body);
            match kind {
                C_RE_PIPELINE => {
                    let id = c.u64();
                    if c.short {
                        return None;
                    }
                    let Some(info) = self.elision_pso.get(&id) else {
                        return rej(3);
                    };
                    cur_rps = id;
                    h.write_u64(kind as u64);
                    h.write_u64(info.pso_gen);
                }
                C_RE_BUFFER => {
                    let (b, off, stage, index) = (c.u64(), c.u64(), c.u32(), c.u32());
                    if c.short || stage >= 2 || index >= 16 {
                        return None;
                    }
                    let slot = if b == 0 { BufSlot::None } else { BufSlot::Buf(b, off) };
                    if stage == 0 {
                        vert_bufs[index as usize] = slot;
                    } else {
                        frag_bufs[index as usize] = slot;
                    }
                }
                C_RE_BUFFER_OFFSET => {
                    let (off, stage, index) = (c.u64(), c.u32(), c.u32());
                    if c.short || stage >= 2 || index >= 16 {
                        return None;
                    }
                    let arr = if stage == 0 { &mut vert_bufs } else { &mut frag_bufs };
                    match &mut arr[index as usize] {
                        BufSlot::Buf(_, o) => *o = off,
                        _ => return None,
                    }
                }
                C_RE_BYTES => {
                    let (stage, index, len, _) = (c.u32(), c.u32(), c.u32(), c.u32());
                    let bytes = c.bytes(len as usize);
                    if c.short || stage >= 2 || index >= 16 {
                        return None;
                    }
                    if stage == 0 {
                        vert_bufs[index as usize] = BufSlot::Bytes(bytes);
                    } else {
                        frag_bufs[index as usize] = BufSlot::Bytes(bytes);
                    }
                }
                C_RE_TEXTURE => {
                    let (tid, stage, index) = (c.u64(), c.u32(), c.u32());
                    if c.short || stage >= 2 || index >= 16 {
                        return None;
                    }
                    if stage == 0 {
                        vert_texs[index as usize] = tid;
                    } else {
                        frag_texs[index as usize] = tid;
                    }
                }
                C_RE_SAMPLER => {
                    let (sid, stage, index, has_lod, lmin, lmax) =
                        (c.u64(), c.u32(), c.u32(), c.u32(), c.f32(), c.f32());
                    if c.short || stage >= 2 || index >= 16 {
                        return None;
                    }
                    let entry = (sid, has_lod, lmin.to_bits(), lmax.to_bits());
                    if stage == 0 {
                        vert_samps[index as usize] = entry;
                    } else {
                        frag_samps[index as usize] = entry;
                    }
                }
                C_RE_VIEWPORT
                | C_RE_VIEWPORTS
                | C_RE_SCISSOR
                | C_RE_SCISSORS
                | C_RE_CULL
                | C_RE_WINDING
                | C_RE_FILL
                | C_RE_DEPTH_CLIP
                | C_RE_DEPTH_BIAS
                | C_RE_STENCIL_REF
                | C_RE_BLEND_COLOR => {
                    h.write_u64(kind as u64);
                    h.write_bytes(body);
                }
                C_RE_DSS => {
                    let id = c.u64();
                    if c.short {
                        return None;
                    }
                    let g = if id == 0 {
                        0
                    } else {
                        let g = tg.obj_gen(id);
                        if g == 0 {
                            return None;
                        }
                        g
                    };
                    h.write_u64(kind as u64);
                    h.write_u64(g);
                }
                C_RE_USE => {
                    let (_res, raw_usage, _is_tex) = (c.u64(), c.u32(), c.u32());
                    if c.short || (raw_usage & 2) != 0 {
                        return None;
                    }
                }
                C_RE_DRAW | C_RE_DRAW_INDEXED => {
                    draw_count = draw_count.saturating_add(1);
                    let Some(info) = self.elision_pso.get(&cur_rps) else {
                        return rej(3);
                    };
                    h.write_u64(kind as u64);
                    h.write_u64(info.pso_gen);
                    let (max_v, inst, base_inst): (u32, u32, u32) = if kind == C_RE_DRAW {
                        let (p, start, count, inst, base_inst) =
                            (c.u32(), c.u32(), c.u32(), c.u32(), c.u32());
                        if c.short {
                            return None;
                        }
                        h.write_u64(((p as u64) << 32) | (start as u64));
                        h.write_u64(((count as u64) << 32) | (inst as u64));
                        h.write_u64(base_inst as u64);
                        (start.checked_add(count)?, inst, base_inst)
                    } else {
                        let (p, count, it_raw, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                        let (ib, off, base_vertex, base_inst) =
                            (c.u64(), c.u64(), c.i32(), c.u32());
                        if c.short || base_vertex < 0 {
                            return None;
                        }
                        let it = IndexType::try_from(it_raw).ok()?;
                        let idx_stride = match it {
                            IndexType::UInt16 => 2usize,
                            IndexType::UInt32 => 4usize,
                        };
                        let ib_len = (count as usize).checked_mul(idx_stride)?;
                        if ib_len > budget {
                            return rej(4);
                        }
                        let Some(ib_all) = self.elision_buf_bytes(ib, off, dirty_bufs) else {
                            return rej(6);
                        };
                        let ib_slice = ib_all.get(..ib_len)?;
                        budget -= ib_len;
                        h.write_u64(((p as u64) << 32) | (count as u64));
                        h.write_u64(((it_raw as u64) << 32) | (inst as u64));
                        h.write_u64(((base_vertex as u32 as u64) << 32) | (base_inst as u64));
                        h.write_bytes(ib_slice);
                        let mut max_idx = 0u32;
                        if count > 0 {
                            match it {
                                IndexType::UInt16 => {
                                    for ch in ib_slice.chunks_exact(2) {
                                        let v = u16::from_le_bytes([ch[0], ch[1]]) as u32;
                                        if v > max_idx {
                                            max_idx = v;
                                        }
                                    }
                                }
                                IndexType::UInt32 => {
                                    for ch in ib_slice.chunks_exact(4) {
                                        let v = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                                        if v > max_idx {
                                            max_idx = v;
                                        }
                                    }
                                }
                            }
                            let mv = max_idx.checked_add(1)?.checked_add(base_vertex as u32)?;
                            (mv, inst, base_inst)
                        } else {
                            (0, inst, base_inst)
                        }
                    };

                    for vi in &info.vertex_inputs {
                        let Some(bytes) = self.elision_slot_bytes(vert_bufs[vi.index as usize], dirty_bufs) else {
                            return rej(6);
                        };
                        let n_elems: usize = match vi.step_function {
                            VertexStepFunction::PerVertex => max_v as usize,
                            VertexStepFunction::Constant => 1,
                            VertexStepFunction::PerInstance => {
                                let total = (base_inst as u64).checked_add(inst as u64)?;
                                usize::try_from(total.div_ceil(vi.step_rate as u64)).ok()?
                            }
                            _ => return rej(7),
                        };
                        let n_bytes = n_elems.checked_mul(vi.stride as usize)?;
                        if n_bytes > budget {
                            return rej(4);
                        }
                        let slice = bytes.get(..n_bytes)?;
                        budget -= n_bytes;
                        h.write_u64(0x100 | (vi.index as u64));
                        h.write_bytes(slice);
                    }

                    for (stage_tag, bufs, slots) in [
                        (0x200u64, &vert_bufs, &info.vert_bufs),
                        (0x300u64, &frag_bufs, &info.frag_bufs),
                    ] {
                        for bs in slots {
                            let Some(bytes) = self.elision_slot_bytes(bufs[bs.index as usize], dirty_bufs) else {
                                return rej(6);
                            };
                            let start = bs.start as usize;
                            let slice = match bs.len {
                                Some(len) => {
                                    let end = start.checked_add(len as usize)?;
                                    bytes.get(start..end)?
                                }
                                None => bytes.get(start..)?,
                            };
                            if slice.len() > budget {
                                return rej(4);
                            }
                            budget -= slice.len();
                            h.write_u64(stage_tag | (bs.index as u64));
                            h.write_bytes(slice);
                        }
                    }

                    for (stage_tag, texs, slots) in [
                        (0x400u64, &vert_texs, &info.vert_texs),
                        (0x500u64, &frag_texs, &info.frag_texs),
                    ] {
                        for &idx in slots {
                            let tid = texs[idx as usize];
                            h.write_u64(stage_tag | (idx as u64));
                            if tid == 0 {
                                h.write_u64(0);
                                h.write_u64(0);
                                h.write_u64(0);
                            } else {
                                let root = tg.root_of(tid);
                                if tg.external.contains(&root) {
                                    return rej(5);
                                }
                                let g = tg.gen_of_root(root);
                                if g == 0 {
                                    return None;
                                }
                                h.write_u64(root);
                                h.write_u64(g);
                                h.write_u64(tg.view_gen(tid));
                            }
                        }
                    }

                    for (stage_tag, samps, slots) in [
                        (0x600u64, &vert_samps, &info.vert_samps),
                        (0x700u64, &frag_samps, &info.frag_samps),
                    ] {
                        for &idx in slots {
                            let (sid, has_lod, lmin_bits, lmax_bits) = samps[idx as usize];
                            h.write_u64(stage_tag | (idx as u64));
                            let sg = if sid == 0 {
                                0
                            } else {
                                let g = tg.obj_gen(sid);
                                if g == 0 {
                                    return None;
                                }
                                g
                            };
                            h.write_u64(sg);
                            h.write_u64(((has_lod as u64) << 32) | (lmin_bits as u64));
                            h.write_u64(lmax_bits as u64);
                        }
                    }
                }
                _ => return rej(7),
            }
        }
        let digest = h.finish();
        if let Some(format_raw) = shadow_meta {
            if att0.load_action == LoadAction::DontCare && draw_count == 0 {
                return None;
            }
            Some(SubpassElisionPlan::ShadowCopy {
                key: PassShadowKey {
                    queue,
                    digest,
                    width: ap.pass_w,
                    height: ap.pass_h,
                    format_raw,
                },
                dst_id: ap.color0_id,
            })
        } else {
            Some(SubpassElisionPlan::SameTarget {
                cache_key: (dst_root, att0.level, att0.slice),
                digest,
            })
        }
    }

    fn is_quad_fast_pass(&self, pass: &RenderPassDescriptor, ap: &ActivePass) -> bool {
        let Some(dst) = pass.color_attachments[0].texture.as_ref() else {
            return false;
        };
        if ap.color0_id == 0
            || !ap.color0_writes
            || pass.color_attachments[0].resolve_texture.is_some()
            || pass.color_attachments[0].level != 0
            || pass.color_attachments[0].slice != 0
            || pass.color_attachments[0].depth_plane != 0
            || !matches!(
                pass.color_attachments[0].store_action,
                StoreAction::Store | StoreAction::Unknown
            )
            || pass.color_attachments[1..].iter().any(|a| a.texture.is_some())
            || pass.depth_attachment.texture.is_some()
            || pass.stencil_attachment.texture.is_some()
            || pass.render_target_array_length > 1
            || pass.default_raster_sample_count > 1
        {
            return false;
        }
        let td = dst.descriptor();
        td.texture_type == TextureType::Type2D
            && td.sample_count == 1
            && td.swizzle == TextureSwizzleChannels::DEFAULT
            && is_linear_unorm8_rgba_or_bgra(td.pixel_format)
    }

    fn update_quad_state_only<'a>(&self, qstate: &mut PassQuadState<'a>, kind: u32, body: &'a [u8]) {
        let mut c = Rd::new(body);
        match kind {
            C_RE_PIPELINE => {
                let id = c.u64();
                qstate.rps_id = id;
                qstate.rps_failed = matches!(self.objs.get(&id), Some(Obj::RpsFailed));
            }
            C_RE_BUFFER => {
                let (b, off, stage, index) = (c.u64(), c.u64(), c.u32(), c.u32());
                let slot = if b == 0 { BufSlot::None } else { BufSlot::Buf(b, off) };
                if stage == 0 && (index as usize) < qstate.s0_bufs.len() {
                    qstate.s0_bufs[index as usize] = slot;
                } else if stage == 1 && index == 1 {
                    qstate.s1_buf1 = slot;
                } else if stage == 1 && index == 2 {
                    qstate.s1_buf2 = slot;
                }
            }
            C_RE_BUFFER_OFFSET => {
                let (off, stage, index) = (c.u64(), c.u32(), c.u32());
                if stage == 0 && (index as usize) < qstate.s0_bufs.len() {
                    if let BufSlot::Buf(b, _) = qstate.s0_bufs[index as usize] {
                        qstate.s0_bufs[index as usize] = BufSlot::Buf(b, off);
                    }
                } else if stage == 1 && index == 1 {
                    if let BufSlot::Buf(b, _) = qstate.s1_buf1 {
                        qstate.s1_buf1 = BufSlot::Buf(b, off);
                    }
                } else if stage == 1 && index == 2 {
                    if let BufSlot::Buf(b, _) = qstate.s1_buf2 {
                        qstate.s1_buf2 = BufSlot::Buf(b, off);
                    }
                }
            }
            C_RE_BYTES => {
                let (stage, index, len, _) = (c.u32(), c.u32(), c.u32(), c.u32());
                let bytes = c.bytes(len as usize);
                if stage == 0 && (index as usize) < qstate.s0_bufs.len() {
                    qstate.s0_bufs[index as usize] = BufSlot::Bytes(bytes);
                } else if stage == 1 && index == 1 {
                    qstate.s1_buf1 = BufSlot::Bytes(bytes);
                } else if stage == 1 && index == 2 {
                    qstate.s1_buf2 = BufSlot::Bytes(bytes);
                }
            }
            C_RE_TEXTURE => {
                let (tid, stage, index) = (c.u64(), c.u32(), c.u32());
                if stage == 1 && index == 3 {
                    qstate.s1_tex3 = tid;
                }
            }
            C_RE_VIEWPORT => {
                qstate.viewport = Some(viewport(&mut c));
                qstate.multi_viewport = false;
            }
            C_RE_VIEWPORTS => {
                let n = c.u32() as usize;
                c.u32();
                if n == 1 {
                    qstate.viewport = Some(viewport(&mut c));
                    qstate.multi_viewport = false;
                } else {
                    qstate.viewport = None;
                    qstate.multi_viewport = true;
                }
            }
            C_RE_SCISSOR => {
                let (sx, sy, sw, sh) = (c.u64(), c.u64(), c.u64(), c.u64());
                qstate.multi_scissor = false;
                qstate.scissor = Some((
                    u32::try_from(sx).unwrap_or(u32::MAX),
                    u32::try_from(sy).unwrap_or(u32::MAX),
                    u32::try_from(sx.saturating_add(sw)).unwrap_or(u32::MAX),
                    u32::try_from(sy.saturating_add(sh)).unwrap_or(u32::MAX),
                ));
            }
            C_RE_SCISSORS => {
                let n = c.u32() as usize;
                c.u32();
                if n == 1 {
                    let (sx, sy, sw, sh) = (c.u64(), c.u64(), c.u64(), c.u64());
                    qstate.multi_scissor = false;
                    qstate.scissor = Some((
                        u32::try_from(sx).unwrap_or(u32::MAX),
                        u32::try_from(sy).unwrap_or(u32::MAX),
                        u32::try_from(sx.saturating_add(sw)).unwrap_or(u32::MAX),
                        u32::try_from(sy.saturating_add(sh)).unwrap_or(u32::MAX),
                    ));
                } else {
                    qstate.multi_scissor = true;
                    qstate.scissor = None;
                }
            }
            C_RE_CULL => qstate.cull = c.u32(),
            C_RE_FILL => qstate.fill = c.u32(),
            C_RE_DSS => qstate.dss = c.u64(),
            _ => {}
        }
    }

    fn update_quad_state<'a>(
        &self,
        qstate: &mut PassQuadState<'a>,
        active_pass: &mut ActivePass,
        kind: u32,
        body: &'a [u8],
    ) {
        self.update_quad_state_only(qstate, kind, body);
        match kind {
            C_RE_PIPELINE => active_pass.cur_rps = qstate.rps_id,
            C_RE_SCISSOR | C_RE_SCISSORS => {
                active_pass.scissor = qstate.scissor;
                active_pass.multi_scissor = qstate.multi_scissor;
            }
            _ => {}
        }
    }

    /// Scans `cmds[start_k..end_idx]` for a `Load+Store` render pass and returns a conservative
    /// `[x, y, width, height]` Vulkan `renderArea` strictly smaller than `pass_w x pass_h` iff
    /// every draw in the range can be bounded by an explicit single scissor and/or verified
    /// QuartzCore `Vfx`/`VfxU10` vertex geometry.
    #[allow(clippy::too_many_arguments)]
    fn compute_load_render_area<'a>(
        &self,
        qstate: &PassQuadState<'a>,
        cmds: &[(u32, &'a [u8])],
        start_k: usize,
        end_idx: usize,
        pass_w: u32,
        pass_h: u32,
        dirty_bufs: &IdSet,
    ) -> Option<[u32; 4]> {
        if pass_w == 0 || pass_h == 0 {
            return None;
        }
        let mut sim = *qstate;
        let mut union: Option<(u32, u32, u32, u32)> = None;
        for &(kind, body) in &cmds[start_k..end_idx] {
            if !is_draw_cmd(kind) {
                self.update_quad_state_only(&mut sim, kind, body);
                continue;
            }
            if sim.rps_failed {
                continue;
            }
            let scissor_bound = if !sim.multi_scissor {
                sim.scissor.map(|(sx0, sy0, sx1, sy1)| {
                    (sx0.min(pass_w), sy0.min(pass_h), sx1.min(pass_w), sy1.min(pass_h))
                })
            } else {
                None
            };
            let vfx_bound = (|| -> Option<(u32, u32, u32, u32)> {
                let meta = self.rps_meta.get(&sim.rps_id)?;
                if !meta.vfx_pos_stride48 || sim.multi_viewport || sim.multi_scissor || sim.fill != 0 {
                    return None;
                }
                let vp = sim.viewport.unwrap_or(Viewport {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    width: pass_w as f64,
                    height: pass_h as f64,
                    znear: 0.0,
                    zfar: 1.0,
                });
                let vb = self.slot_bytes(sim.s0_bufs[1], dirty_bufs)?;
                let mat = self.slot_bytes(sim.s0_bufs[2], dirty_bufs)?;
                match kind {
                    C_RE_DRAW_INDEXED => {
                        let mut c = Rd::new(body);
                        let (p, count, it, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                        let (ib, off, base_vertex, base_inst) = (c.u64(), c.u64(), c.i32(), c.u32());
                        if c.short || inst != 1 || base_vertex != 0 || base_inst != 0 {
                            return None;
                        }
                        if !matches!(
                            PrimitiveType::try_from(p).ok()?,
                            PrimitiveType::Triangle | PrimitiveType::TriangleStrip
                        ) {
                            return None;
                        }
                        let it = IndexType::try_from(it).ok()?;
                        let ib_bytes = self.host_buf_bytes(ib, off, dirty_bufs)?;
                        decode_vfx_draw_dst_rect(
                            vb,
                            Some((ib_bytes, it)),
                            0,
                            count,
                            mat,
                            vp,
                            sim.scissor,
                            pass_w,
                            pass_h,
                        )
                    }
                    C_RE_DRAW => {
                        let mut c = Rd::new(body);
                        let (p, start, count, inst, base_inst) =
                            (c.u32(), c.u32(), c.u32(), c.u32(), c.u32());
                        if c.short || inst != 1 || base_inst != 0 {
                            return None;
                        }
                        if !matches!(
                            PrimitiveType::try_from(p).ok()?,
                            PrimitiveType::Triangle | PrimitiveType::TriangleStrip
                        ) {
                            return None;
                        }
                        decode_vfx_draw_dst_rect(
                            vb, None, start, count, mat, vp, sim.scissor, pass_w, pass_h,
                        )
                    }
                    _ => None,
                }
            })();
            let draw_rect = match (vfx_bound, scissor_bound) {
                (Some((vx0, vy0, vx1, vy1)), Some((sx0, sy0, sx1, sy1))) => {
                    (vx0.max(sx0), vy0.max(sy0), vx1.min(sx1), vy1.min(sy1))
                }
                (Some(r), None) | (None, Some(r)) => r,
                (None, None) => return None,
            };
            if draw_rect.0 < draw_rect.2 && draw_rect.1 < draw_rect.3 {
                union = Some(match union {
                    Some((ux0, uy0, ux1, uy1)) => (
                        ux0.min(draw_rect.0),
                        uy0.min(draw_rect.1),
                        ux1.max(draw_rect.2),
                        uy1.max(draw_rect.3),
                    ),
                    None => draw_rect,
                });
            }
        }
        let (x0, y0, x1, y1) = union?;
        if x0 >= x1 || y0 >= y1 {
            return None;
        }
        let w = x1 - x0;
        let h = y1 - y0;
        let full_px = (pass_w as u64).saturating_mul(pass_h as u64);
        let scoped_px = (w as u64).saturating_mul(h as u64);
        if scoped_px >= full_px {
            return None;
        }
        Some([x0, y0, w, h])
    }

    fn try_decode_fullscreen_clear<'a>(
        &self,
        qstate: &PassQuadState<'a>,
        active_pass: &ActivePass,
        kind: u32,
        body: &[u8],
        dirty_bufs: &IdSet,
    ) -> Option<(ClearColor, Option<(u32, u64)>)> {
        let meta = self.rps_meta.get(&qstate.rps_id)?;
        if qstate.cull != 0
            || qstate.fill != 0
            || qstate.multi_viewport
            || active_pass.multi_scissor
        {
            return None;
        }
        let dst_desc = self.tex(active_pass.color0_id).ok()?.descriptor();
        if active_pass.pass_w != dst_desc.width || active_pass.pass_h != dst_desc.height {
            return None;
        }
        let vp = qstate.viewport.unwrap_or(Viewport {
            origin_x: 0.0,
            origin_y: 0.0,
            width: dst_desc.width as f64,
            height: dst_desc.height as f64,
            znear: 0.0,
            zfar: 1.0,
        });
        if let Some(skia_solid) = meta.skia_solid {
            let rt_bytes = self.slot_bytes(qstate.s0_bufs[0], dirty_bufs)?;
            let vb_bytes = self.slot_bytes(qstate.s0_bufs[skia_solid.vb_slot as usize], dirty_bufs)?;
            return match kind {
                C_RE_DRAW => {
                    let mut c = Rd::new(body);
                    let (p, start, count, inst, base_inst) =
                        (c.u32(), c.u32(), c.u32(), c.u32(), c.u32());
                    if c.short || inst != 1 || base_inst != 0 {
                        return None;
                    }
                    let prim = PrimitiveType::try_from(p).ok()?;
                    decode_skia_fullscreen_clear_quad(
                        rt_bytes,
                        vb_bytes,
                        None,
                        prim,
                        start,
                        count,
                        skia_solid,
                        meta.blend,
                        vp,
                        active_pass.scissor,
                        dst_desc.width,
                        dst_desc.height,
                    )
                    .map(|cc| (cc, None))
                }
                C_RE_DRAW_INDEXED => {
                    let mut c = Rd::new(body);
                    let (p, count, it, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                    let (ib, off, base_vertex, base_inst) = (c.u64(), c.u64(), c.i32(), c.u32());
                    if c.short || inst != 1 || base_inst != 0 {
                        return None;
                    }
                    let prim = PrimitiveType::try_from(p).ok()?;
                    let it = IndexType::try_from(it).ok()?;
                    let ib_bytes = self.host_buf_bytes(ib, off, dirty_bufs)?;
                    // Inv 174 (J1): support both single-quad draws (4/6/18/24/30) and batched
                    // leading full-screen background quad #0 (`count = 6*N` non-AA or `30*N` AA).
                    let (probe_count, remainder) = if prim == PrimitiveType::Triangle
                        && body.len() >= 40
                        && skia_solid.cov_attr.is_none()
                        && count > 6
                        && count % 6 == 0
                    {
                        let step = match it {
                            IndexType::UInt16 => 2u64,
                            IndexType::UInt32 => 4u64,
                        };
                        (6u32, Some((count - 6, off.checked_add(6 * step)?)))
                    } else if prim == PrimitiveType::Triangle
                        && body.len() >= 40
                        && skia_solid.cov_attr.is_some()
                        && count > 30
                        && count % 30 == 0
                    {
                        let step = match it {
                            IndexType::UInt16 => 2u64,
                            IndexType::UInt32 => 4u64,
                        };
                        (30u32, Some((count - 30, off.checked_add(30 * step)?)))
                    } else {
                        (count, None)
                    };
                    decode_skia_fullscreen_clear_quad(
                        rt_bytes,
                        vb_bytes,
                        Some((ib_bytes, it, base_vertex)),
                        prim,
                        0,
                        probe_count,
                        skia_solid,
                        meta.blend,
                        vp,
                        active_pass.scissor,
                        dst_desc.width,
                        dst_desc.height,
                    )
                    .map(|cc| (cc, remainder))
                }
                _ => None,
            };
        }
        if kind != C_RE_DRAW_INDEXED
            || meta.quad_kind != QuadFastKind::VfxXc
            || meta.blend != RpsBlendKind::OpaqueOverwrite
        {
            return None;
        }
        let mut c = Rd::new(body);
        let (p, count, it, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
        let (ib, off, base_vertex, base_inst) = (c.u64(), c.u64(), c.i32(), c.u32());
        if c.short || count != 6 || inst != 1 || base_vertex != 0 || base_inst != 0 {
            return None;
        }
        if PrimitiveType::try_from(p).ok()? != PrimitiveType::Triangle {
            return None;
        }
        let it = IndexType::try_from(it).ok()?;
        let vb = self.slot_bytes(qstate.s0_bufs[1], dirty_bufs)?;
        let mat = self.slot_bytes(qstate.s0_bufs[2], dirty_bufs)?;
        let ib_bytes = self.host_buf_bytes(ib, off, dirty_bufs)?;
        let cc = decode_fullscreen_clear_quad(
            vb,
            ib_bytes,
            it,
            mat,
            vp,
            active_pass.scissor,
            dst_desc.width,
            dst_desc.height,
        )?;
        let alpha_is_one = cc.alpha.is_finite() && cc.alpha >= 1.0;
        if !self.check_quad_frag_uniforms(meta, qstate, alpha_is_one, dirty_bufs) {
            return None;
        }
        Some((cc, None))
    }

    /// Returns true iff `src_id` and `dst_id` are non-aliasing, host-mapped linear UNORM8
    /// `BrokerPlane` textures eligible for bit-exact CPU SIMD `PremulSrcOver`/copy blitting.
    fn pair_eligible_for_cpu_broker_blit(&self, src_id: u64, dst_id: u64) -> bool {
        if !self.is_cpu
            || !KNOBS.cpu_premul_blit
            || self.proxies.contains_key(&src_id)
            || self.proxies.contains_key(&dst_id)
            || self.proxy_views.contains_key(&src_id)
            || self.proxy_views.contains_key(&dst_id)
        {
            return false;
        }
        let (Some(sp), Some(dp)) = (self.broker_planes.get(&src_id), self.broker_planes.get(&dst_id)) else {
            return false;
        };
        if sp.key == dp.key
            || sp.has_in_flight_gpu_ops()
            || dp.has_in_flight_gpu_ops()
            || sp.buffer.contents().is_none()
            || dp.buffer.contents().is_none()
        {
            return false;
        }
        let (Ok(st), Ok(dt)) = (self.tex(src_id), self.tex(dst_id)) else {
            return false;
        };
        if !st.host_reads() || !dt.host_reads() {
            return false;
        }
        let sd = st.descriptor();
        let dd = dt.descriptor();
        sd.pixel_format == dd.pixel_format
            && cpu_premul_format_supported(sd.pixel_format)
            && sd.swizzle == TextureSwizzleChannels::DEFAULT
            && dd.swizzle == TextureSwizzleChannels::DEFAULT
            && sd.texture_type == TextureType::Type2D
            && dd.texture_type == TextureType::Type2D
            && sd.sample_count == 1
            && dd.sample_count == 1
    }

    /// Attempts to execute a decoded 1:1 `QuadBlitPlan` directly on host-mapped linear
    /// `BrokerPlane` memory (AVX2/scalar bit-exact `PremulSrcOver` and/or `memcpy`), returning
    /// `true` iff completed on CPU without opening any Vulkan render/blit encoder.
    fn try_execute_cpu_broker_blit(&self, dst_id: u64, plan: &QuadBlitPlan) -> bool {
        if plan.opaque_only_sample && plan.hole_dst.is_some() {
            return false;
        }
        if !self.pair_eligible_for_cpu_broker_blit(plan.src_id, dst_id) {
            return false;
        }
        let (Some(sp), Some(dp)) = (self.broker_planes.get(&plan.src_id), self.broker_planes.get(&dst_id)) else {
            return false;
        };
        let (Some(src_ptr), Some(dst_ptr)) = (sp.buffer.contents(), dp.buffer.contents()) else {
            return false;
        };
        let (sx, sy) = (plan.src_origin[0] as u64, plan.src_origin[1] as u64);
        let (dx, dy) = (plan.dst_origin[0] as u64, plan.dst_origin[1] as u64);
        let (w, h) = (plan.extent[0] as u64, plan.extent[1] as u64);
        if w == 0 || h == 0 {
            return false;
        }
        let src_ok = sx.checked_add(w).and_then(|v| v.checked_mul(4)).is_some_and(|b| b <= sp.pitch)
            && sy.checked_add(h).and_then(|r| r.checked_mul(sp.pitch)).is_some_and(|b| b <= sp.buffer.length());
        let dst_ok = dx.checked_add(w).and_then(|v| v.checked_mul(4)).is_some_and(|b| b <= dp.pitch)
            && dy.checked_add(h).and_then(|r| r.checked_mul(dp.pitch)).is_some_and(|b| b <= dp.buffer.length());
        if !src_ok || !dst_ok {
            return false;
        }
        // Hold cross-connection CPU-read on `sp` and exclusive CPU-write on `dp` across the SIMD
        // blit so sibling connections cannot submit concurrent GPU work or CPU blits on either plane.
        let Some(_src_guard) = sp.try_begin_cpu_read() else {
            return false;
        };
        let Some(_dst_guard) = dp.try_begin_cpu_write() else {
            return false;
        };
        let src_pitch = sp.pitch as usize;
        let dst_pitch = dp.pitch as usize;
        if plan.cpu_premul_only {
            // SAFETY: non-aliasing BrokerPlanes (sp.key != dp.key), bounds checked above, GPU idle.
            unsafe {
                linear_rect_blit(
                    dst_ptr.as_ptr(),
                    dst_pitch,
                    plan.dst_origin[0],
                    plan.dst_origin[1],
                    src_ptr.as_ptr(),
                    src_pitch,
                    plan.src_origin[0],
                    plan.src_origin[1],
                    plan.extent[0],
                    plan.extent[1],
                    true,
                );
            }
            self.cpu_premul_blits.set(self.cpu_premul_blits.get() + 1);
            return true;
        }
        if let Some((hx0, hy0, hx1, hy1)) = plan.hole_dst {
            let dx0 = plan.dst_origin[0];
            let dy0 = plan.dst_origin[1];
            let dx1 = dx0.saturating_add(plan.extent[0]);
            let dy1 = dy0.saturating_add(plan.extent[1]);
            let (strips, n_strips) = compute_opaque_strips((dx0, dy0, dx1, dy1), (hx0, hy0, hx1, hy1));
            // SAFETY: non-aliasing BrokerPlanes, strips & hole are strictly inside checked bounds, GPU idle.
            unsafe {
                for strip in strips.iter().take(n_strips).flatten() {
                    let &(sx_dst, sy_dst, ex_dst, ey_dst) = strip;
                    linear_rect_blit(
                        dst_ptr.as_ptr(),
                        dst_pitch,
                        sx_dst,
                        sy_dst,
                        src_ptr.as_ptr(),
                        src_pitch,
                        plan.src_origin[0] + (sx_dst - dx0),
                        plan.src_origin[1] + (sy_dst - dy0),
                        ex_dst - sx_dst,
                        ey_dst - sy_dst,
                        false,
                    );
                }
                linear_rect_blit(
                    dst_ptr.as_ptr(),
                    dst_pitch,
                    hx0,
                    hy0,
                    src_ptr.as_ptr(),
                    src_pitch,
                    plan.src_origin[0] + (hx0 - dx0),
                    plan.src_origin[1] + (hy0 - dy0),
                    hx1 - hx0,
                    hy1 - hy0,
                    true,
                );
            }
            self.cpu_premul_blits.set(self.cpu_premul_blits.get() + 1);
            return true;
        }
        // SAFETY: non-aliasing BrokerPlanes, bounds checked above, GPU idle.
        unsafe {
            linear_rect_blit(
                dst_ptr.as_ptr(),
                dst_pitch,
                plan.dst_origin[0],
                plan.dst_origin[1],
                src_ptr.as_ptr(),
                src_pitch,
                plan.src_origin[0],
                plan.src_origin[1],
                plan.extent[0],
                plan.extent[1],
                false,
            );
        }
        self.cpu_copy_blits.set(self.cpu_copy_blits.get() + 1);
        true
    }

    /// Inv 176 (`L2-A`): executes the 4 opaque strips `D \ H` of a `quad_hole_blit` directly on
    /// host-mapped linear `BrokerPlane` memory (`premul=false`), eliminating `vkCmdCopyImage` and
    /// both `blit_barriers` while leaving the tiny scoped Hole RenderPass (`renderArea = H`) on Vulkan.
    fn try_execute_cpu_broker_strips(
        &self,
        dst_id: u64,
        plan: &QuadBlitPlan,
        strips: &[Option<(u32, u32, u32, u32)>],
    ) -> bool {
        if !self.pair_eligible_for_cpu_broker_blit(plan.src_id, dst_id) {
            return false;
        }
        let (Some(sp), Some(dp)) = (self.broker_planes.get(&plan.src_id), self.broker_planes.get(&dst_id)) else {
            return false;
        };
        let (Some(src_ptr), Some(dst_ptr)) = (sp.buffer.contents(), dp.buffer.contents()) else {
            return false;
        };
        let (sx, sy) = (plan.src_origin[0] as u64, plan.src_origin[1] as u64);
        let (dx, dy) = (plan.dst_origin[0] as u64, plan.dst_origin[1] as u64);
        let (w, h) = (plan.extent[0] as u64, plan.extent[1] as u64);
        if w == 0 || h == 0 {
            return false;
        }
        let src_ok = sx.checked_add(w).and_then(|v| v.checked_mul(4)).is_some_and(|b| b <= sp.pitch)
            && sy.checked_add(h).and_then(|r| r.checked_mul(sp.pitch)).is_some_and(|b| b <= sp.buffer.length());
        let dst_ok = dx.checked_add(w).and_then(|v| v.checked_mul(4)).is_some_and(|b| b <= dp.pitch)
            && dy.checked_add(h).and_then(|r| r.checked_mul(dp.pitch)).is_some_and(|b| b <= dp.buffer.length());
        if !src_ok || !dst_ok {
            return false;
        }
        // Hold cross-connection CPU-read on `sp` and exclusive CPU-write on `dp` across the SIMD
        // strip copies so sibling connections cannot race GPU submits or concurrent CPU blits.
        let Some(_src_guard) = sp.try_begin_cpu_read() else {
            return false;
        };
        let Some(_dst_guard) = dp.try_begin_cpu_write() else {
            return false;
        };
        let src_pitch = sp.pitch as usize;
        let dst_pitch = dp.pitch as usize;
        let dx0 = plan.dst_origin[0];
        let dy0 = plan.dst_origin[1];
        // SAFETY: non-aliasing BrokerPlanes (sp.key != dp.key), bounds checked above, caller verified
        // no in-flight GPU CBs, no unsignaled waits, and neither src nor dst touched by earlier GPU work in this CB.
        unsafe {
            for &(sx_dst, sy_dst, ex_dst, ey_dst) in strips.iter().flatten() {
                linear_rect_blit(
                    dst_ptr.as_ptr(),
                    dst_pitch,
                    sx_dst,
                    sy_dst,
                    src_ptr.as_ptr(),
                    src_pitch,
                    plan.src_origin[0] + (sx_dst - dx0),
                    plan.src_origin[1] + (sy_dst - dy0),
                    ex_dst - sx_dst,
                    ey_dst - sy_dst,
                    false,
                );
            }
        }
        self.cpu_copy_blits.set(self.cpu_copy_blits.get() + 1);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn try_decode_1to1_blit<'a>(
        &self,
        qstate: &PassQuadState<'a>,
        active_pass: &ActivePass,
        body: &[u8],
        dirty_bufs: &IdSet,
        min_pixels: u64,
        dst_is_clear_zero: bool,
        allow_cpu_premul: bool,
    ) -> Option<QuadBlitPlan> {
        let meta = self.rps_meta.get(&qstate.rps_id)?;
        if meta.quad_kind != QuadFastKind::TimgXcIsrc
            || qstate.cull != 0
            || qstate.fill != 0
            || qstate.multi_viewport
            || active_pass.multi_scissor
        {
            return None;
        }
        let src_id = qstate.s1_tex3;
        let dst_id = active_pass.color0_id;
        if src_id == 0 || src_id == dst_id {
            return None;
        }
        let src_root = *self.proxy_views.get(&src_id).unwrap_or(&src_id);
        let dst_root = *self.proxy_views.get(&dst_id).unwrap_or(&dst_id);
        if src_root == dst_root {
            return None;
        }
        if let (Some(sp), Some(dp)) = (
            self.broker_planes.get(&src_id).or_else(|| self.broker_planes.get(&src_root)),
            self.broker_planes.get(&dst_id).or_else(|| self.broker_planes.get(&dst_root)),
        ) {
            if Arc::ptr_eq(sp, dp) {
                return None;
            }
        }
        if let (Some(sb), Some(db)) = (self.sync.backing_buf(src_id), self.sync.backing_buf(dst_id)) {
            if sb == db {
                return None;
            }
        }
        let src_alpha = self.tex_alpha_state(src_id);
        let mut cpu_premul_only = false;
        let blend_ok = if meta.opaque_only_sample {
            // `peel_opaque_repremul` is bit-exact identity ONLY for `src.a == 1.0` pixels
            // (`Opaque` or strictly outside an `OpaqueWithHole` hole `H`). Never bypass `NonOpaque`
            // (not even on `OpaqueOverwrite`, `dst_is_clear_zero`, or CPU premul).
            matches!(meta.blend, RpsBlendKind::OpaqueOverwrite | RpsBlendKind::PremulSrcOver)
                && matches!(src_alpha, TexAlphaState::Opaque | TexAlphaState::OpaqueWithHole(..))
        } else {
            match meta.blend {
                RpsBlendKind::OpaqueOverwrite => true,
                RpsBlendKind::PremulSrcOver => {
                    if dst_is_clear_zero || matches!(src_alpha, TexAlphaState::Opaque | TexAlphaState::OpaqueWithHole(..)) {
                        true
                    } else if allow_cpu_premul && self.pair_eligible_for_cpu_broker_blit(src_id, dst_id) {
                        cpu_premul_only = true;
                        true
                    } else {
                        false
                    }
                }
                RpsBlendKind::Other => false,
            }
        };
        if !blend_ok {
            static BLEND_SKIP_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if let Ok(st) = self.tex(src_id) {
                let sd = st.descriptor();
                if sd.width >= 400 && BLEND_SKIP_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    eprintln!(
                        "mtlvk: quad_fast blit skipped (blend_ok=false, conn{} src={src_id:#x} {}x{} alpha={src_alpha:?} blend={:?})",
                        self.conn, sd.width, sd.height, meta.blend
                    );
                }
            }
            return None;
        }
        let src_desc = self.tex(src_id).ok()?.descriptor();
        let dst_desc = self.tex(dst_id).ok()?.descriptor();
        if src_desc.texture_type != TextureType::Type2D
            || src_desc.sample_count != 1
            || src_desc.mipmap_level_count != 1
            || src_desc.swizzle != TextureSwizzleChannels::DEFAULT
            || src_desc.pixel_format != dst_desc.pixel_format
        {
            return None;
        }
        let mut c = Rd::new(body);
        let (p, count, it, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
        let (ib, off, base_vertex, base_inst) = (c.u64(), c.u64(), c.i32(), c.u32());
        if c.short || count != 6 || inst != 1 || base_vertex != 0 || base_inst != 0 {
            return None;
        }
        if PrimitiveType::try_from(p).ok()? != PrimitiveType::Triangle {
            return None;
        }
        let it = IndexType::try_from(it).ok()?;
        let vb = self.slot_bytes(qstate.s0_bufs[1], dirty_bufs)?;
        let mat = self.slot_bytes(qstate.s0_bufs[2], dirty_bufs)?;
        let uv_scale = self.slot_bytes(qstate.s0_bufs[3], dirty_bufs)?;
        let ib_bytes = self.host_buf_bytes(ib, off, dirty_bufs)?;
        let vp = qstate.viewport.unwrap_or(Viewport {
            origin_x: 0.0,
            origin_y: 0.0,
            width: active_pass.pass_w as f64,
            height: active_pass.pass_h as f64,
            znear: 0.0,
            zfar: 1.0,
        });
        let (src_origin, dst_origin, extent, full_pass) = decode_1to1_blit_quad(
            vb,
            ib_bytes,
            it,
            mat,
            uv_scale,
            meta.uv_matrix_is_float4,
            vp,
            active_pass.scissor,
            src_desc.width,
            src_desc.height,
            active_pass.pass_w,
            active_pass.pass_h,
            min_pixels,
        )?;
        // Map any `OpaqueWithHole` from src coords into dst coords:
        // - Always required when `meta.opaque_only_sample` (so any potentially non-opaque pixel in
        //   hole `H` executes the real Vulkan shader even on `dst_is_clear_zero` / `OpaqueOverwrite`).
        // - Otherwise only needed for `PremulSrcOver` when dst is not freshly cleared to zero.
        let hole_dst = match src_alpha {
            TexAlphaState::OpaqueWithHole(hx0, hy0, hx1, hy1)
                if meta.opaque_only_sample
                    || (!dst_is_clear_zero && meta.blend == RpsBlendKind::PremulSrcOver) =>
            {
                let rdx = src_origin[0] as i64 - dst_origin[0] as i64;
                let rdy = src_origin[1] as i64 - dst_origin[1] as i64;
                let dx0 = dst_origin[0] as i64;
                let dy0 = dst_origin[1] as i64;
                let dx1 = dx0 + extent[0] as i64;
                let dy1 = dy0 + extent[1] as i64;
                let dhx0 = (hx0 as i64 - rdx).clamp(dx0, dx1) as u32;
                let dhy0 = (hy0 as i64 - rdy).clamp(dy0, dy1) as u32;
                let dhx1 = (hx1 as i64 - rdx).clamp(dx0, dx1) as u32;
                let dhy1 = (hy1 as i64 - rdy).clamp(dy0, dy1) as u32;
                if dhx0 < dhx1 && dhy0 < dhy1 {
                    let total_px = (extent[0] as u64).saturating_mul(extent[1] as u64);
                    let hole_px = ((dhx1 - dhx0) as u64).saturating_mul((dhy1 - dhy0) as u64);
                    if total_px.saturating_sub(hole_px) < min_pixels {
                        return None;
                    }
                    Some((dhx0, dhy0, dhx1, dhy1))
                } else {
                    None
                }
            }
            _ => None,
        };
        // Every pixel copied by the fast path (all of `D` when `Opaque`, or `D \ H` when
        // `OpaqueWithHole` + hole-carved) has `src_alpha == 1.0`.
        // When `dst_is_clear_zero` bypasses `NonOpaque` or an un-holed `OpaqueWithHole`, pass
        // `alpha_is_one = false` so any `premultiply == 1` uniform is safely rejected.
        let copy_alpha_is_one = !cpu_premul_only
            && (matches!(src_alpha, TexAlphaState::Opaque)
                || (matches!(src_alpha, TexAlphaState::OpaqueWithHole(..))
                    && (meta.opaque_only_sample
                        || (!dst_is_clear_zero && meta.blend == RpsBlendKind::PremulSrcOver))));
        if !self.check_quad_frag_uniforms(meta, qstate, copy_alpha_is_one, dirty_bufs) {
            return None;
        }
        let is_full_target =
            full_pass && active_pass.pass_w == dst_desc.width && active_pass.pass_h == dst_desc.height;
        Some(QuadBlitPlan {
            src_id,
            src_origin,
            dst_origin,
            extent,
            is_full_target,
            src_alpha,
            hole_dst,
            cpu_premul_only,
            opaque_only_sample: meta.opaque_only_sample,
            preserves_prior_opaque: meta.blend == RpsBlendKind::PremulSrcOver,
        })
    }

    /// Pure read-only check: returns `Ok(())` iff a raw `C_RENDER_PASS` payload is a single-color
    /// `LoadAction::Load` pass targeting the exact same `color0_id`, effective dimensions
    /// (`target_pass_w` x `target_pass_h` on a `target_tex_w` x `target_tex_h` texture), mip 0 /
    /// slice 0 / plane 0, with `Store`/`Unknown` store action, no resolve, no secondary colors,
    /// and no depth/stencil attachments. On mismatch returns `Err(bucket)`:
    /// `0=diff_tex`, `1=non_load`, `2=depth_or_stencil`, `3=other`.
    fn peek_coalescible_load_pass(
        body: &[u8],
        target_color0: u64,
        target_pass_w: u32,
        target_pass_h: u32,
        target_tex_w: u32,
        target_tex_h: u32,
    ) -> Result<(), usize> {
        if target_color0 == 0 {
            return Err(3);
        }
        let mut c = Rd::new(body);
        let Ok(colors) = decode_color_atts(&mut c, |rd| Ok(read_att(rd))) else {
            return Err(3);
        };
        let depth = read_att(&mut c);
        let stencil = read_att(&mut c);
        let (w, h, layers, samples) = (c.u64(), c.u64(), c.u64(), c.u64());
        if c.short {
            return Err(3);
        }
        let Some(att0) = colors[0].as_ref() else {
            return Err(0);
        };
        if att0.tex != target_color0 {
            return Err(0);
        }
        if att0.load != 1 {
            return Err(1);
        }
        if depth.tex != 0 || stencil.tex != 0 {
            return Err(2);
        }
        let eff_w = if w > 0 { (w as u32).min(target_tex_w) } else { target_tex_w };
        let eff_h = if h > 0 { (h as u32).min(target_tex_h) } else { target_tex_h };
        if !matches!(att0.store, 1 | 4) // Store | Unknown (matches is_quad_fast_pass)
            || att0.level != 0
            || att0.slice != 0
            || att0.plane != 0
            || att0.resolve_tex != 0
            || eff_w != target_pass_w
            || eff_h != target_pass_h
            || layers > 1
            || samples > 1
            || !colors[1..].iter().all(|slot| slot.as_ref().is_none_or(|a| a.tex == 0))
        {
            return Err(3);
        }
        Ok(())
    }

    /// Read-only check: returns `Some(color0_tex)` iff raw `C_RENDER_PASS` targets a Private
    /// (non-proxy) texture other than `target_color0` so speculative `self.pass()` has zero
    /// `mark_rect` side effects when probing unchanged-subpass elision or offscreen hoisting (`E3-C` v2).
    fn peek_private_offscreen_color0(&self, body: &[u8], target_color0: u64) -> Option<u64> {
        let mut c = Rd::new(body);
        let Ok(colors) = decode_color_atts(&mut c, |rd| Ok(read_att(rd))) else {
            return None;
        };
        let Some(att0) = colors[0].as_ref() else {
            return None;
        };
        if att0.tex == 0 || att0.tex == target_color0 || att0.resolve_tex != 0 {
            return None;
        }
        if !colors[1..].iter().all(|slot| slot.as_ref().is_none_or(|a| a.tex == 0)) {
            return None;
        }
        let root = *self.proxy_views.get(&att0.tex).unwrap_or(&att0.tex);
        (!self.proxies.contains_key(&root)).then_some(att0.tex)
    }

    /// Collects the root texture IDs of all `C_RE_TEXTURE` and texture `C_RE_USE` commands in
    /// `cmds[start + 1..end]` (used by `E3-C` to prevent WAR hazards when hoisting offscreen passes).
    fn collect_pass_read_roots(&self, cmds: &[(u32, &[u8])], start: usize, end: usize, out: &mut IdSet) {
        let tg = self.tex_gen_state.borrow();
        for &(kind, body) in &cmds[start + 1..end] {
            match kind {
                C_RE_TEXTURE => {
                    let mut c = Rd::new(body);
                    let tid = c.u64();
                    if !c.short && tid != 0 {
                        out.insert(tg.root_of(tid));
                    }
                }
                C_RE_USE => {
                    let mut c = Rd::new(body);
                    let (res, _raw_usage, is_tex) = (c.u64(), c.u32(), c.u32());
                    if !c.short && is_tex != 0 && res != 0 {
                        out.insert(tg.root_of(res));
                    }
                }
                _ => {}
            }
        }
    }

    /// Fail-closed hazard check on a render pass body `cmds[start + 1..end]` before coalescing it
    /// into an open Vulkan render pass targeting `(target_color0, target_root)`.
    /// Returns `Some(bucket)` on hazard (`0=rps_write, 1=self_sample, 2=use_write, 3=indirect`),
    /// or `None` when provably hazard-free.
    fn pass_slice_coalesce_hazard(
        &self,
        cmds: &[(u32, &[u8])],
        start: usize,
        end: usize,
        target_color0: u64,
        target_root: u64,
    ) -> Option<usize> {
        let tg = self.tex_gen_state.borrow();
        let mut rps_safe = false;
        for &(kind, body) in &cmds[start + 1..end] {
            match kind {
                C_RE_PIPELINE => {
                    let mut c = Rd::new(body);
                    let rps_id = c.u64();
                    if c.short {
                        return Some(0);
                    }
                    rps_safe = self
                        .rps_meta
                        .get(&rps_id)
                        .is_some_and(|m| !m.may_write_any_slot);
                }
                C_RE_DRAW | C_RE_DRAW_INDEXED => {
                    if !rps_safe {
                        return Some(0);
                    }
                }
                C_RE_TEXTURE => {
                    let mut c = Rd::new(body);
                    let tid = c.u64();
                    if tid != 0 && (tid == target_color0 || tg.root_of(tid) == target_root) {
                        return Some(1);
                    }
                }
                C_RE_USE => {
                    let mut c = Rd::new(body);
                    let (res, raw_usage, is_tex) = (c.u64(), c.u32(), c.u32());
                    if c.short
                        || (raw_usage & 2) != 0
                        || (is_tex != 0 && res != 0 && (res == target_color0 || tg.root_of(res) == target_root))
                    {
                        return Some(2);
                    }
                }
                C_RE_DRAW_INDIRECT | C_RE_DRAW_INDEXED_INDIRECT => return Some(3),
                _ => {}
            }
        }
        None
    }

    /// Returns true if any `C_RE_DRAW_INDEXED` in `cmds[start + 1..end]` can plausibly trigger
    /// `try_decode_1to1_blit` (`quad_blit` / `quad_hole_blit`, which closes the active Vulkan RP
    /// and switches `load_action` to `LoadAction::Load`).
    ///
    /// Inv 170 (E3-A): caller finalizes the preceding `active_pass` BEFORE invoking coalescing, so
    /// `self.tex_alpha_state(cur_s1_tex3)` is 100% up-to-date. Filtering out `NonOpaque`
    /// `PremulSrcOver` overlays when neither `dst_is_clear_zero` nor `allow_cpu_premul` applies
    /// restores ~4,000–5,500 coalesced Load passes on 2x while preserving 100% of `scoped_ra`.
    fn pass_slice_has_blit_candidate(
        &self,
        cmds: &[(u32, &[u8])],
        start: usize,
        end: usize,
        dst_is_clear_zero: bool,
        allow_cpu_premul: bool,
    ) -> bool {
        let mut cur_meta: Option<(RpsBlendKind, bool)> = None;
        let mut cur_s1_tex3: u64 = 0;
        for &(kind, body) in &cmds[start + 1..end] {
            match kind {
                C_RE_PIPELINE => {
                    let mut c = Rd::new(body);
                    let rps_id = c.u64();
                    cur_meta = if !c.short {
                        self.rps_meta.get(&rps_id).and_then(|m| {
                            (m.quad_kind == QuadFastKind::TimgXcIsrc && m.blend != RpsBlendKind::Other)
                                .then_some((m.blend, m.opaque_only_sample))
                        })
                    } else {
                        None
                    };
                }
                C_RE_TEXTURE => {
                    let mut c = Rd::new(body);
                    let (tid, stage, index) = (c.u64(), c.u32(), c.u32());
                    if !c.short && stage == 1 && index == 3 {
                        cur_s1_tex3 = tid;
                    }
                }
                C_RE_DRAW_INDEXED => {
                    if let Some((blend, opaque_only_sample)) = cur_meta {
                        let src_alpha = self.tex_alpha_state(cur_s1_tex3);
                        let can_blit = match blend {
                            RpsBlendKind::OpaqueOverwrite => {
                                !opaque_only_sample || src_alpha == TexAlphaState::Opaque
                            }
                            RpsBlendKind::PremulSrcOver => {
                                matches!(
                                    src_alpha,
                                    TexAlphaState::Opaque | TexAlphaState::OpaqueWithHole(..)
                                ) || (!opaque_only_sample && (dst_is_clear_zero || allow_cpu_premul))
                            }
                            RpsBlendKind::Other => false,
                        };
                        if can_blit {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Returns true if a pass with bounding `renderArea` `ra` (`None` = unbounded) can reach
    /// `try_decode_1to1_blit`'s minimum pixel threshold (`min_blit_px`).
    fn render_area_can_reach_blit_min_px(ra: Option<[u32; 4]>, min_blit_px: u64) -> bool {
        match ra {
            Some([_, _, w, h]) => (w as u64).saturating_mul(h as u64) >= min_blit_px,
            None => true,
        }
    }

    /// Bounding union of two `[x, y, w, h]` rects, returning `Some(union)` iff coalescing does not
    /// inflate rasterized area past `1.125x` the sum of individual areas (plus an 8 Kpx slack)
    /// — preventing merging tiny distant strips into a full-screen render area.
    fn rect_union_within_budget(a: [u32; 4], b: [u32; 4]) -> Option<[u32; 4]> {
        let ax1 = a[0].saturating_add(a[2]);
        let ay1 = a[1].saturating_add(a[3]);
        let bx1 = b[0].saturating_add(b[2]);
        let by1 = b[1].saturating_add(b[3]);
        let ux0 = a[0].min(b[0]);
        let uy0 = a[1].min(b[1]);
        let ux1 = ax1.max(bx1);
        let uy1 = ay1.max(by1);
        let uw = ux1.saturating_sub(ux0);
        let uh = uy1.saturating_sub(uy0);
        let u_px = (uw as u64).saturating_mul(uh as u64);
        let sum_px = (a[2] as u64)
            .saturating_mul(a[3] as u64)
            .saturating_add((b[2] as u64).saturating_mul(b[3] as u64));
        if u_px <= sum_px.saturating_add(sum_px / 8).saturating_add(8_192) {
            Some([ux0, uy0, uw, uh])
        } else {
            None
        }
    }

    /// Computes the bounding `renderArea` across the remaining draws in the active pass
    /// (`cmds[cur_k..cur_end]`) plus any coalesced trailing passes (`trailing_passes`).
    /// Returns `None` if any remaining draw is unbounded or the union covers the full target.
    #[allow(clippy::too_many_arguments)]
    fn compute_coalesced_load_render_area<'a>(
        &self,
        cur_qstate: &PassQuadState<'a>,
        cmds: &[(u32, &'a [u8])],
        cur_k: usize,
        cur_end: usize,
        trailing_passes: &[(usize, usize)],
        pass_w: u32,
        pass_h: u32,
        dirty_bufs: &IdSet,
    ) -> Option<[u32; 4]> {
        let mut union: Option<(u32, u32, u32, u32)> = None;
        let mut merge = |ra: [u32; 4]| {
            let r = (
                ra[0],
                ra[1],
                ra[0].saturating_add(ra[2]),
                ra[1].saturating_add(ra[3]),
            );
            union = Some(match union {
                Some((ux0, uy0, ux1, uy1)) => (ux0.min(r.0), uy0.min(r.1), ux1.max(r.2), uy1.max(r.3)),
                None => r,
            });
        };
        if has_remaining_draws(cmds, cur_k, cur_end) {
            let ra = self.compute_load_render_area(cur_qstate, cmds, cur_k, cur_end, pass_w, pass_h, dirty_bufs)?;
            merge(ra);
        }
        let default_q = PassQuadState::default();
        for &(ps, pe) in trailing_passes {
            if !has_remaining_draws(cmds, ps + 1, pe) {
                continue;
            }
            let ra = self.compute_load_render_area(&default_q, cmds, ps + 1, pe, pass_w, pass_h, dirty_bufs)?;
            merge(ra);
        }
        let (x0, y0, x1, y1) = union?;
        let w = x1.saturating_sub(x0);
        let h = y1.saturating_sub(y0);
        let full_px = (pass_w as u64).saturating_mul(pass_h as u64);
        let scoped_px = (w as u64).saturating_mul(h as u64);
        if w == 0 || h == 0 || scoped_px >= full_px {
            return None;
        }
        Some([x0, y0, w, h])
    }

    /// Resets dynamic `MTLRenderCommandEncoder` state to Metal's initial encoder defaults when
    /// continuing into a coalesced same-target `LoadAction::Load` pass without ending the Vulkan RP.
    fn reset_render_encoder_defaults(enc: &mut RenderCommandEncoder, active_pass: &mut ActivePass) -> Res<()> {
        let e = |e: metal2vulkan_runtime::Error| e.to_string();
        let w = active_pass.pass_w.max(1);
        let h = active_pass.pass_h.max(1);
        enc.set_viewport(Viewport {
            origin_x: 0.0,
            origin_y: 0.0,
            width: w as f64,
            height: h as f64,
            znear: 0.0,
            zfar: 1.0,
        })
        .map_err(e)?;
        enc.set_scissor_rect(ScissorRect { x: 0, y: 0, width: w as u64, height: h as u64 });
        enc.set_cull_mode(CullMode::None);
        enc.set_front_facing_winding(Winding::Clockwise);
        enc.set_triangle_fill_mode(TriangleFillMode::Fill).map_err(e)?;
        enc.set_depth_clip_mode(DepthClipMode::Clip).map_err(e)?;
        enc.set_depth_bias(0.0, 0.0, 0.0);
        enc.set_stencil_front_back_reference_value(0, 0);
        enc.set_blend_color(0.0, 0.0, 0.0, 0.0);
        enc.set_depth_stencil_state(None).map_err(e)?;
        active_pass.viewport = None;
        active_pass.multi_viewport = false;
        active_pass.scissor = None;
        active_pass.multi_scissor = false;
        active_pass.s0_bufs = [(0, 0); 4];
        active_pass.s0_inline0 = None;
        active_pass.cur_rps = 0;
        Ok(())
    }

    /// Executes one or more coalesced single-color-attachment UNORM8 render passes (`pass_ranges`)
    /// with lazy render-encoder open, folding leading full-target opaque `Vfx/Xc` draws into
    /// `LoadAction::Clear`, bypassing eligible 1:1 `VfxU10/TimgXc_Isrc` draws via
    /// `BlitCommandEncoder::copy_from_texture` (including Stage C 4-strip + 1 tiny hole draw),
    /// and keeping one Vulkan `RenderCommandEncoder` open across hazard-free same-target `Load` passes.
    #[allow(clippy::too_many_arguments)]
    fn execute_quad_fast_pass(
        &mut self,
        cb: &CommandBuffer,
        cb_id: u64,
        cmds: &[(u32, &[u8])],
        pass_ranges: &[(usize, usize)],
        pass: &mut RenderPassDescriptor,
        active_pass: &mut ActivePass,
        rp_count: &mut u64,
        dirty_bufs: &IdSet,
        cb_has_gpu_work: &mut bool,
        cb_has_unsignaled_wait: bool,
        cb_gpu_touched_roots: &mut IdSet,
        cb_gpu_touched_all: bool,
    ) -> Res<()> {
        let mut enc = Enc::None;
        let mut pass_opened = false;
        let mut any_emitted = false;
        let mut pending_clear = (pass.color_attachments[0].load_action == LoadAction::Clear)
            .then_some(pass.color_attachments[0].clear_color);

        for (p_pos, &(pass_idx, end_idx)) in pass_ranges.iter().enumerate() {
            let mut qstate = PassQuadState::default();
            self.skip_draws.set(false);
            if p_pos > 0 {
                if pass_opened {
                    let Enc::Render(re) = &mut enc else { unreachable!() };
                    Self::reset_render_encoder_defaults(re, active_pass)?;
                } else {
                    active_pass.viewport = None;
                    active_pass.multi_viewport = false;
                    active_pass.scissor = None;
                    active_pass.multi_scissor = false;
                    active_pass.s0_bufs = [(0, 0); 4];
                    active_pass.s0_inline0 = None;
                    active_pass.cur_rps = 0;
                }
            }

        for k in (pass_idx + 1)..end_idx {
            let (kind, body) = cmds[k];
            if self.log {
                eprintln!("mtlvk: cb {cb_id:#x}: command {kind} ({} bytes)", body.len());
            }
            if !is_draw_cmd(kind) {
                self.update_quad_state(&mut qstate, active_pass, kind, body);
                if pass_opened {
                    let Enc::Render(re) = &mut enc else { unreachable!() };
                    self.render_command(re, kind, &mut Rd::new(body), active_pass, dirty_bufs, false)
                        .map_err(|e| format!("render command {kind}: {e}"))?;
                }
                continue;
            }
            if qstate.rps_failed {
                continue;
            }
            let mut patched_draw_buf = [0u8; 40];
            let mut draw_body: &[u8] = body;
            // Step 1: fold consecutive leading full-target opaque `Vfx/Xc` or verified `SkiaSolid`
            // draws (including batched leading quad #0) into LoadAction::Clear.
            if !any_emitted && !pass_opened && matches!(kind, C_RE_DRAW | C_RE_DRAW_INDEXED) {
                if let Some((clear_color, remainder)) =
                    self.try_decode_fullscreen_clear(&qstate, active_pass, kind, draw_body, dirty_bufs)
                {
                    pass.color_attachments[0].load_action = LoadAction::Clear;
                    pass.color_attachments[0].clear_color = clear_color;
                    pending_clear = Some(clear_color);
                    active_pass.pass_alpha = if clear_color.alpha.is_finite() && clear_color.alpha >= 1.0 {
                        TexAlphaState::Opaque
                    } else {
                        TexAlphaState::NonOpaque
                    };
                    for &root in &active_pass.load_proxies {
                        self.mark_rect(root, 0, 0, active_pass.pass_w, active_pass.pass_h);
                    }
                    self.quad_clears_folded.set(self.quad_clears_folded.get() + 1);
                    if let Some((rem_count, rem_off)) = remainder {
                        patched_draw_buf.copy_from_slice(&draw_body[..40]);
                        patched_draw_buf[4..8].copy_from_slice(&rem_count.to_le_bytes());
                        patched_draw_buf[24..32].copy_from_slice(&rem_off.to_le_bytes());
                        draw_body = &patched_draw_buf[..40];
                    } else {
                        continue;
                    }
                } else if let Some(meta) = self.rps_meta.get(&qstate.rps_id) {
                    if meta.quad_kind == QuadFastKind::None
                        && (meta.skia_solid.is_some() || meta.skia_quad.is_some() || self.conn > 2)
                    {
                        static SKIA_CLEAR_MISS_LOGS: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if SKIA_CLEAR_MISS_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6 {
                            let mut c = Rd::new(body);
                            let (p, n_or_s, c_or_it) = (c.u32(), c.u32(), c.u32());
                            eprintln!(
                                "mtlvk: skia_clear_miss conn{} pso={:#x} kind={} p={} a={} b={} solid={} blend={:?} cull={} fill={} sc={:?} load={:?} dst={}x{}",
                                self.conn, qstate.rps_id, kind, p, n_or_s, c_or_it,
                                meta.skia_solid.is_some(), meta.blend, qstate.cull, qstate.fill,
                                active_pass.scissor, pass.color_attachments[0].load_action,
                                active_pass.pass_w, active_pass.pass_h
                            );
                        }
                    }
                }
            }
            // Step 2: bypass eligible 1:1 `VfxU10/TimgXc_Isrc` compositor quads via copy_from_texture
            // (and Stage C 4-strip copy + 1 tiny scissored hole draw for `OpaqueWithHole`).
            if kind == C_RE_DRAW_INDEXED {
                let will_split = pass_opened
                    && (has_remaining_draws(cmds, k + 1, end_idx)
                        || pass_ranges[p_pos + 1..]
                            .iter()
                            .any(|&(ps, pe)| has_remaining_draws(cmds, ps + 1, pe)));
                let min_pixels = if will_split { 131_072 } else { 65_536 };
                let dst_is_clear_zero = !any_emitted
                    && !pass_opened
                    && pending_clear.is_some_and(|c| {
                        c.red == 0.0 && c.green == 0.0 && c.blue == 0.0 && c.alpha == 0.0
                    });
                let conn_gpu_idle = self.is_cpu
                    && KNOBS.cpu_premul_blit
                    && !pass_opened
                    && !*cb_has_gpu_work
                    && !cb_has_unsignaled_wait
                    && self.in_flight_gpu_cbs.count() == 0;
                let allow_cpu_premul = conn_gpu_idle && pending_clear.is_none();
                let effective_min_pixels = if allow_cpu_premul { 16_384 } else { min_pixels };
                if let Some(plan) = self.try_decode_1to1_blit(
                    &qstate,
                    active_pass,
                    draw_body,
                    dirty_bufs,
                    effective_min_pixels,
                    dst_is_clear_zero,
                    allow_cpu_premul,
                ) {
                    let prior_pass_alpha = active_pass.pass_alpha;
                    let cpu_clear_ok = cpu_broker_clear_ok(
                        pending_clear.is_some(),
                        plan.is_full_target,
                        plan.hole_dst.is_some(),
                        plan.cpu_premul_only,
                        dst_is_clear_zero,
                    );
                    if conn_gpu_idle
                        && cpu_clear_ok
                        && self.try_execute_cpu_broker_blit(active_pass.color0_id, &plan)
                    {
                        pass.color_attachments[0].load_action = LoadAction::Load;
                        pending_clear = None;
                        any_emitted = true;
                        let dx0 = plan.dst_origin[0];
                        let dy0 = plan.dst_origin[1];
                        let dx1 = dx0.saturating_add(plan.extent[0]);
                        let dy1 = dy0.saturating_add(plan.extent[1]);
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, dx0, dy0, dx1, dy1);
                        }
                        if plan.cpu_premul_only {
                            active_pass.pass_alpha = if prior_pass_alpha == TexAlphaState::Opaque {
                                TexAlphaState::Opaque
                            } else {
                                TexAlphaState::NonOpaque
                            };
                        } else if let Some((hx0, hy0, hx1, hy1)) = plan.hole_dst {
                            active_pass.pass_alpha = if prior_pass_alpha == TexAlphaState::Opaque {
                                TexAlphaState::Opaque
                            } else if plan.is_full_target {
                                TexAlphaState::OpaqueWithHole(hx0, hy0, hx1, hy1)
                            } else {
                                TexAlphaState::NonOpaque
                            };
                        } else if plan.is_full_target {
                            active_pass.pass_alpha = if plan.src_alpha == TexAlphaState::Opaque
                                || (!dst_is_clear_zero && matches!(plan.src_alpha, TexAlphaState::OpaqueWithHole(..)))
                            {
                                TexAlphaState::Opaque
                            } else if dst_is_clear_zero && plan.src_origin == plan.dst_origin {
                                plan.src_alpha
                            } else {
                                TexAlphaState::NonOpaque
                            };
                        } else if prior_pass_alpha == TexAlphaState::Opaque
                            && (plan.src_alpha == TexAlphaState::Opaque
                                || (!dst_is_clear_zero && matches!(plan.src_alpha, TexAlphaState::OpaqueWithHole(..))))
                        {
                            active_pass.pass_alpha = TexAlphaState::Opaque;
                        } else {
                            active_pass.pass_alpha = TexAlphaState::NonOpaque;
                        }
                        continue;
                    }
                    if plan.cpu_premul_only {
                        // Should never happen when cpu_clear_ok & conn_gpu_idle hold; fall back safely to Vulkan draw.
                    } else if let Some((hx0, hy0, hx1, hy1)) = plan.hole_dst {
                        let dx0 = plan.dst_origin[0];
                        let dy0 = plan.dst_origin[1];
                        let dx1 = dx0.saturating_add(plan.extent[0]);
                        let dy1 = dy0.saturating_add(plan.extent[1]);
                        let (strips, n_strips) = compute_opaque_strips((dx0, dy0, dx1, dy1), (hx0, hy0, hx1, hy1));
                        // Inv 172 (E3-D): on full-target un-opened quad_hole_blit, emit the 4-strip
                        // `vkCmdCopyImage` (D \ H) FIRST so the Hole RP can scope `render_area = H`
                        // even on `LoadAction::Clear` (Vulkan LOAD_OP_CLEAR clears strictly inside
                        // `renderArea`, preserving D \ H and eliminating ~3.7-5.2 GB of wasted
                        // full-screen Lavapipe clears on 2x!).
                        let strip_first = should_strip_first(
                            pass_opened,
                            plan.is_full_target,
                            KNOBS.scoped_render_area,
                            pass.color_attachments[0].load_action,
                        );
                        let (src_root, dst_root) = {
                            let tg = self.tex_gen_state.borrow();
                            (tg.root_of(plan.src_id), tg.root_of(active_pass.color0_id))
                        };
                        if strip_first && n_strips > 0 {
                            let cpu_strips_ok = self.is_cpu
                                && KNOBS.cpu_premul_blit
                                && !cb_has_unsignaled_wait
                                && !cb_gpu_touched_all
                                && self.is_surface_pair_idle_for_cpu_broker(src_root, dst_root)
                                && !cb_gpu_touched_roots.contains(&src_root)
                                && !cb_gpu_touched_roots.contains(&dst_root);
                            if !(cpu_strips_ok
                                && self.try_execute_cpu_broker_strips(
                                    active_pass.color0_id,
                                    &plan,
                                    &strips[..n_strips],
                                ))
                            {
                                let mut be = cb.blit_command_encoder().map_err(err("blit encoder"))?;
                                let src_tex = self.tex(plan.src_id)?;
                                let dst_tex = self.tex(active_pass.color0_id)?;
                                let mut copy_res = Ok(());
                                for strip in strips.iter().take(n_strips).flatten() {
                                    let &(sx_dst, sy_dst, ex_dst, ey_dst) = strip;
                                    let src_o = [
                                        plan.src_origin[0] + (sx_dst - dx0),
                                        plan.src_origin[1] + (sy_dst - dy0),
                                        0,
                                    ];
                                    let dst_o = [sx_dst, sy_dst, 0];
                                    let ext = [ex_dst - sx_dst, ey_dst - sy_dst, 1];
                                    if let Err(e) = be
                                        .copy_from_texture(src_tex, place(0, 0, src_o), ext, dst_tex, place(0, 0, dst_o))
                                        .map_err(err("quad hole strip copy"))
                                    {
                                        copy_res = Err(e);
                                        break;
                                    }
                                }
                                be.end_encoding();
                                copy_res?;
                                *cb_has_gpu_work = true;
                                cb_gpu_touched_roots.insert(src_root);
                                cb_gpu_touched_roots.insert(dst_root);
                            }
                        }
                        if !pass_opened {
                            cb_gpu_touched_roots.insert(src_root);
                            cb_gpu_touched_roots.insert(dst_root);
                            if KNOBS.scoped_render_area
                                && (strip_first || pass.color_attachments[0].load_action == LoadAction::Load)
                            {
                                let hw = hx1.saturating_sub(hx0);
                                let hh = hy1.saturating_sub(hy0);
                                let full_px =
                                    (active_pass.pass_w as u64).saturating_mul(active_pass.pass_h as u64);
                                let hole_px = (hw as u64).saturating_mul(hh as u64);
                                if hw > 0 && hh > 0 && hole_px < full_px {
                                    pass.render_area = Some([hx0, hy0, hw, hh]);
                                    self.scoped_render_areas.set(self.scoped_render_areas.get() + 1);
                                    self.scoped_render_area_saved_px.set(
                                        self.scoped_render_area_saved_px
                                            .get()
                                            .saturating_add(full_px - hole_px),
                                    );
                                }
                            }
                            let re_res = cb.render_command_encoder(pass).map_err(err("render encoder"));
                            pass.render_area = None;
                            let mut re = Box::new(re_res?);
                            *rp_count += 1;
                            *cb_has_gpu_work = true;
                            pass.color_attachments[0].load_action = LoadAction::Load;
                            active_pass.scissor = None;
                            active_pass.multi_scissor = false;
                            active_pass.viewport = None;
                            active_pass.multi_viewport = false;
                            active_pass.s0_bufs = [(0, 0); 4];
                            active_pass.s0_inline0 = None;
                            active_pass.cur_rps = 0;
                            active_pass.writable_bound_tex.clear();
                            self.skip_draws.set(false);
                            for &(rk, rb) in &cmds[pass_idx + 1..k] {
                                if !is_draw_cmd(rk) {
                                    self.render_command(&mut re, rk, &mut Rd::new(rb), active_pass, dirty_bufs, false)
                                        .map_err(|e| format!("render command {rk}: {e}"))?;
                                }
                            }
                            enc = Enc::Render(re);
                        }
                        let Enc::Render(re) = &mut enc else { unreachable!() };
                        re.set_scissor_rect(ScissorRect {
                            x: hx0 as u64,
                            y: hy0 as u64,
                            width: (hx1 - hx0) as u64,
                            height: (hy1 - hy0) as u64,
                        });
                        self.render_command(re, kind, &mut Rd::new(draw_body), active_pass, dirty_bufs, false)
                            .map_err(|e| format!("render command {kind}: {e}"))?;
                        enc.end()?;
                        pass_opened = false;
                        pass.color_attachments[0].load_action = LoadAction::Load;
                        pending_clear = None;

                        if !strip_first && n_strips > 0 {
                            let mut be = cb.blit_command_encoder().map_err(err("blit encoder"))?;
                            let src_tex = self.tex(plan.src_id)?;
                            let dst_tex = self.tex(active_pass.color0_id)?;
                            let mut copy_res = Ok(());
                            for strip in strips.iter().take(n_strips).flatten() {
                                let &(sx_dst, sy_dst, ex_dst, ey_dst) = strip;
                                let src_o = [
                                    plan.src_origin[0] + (sx_dst - dx0),
                                    plan.src_origin[1] + (sy_dst - dy0),
                                    0,
                                ];
                                let dst_o = [sx_dst, sy_dst, 0];
                                let ext = [ex_dst - sx_dst, ey_dst - sy_dst, 1];
                                if let Err(e) = be
                                    .copy_from_texture(src_tex, place(0, 0, src_o), ext, dst_tex, place(0, 0, dst_o))
                                    .map_err(err("quad hole strip copy"))
                                {
                                    copy_res = Err(e);
                                    break;
                                }
                            }
                            be.end_encoding();
                            copy_res?;
                        }
                        any_emitted = true;
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, dx0, dy0, dx1, dy1);
                        }
                        active_pass.pass_alpha = if prior_pass_alpha == TexAlphaState::Opaque && plan.preserves_prior_opaque {
                            TexAlphaState::Opaque
                        } else if plan.is_full_target || prior_pass_alpha == TexAlphaState::Opaque {
                            TexAlphaState::OpaqueWithHole(hx0, hy0, hx1, hy1)
                        } else {
                            TexAlphaState::NonOpaque
                        };
                        self.quad_hole_blits_bypassed.set(self.quad_hole_blits_bypassed.get() + 1);
                        continue;
                    }
                    if !plan.cpu_premul_only {
                    if pass_opened {
                        enc.end()?;
                        pass_opened = false;
                        pass.color_attachments[0].load_action = LoadAction::Load;
                        pending_clear = None;
                    } else if pending_clear.is_some() {
                        if !plan.is_full_target {
                            let clear_enc = cb
                                .render_command_encoder(pass)
                                .map_err(err("render encoder clear"))?;
                            clear_enc.end_encoding();
                            *rp_count += 1;
                            *cb_has_gpu_work = true;
                        }
                        pass.color_attachments[0].load_action = LoadAction::Load;
                        pending_clear = None;
                    }
                    *cb_has_gpu_work = true;
                    {
                        let tg = self.tex_gen_state.borrow();
                        cb_gpu_touched_roots.insert(tg.root_of(plan.src_id));
                        cb_gpu_touched_roots.insert(tg.root_of(active_pass.color0_id));
                    }
                    let mut be = cb.blit_command_encoder().map_err(err("blit encoder"))?;
                    let src_tex = self.tex(plan.src_id)?;
                    let dst_tex = self.tex(active_pass.color0_id)?;
                    let copy_res = be
                        .copy_from_texture(
                            src_tex,
                            place(0, 0, plan.src_origin),
                            plan.extent,
                            dst_tex,
                            place(0, 0, plan.dst_origin),
                        )
                        .map_err(err("quad blit copy"));
                    be.end_encoding();
                    copy_res?;
                    any_emitted = true;
                    for &root in &active_pass.load_proxies {
                        self.mark_rect(
                            root,
                            plan.dst_origin[0],
                            plan.dst_origin[1],
                            plan.dst_origin[0].saturating_add(plan.extent[0]),
                            plan.dst_origin[1].saturating_add(plan.extent[1]),
                        );
                    }
                    if plan.is_full_target {
                        active_pass.pass_alpha = if plan.src_alpha == TexAlphaState::Opaque
                            || (!dst_is_clear_zero && matches!(plan.src_alpha, TexAlphaState::OpaqueWithHole(..)))
                        {
                            // `hole_dst` was `None` over non-zero dst, so the copied region had zero hole intersection.
                            TexAlphaState::Opaque
                        } else if dst_is_clear_zero && plan.src_origin == plan.dst_origin {
                            plan.src_alpha
                        } else {
                            TexAlphaState::NonOpaque
                        };
                    } else if prior_pass_alpha == TexAlphaState::Opaque
                        && (plan.src_alpha == TexAlphaState::Opaque
                            || (!dst_is_clear_zero && matches!(plan.src_alpha, TexAlphaState::OpaqueWithHole(..))))
                    {
                        active_pass.pass_alpha = TexAlphaState::Opaque;
                    } else {
                        active_pass.pass_alpha = TexAlphaState::NonOpaque;
                    }
                    self.quad_blits_bypassed.set(self.quad_blits_bypassed.get() + 1);
                    continue;
                    }
                }
            }
            // Step 3: regular draw — lazily open (or reopen) RenderCommandEncoder and replay
            // all prior non-draw state commands from this pass in exact order.
            if !pass_opened {
                if KNOBS.scoped_render_area && pass.color_attachments[0].load_action == LoadAction::Load {
                    if let Some(ra) = self.compute_coalesced_load_render_area(
                        &qstate,
                        cmds,
                        k,
                        end_idx,
                        &pass_ranges[p_pos + 1..],
                        active_pass.pass_w,
                        active_pass.pass_h,
                        dirty_bufs,
                    ) {
                        let full_px =
                            (active_pass.pass_w as u64).saturating_mul(active_pass.pass_h as u64);
                        let scoped_px = (ra[2] as u64).saturating_mul(ra[3] as u64);
                        pass.render_area = Some(ra);
                        self.scoped_render_areas.set(self.scoped_render_areas.get() + 1);
                        self.scoped_render_area_saved_px.set(
                            self.scoped_render_area_saved_px
                                .get()
                                .saturating_add(full_px.saturating_sub(scoped_px)),
                        );
                    }
                }
                let re_res = cb.render_command_encoder(pass).map_err(err("render encoder"));
                pass.render_area = None;
                let mut re = Box::new(re_res?);
                *rp_count += 1;
                *cb_has_gpu_work = true;
                if active_pass.color0_id != 0 {
                    cb_gpu_touched_roots.insert(self.tex_gen_state.borrow().root_of(active_pass.color0_id));
                }
                pending_clear = None;
                pass.color_attachments[0].load_action = LoadAction::Load;
                active_pass.scissor = None;
                active_pass.multi_scissor = false;
                active_pass.viewport = None;
                active_pass.multi_viewport = false;
                active_pass.s0_bufs = [(0, 0); 4];
                active_pass.s0_inline0 = None;
                active_pass.cur_rps = 0;
                active_pass.writable_bound_tex.clear();
                self.skip_draws.set(false);
                for &(rk, rb) in &cmds[pass_idx + 1..k] {
                    if !is_draw_cmd(rk) {
                        self.render_command(&mut re, rk, &mut Rd::new(rb), active_pass, dirty_bufs, false)
                            .map_err(|e| format!("render command {rk}: {e}"))?;
                    }
                }
                enc = Enc::Render(re);
                pass_opened = true;
            }
            let Enc::Render(re) = &mut enc else { unreachable!() };
            self.render_command(re, kind, &mut Rd::new(draw_body), active_pass, dirty_bufs, false)
                .map_err(|e| format!("render command {kind}: {e}"))?;
            any_emitted = true;
        }
        }
        if pass_opened {
            enc.end()?;
        } else if pending_clear.is_some() {
            let clear_enc = cb
                .render_command_encoder(pass)
                .map_err(err("render encoder clear"))?;
            clear_enc.end_encoding();
            *rp_count += 1;
            *cb_has_gpu_work = true;
            if active_pass.color0_id != 0 {
                cb_gpu_touched_roots.insert(self.tex_gen_state.borrow().root_of(active_pass.color0_id));
            }
        }
        let captured_alpha = active_pass.pass_alpha;
        let pending_shadow = active_pass.pending_shadow_capture.take();
        self.finalize_active_pass(active_pass);
        if let Some((shadow_key, dst_id)) = pending_shadow {
            if self.capture_pass_shadow(cb, dst_id, shadow_key, captured_alpha) {
                *cb_has_gpu_work = true;
                cb_gpu_touched_roots.insert(self.tex_gen_state.borrow().root_of(dst_id));
            }
        }
        Ok(())
    }

    fn cb_commit(&mut self, queue: u64, id: u64, r: &mut Rd) -> Res<()> {
        let q = match self.objs.get(&queue) {
            Some(Obj::Queue(q)) => q.clone(),
            _ => return Err(format!("no queue {queue:#x}")),
        };
        let t_recv = (*TIMING).then(std::time::Instant::now);
        let count = r.u32();
        r.u32();
        if r.short || (count as usize) > r.b.len().saturating_sub(r.at) / 8 {
            return Err(format!("invalid command count {count}"));
        }
        self.reap_retired_textures();
        self.flush_helper()?;
        let cb: CommandBuffer = q.command_buffer().map_err(err("command buffer"))?;
        let mut cb_has_gpu_work = false;
        let mut cb_has_unsignaled_wait = false;
        let mut cb_has_signal = false;
        let mut cb_signaled: IdMap<u64> = IdMap::default();
        let mut pending_timed_waits: Vec<PendingTimedWait<SharedEvent>> = Vec::new();
        let cb_timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut cb_gpu_touched_roots = IdSet::default();
        let mut cb_gpu_touched_all = false;
        let wait_helper_epoch = pending_helper_wait_epoch(&self.queue_helper_epoch, queue, self.helper_epoch);
        if let Some(wait_epoch) = wait_helper_epoch {
            cb.encode_wait_for_event(&self.helper_event, wait_epoch).map_err(err("helper wait"))?;
            cb_has_gpu_work = true;
            cb_gpu_touched_all = true;
        }
        let mut enc = Enc::None;
        // x86Sim: diagnostics, MTLVK_DUMP_PASSES=<dir>: every render pass's colour attachments are copied out
        // after the pass (in this command buffer) and written to <dir> when it completes (MTLVK_DUMP_MAX command
        // buffers with render passes, default 60)
        let dump_dir = KNOBS.dump_dir.as_deref();
        let render_debug = KNOBS.any_render_debug;
        let mut dump_targets: Vec<(Texture, u64)> = Vec::new();
        let mut dumps: Vec<(String, Buffer)> = Vec::new();
        let mut npass = 0u32;
        let mut rp_count = 0u64;
        let mut active_pass = ActivePass::default();
        let hang_on = crate::hang::enabled();
        let mut sum = crate::hang::summary_enabled().then(crate::hang::Summary::default);
        let track_mirrors = !self.mirrors.is_empty();
        let track_push = self.push_readback && !self.copied_bufs.is_empty();
        let track_sync = track_mirrors || track_push;
        if track_sync {
            self.cb_access.clear();
        }
        if self.in_flight_gpu_cbs.count() == 0 {
            self.pending_gpu_written_bufs.clear();
            if self
                .in_flight_buf_counts_nonempty
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                self.in_flight_buf_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
            }
            self.queue_last_cb.clear();
            self.orphaned_in_flight_cbs.clear();
            self.deleted_events.clear();
            self.in_flight_event_signals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        let mut cb_gpu_written_bufs = IdSet::default();
        // Pre-index command slices (zero-copy borrow of payload), reusing `self.cmds_scratch`'s
        // heap allocation across `cb_commit` calls without any `unsafe`.
        let mut cmds: Vec<(u32, &[u8])> = std::mem::take(&mut self.cmds_scratch)
            .into_iter()
            .map(|_| unreachable!())
            .collect();
        cmds.reserve(count as usize);
        for _ in 0..count {
            let (kind, size) = (r.u32(), r.u32());
            let body = r.bytes(size as usize);
            if r.short {
                return Err("truncated command".into());
            }
            cmds.push((kind, body));
        }
        let mut cmd_idx = 0usize;
        while cmd_idx < cmds.len() {
            let (kind, body) = cmds[cmd_idx];
            if kind == C_RENDER_PASS {
                let empty_end = if KNOBS.elide_empty_passes && !render_debug {
                    find_empty_render_pass_end(&cmds, cmd_idx)
                } else {
                    None
                };
                let mut c = Rd::new(body);
                if self.log {
                    eprintln!("mtlvk: cb {id:#x}: command {kind} ({} bytes)", body.len());
                }
                let (mut pass, mut ap) = self.pass(&mut c, render_debug)?;
                if let Some(end_idx) = empty_end {
                    if is_elidable_empty_load_pass(&pass) {
                        enc.end()?;
                        self.finalize_active_pass(&mut active_pass);
                        self.empty_passes_elided.set(self.empty_passes_elided.get() + 1);
                        cmd_idx = end_idx + 1;
                        continue;
                    }
                }
                let pass_end_idx = if !render_debug {
                    find_render_pass_end(&cmds, cmd_idx)
                } else {
                    None
                };
                let (depth_used_by_draws, stencil_used_by_draws) = if let Some(end_idx) = pass_end_idx {
                    self.optimize_scratch_depth_stencil(&mut pass, &cmds, cmd_idx, end_idx)
                } else {
                    (
                        pass.depth_attachment.texture.is_some(),
                        pass.stencil_attachment.texture.is_some(),
                    )
                };
                if KNOBS.elide_unchanged_subpass && !render_debug {
                    if let Some(end_idx) = pass_end_idx {
                        enc.end()?;
                        self.finalize_active_pass(&mut active_pass);
                        if let Some(plan) = self.compute_subpass_elision_digest(
                            queue,
                            &pass,
                            &ap,
                            &cmds,
                            cmd_idx,
                            end_idx,
                            &cb_gpu_written_bufs,
                            depth_used_by_draws,
                            stencil_used_by_draws,
                        ) {
                            match plan {
                                SubpassElisionPlan::SameTarget { cache_key, digest } => {
                                    let hit = {
                                        let tg = self.tex_gen_state.borrow();
                                        let cur_dst_gen = tg.gen_of_root(cache_key.0);
                                        tg.subpass_cache
                                            .get(&cache_key)
                                            .is_some_and(|e| e.dst_gen == cur_dst_gen && e.digest == digest)
                                    };
                                    if hit {
                                        if let Some(s) = &mut sum {
                                            for &(pk, pb) in &cmds[cmd_idx..=end_idx] {
                                                self.summarize(s, pk, pb);
                                            }
                                        }
                                        self.unchanged_subpasses_elided
                                            .set(self.unchanged_subpasses_elided.get() + 1);
                                        cmd_idx = end_idx + 1;
                                        continue;
                                    }
                                    ap.pending_subpass_cache = Some((cache_key, digest));
                                }
                                SubpassElisionPlan::ShadowCopy { key, dst_id } => {
                                    if let Some(pos) =
                                        self.pass_content_shadows.iter().position(|e| e.key == key)
                                    {
                                        let entry = self.pass_content_shadows.remove(pos);
                                        let dst_tex = self.tex(dst_id)?.clone();
                                        let mut be = cb.blit_command_encoder().map_err(err("shadow blit encoder"))?;
                                        let copy_res = be
                                            .copy_from_texture(
                                                &entry.tex,
                                                place(0, 0, [0; 3]),
                                                [key.width, key.height, 1],
                                                &dst_tex,
                                                place(0, 0, [0; 3]),
                                            )
                                            .map_err(err("shadow copy"));
                                        be.end_encoding();
                                        let alpha_state = entry.alpha_state;
                                        self.pass_content_shadows.insert(0, entry);
                                        copy_res?;
                                        cb_has_gpu_work = true;
                                        cb_gpu_touched_all = true;
                                        for &(pk, pb) in &cmds[cmd_idx..=end_idx] {
                                            if let Some(s) = &mut sum {
                                                self.summarize(s, pk, pb);
                                            }
                                            if track_sync {
                                                self.sync.record_command(&mut self.cb_access, pk, pb);
                                            }
                                        }
                                        self.set_tex_alpha_state(dst_id, alpha_state);
                                        self.tex_gen_state.borrow_mut().bump(dst_id);
                                        self.shadow_passes_copied
                                            .set(self.shadow_passes_copied.get() + 1);
                                        cmd_idx = end_idx + 1;
                                        continue;
                                    }
                                    if let Some(seen_pos) =
                                        self.seen_shadow_keys.iter().position(|k| *k == key)
                                    {
                                        self.seen_shadow_keys.remove(seen_pos);
                                        ap.pending_shadow_capture = Some((key, dst_id));
                                    } else {
                                        if self.seen_shadow_keys.len() >= MAX_SEEN_SHADOW_KEYS {
                                            self.seen_shadow_keys.pop();
                                        }
                                        self.seen_shadow_keys.insert(0, key);
                                    }
                                }
                            }
                        }
                    }
                }
                if KNOBS.quad_blit_bypass && !render_debug && !KNOBS.quad_diag && self.is_quad_fast_pass(&pass, &ap) {
                    if let Some(first_end) = find_render_pass_end(&cmds, cmd_idx) {
                        // Inv 170 (E3-A): finalize the preceding pass BEFORE coalescing lookahead
                        // so `tex_alpha_state` and `tex_gen_state` reflect the just-finished pass.
                        enc.end()?;
                        self.finalize_active_pass(&mut active_pass);
                        let mut pass_ranges = vec![(cmd_idx, first_end)];
                        let mut elided_between: Vec<(usize, usize)> = Vec::new();
                        let mut hoisted_before: Vec<(usize, usize)> = Vec::new();
                        if KNOBS.coalesce_load_passes {
                            if ap.pending_shadow_capture.is_some() {
                                self.coalesce_rej[0].set(self.coalesce_rej[0].get() + 1);
                            } else {
                                let target_root = self.tex_gen_state.borrow().root_of(ap.color0_id);
                                if let Some(hb) = self.pass_slice_coalesce_hazard(&cmds, cmd_idx, first_end, ap.color0_id, target_root) {
                                    self.coalesce_rej[1].set(self.coalesce_rej[1].get() + 1);
                                    self.coalesce_haz[hb].set(self.coalesce_haz[hb].get() + 1);
                                } else {
                                    let (target_tex_w, target_tex_h) = pass.color_attachments[0]
                                        .texture
                                        .as_ref()
                                        .map(|t| {
                                            let d = t.descriptor();
                                            (d.width.max(1), d.height.max(1))
                                        })
                                        .unwrap_or((ap.pass_w, ap.pass_h));
                                    let head_has_draws = has_remaining_draws(&cmds, cmd_idx + 1, first_end);
                                    let mut accum_ra: Option<[u32; 4]> =
                                        if KNOBS.scoped_render_area
                                            && pass.color_attachments[0].load_action == LoadAction::Load
                                        {
                                            if head_has_draws {
                                                self.compute_load_render_area(
                                                    &PassQuadState::default(),
                                                    &cmds,
                                                    cmd_idx + 1,
                                                    first_end,
                                                    ap.pass_w,
                                                    ap.pass_h,
                                                    &cb_gpu_written_bufs,
                                                )
                                            } else {
                                                Some([0, 0, 0, 0])
                                            }
                                        } else {
                                            None
                                        };
                                    let head_cc = pass.color_attachments[0].clear_color;
                                    let head_dst_clear_zero =
                                        pass.color_attachments[0].load_action == LoadAction::Clear
                                            && head_cc.red == 0.0
                                            && head_cc.green == 0.0
                                            && head_cc.blue == 0.0
                                            && head_cc.alpha == 0.0;
                                    let head_allow_cpu_premul = self.is_cpu
                                        && KNOBS.cpu_premul_blit
                                        && !cb_has_gpu_work
                                        && !cb_has_unsignaled_wait
                                        && pass.color_attachments[0].load_action != LoadAction::Clear
                                        && self.in_flight_gpu_cbs.count() == 0;
                                    let head_min_blit_px: u64 =
                                        if head_allow_cpu_premul { 16_384 } else { 65_536 };
                                    let head_splits_unbounded = KNOBS.scoped_render_area
                                        && Self::render_area_can_reach_blit_min_px(accum_ra, head_min_blit_px)
                                        && self.pass_slice_has_blit_candidate(
                                            &cmds,
                                            cmd_idx,
                                            first_end,
                                            head_dst_clear_zero,
                                            head_allow_cpu_premul,
                                        );
                                    // Inv 176 (`L2-B`): when a single-draw head pass splits via quad/hole
                                    // blit, it closes `enc` (`pass_opened = false`, `LoadAction::Load`)
                                    // after its tiny scoped Hole RP, and `execute_quad_fast_pass` recomputes
                                    // a tight `compute_coalesced_load_render_area` for any trailing passes.
                                    // Allow trailing same-target `Load` passes to coalesce under a fresh
                                    // empty `accum_ra` budget instead of aborting with `coalesce_rej[6]`.
                                    let head_single_draw = head_splits_unbounded
                                        && cmds[cmd_idx + 1..first_end]
                                            .iter()
                                            .filter(|&&(k, _)| is_draw_cmd(k))
                                            .count()
                                            == 1;
                                    let head_blocks_coalesce = head_splits_unbounded && !head_single_draw;
                                    if head_single_draw {
                                        accum_ra = Some([0, 0, 0, 0]);
                                    }
                                    let mut chain_has_draws = head_has_draws;
                                    let mut chain_read_roots: IdSet = IdSet::default();
                                    let mut hoisted_written_roots: IdSet = IdSet::default();
                                    self.collect_pass_read_roots(&cmds, cmd_idx, first_end, &mut chain_read_roots);
                                    let mut next_idx = first_end + 1;
                                    if head_blocks_coalesce {
                                        self.coalesce_rej[6].set(self.coalesce_rej[6].get() + 1);
                                    } else if next_idx >= cmds.len() || cmds[next_idx].0 != C_RENDER_PASS {
                                        self.coalesce_rej[2].set(self.coalesce_rej[2].get() + 1);
                                    }
                                    while !head_blocks_coalesce
                                        && next_idx < cmds.len()
                                        && cmds[next_idx].0 == C_RENDER_PASS
                                    {
                                        let Some(next_end) = find_render_pass_end(&cmds, next_idx) else {
                                            self.coalesce_rej[2].set(self.coalesce_rej[2].get() + 1);
                                            break;
                                        };
                                        if let Err(pb) = Self::peek_coalescible_load_pass(
                                            cmds[next_idx].1,
                                            ap.color0_id,
                                            ap.pass_w,
                                            ap.pass_h,
                                            target_tex_w,
                                            target_tex_h,
                                        ) {
                                            // Inv 164 + Inv 172 (E3-C): when an intervening Private offscreen
                                            // Clear/DontCare pass sits between same-target Load passes:
                                            // 1) If unchanged subpass cache hit (and no prior hoisted passes
                                            //    mutated gen state), elide it (`elided_between`).
                                            // 2) Else if provably hazard-free (no reads of `target_root`,
                                            //    no writes to slots, `off_root` unread by `pass_ranges`,
                                            //    attachment-free quad-fast pass), hoist it before `pass_ranges`
                                            //    so adjacent same-target Load passes merge!
                                            let mut skipped_or_hoisted = false;
                                            if pb == 0 {
                                                if let Some(off_tex) = self.peek_private_offscreen_color0(
                                                    cmds[next_idx].1,
                                                    ap.color0_id,
                                                ) {
                                                    if let Ok((mut np, nap)) =
                                                        self.pass(&mut Rd::new(cmds[next_idx].1), false)
                                                    {
                                                        let (du, su) = self.optimize_scratch_depth_stencil(
                                                            &mut np, &cmds, next_idx, next_end,
                                                        );
                                                        if KNOBS.elide_unchanged_subpass {
                                                            let mut cand_reads = IdSet::default();
                                                            self.collect_pass_read_roots(&cmds, next_idx, next_end, &mut cand_reads);
                                                            let elide_safe = subpass_elide_between_safe(
                                                                target_root,
                                                                &hoisted_written_roots,
                                                                &cand_reads,
                                                            );
                                                            if elide_safe {
                                                                if let Some(SubpassElisionPlan::SameTarget {
                                                                    cache_key,
                                                                    digest,
                                                                }) = self.compute_subpass_elision_digest(
                                                                    queue,
                                                                    &np,
                                                                    &nap,
                                                                    &cmds,
                                                                    next_idx,
                                                                    next_end,
                                                                    &cb_gpu_written_bufs,
                                                                    du,
                                                                    su,
                                                                ) {
                                                                    if cache_key.0 != target_root
                                                                        && !hoisted_written_roots.contains(&cache_key.0)
                                                                    {
                                                                        let hit = {
                                                                            let tg = self.tex_gen_state.borrow();
                                                                            let cur_dst_gen = tg.gen_of_root(cache_key.0);
                                                                            tg.subpass_cache.get(&cache_key).is_some_and(|e| {
                                                                                e.dst_gen == cur_dst_gen && e.digest == digest
                                                                            })
                                                                        };
                                                                        if hit {
                                                                            elided_between.push((next_idx, next_end));
                                                                            next_idx = next_end + 1;
                                                                            skipped_or_hoisted = true;
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        if !skipped_or_hoisted
                                                            && hoisted_before.len() < 8
                                                            && self.is_quad_fast_pass(&np, &nap)
                                                        {
                                                            let off_root = self.tex_gen_state.borrow().root_of(off_tex);
                                                            if off_root != target_root
                                                                && !chain_read_roots.contains(&off_root)
                                                                && self
                                                                    .pass_slice_coalesce_hazard(
                                                                        &cmds,
                                                                        next_idx,
                                                                        next_end,
                                                                        ap.color0_id,
                                                                        target_root,
                                                                    )
                                                                    .is_none()
                                                            {
                                                                hoisted_before.push((next_idx, next_end));
                                                                hoisted_written_roots.insert(off_root);
                                                                next_idx = next_end + 1;
                                                                skipped_or_hoisted = true;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            if skipped_or_hoisted {
                                                continue;
                                            }
                                            self.coalesce_rej[3].set(self.coalesce_rej[3].get() + 1);
                                            self.coalesce_peek[pb].set(self.coalesce_peek[pb].get() + 1);
                                            break;
                                        }
                                        if let Some(hb) = self.pass_slice_coalesce_hazard(
                                            &cmds,
                                            next_idx,
                                            next_end,
                                            ap.color0_id,
                                            target_root,
                                        ) {
                                            self.coalesce_rej[4].set(self.coalesce_rej[4].get() + 1);
                                            self.coalesce_haz[hb].set(self.coalesce_haz[hb].get() + 1);
                                            break;
                                        }
                                        let next_has_draws = has_remaining_draws(&cmds, next_idx + 1, next_end);
                                        if KNOBS.scoped_render_area && next_has_draws {
                                            // Inv 166: compute `next_ra` BEFORE the blit guard! Any trailing
                                            // pass whose bounding renderArea is smaller than `min_blit_px`
                                            // (65,536 px once the chain has draws, or 16,384 px if idle CPU
                                            // premul could run) can NEVER trigger `try_decode_1to1_blit`, so
                                            // skip the blit guard and let `rect_union_within_budget` decide.
                                            let next_ra = self.compute_load_render_area(
                                                &PassQuadState::default(),
                                                &cmds,
                                                next_idx + 1,
                                                next_end,
                                                ap.pass_w,
                                                ap.pass_h,
                                                &cb_gpu_written_bufs,
                                            );
                                            let next_allow_cpu_premul =
                                                !chain_has_draws && head_allow_cpu_premul;
                                            let min_blit_px: u64 =
                                                if next_allow_cpu_premul {
                                                    16_384
                                                } else {
                                                    65_536
                                                };
                                            if Self::render_area_can_reach_blit_min_px(next_ra, min_blit_px)
                                                && self.pass_slice_has_blit_candidate(
                                                    &cmds,
                                                    next_idx,
                                                    next_end,
                                                    false,
                                                    next_allow_cpu_premul,
                                                )
                                            {
                                                self.coalesce_rej[7].set(self.coalesce_rej[7].get() + 1);
                                                break;
                                            }
                                            if let Some(a) = accum_ra {
                                                if let Some(b) = next_ra {
                                                    if a[2] == 0 || a[3] == 0 {
                                                        accum_ra = Some(b);
                                                    } else if let Some(u) = Self::rect_union_within_budget(a, b) {
                                                        accum_ra = Some(u);
                                                    } else {
                                                        self.coalesce_rej[5].set(self.coalesce_rej[5].get() + 1);
                                                        break;
                                                    }
                                                } else {
                                                    // Next pass is truly unbounded non-blit full-screen:
                                                    // coalescing saves 1 RP with <= pixels.
                                                    accum_ra = None;
                                                }
                                            }
                                        }
                                        if next_has_draws {
                                            chain_has_draws = true;
                                        }
                                        self.collect_pass_read_roots(&cmds, next_idx, next_end, &mut chain_read_roots);
                                        pass_ranges.push((next_idx, next_end));
                                        next_idx = next_end + 1;
                                    }
                                }
                            }
                        }
                        let last_end = pass_ranges.last().unwrap().1;
                        hoisted_before.retain(|&(_, he)| he < last_end);
                        if pass_ranges.len() > 1 {
                            // Clear single-pass subpass cache token when trailing Load passes merged in.
                            ap.pending_subpass_cache = None;
                            self.coalesced_load_passes
                                .set(self.coalesced_load_passes.get() + (pass_ranges.len() as u64 - 1));
                        }
                        for &(es, ee) in &elided_between {
                            if ee < last_end {
                                if let Some(s) = &mut sum {
                                    for &(pk, pb) in &cmds[es..=ee] {
                                        self.summarize(s, pk, pb);
                                    }
                                }
                                self.unchanged_subpasses_elided
                                    .set(self.unchanged_subpasses_elided.get() + 1);
                            }
                        }
                        // Inv 172 (E3-C) + Inv 176 (L2-C): execute hoisted Private offscreen passes in
                        // exact original order BEFORE the coalesced `pass_ranges` chain, checking
                        // unchanged-subpass elision & populating `pending_subpass_cache` as each
                        // earlier hoisted pass finalizes `tex_gen_state`.
                        for &(hs, he) in &hoisted_before {
                            let (mut hp, mut hap) = self
                                .pass(&mut Rd::new(cmds[hs].1), false)
                                .map_err(|e| format!("hoisted render pass: {e}"))?;
                            let (h_du, h_su) = self.optimize_scratch_depth_stencil(&mut hp, &cmds, hs, he);
                            if KNOBS.elide_unchanged_subpass {
                                if let Some(SubpassElisionPlan::SameTarget { cache_key, digest }) =
                                    self.compute_subpass_elision_digest(
                                        queue,
                                        &hp,
                                        &hap,
                                        &cmds,
                                        hs,
                                        he,
                                        &cb_gpu_written_bufs,
                                        h_du,
                                        h_su,
                                    )
                                {
                                    let hit = {
                                        let tg = self.tex_gen_state.borrow();
                                        let cur_dst_gen = tg.gen_of_root(cache_key.0);
                                        tg.subpass_cache
                                            .get(&cache_key)
                                            .is_some_and(|e| e.dst_gen == cur_dst_gen && e.digest == digest)
                                    };
                                    if hit {
                                        if let Some(s) = &mut sum {
                                            for &(pk, pb) in &cmds[hs..=he] {
                                                self.summarize(s, pk, pb);
                                            }
                                        }
                                        self.unchanged_subpasses_elided
                                            .set(self.unchanged_subpasses_elided.get() + 1);
                                        continue;
                                    }
                                    hap.pending_subpass_cache = Some((cache_key, digest));
                                }
                            }
                            for &(pk, pb) in &cmds[hs..=he] {
                                if let Some(s) = &mut sum {
                                    self.summarize(s, pk, pb);
                                }
                                if track_sync {
                                    self.sync.record_command(&mut self.cb_access, pk, pb);
                                }
                            }
                            let hap_color0 = hap.color0_id;
                            self.execute_quad_fast_pass(
                                &cb,
                                id,
                                &cmds,
                                &[(hs, he)],
                                &mut hp,
                                &mut hap,
                                &mut rp_count,
                                &cb_gpu_written_bufs,
                                &mut cb_has_gpu_work,
                                cb_has_unsignaled_wait,
                                &mut cb_gpu_touched_roots,
                                cb_gpu_touched_all,
                            )?;
                            if hap_color0 != 0 {
                                let hroot = self.tex_gen_state.borrow().root_of(hap_color0);
                                cb_gpu_touched_roots.insert(hroot);
                            }
                            self.collect_pass_read_roots(&cmds, hs, he, &mut cb_gpu_touched_roots);
                        }
                        for &(ps, pe) in &pass_ranges {
                            for &(pk, pb) in &cmds[ps..=pe] {
                                if let Some(s) = &mut sum {
                                    self.summarize(s, pk, pb);
                                }
                                if track_sync {
                                    self.sync.record_command(&mut self.cb_access, pk, pb);
                                }
                            }
                        }
                        active_pass = ap;
                        let pass_color0 = active_pass.color0_id;
                        self.execute_quad_fast_pass(
                            &cb,
                            id,
                            &cmds,
                            &pass_ranges,
                            &mut pass,
                            &mut active_pass,
                            &mut rp_count,
                            &cb_gpu_written_bufs,
                            &mut cb_has_gpu_work,
                            cb_has_unsignaled_wait,
                            &mut cb_gpu_touched_roots,
                            cb_gpu_touched_all,
                        )?;
                        if pass_color0 != 0 {
                            let proot = self.tex_gen_state.borrow().root_of(pass_color0);
                            cb_gpu_touched_roots.insert(proot);
                        }
                        for &(ps, pe) in &pass_ranges {
                            self.collect_pass_read_roots(&cmds, ps, pe, &mut cb_gpu_touched_roots);
                        }
                        cmd_idx = last_end + 1;
                        continue;
                    }
                }
                cb_has_gpu_work = true;
                cb_gpu_touched_all = true;
                if let Some(s) = &mut sum {
                    self.summarize(s, kind, body);
                }
                if track_sync {
                    self.sync.record_command(&mut self.cb_access, kind, body);
                }
                enc.end()?;
                self.dksv_pass.borrow_mut().clear_render();
                self.finalize_active_pass(&mut active_pass);
                rp_count += 1;
                active_pass = ap;
                if render_debug {
                    let resolves = pass.color_attachments.iter().any(|a| a.resolve_texture.is_some());
                    let wanted =
                        KNOBS.dump_ids.as_ref().is_none_or(|ids| LAST_PASS_IDS.with(|v| v.borrow().iter().any(|t| ids.contains(t)))) && (!KNOBS.dump_resolves || resolves) && KNOBS.dump_started();
                    if dump_dir.is_some() && wanted {
                        dump_targets = pass
                            .color_attachments
                            .iter()
                            .filter_map(|a| match &a.resolve_texture {
                                Some(r) => Some((r.clone(), a.resolve_level as u64)),
                                None => a.texture.clone().map(|t| (t, a.level as u64)),
                            })
                            .collect();
                    }
                    SKIP_PASS_RESOLVES.with(|c| c.set(resolves));
                    SKIP_PASS.with(|c| c.set(KNOBS.skip_resolve_draws && resolves));
                }
                self.skip_draws.set(false);
                enc = Enc::Render(Box::new(cb.render_command_encoder(&pass).map_err(err("render encoder"))?));
                cmd_idx += 1;
                continue;
            }
            if let Some(s) = &mut sum {
                self.summarize(s, kind, body);
            }
            if track_sync {
                self.sync.record_command(&mut self.cb_access, kind, body);
            }
            if KNOBS.quad_blit_bypass || KNOBS.elide_unchanged_subpass {
                match kind {
                    C_COPY_BB => {
                        let mut dc = Rd::new(body);
                        let (_s, _so, d) = (dc.u64(), dc.u64(), dc.u64());
                        if d != 0 {
                            cb_gpu_written_bufs.insert(d);
                            self.pending_gpu_written_bufs.insert(d);
                        }
                    }
                    C_COPY_TB => {
                        let mut dc = Rd::new(body);
                        let _ = dc.bytes(8 + 8 + 6 * 8);
                        let d = dc.u64();
                        if d != 0 {
                            cb_gpu_written_bufs.insert(d);
                            self.pending_gpu_written_bufs.insert(d);
                        }
                    }
                    C_FILL | C_CS_BUFFER => {
                        let mut dc = Rd::new(body);
                        let b = dc.u64();
                        if b != 0 {
                            cb_gpu_written_bufs.insert(b);
                            self.pending_gpu_written_bufs.insert(b);
                        }
                    }
                    C_CS_USE | C_RE_USE => {
                        let mut dc = Rd::new(body);
                        let (res, raw_usage, is_tex) = (dc.u64(), dc.u32(), dc.u32());
                        if is_tex == 0 && (raw_usage & 2) != 0 && res != 0 {
                            cb_gpu_written_bufs.insert(res);
                            self.pending_gpu_written_bufs.insert(res);
                        }
                    }
                    _ => {}
                }
            }
            let mut c = Rd::new(body);
            if self.log {
                eprintln!("mtlvk: cb {id:#x}: command {kind} ({} bytes)", body.len());
            }
            match kind {
                C_COPY_BB | C_COPY_BT | C_COPY_TB | C_COPY_TT | C_FILL | C_MIPMAPS => {
                    cb_has_gpu_work = true;
                    cb_gpu_touched_all = true;
                    if !matches!(enc, Enc::Blit(_)) {
                        enc.end()?;
                        self.finalize_active_pass(&mut active_pass);
                        enc = Enc::Blit(Box::new(cb.blit_command_encoder().map_err(err("blit encoder"))?));
                    }
                    let Enc::Blit(enc) = &mut enc else { unreachable!() };
                    self.blit_command(enc, kind, &mut c)?;
                }
                C_CS_BEGIN => {
                    cb_has_gpu_work = true;
                    cb_gpu_touched_all = true;
                    enc.end()?;
                    self.dksv_pass.borrow_mut().clear_compute();
                    self.finalize_active_pass(&mut active_pass);
                    let dt = if c.u32() == 1 { DispatchType::Concurrent } else { DispatchType::Serial };
                    self.skip_draws.set(false);
                    let mut ce = cb.compute_command_encoder(dt).map_err(err("compute encoder"))?;
                    // x86Sim: Apple's simulator fetches a [[stage_in]] kernel's elements on an encoder that never
                    // set a stage-in region (origin 0, nothing clamped); the runtime wants one set
                    ce.set_stage_in_region(Region { origin: [0; 3], size: [0; 3] });
                    enc = Enc::Compute(Box::new(ce));
                }
                C_CS_END => {
                    enc.end()?;
                    self.dksv_pass.borrow_mut().clear_compute();
                    // x86Sim: MTLVK_DUMP_PASSES also dumps the textures a compute encoder bound (every level)
                    if let Some(dir) = dump_dir.filter(|_| KNOBS.dump_compute && !dump_targets.is_empty() && DUMPED.load(std::sync::atomic::Ordering::Relaxed) < 400) {
                        let ts = std::mem::take(&mut dump_targets);
                        for (t, _) in ts {
                            for l in 0..t.descriptor().mipmap_level_count as u64 {
                                dump_targets.push((t.clone(), l));
                            }
                        }
                        self.dump_now(&cb, &mut dump_targets, &mut dumps, dir, id, npass, "cs")?;
                        npass += 1;
                    }
                    dump_targets.clear();
                }
                // Every compute encoder command (C_CS_END, matched above, ends one); a new one is numbered
                // after the last, so this range takes it (C_CS_STAGE_IN_REGION was left out of a list here
                // once, and every command buffer that set a stage-in region failed as "unknown command 23").
                C_CS_PIPELINE..=C_CS_LAST => {
                    if KNOBS.dump_compute {
                        self.dump_compute_command(id, kind, body, &mut dump_targets);
                    }
                    let Enc::Compute(ce) = &mut enc else {
                        return Err(format!("compute command {kind} outside a compute encoder"));
                    };
                    self.compute_command(ce, kind, &mut c).map_err(|e| format!("compute command {kind}: {e}"))?;
                }
                C_RE_END => {
                    enc.end()?;
                    self.dksv_pass.borrow_mut().clear_render();
                    let captured_alpha = active_pass.pass_alpha;
                    let pending_shadow = active_pass.pending_shadow_capture.take();
                    self.finalize_active_pass(&mut active_pass);
                    if let Some((shadow_key, dst_id)) = pending_shadow {
                        if self.capture_pass_shadow(&cb, dst_id, shadow_key, captured_alpha) {
                            cb_has_gpu_work = true;
                        }
                    }
                    if render_debug {
                        SAMPLED_MATCH.with(|c| c.set(false));
                        let sampled: Vec<(Texture, u64)> = SAMPLED.with(|v| v.borrow_mut().drain(..).collect());
                        if !sampled.is_empty() && dump_dir.is_some() && KNOBS.dump_started() {
                            dump_targets.extend(sampled);
                        }
                        if let Some(dir) = dump_dir {
                            if DUMPED.load(std::sync::atomic::Ordering::Relaxed) < KNOBS.dump_max && !dump_targets.is_empty() {
                                self.dump_now(&cb, &mut dump_targets, &mut dumps, dir, id, npass, "p")?;
                            }
                            npass += 1;
                        }
                    }
                }
                // Every render encoder command (C_RE_END, matched above, ends one), as the compute range.
                C_RE_PIPELINE..=C_RE_LAST => {
                    let Enc::Render(re) = &mut enc else {
                        return Err(format!("render command {kind} outside a render encoder"));
                    };
                    self.render_command(re, kind, &mut c, &mut active_pass, &cb_gpu_written_bufs, render_debug)
                        .map_err(|e| format!("render command {kind}: {e}"))?;
                }
                C_SIGNAL | C_WAIT => {
                    enc.end()?;
                    self.finalize_active_pass(&mut active_pass);
                    if kind == C_SIGNAL {
                        let (e, v) = (c.u64(), c.u64());
                        let ev = self.event(e)?;
                        cb.encode_signal_event(ev.as_event(), v).map_err(err("signal"))?;
                        cb_signaled.entry(e).and_modify(|cur| *cur = (*cur).max(v)).or_insert(v);
                        cb_has_signal = true;
                        cb_has_gpu_work = true;
                        cb_gpu_touched_all = true;
                    } else {
                        let Some((e, v, timeout_ms)) = parse_c_wait(body) else {
                            return Err("truncated wait command".into());
                        };
                        let ev = self.event(e)?.clone();
                        let intra_cb_satisfied = cb_signaled.get(&e).copied().unwrap_or(0) >= v;
                        let deadline_opt = timeout_ms.and_then(|ms| {
                            std::time::Instant::now().checked_add(std::time::Duration::from_millis(ms))
                        });
                        if let Some(deadline) = deadline_opt {
                            if ev.signaled_value() < v && !intra_cb_satisfied {
                                // Synthetic timeline gate unblocks Vulkan on timeout without mutating `ev`.
                                // Note: trailing GPU commands encoded after C_WAIT in this same CB still run once
                                // `gate` releases, while EV_CB_DONE reports (Error, Timeout) and skips host readbacks.
                                let gate = self.device.new_shared_event().map_err(err("timed wait gate"))?;
                                cb.encode_wait_for_event(gate.as_event(), 1).map_err(err("timed wait"))?;
                                cb_has_unsignaled_wait = true;
                                pending_timed_waits.push(PendingTimedWait {
                                    ev,
                                    target: v,
                                    gate,
                                    deadline,
                                    timed_out: cb_timed_out.clone(),
                                    conn_closed: self.conn_closed.clone(),
                                });
                            } else {
                                cb.encode_wait_for_event(ev.as_event(), v).map_err(err("wait"))?;
                            }
                        } else {
                            if !intra_cb_satisfied && ev.signaled_value() < v {
                                cb_has_unsignaled_wait = true;
                            }
                            cb.encode_wait_for_event(ev.as_event(), v).map_err(err("wait"))?;
                        }
                    }
                }
                C_TOUCH => {
                    let n = c.u32();
                    c.u32();
                    if c.short || (n as usize) > c.b.len().saturating_sub(c.at) / 8 {
                        return Err("truncated touch list".into());
                    }
                    for _ in 0..n {
                        let rid = c.u64();
                        if c.short {
                            return Err("truncated touch list".into());
                        }
                        if rid != 0 {
                            self.touch(rid);
                            if (KNOBS.quad_blit_bypass || KNOBS.elide_unchanged_subpass)
                                && matches!(self.objs.get(&rid), Some(Obj::Buf(_)))
                            {
                                cb_gpu_written_bufs.insert(rid);
                                self.pending_gpu_written_bufs.insert(rid);
                            }
                        }
                    }
                    if c.short {
                        return Err("truncated touch list".into());
                    }
                }
                k => return Err(format!("unknown command {k}")),
            }
            cmd_idx += 1;
        }
        enc.end()?;
        self.finalize_active_pass(&mut active_pass);
        let written = std::mem::take(&mut *self.written.borrow_mut());
        let mut proxy_ranges: IdMap<(u64, u64)> = IdMap::default();
        let mut written_proxy_roots: IdSet = IdSet::default();
        let mut writebacks = self.surface_diag.as_ref().map(|_| ProxyBlits::default());
        if !written.is_empty() {
            let mut planned = Vec::with_capacity(written.len());
            for (tex_id, region) in written {
                if let (Some(p), Ok(v)) = (self.proxies.get(&tex_id), self.tex(tex_id)) {
                    let desc = v.descriptor();
                    let bpp = uncompressed_bpp(desc.pixel_format);
                    // On `CAP_PUSH_READBACK` (`track_push`), `EV_BUF_DATA` streams a single contiguous
                    // 1D byte range `[y0*bpr .. y1*bpr)`. Widen partial-width dirty rects horizontally
                    // to full scanlines `[0..desc.width, y0..y1)` so `EV_BUF_DATA` never pushes stale
                    // or zero left/right margin bytes from `p.buf` over valid guest pixels.
                    let copy_region = match region {
                        DirtyRegion::Rect { x0, y0, x1, y1 }
                            if track_push && x0 < x1 && x0 < desc.width && (x0 > 0 || x1 < desc.width) =>
                        {
                            DirtyRegion::Rect { x0: 0, y0, x1: desc.width, y1 }
                        }
                        other => other,
                    };
                    if let Some((origin, size, layout)) = clamped_proxy_copy(
                        copy_region,
                        desc.width,
                        desc.height,
                        bpp,
                        p.offset,
                        p.bpr,
                        p.buf.length(),
                    ) {
                        if track_push {
                            let row_bytes = if bpp > 0 {
                                u64::from(size[0]).saturating_mul(bpp)
                            } else {
                                layout.bytes_per_row
                            };
                            let span = if size[1] <= 1 {
                                row_bytes
                            } else {
                                u64::from(size[1] - 1)
                                    .saturating_mul(layout.bytes_per_row)
                                    .saturating_add(row_bytes)
                            };
                            let start = layout.offset.min(p.buf.length());
                            let end = start.saturating_add(span).min(p.buf.length());
                            proxy_ranges
                                .entry(p.buf_id)
                                .and_modify(|(s, e)| {
                                    *s = (*s).min(start);
                                    *e = (*e).max(end);
                                })
                                .or_insert((start, end));
                            written_proxy_roots.insert(tex_id);
                        }
                        cb_gpu_touched_roots.insert(tex_id);
                        cb_gpu_touched_roots.insert(p.buf_id);
                        planned.push((v, p, origin, size, layout));
                    }
                }
            }
            if !planned.is_empty() {
                cb_has_gpu_work = true;
                if let Some(s) = &mut sum {
                    s.proxy_copies = planned.len();
                }
                let mut be = cb.blit_command_encoder().map_err(err("blit encoder"))?;
                let mut r = Ok(());
                for (v, p, origin, size, layout) in planned {
                    let copy = be
                        .copy_from_texture_to_buffer(v, place(0, 0, origin), size, &p.buf, layout)
                        .map_err(err("copy back"));
                    r = r.and(copy);
                    if let Some(diag) = &mut writebacks {
                        // These totals are published only if every blit and the commit succeed.
                        diag.record(v);
                    }
                }
                be.end_encoding();
                r?;
            }
        }
        // x86Sim: selective mirror sync — copy to_gpu only for (ReadSet ∪ WriteSet ∪ exposed) and to_host
        // only for (WriteSet ∪ exposed), skipping untouched mirrors and read-only to_host copies.
        let to_host_mirrors: Vec<MirrorSnapshot> = if track_mirrors {
            let (to_gpu_ids, to_host_ids) = self.sync.select_sync_ids(&self.cb_access, &self.mirrors);
            // Serialize before mutating a mirrored buffer or its shared `sent` snapshot while a prior
            // pipelined CB referencing that mirror is still executing on the GPU.
            if self.in_flight_gpu_cbs.count() > 0
                && (to_gpu_ids.iter().any(|&mid| self.buf_needs_drain_in_flight(mid))
                    || to_host_ids.iter().any(|&mid| self.buf_needs_drain_in_flight(mid)))
            {
                self.drain_in_flight_guest_cbs();
            }
            let mut snaps = Vec::with_capacity(to_host_ids.len());
            for &mid in &to_gpu_ids {
                self.drain_helper_if_reading(mid)?;
                if let Some(m) = self.mirrors.get(&mid) {
                    if to_host_ids.contains(&mid) {
                        snaps.push(m.to_gpu_snapshot());
                    } else {
                        m.to_gpu();
                    }
                }
            }
            for &mid in &to_host_ids {
                if !to_gpu_ids.contains(&mid) {
                    self.drain_helper_if_reading(mid)?;
                    if let Some(m) = self.mirrors.get(&mid) {
                        snaps.push(m.snapshot_gpu());
                    }
                }
            }
            snaps
        } else {
            Vec::new()
        };
        // x86Sim (CAP_PUSH_READBACK): proactively stream GPU-written copied buffer ranges ahead of
        // EV_CB_DONE so metalhostd/libvkmtl avoids a synchronous BUF_READ round-trip per frame.
        // For non-proxy shader-written shared buffers <= MAX_DIFF_READBACK_BYTES that are idle before
        // commit, snapshot pre-CB bytes so we emit ONLY the exact byte spans the GPU actually modified
        // (preventing stale full-buffer EV_BUF_DATA from clobbering concurrent CPU ring-buffer writes).
        let push_readbacks: Vec<(u64, Buffer, u64, u64, Option<Vec<u8>>)> = if track_push {
            let (_, push_ids) = self.sync.select_sync_ids(&self.cb_access, &self.copied_bufs);
            let mut out_push = Vec::with_capacity(push_ids.len());
            for buf_id in push_ids {
                let Some(buf) = self.copied_bufs.get(&buf_id) else {
                    continue;
                };
                let can_use_proxy_range = !self.sync.exposed.contains(&buf_id)
                    && !self.cb_access.buf_writes.contains(&buf_id)
                    && proxy_ranges.contains_key(&buf_id)
                    && self.cb_access.tex_writes.iter().all(|&tid| {
                        self.sync.backing_buf(tid) != Some(buf_id)
                            || written_proxy_roots.contains(self.proxy_views.get(&tid).unwrap_or(&tid))
                    });
                let (off, len) = if can_use_proxy_range {
                    let (s, e) = proxy_ranges[&buf_id];
                    (s, e.saturating_sub(s))
                } else {
                    (0u64, buf.length())
                };
                if let Ok(len_u) = usize::try_from(len) {
                    if len_u <= MAX_PUSH_READBACK_BYTES {
                        // Only diff buffers guaranteed to have been uploaded via pre-CB `pushToGPU` and idle
                        // across all prior in-flight CBs. Exclude any buffer written through a texture
                        // (`tex_writes`) because small `< 200k px` IOSurface `TexOverBuf` Clear/DontCare
                        // render targets elide pre-CB `pushToGPU` (`VK_SYNC_FULL_OVERWRITE`), leaving host
                        // bytes stale relative to guest CPU pixels.
                        let has_tex_write_on_buf = self
                            .cb_access
                            .tex_writes
                            .iter()
                            .any(|&tid| self.sync.backing_buf(tid) == Some(buf_id));
                        let pre_snapshot = if !can_use_proxy_range
                            && !has_tex_write_on_buf
                            && off == 0
                            && len_u > 0
                            && len_u <= MAX_DIFF_READBACK_BYTES
                            && !self.buf_is_in_flight(buf_id)
                            && !self.helper_written_bufs.contains(&buf_id)
                        {
                            buf.contents().and_then(|ptr| {
                                let total = buf.length() as usize;
                                (len_u <= total).then(|| {
                                    // SAFETY: `buf` is idle across prior in-flight CBs (`!in_flight_bufs`,
                                    // `!helper_written_bufs`) and `len_u <= buf.length()`.
                                    unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len_u) }.to_vec()
                                })
                            })
                        } else {
                            None
                        };
                        out_push.push((buf_id, buf.clone(), off, len, pre_snapshot));
                    }
                }
            }
            out_push
        } else {
            Vec::new()
        };
        if !dumps.is_empty() {
            DUMPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let out = self.out.clone();
        let qstat = self.queue_stats.entry(queue).or_insert_with(|| Arc::new(QueueStat::default())).clone();
        // Inv 148 Rank 3: zero-work CB submit elision & FIFO completion chaining.
        // A CB with no GPU commands, no unsignaled event wait, no host mirror readback, and no dumps has no Vulkan
        // work to submit. Complete immediately if the queue is idle, or chain `EV_CB_DONE` behind the queue's tail
        // in-flight GPU CB to preserve exact Metal FIFO completion ordering without a `vkQueueSubmit` + fence wakeup.
        if !cb_has_gpu_work && !cb_has_unsignaled_wait && to_host_mirrors.is_empty() && push_readbacks.is_empty() && dumps.is_empty() {
            self.empty_cbs_elided += 1;
            qstat.cbs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let chained = self.queue_tails.get(&queue).is_some_and(|tail| {
                let mut guard = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(pending) = guard.as_mut() {
                    pending.push(id);
                    true
                } else {
                    false
                }
            });
            if !chained {
                let ev = encode_cb_done(id, 4, 0, 0.0, 0.0);
                out(EV_CB_DONE, 0, &ev);
            }
            cmds.clear();
            if cmds.capacity() > 4096 {
                cmds.shrink_to(4096);
            }
            self.cmds_scratch = cmds.into_iter().map(|_| unreachable!()).collect();
            return Ok(());
        }
        let flight = begin_flight();
        let qstat_start = std::time::Instant::now();
        let t_commit = (*TIMING).then(|| std::sync::Arc::new(std::sync::OnceLock::<std::time::Instant>::new()));
        let t_commit2 = t_commit.clone();
        // Noted before add_completed_handler/commit: avoids per-CB Arc<OnceLock<u64>> allocation;
        // cleaned up on error paths below if either call fails.
        let token = if hang_on { crate::hang::committed(self.conn, id, sum) } else { 0 };
        // Collect unique buffer IDs referenced by this CB so completion releases only this CB's
        // references (enabling per-buffer pre_snapshot diffing & non-stalling BUF_WRITE under pipelining).
        let (cb_blocking_bufs, cb_wait_exposed_bufs) = classify_cb_tracked_bufs(
            track_sync,
            cb_has_unsignaled_wait,
            &self.cb_access.reads,
            &self.cb_access.writes,
            &self.sync.exposed,
            &cb_gpu_written_bufs,
            proxy_ranges.keys(),
        );
        let buf_counts_ref = self.in_flight_buf_counts.clone();
        let buf_counts_nonempty_ref = self.in_flight_buf_counts_nonempty.clone();
        if !cb_blocking_bufs.is_empty() || !cb_wait_exposed_bufs.is_empty() {
            let mut m = buf_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            inc_in_flight_bufs(&mut m, &cb_blocking_bufs, &cb_wait_exposed_bufs);
            buf_counts_nonempty_ref.store(true, std::sync::atomic::Ordering::Release);
        }
        let buf_counts_done = buf_counts_ref.clone();
        let buf_counts_nonempty_done = buf_counts_nonempty_ref.clone();
        let cb_blocking_bufs_err = cb_blocking_bufs.clone();
        let cb_wait_exposed_bufs_err = cb_wait_exposed_bufs.clone();
        let cb_signaled_events: Vec<u64> = cb_signaled.keys().copied().collect();
        let ev_sig_counts_ref = self.in_flight_event_signals.clone();
        if !cb_signaled_events.is_empty() {
            let mut m = ev_sig_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for &eid in &cb_signaled_events {
                *m.entry(eid).or_insert(0) += 1;
            }
        }
        let ev_sig_counts_done = ev_sig_counts_ref.clone();
        let cb_signaled_events_err = cb_signaled_events.clone();
        // Track per-surface in-flight GPU ops across connections so CPU SIMD broker blits on
        // sibling connections (e.g. backboardd compositing double-buffered IOSurfaces at 2x)
        // never race with active GPU work on the SAME surface and never stall on unrelated surfaces.
        let cb_tracked_planes = self.collect_cb_broker_planes(&cmds, &cb_gpu_touched_roots, &cb_blocking_bufs);
        // Unified M3.2 / TexShared CB retirement sequence: stamp every texture referenced directly
        // OR via buffer-backed aliasing (`sync.textures_backed_by`), and record `last_unbound_cb_seq`
        // whenever bindless/unbound access is possible (`cb_gpu_touched_all`, `!client_has_touch`,
        // or any pipeline in `pipe_reads_unbound`) so `TexShared` recycling can NEVER race GPU reads.
        let cb_retire_seq = self.cb_retirement.begin_cb();
        let mut cb_has_unbound = cb_gpu_touched_all || !self.client_has_touch;
        for &(kind, body) in &cmds {
            if matches!(kind, C_RE_PIPELINE | C_CS_PIPELINE) && body.len() >= 8 {
                let pid = u64::from_le_bytes(body[0..8].try_into().unwrap());
                if self.pipe_reads_unbound.contains(&pid) {
                    cb_has_unbound = true;
                    break;
                }
            }
        }
        if cb_has_unbound {
            self.last_unbound_cb_seq = cb_retire_seq;
        }
        {
            let tg = self.tex_gen_state.borrow();
            let mut stamp_tex = |tid: u64| {
                self.tex_last_cb_seq.insert(tid, cb_retire_seq);
                let root = tg.root_of(tid);
                if root != 0 && root != tid {
                    self.tex_last_cb_seq.insert(root, cb_retire_seq);
                }
            };
            let mut note_res = |rid: u64| {
                if rid == 0 {
                    return;
                }
                match self.objs.get(&rid) {
                    Some(Obj::Tex(_)) => stamp_tex(rid),
                    Some(Obj::Buf(_)) => {
                        for tid in self.sync.textures_backed_by(rid) {
                            stamp_tex(tid);
                        }
                    }
                    _ => {}
                }
            };
            for &rid in &cb_gpu_touched_roots {
                note_res(rid);
            }
            Self::for_each_cmd_resource_id(&cmds, note_res);
        }
        let cb_retirement_done = self.cb_retirement.clone();
        let cb_retirement_err = self.cb_retirement.clone();
        cmds.clear();
        if cmds.capacity() > 4096 {
            cmds.shrink_to(4096);
        }
        self.cmds_scratch = cmds.into_iter().map(|_| unreachable!()).collect();
        for plane in &cb_tracked_planes {
            plane.inc_in_flight_gpu_ops();
        }
        let cb_tracked_planes_err = cb_tracked_planes.clone();
        let in_flight = self.in_flight_gpu_cbs.clone();
        in_flight.inc();
        let in_flight_done = in_flight.clone();
        let tail_chain: Arc<std::sync::Mutex<Option<Vec<u64>>>> = Arc::new(std::sync::Mutex::new(Some(Vec::new())));
        let tail_chain_done = tail_chain.clone();
        let cb_timed_out_done = cb_timed_out.clone();
        cb.add_completed_handler(move |cb: &CommandBuffer| {
            // Keep `in_flight` elevated until `dumps`, `to_host_mirrors`, and `push_readbacks` have
            // finished reading `buf.contents()`, preventing concurrent `BUF_WRITE` overwrites/UB.
            let in_flight_guard = InFlightGuard(in_flight_done.clone());
            let _cb_retire_guard = CbRetirementGuard {
                state: cb_retirement_done,
                seq: cb_retire_seq,
            };
            // Release per-surface GPU refcounts once this CB finishes (via drop guard).
            let _plane_ref_guard = PlaneRefGuard(cb_tracked_planes);
            // Release per-buffer in-flight refcounts after GPU + readback copies finish (via drop guard).
            struct BufRefGuard {
                map: Arc<Mutex<IdMap<InFlightBufCount>>>,
                nonempty: Arc<std::sync::atomic::AtomicBool>,
                blocking: Vec<u64>,
                wait_exposed: Vec<u64>,
            }
            impl Drop for BufRefGuard {
                fn drop(&mut self) {
                    if !self.blocking.is_empty() || !self.wait_exposed.is_empty() {
                        let mut m = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        dec_in_flight_bufs(&mut m, &self.blocking, &self.wait_exposed);
                        if m.is_empty() {
                            self.nonempty.store(false, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            }
            let _buf_ref_guard = BufRefGuard {
                map: buf_counts_done,
                nonempty: buf_counts_nonempty_done,
                blocking: cb_blocking_bufs,
                wait_exposed: cb_wait_exposed_bufs,
            };
            struct EvSigRefGuard {
                map: Arc<Mutex<IdMap<u32>>>,
                ids: Vec<u64>,
            }
            impl Drop for EvSigRefGuard {
                fn drop(&mut self) {
                    if !self.ids.is_empty() {
                        let mut m = self.map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        for &eid in &self.ids {
                            if let Some(c) = m.get_mut(&eid) {
                                if *c <= 1 {
                                    m.remove(&eid);
                                } else {
                                    *c -= 1;
                                }
                            }
                        }
                    }
                }
            }
            let _ev_sig_ref_guard = EvSigRefGuard {
                map: ev_sig_counts_done,
                ids: cb_signaled_events,
            };
            // GPU execution has already retired; release the submission epoch before any blocking socket/file I/O.
            drop(flight);
            qstat.cbs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            qstat.passes.fetch_add(rp_count, std::sync::atomic::Ordering::Relaxed);
            qstat.wall_ns.fetch_add(qstat_start.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            let timed_out = cb_timed_out_done.load(std::sync::atomic::Ordering::Acquire);
            if token != 0 {
                crate::hang::done(token, !timed_out && matches!(cb.status(), CommandBufferStatus::Completed));
            }
            if let Some(t_recv) = t_recv {
                let now = std::time::Instant::now();
                let tc = t_commit2.as_ref().and_then(|l| l.get().copied()).unwrap_or(now);
                let gpu = cb.gpu_end_time().saturating_sub(cb.gpu_start_time()) as f64 / 1e6;
                timing_add((tc - t_recv).as_secs_f64() * 1000.0, (now - tc).as_secs_f64() * 1000.0, gpu);
            }
            let ok = !timed_out && matches!(cb.status(), CommandBufferStatus::Completed);
            if !timed_out {
                for (name, b) in &dumps {
                    if let Some(c) = b.contents() {
                        // SAFETY: the buffer's own length.
                        let _ = std::fs::write(name, unsafe { std::slice::from_raw_parts(c.as_ptr(), b.length() as usize) });
                    }
                }
                for snap in to_host_mirrors {
                    snap.to_host();
                }
            }
            if ok {
                let emit_buf_data = |buf_id: u64, send_off: u64, slice: &[u8]| {
                    let send_len = slice.len() as u64;
                    thread_local! {
                        static PUSH_READBACK_SCRATCH: std::cell::RefCell<Vec<u8>> =
                            std::cell::RefCell::new(Vec::new());
                    }
                    let need = 32 + slice.len();
                    PUSH_READBACK_SCRATCH.with(|cell| {
                        if let Ok(mut frame) = cell.try_borrow_mut() {
                            frame.clear();
                            frame.reserve(need);
                            frame.extend_from_slice(&id.to_le_bytes());
                            frame.extend_from_slice(&buf_id.to_le_bytes());
                            frame.extend_from_slice(&send_off.to_le_bytes());
                            frame.extend_from_slice(&send_len.to_le_bytes());
                            frame.extend_from_slice(slice);
                            out(EV_BUF_DATA, 0, &frame);
                            if frame.capacity() > 8 * 1024 * 1024 {
                                frame.clear();
                                frame.shrink_to_fit();
                            }
                        } else {
                            let mut frame = Vec::with_capacity(need);
                            frame.extend_from_slice(&id.to_le_bytes());
                            frame.extend_from_slice(&buf_id.to_le_bytes());
                            frame.extend_from_slice(&send_off.to_le_bytes());
                            frame.extend_from_slice(&send_len.to_le_bytes());
                            frame.extend_from_slice(slice);
                            out(EV_BUF_DATA, 0, &frame);
                        }
                    });
                };
                for (buf_id, buf, off, len, pre_snapshot) in &push_readbacks {
                    if let Some(ptr) = buf.contents() {
                        let total = buf.length() as usize;
                        let off_u = *off as usize;
                        let len_u = *len as usize;
                        if off_u <= total && len_u <= total - off_u {
                            // SAFETY: GPU CB has completed (`add_completed_handler`), `buf` is cloned/alive,
                            // and `off_u..off_u + len_u` is bounds-checked within `buf.length()`.
                            let slice = unsafe { std::slice::from_raw_parts(ptr.as_ptr().add(off_u), len_u) };
                            if let Some(pre) = pre_snapshot {
                                if pre.len() == slice.len() {
                                    let spans = diff_changed_spans(pre, slice);
                                    if spans.is_empty() {
                                        // Zero bytes modified on GPU: send a 0-length ack so guest marks
                                        // the buffer pushed and skips synchronous BUF_READ fallback.
                                        emit_buf_data(*buf_id, 0, &[]);
                                    } else {
                                        for (s, e) in spans {
                                            emit_buf_data(*buf_id, off + s as u64, &slice[s..e]);
                                        }
                                    }
                                    continue;
                                }
                            }
                            emit_buf_data(*buf_id, *off, slice);
                        }
                    }
                }
            }
            // All host-visible buffer reads (`dumps`, `to_host_mirrors`, `push_readbacks`) are complete.
            // Drop per-buffer & per-surface refcounts BEFORE decrementing `in_flight_gpu_cbs` and sending `EV_CB_DONE`,
            // so a subsequent commit/BUF_WRITE/CPU broker blit can never race with our decrement.
            drop(_buf_ref_guard);
            drop(_ev_sig_ref_guard);
            drop(_plane_ref_guard);
            drop(_cb_retire_guard);
            drop(in_flight_guard);
            if cb_has_signal && !timed_out {
                notify_wait_timeout_monitor();
            }
            let (done_status, done_error) = if timed_out {
                (5u32, 2u32) // MTLCommandBufferStatusError, MTLCommandBufferErrorTimeout
            } else if ok {
                (4u32, 0u32)
            } else {
                (5u32, 1u32)
            };
            let ev = encode_cb_done(
                id,
                done_status,
                done_error,
                cb.gpu_start_time() as f64 / 1e9,
                cb.gpu_end_time() as f64 / 1e9,
            );
            out(EV_CB_DONE, 0, &ev);
            let deferred = tail_chain_done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
            if let Some(ids) = deferred {
                for empty_id in ids {
                    let empty_ev = encode_cb_done(empty_id, 4, 0, 0.0, 0.0);
                    out(EV_CB_DONE, 0, &empty_ev);
                }
            }
        })
        .inspect_err(|_| {
            if !cb_blocking_bufs_err.is_empty() || !cb_wait_exposed_bufs_err.is_empty() {
                let mut m = buf_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                dec_in_flight_bufs(&mut m, &cb_blocking_bufs_err, &cb_wait_exposed_bufs_err);
                if m.is_empty() {
                    buf_counts_nonempty_ref.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            for plane in &cb_tracked_planes_err {
                plane.dec_in_flight_gpu_ops();
            }
            if !cb_signaled_events_err.is_empty() {
                let mut m = ev_sig_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                for &eid in &cb_signaled_events_err {
                    if let Some(c) = m.get_mut(&eid) {
                        if *c <= 1 {
                            m.remove(&eid);
                        } else {
                            *c -= 1;
                        }
                    }
                }
            }
            cb_retirement_err.finish_cb(cb_retire_seq);
            in_flight.dec();
            crate::hang::done(token, false);
        })
        .map_err(err("completed handler"))?;
        if let Some(tc) = &t_commit {
            let _ = tc.set(std::time::Instant::now());
        }
        // a commit that fails runs no handler: its entry goes now
        cb.commit()
            .inspect_err(|_| {
                if !cb_blocking_bufs_err.is_empty() || !cb_wait_exposed_bufs_err.is_empty() {
                    let mut m = buf_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    dec_in_flight_bufs(&mut m, &cb_blocking_bufs_err, &cb_wait_exposed_bufs_err);
                    if m.is_empty() {
                        buf_counts_nonempty_ref.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                for plane in &cb_tracked_planes_err {
                    plane.dec_in_flight_gpu_ops();
                }
                if !cb_signaled_events_err.is_empty() {
                    let mut m = ev_sig_counts_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for &eid in &cb_signaled_events_err {
                        if let Some(c) = m.get_mut(&eid) {
                            if *c <= 1 {
                                m.remove(&eid);
                            } else {
                                *c -= 1;
                            }
                        }
                    }
                }
                cb_retirement_err.finish_cb(cb_retire_seq);
                in_flight.dec();
                crate::hang::done(token, false);
            })
            .map_err(err("commit"))?;
        if let Some(wait_epoch) = wait_helper_epoch {
            self.queue_helper_epoch.insert(queue, wait_epoch);
        }
        if !pending_timed_waits.is_empty() {
            wait_timeout_monitor().register(pending_timed_waits);
        }
        self.queue_tails.insert(queue, tail_chain);
        self.queue_last_cb.insert(queue, cb);
        if let (Some(diag), Some(blits)) = (&mut self.surface_diag, writebacks) {
            diag.writeback.count += blits.count;
            diag.writeback.bytes += blits.bytes;
            diag.writeback.unknown_bytes += blits.unknown_bytes;
        }
        Ok(())
    }

    /// Visits every texture/buffer object ID referenced by `cmds` for per-surface GPU tracking.
    fn for_each_cmd_resource_id(cmds: &[(u32, &[u8])], mut note: impl FnMut(u64)) {
        for &(kind, body) in cmds {
            let mut c = Rd::new(body);
            match kind {
                C_COPY_BB => {
                    let (src, _so, dst) = (c.u64(), c.u64(), c.u64());
                    note(src);
                    note(dst);
                }
                C_COPY_BT => {
                    let src = c.u64();
                    let _ = c.bytes(6 * 8);
                    let dst = c.u64();
                    note(src);
                    note(dst);
                }
                C_COPY_TB | C_COPY_TT => {
                    let src = c.u64();
                    let _ = c.bytes(8 + 6 * 8);
                    let dst = c.u64();
                    note(src);
                    note(dst);
                }
                C_FILL | C_MIPMAPS | C_CS_BUFFER | C_RE_BUFFER | C_CS_TEXTURE | C_RE_TEXTURE
                | C_CS_USE | C_RE_USE | C_CS_DISPATCH_INDIRECT => {
                    note(c.u64());
                }
                C_RE_DRAW_INDEXED => {
                    let _ = c.bytes(4 * 4); // primitive, indexCount, indexType, instanceCount
                    note(c.u64());
                }
                C_RE_DRAW_INDIRECT => {
                    let _ = c.bytes(2 * 4); // primitive, pad
                    note(c.u64());
                }
                C_RE_DRAW_INDEXED_INDIRECT => {
                    let _ = c.bytes(2 * 4); // primitive, indexType
                    let xb = c.u64();
                    let _ = c.u64(); // indexBufferOffset
                    let ib = c.u64();
                    note(xb);
                    note(ib);
                }
                C_RENDER_PASS => {
                    for _ in 0..(MAX_COLOR + 2) {
                        let raw = read_att(&mut c);
                        note(raw.tex);
                        note(raw.resolve_tex);
                    }
                }
                C_TOUCH => {
                    let n = c.u32();
                    c.u32();
                    let max_n = c.b.len().saturating_sub(c.at) / 8;
                    if !c.short {
                        for _ in 0..(n as usize).min(max_n) {
                            let rid = c.u64();
                            if c.short {
                                break;
                            }
                            note(rid);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Collects the unique `BrokerPlane`s referenced by a GPU command buffer so cross-connection
    /// CPU SIMD broker blits skip ONLY the specific shared surfaces currently in flight on GPU.
    fn collect_cb_broker_planes(
        &self,
        cmds: &[(u32, &[u8])],
        cb_gpu_touched_roots: &IdSet,
        cb_tracked_bufs: &[u64],
    ) -> Vec<Arc<surface::BrokerPlane>> {
        if self.broker_planes.is_empty() && self.broker_plane_aliases.is_empty() {
            return Vec::new();
        }
        let mut planes: Vec<Arc<surface::BrokerPlane>> = Vec::new();
        let mut note = |id: u64| {
            if id == 0 {
                return;
            }
            if let Some(plane) = self.broker_plane_for(id) {
                if !planes.iter().any(|p| p.key == plane.key) {
                    planes.push(plane.clone());
                }
            }
        };
        for &id in cb_gpu_touched_roots {
            note(id);
        }
        for &id in cb_tracked_bufs {
            note(id);
        }
        for &id in &self.sync.exposed {
            note(id);
        }
        Self::for_each_cmd_resource_id(cmds, note);
        planes
    }

    /// x86Sim (issue #37): what one command adds to its command buffer's summary (`crate::hang`), read from the
    /// command's own bytes, apart from its decoding.
    fn summarize(&self, sum: &mut crate::hang::Summary, kind: u32, body: &[u8]) {
        let mut c = Rd::new(body);
        match kind {
            C_COPY_BB | C_COPY_BT | C_COPY_TB | C_COPY_TT | C_FILL | C_MIPMAPS => sum.blits += 1,
            C_RENDER_PASS => {
                sum.passes += 1;
                if sum.can_add_target() {
                    // the first colour attachment named, or the depth one (MAX_COLOR + 1 records of 9 words + 4 f64)
                    let rec = 8 + 6 * 4 + 4 * 8 + 8 + 4 + 4;
                    let ids = (0..=MAX_COLOR).filter_map(|i| body.get(i * rec..i * rec + 8)).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
                    if let Some(t) = ids.filter(|&t| t != 0).find_map(|t| self.tex(t).ok()) {
                        let d = t.descriptor();
                        sum.push_target(d.width, d.height);
                    }
                }
            }
            C_SIGNAL | C_WAIT => {
                let (e, v) = (c.u64(), c.u64());
                if kind == C_SIGNAL {
                    sum.signals.push((e, v));
                } else if let Ok(ev) = self.event(e) {
                    sum.waits.push((e, ev.clone(), v));
                }
            }
            C_CS_PIPELINE | C_RE_PIPELINE => {
                let id = c.u64();
                sum.pipeline(self.pso_names.get(&id));
            }
            C_CS_DISPATCH => {
                let (k, _) = (c.u32(), c.u32());
                let (g, t) = ([c.u64(), c.u64(), c.u64()], [c.u64(), c.u64(), c.u64()]);
                let n = g.iter().product::<u64>().saturating_mul(if k == 0 { 1 } else { t.iter().product() });
                sum.dispatches += 1;
                sum.max_threads = sum.max_threads.max(n);
            }
            C_CS_DISPATCH_INDIRECT => sum.indirect_dispatches += 1,
            C_RE_DRAW => {
                let (_, _, count, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                sum.draws += 1;
                sum.max_draw = sum.max_draw.max(count as u64 * inst.max(1) as u64);
            }
            C_RE_DRAW_INDEXED => {
                let (_, count, _, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                sum.draws += 1;
                sum.max_draw = sum.max_draw.max(count as u64 * inst.max(1) as u64);
            }
            C_RE_DRAW_INDIRECT | C_RE_DRAW_INDEXED_INDIRECT => sum.indirect_draws += 1,
            _ => {}
        }
    }

    /// x86Sim: MTLVK_DUMP_PASSES: log a compute command's buffer bindings, bytes and dispatches, and collect its
    /// textures for the dump at C_CS_END.
    fn dump_compute_command(&self, id: u64, kind: u32, body: &[u8], dump_targets: &mut Vec<(Texture, u64)>) {
        let mut c = Rd::new(body);
        match kind {
            C_CS_DISPATCH => {
                let (k, _) = (c.u32(), c.u32());
                let g = [c.u64(), c.u64(), c.u64(), c.u64(), c.u64(), c.u64()];
                eprintln!("mtlvk: cb {id:#x} dispatch kind {k} {g:?}");
            }
            C_CS_BUFFER | C_CS_BUFFER_OFFSET => {
                let b = if kind == C_CS_BUFFER { c.u64() } else { 0 };
                let (off, index) = (c.u64(), c.u32());
                let mut head = String::new();
                if let Ok(buf) = self.buf(b) {
                    if let (Some(p), true) = (buf.contents(), off < buf.length()) {
                        let n = (buf.length() - off).min(64) as usize;
                        // SAFETY: within the buffer.
                        let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize), n) };
                        let words: Vec<u32> = bytes.as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
                        head = format!("len {} {words:?}", buf.length());
                    }
                }
                eprintln!("mtlvk: cb {id:#x} compute buffer [{index}] {b:#x} +{off} {head}");
            }
            C_CS_BYTES => {
                let (index, len) = (c.u32(), c.u32());
                let words: Vec<u32> = c
                    .bytes(len as usize)
                    .chunks(4)
                    .map(|w| {
                        let mut a = [0u8; 4];
                        a[..w.len()].copy_from_slice(w);
                        u32::from_le_bytes(a)
                    })
                    .collect();
                eprintln!("mtlvk: cb {id:#x} compute bytes [{index}]: {words:?}");
            }
            C_CS_TEXTURE => {
                if let Ok(t) = self.tex(c.u64()) {
                    dump_targets.push((t.clone(), 0));
                }
            }
            _ => {}
        }
    }

    /// x86Sim: MTLVK_DUMP_PASSES: copy `targets` (texture, level) into new buffers at this point of `cb`.
    #[allow(clippy::too_many_arguments)]
    fn dump_now(&self, cb: &CommandBuffer, targets: &mut Vec<(Texture, u64)>, dumps: &mut Vec<(String, Buffer)>, dir: &str, id: u64, npass: u32, tag: &str) -> Res<()> {
        let n = DUMPED.load(std::sync::atomic::Ordering::Relaxed);
        let mut be = cb.blit_command_encoder().map_err(err("blit encoder"))?;
        for (i, (t, level)) in targets.drain(..).enumerate() {
            let td = *t.descriptor();
            let bpp = match td.pixel_format.as_raw() {
                10 | 13 => 1,
                30 | 25 => 2,
                65 | 70 | 71 | 80 | 81 | 90 | 92 | 93 | 94 | 53 | 54 | 55 => 4,
                105 | 115 => 8,
                125 => 16,
                _ => 0,
            };
            if bpp == 0 || td.sample_count > 1 {
                continue;
            }
            let (w, h) = ((td.width as u64 >> level).max(1), (td.height as u64 >> level).max(1));
            let bpr = (w * bpp).div_ceil(256) * 256;
            let st = own_buffer(&self.device, bpr * h)?;
            let layout = BufferLayout { offset: 0, bytes_per_row: bpr, bytes_per_image: bpr * h };
            if let Err(e) = be.copy_from_texture_to_buffer(&t, place(0, level, [0; 3]), [w as u32, h as u32, 1], &st, layout) {
                eprintln!("mtlvk: dump copy f{} {w}x{h} level {level}: {e}", td.pixel_format.as_raw());
                continue;
            }
            dumps.push((format!("{dir}/cb{n:04}-{id:x}-{tag}{npass:02}-a{i}-l{level}-f{}-{w}x{h}-r{bpr}.raw", td.pixel_format.as_raw()), st));
        }
        be.end_encoding();
        Ok(())
    }

    fn blit_command(&self, enc: &mut BlitCommandEncoder, kind: u32, c: &mut Rd) -> Res<()> {
        match kind {
            C_COPY_BB => {
                let (s, so, d, dof, n) = (c.u64(), c.u64(), c.u64(), c.u64(), c.u64());
                self.invalidate_buf_opaque_alpha(d);
                enc.copy_from_buffer_to_buffer(self.buf(s)?, so, self.buf(d)?, dof, n).map_err(err("copy buffer"))?;
            }
            C_COPY_BT => {
                let (s, so, bpr, bpi) = (c.u64(), c.u64(), c.u64(), c.u64());
                let size = origin3(c.u64(), c.u64(), c.u64());
                let d = c.u64();
                let (slice, level) = (c.u32() as u64, c.u32() as u64);
                if KNOBS.log_passes {
                    eprintln!("mtlvk: blit buffer {s:#x} -> texture {d:#x} slice {slice} level {level}");
                }
                let origin = origin3(c.u64(), c.u64(), c.u64());
                if level == 0 && slice == 0 {
                    self.mark_rect(d, origin[0], origin[1], origin[0].saturating_add(size[0]), origin[1].saturating_add(size[1]));
                    self.set_tex_opaque_alpha(d, false);
                } else {
                    self.mark(d);
                }
                self.tex_gen_state.borrow_mut().bump(d);
                let layout = BufferLayout { offset: so, bytes_per_row: bpr, bytes_per_image: bpi };
                enc.copy_from_buffer(self.buf(s)?, layout, size, self.tex(d)?, place(slice, level, origin)).map_err(err("copy buffer to texture"))?;
            }
            C_COPY_TB => {
                let s = c.u64();
                let (slice, level) = (c.u32() as u64, c.u32() as u64);
                let origin = origin3(c.u64(), c.u64(), c.u64());
                let size = origin3(c.u64(), c.u64(), c.u64());
                let (d, dof, bpr, bpi) = (c.u64(), c.u64(), c.u64(), c.u64());
                self.invalidate_buf_opaque_alpha(d);
                let layout = BufferLayout { offset: dof, bytes_per_row: bpr, bytes_per_image: bpi };
                enc.copy_from_texture_to_buffer(self.tex(s)?, place(slice, level, origin), size, self.buf(d)?, layout).map_err(err("copy texture to buffer"))?;
            }
            C_COPY_TT => {
                let s = c.u64();
                let (ss, sl) = (c.u32() as u64, c.u32() as u64);
                let so = origin3(c.u64(), c.u64(), c.u64());
                let size = origin3(c.u64(), c.u64(), c.u64());
                let d = c.u64();
                if KNOBS.log_passes {
                    eprintln!("mtlvk: blit texture -> texture {d:#x}");
                }
                let (ds, dl) = (c.u32() as u64, c.u32() as u64);
                let dor = origin3(c.u64(), c.u64(), c.u64());
                if dl == 0 && ds == 0 {
                    self.mark_rect(d, dor[0], dor[1], dor[0].saturating_add(size[0]), dor[1].saturating_add(size[1]));
                    self.set_tex_opaque_alpha(d, false);
                } else {
                    self.mark(d);
                }
                self.tex_gen_state.borrow_mut().bump(d);
                enc.copy_from_texture(self.tex(s)?, place(ss, sl, so), size, self.tex(d)?, place(ds, dl, dor)).map_err(err("copy texture"))?;
            }
            C_FILL => {
                let (b, start, len, v) = (c.u64(), c.u64(), c.u64(), c.u32());
                let end = start.checked_add(len).ok_or_else(|| "fill_buffer range overflow".to_string())?;
                self.invalidate_buf_opaque_alpha(b);
                enc.fill_buffer(self.buf(b)?, start..end, v as u8).map_err(err("fill"))?;
            }
            _ => {
                let t = c.u64();
                if KNOBS.log_passes {
                    eprintln!("mtlvk: blit kind {kind} texture {t:#x}");
                }
                self.tex_gen_state.borrow_mut().bump(t);
                enc.generate_mipmaps(self.tex(t)?).map_err(err("mipmaps"))?;
            }
        }
        Ok(())
    }

    /// Executes a direct-SPIR-V `DKSV` compute pipeline (`Obj::DksvPso`) on Vulkan via
    /// `Device::raw()` + `Device::with_present_queue`, binding host-visible storage/uniform
    /// buffers and push constants and copying storage buffer writes back to Metal `Buffer`s.
    fn execute_dksv_compute_dispatch(
        &self,
        pso: &DksvComputePipeline,
        gx: u32,
        gy: u32,
        gz: u32,
    ) -> Res<()> {
        use ash::vk;
        if gx == 0 || gy == 0 || gz == 0 {
            return Ok(());
        }
        let raw = self.device.raw();
        let dev = raw.device;
        let pass = self.dksv_pass.borrow();

        struct StagingBuf {
            binding: u32,
            descriptor_type: vk::DescriptorType,
            vk_buf: vk::Buffer,
            vk_mem: vk::DeviceMemory,
            size: usize,
            metal_buf: Option<(u64, u64)>,
        }
        let mut staged: Vec<StagingBuf> = Vec::new();
        let set0_buf_bindings: Vec<_> = pso
            .reflection
            .bindings
            .iter()
            .filter(|b| {
                b.set == 0
                    && matches!(
                        b.descriptor_type,
                        vk::DescriptorType::STORAGE_BUFFER | vk::DescriptorType::UNIFORM_BUFFER
                    )
            })
            .copied()
            .collect();

        let cleanup_staged = |dev: &ash::Device, items: &mut Vec<StagingBuf>| {
            for s in items.drain(..) {
                // SAFETY: transient Vulkan buffer/memory owned exclusively by this dispatch.
                unsafe {
                    dev.destroy_buffer(s.vk_buf, None);
                    dev.free_memory(s.vk_mem, None);
                }
            }
        };

        for binfo in &set0_buf_bindings {
            let (init_bytes, metal_src): (Vec<u8>, Option<(u64, u64)>) =
                if let Some(&(bid, off)) = pass.cs_buffers.get(&u64::from(binfo.binding)) {
                    let b = self.buf(bid)?;
                    let avail = usize::try_from(b.length().saturating_sub(off)).unwrap_or(0).max(4);
                    let mut copy = vec![0u8; avail];
                    if let Some(ptr) = b.contents() {
                        let copy_len = usize::try_from(b.length().saturating_sub(off)).unwrap_or(0);
                        if copy_len > 0 {
                            // SAFETY: `off + copy_len <= b.length()` inside host-visible mapping.
                            let src = unsafe {
                                std::slice::from_raw_parts(ptr.as_ptr().add(off as usize), copy_len)
                            };
                            copy[..copy_len].copy_from_slice(src);
                        }
                    }
                    (copy, Some((bid, off)))
                } else if let Some(inline) = pass.cs_bytes.get(&u64::from(binfo.binding)) {
                    let mut v = inline.clone();
                    if v.is_empty() {
                        v.resize(4, 0);
                    }
                    (v, None)
                } else {
                    (vec![0u8; 64], None)
                };

            let usage = if binfo.descriptor_type == vk::DescriptorType::UNIFORM_BUFFER {
                vk::BufferUsageFlags::UNIFORM_BUFFER
            } else {
                vk::BufferUsageFlags::STORAGE_BUFFER
            };
            let bci = vk::BufferCreateInfo::default()
                .size(init_bytes.len() as u64)
                .usage(usage)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let vk_buf = match unsafe { dev.create_buffer(&bci, None) } {
                Ok(b) => b,
                Err(e) => {
                    cleanup_staged(dev, &mut staged);
                    return Err(format!("DKSV staging create_buffer: {e:?}"));
                }
            };
            let req = unsafe { dev.get_buffer_memory_requirements(vk_buf) };
            let Some(mem_ty) = find_vk_memory_type(
                raw.instance,
                raw.physical_device,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            ) else {
                unsafe { dev.destroy_buffer(vk_buf, None) };
                cleanup_staged(dev, &mut staged);
                return Err("DKSV staging buffer: no HOST_VISIBLE|HOST_COHERENT memory type".into());
            };
            let mai = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_ty);
            let vk_mem = match unsafe { dev.allocate_memory(&mai, None) } {
                Ok(m) => m,
                Err(e) => {
                    unsafe { dev.destroy_buffer(vk_buf, None) };
                    cleanup_staged(dev, &mut staged);
                    return Err(format!("DKSV staging allocate_memory: {e:?}"));
                }
            };
            if let Err(e) = unsafe { dev.bind_buffer_memory(vk_buf, vk_mem, 0) } {
                unsafe {
                    dev.free_memory(vk_mem, None);
                    dev.destroy_buffer(vk_buf, None);
                }
                cleanup_staged(dev, &mut staged);
                return Err(format!("DKSV staging bind_buffer_memory: {e:?}"));
            }
            match unsafe { dev.map_memory(vk_mem, 0, init_bytes.len() as u64, vk::MemoryMapFlags::empty()) } {
                Ok(ptr) => {
                    // SAFETY: mapped host-coherent staging memory is at least `init_bytes.len()` bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(init_bytes.as_ptr(), ptr.cast::<u8>(), init_bytes.len());
                        dev.unmap_memory(vk_mem);
                    }
                }
                Err(e) => {
                    unsafe {
                        dev.free_memory(vk_mem, None);
                        dev.destroy_buffer(vk_buf, None);
                    }
                    cleanup_staged(dev, &mut staged);
                    return Err(format!("DKSV staging map_memory: {e:?}"));
                }
            }
            staged.push(StagingBuf {
                binding: binfo.binding,
                descriptor_type: binfo.descriptor_type,
                vk_buf,
                vk_mem,
                size: init_bytes.len(),
                metal_buf: metal_src,
            });
        }

        let mut desc_pool = vk::DescriptorPool::null();
        let mut desc_set = vk::DescriptorSet::null();
        if !staged.is_empty() {
            let pool_sizes: Vec<vk::DescriptorPoolSize> = staged
                .iter()
                .map(|s| {
                    vk::DescriptorPoolSize::default()
                        .ty(s.descriptor_type)
                        .descriptor_count(1)
                })
                .collect();
            let dpci = vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&pool_sizes);
            desc_pool = match unsafe { dev.create_descriptor_pool(&dpci, None) } {
                Ok(p) => p,
                Err(e) => {
                    cleanup_staged(dev, &mut staged);
                    return Err(format!("DKSV create_descriptor_pool: {e:?}"));
                }
            };
            let set_layouts = [pso.desc_set_layout];
            let dsai = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(desc_pool)
                .set_layouts(&set_layouts);
            desc_set = match unsafe { dev.allocate_descriptor_sets(&dsai) } {
                Ok(mut sets) => sets.pop().unwrap_or(vk::DescriptorSet::null()),
                Err(e) => {
                    unsafe { dev.destroy_descriptor_pool(desc_pool, None) };
                    cleanup_staged(dev, &mut staged);
                    return Err(format!("DKSV allocate_descriptor_sets: {e:?}"));
                }
            };
            let buf_infos: Vec<vk::DescriptorBufferInfo> = staged
                .iter()
                .map(|s| {
                    vk::DescriptorBufferInfo::default()
                        .buffer(s.vk_buf)
                        .offset(0)
                        .range(s.size as u64)
                })
                .collect();
            let writes: Vec<vk::WriteDescriptorSet<'_>> = staged
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(desc_set)
                        .dst_binding(s.binding)
                        .descriptor_type(s.descriptor_type)
                        .buffer_info(&buf_infos[i..i + 1])
                })
                .collect();
            unsafe { dev.update_descriptor_sets(&writes, &[]) };
        }

        let cpci = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::TRANSIENT)
            .queue_family_index(raw.queue_family_index);
        let cmd_pool = match unsafe { dev.create_command_pool(&cpci, None) } {
            Ok(p) => p,
            Err(e) => {
                if desc_pool != vk::DescriptorPool::null() {
                    unsafe { dev.destroy_descriptor_pool(desc_pool, None) };
                }
                cleanup_staged(dev, &mut staged);
                return Err(format!("DKSV create_command_pool: {e:?}"));
            }
        };
        let cbai = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let exec_res = (|| -> Res<()> {
            let cmd = unsafe { dev.allocate_command_buffers(&cbai) }
                .map_err(|e| format!("DKSV allocate_command_buffers: {e:?}"))?[0];
            let bi = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            unsafe {
                dev.begin_command_buffer(cmd, &bi)
                    .map_err(|e| format!("DKSV begin_command_buffer: {e:?}"))?;
                dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pso.pipeline);
                if desc_set != vk::DescriptorSet::null() {
                    dev.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        pso.pipeline_layout,
                        0,
                        &[desc_set],
                        &[],
                    );
                }
                if pso.reflection.has_push_constants {
                    if let Some(pc) = pass.cs_bytes.get(&0) {
                        let len = pc.len().min(128);
                        if len > 0 {
                            let mut aligned = [0u8; 128];
                            aligned[..len].copy_from_slice(&pc[..len]);
                            let padded = (len + 3) & !3;
                            dev.cmd_push_constants(
                                cmd,
                                pso.pipeline_layout,
                                vk::ShaderStageFlags::COMPUTE,
                                0,
                                &aligned[..padded],
                            );
                        }
                    }
                }
                dev.cmd_dispatch(cmd, gx, gy, gz);
                dev.end_command_buffer(cmd)
                    .map_err(|e| format!("DKSV end_command_buffer: {e:?}"))?;
            }
            let cbs = [cmd];
            let submit = vk::SubmitInfo::default().command_buffers(&cbs);
            self.device
                .with_present_queue(|vk_q| unsafe {
                    dev.queue_submit(vk_q, &[submit], vk::Fence::null())?;
                    dev.queue_wait_idle(vk_q)
                })
                .map_err(|e| format!("DKSV compute queue_submit: {e:?}"))?;
            // Copy STORAGE_BUFFER writes back into bound host-visible Metal Buffers.
            for s in &staged {
                if s.descriptor_type != vk::DescriptorType::STORAGE_BUFFER {
                    continue;
                }
                if let Some((bid, off)) = s.metal_buf {
                    if let Ok(b) = self.buf(bid) {
                        if let Some(dst_ptr) = b.contents() {
                            let avail = usize::try_from(b.length().saturating_sub(off)).unwrap_or(0);
                            let copy_len = avail.min(s.size);
                            if copy_len > 0 {
                                if let Ok(src_ptr) = unsafe {
                                    dev.map_memory(s.vk_mem, 0, copy_len as u64, vk::MemoryMapFlags::empty())
                                } {
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            src_ptr.cast::<u8>(),
                                            dst_ptr.as_ptr().add(off as usize),
                                            copy_len,
                                        );
                                        dev.unmap_memory(s.vk_mem);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        })();

        unsafe {
            dev.destroy_command_pool(cmd_pool, None);
            if desc_pool != vk::DescriptorPool::null() {
                dev.destroy_descriptor_pool(desc_pool, None);
            }
        }
        cleanup_staged(dev, &mut staged);
        exec_res
    }

    /// Executes a direct-SPIR-V `DKSV` graphics pipeline (`Obj::DksvRps`) on Vulkan 1.3 dynamic
    /// rendering (`vkCmdBeginRendering` -> `vkCmdBindPipeline(GRAPHICS)` -> `vkCmdDraw`).
    fn execute_dksv_render_draw(
        &self,
        rps: &DksvRenderPipeline,
        active_pass: &ActivePass,
        start: u32,
        count: u32,
        inst: u32,
        base_inst: u32,
    ) -> Res<()> {
        use ash::vk;
        if count == 0 || inst == 0 {
            return Ok(());
        }
        let raw = self.device.raw();
        let dev = raw.device;
        let w = active_pass.pass_w.max(1);
        let h = active_pass.pass_h.max(1);
        let push_bytes = self.dksv_pass.borrow().re_push.clone();

        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(rps.color_format)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let img = unsafe { dev.create_image(&ici, None) }
            .map_err(|e| format!("DKSV render create_image: {e:?}"))?;
        let req = unsafe { dev.get_image_memory_requirements(img) };
        let Some(mem_ty) = find_vk_memory_type(
            raw.instance,
            raw.physical_device,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_vk_memory_type(
                raw.instance,
                raw.physical_device,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        }) else {
            unsafe { dev.destroy_image(img, None) };
            return Err("DKSV render image: no compatible memory type".into());
        };
        let mai = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(mem_ty);
        let mem = match unsafe { dev.allocate_memory(&mai, None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe { dev.destroy_image(img, None) };
                return Err(format!("DKSV render allocate_memory: {e:?}"));
            }
        };
        if let Err(e) = unsafe { dev.bind_image_memory(img, mem, 0) } {
            unsafe {
                dev.free_memory(mem, None);
                dev.destroy_image(img, None);
            }
            return Err(format!("DKSV render bind_image_memory: {e:?}"));
        }
        let sub = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .base_mip_level(0)
            .level_count(1)
            .base_array_layer(0)
            .layer_count(1);
        let ivci = vk::ImageViewCreateInfo::default()
            .image(img)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(rps.color_format)
            .subresource_range(sub);
        let view = match unsafe { dev.create_image_view(&ivci, None) } {
            Ok(v) => v,
            Err(e) => {
                unsafe {
                    dev.free_memory(mem, None);
                    dev.destroy_image(img, None);
                }
                return Err(format!("DKSV render create_image_view: {e:?}"));
            }
        };
        let cpci = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::TRANSIENT)
            .queue_family_index(raw.queue_family_index);
        let cmd_pool = match unsafe { dev.create_command_pool(&cpci, None) } {
            Ok(p) => p,
            Err(e) => {
                unsafe {
                    dev.destroy_image_view(view, None);
                    dev.free_memory(mem, None);
                    dev.destroy_image(img, None);
                }
                return Err(format!("DKSV render create_command_pool: {e:?}"));
            }
        };
        let exec_res = (|| -> Res<()> {
            let cbai = vk::CommandBufferAllocateInfo::default()
                .command_pool(cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            let cmd = unsafe { dev.allocate_command_buffers(&cbai) }
                .map_err(|e| format!("DKSV render allocate_command_buffers: {e:?}"))?[0];
            let bi = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            let to_att = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .image(img)
                .subresource_range(sub)];
            let dep = vk::DependencyInfo::default().image_memory_barriers(&to_att);
            let color_att = [vk::RenderingAttachmentInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)];
            let area = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: w, height: h },
            };
            let ri = vk::RenderingInfo::default()
                .render_area(area)
                .layer_count(1)
                .color_attachments(&color_att);
            let vp = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: w as f32,
                height: h as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let want_readback = active_pass.color0_id != 0
                && matches!(
                    rps.color_format,
                    vk::Format::B8G8R8A8_UNORM
                        | vk::Format::B8G8R8A8_SRGB
                        | vk::Format::R8G8B8A8_UNORM
                        | vk::Format::R8G8B8A8_SRGB
                )
                && self.tex(active_pass.color0_id).ok().is_some_and(|t| {
                    let td = t.descriptor();
                    td.width == w && td.height == h && td.sample_count == 1
                });
            let rb_bytes = u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4);
            let mut rb_buf = vk::Buffer::null();
            let mut rb_mem = vk::DeviceMemory::null();
            if want_readback && rb_bytes > 0 && rb_bytes <= (64 << 20) {
                let bci = vk::BufferCreateInfo::default()
                    .size(rb_bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                if let Ok(b) = unsafe { dev.create_buffer(&bci, None) } {
                    let breq = unsafe { dev.get_buffer_memory_requirements(b) };
                    if let Some(mty) = find_vk_memory_type(
                        raw.instance,
                        raw.physical_device,
                        breq.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    ) {
                        let bmai = vk::MemoryAllocateInfo::default()
                            .allocation_size(breq.size)
                            .memory_type_index(mty);
                        if let Ok(m) = unsafe { dev.allocate_memory(&bmai, None) } {
                            if unsafe { dev.bind_buffer_memory(b, m, 0) }.is_ok() {
                                rb_buf = b;
                                rb_mem = m;
                            } else {
                                unsafe {
                                    dev.free_memory(m, None);
                                    dev.destroy_buffer(b, None);
                                }
                            }
                        } else {
                            unsafe { dev.destroy_buffer(b, None) };
                        }
                    } else {
                        unsafe { dev.destroy_buffer(b, None) };
                    }
                }
            }
            let submit_res = (|| -> Res<()> {
                unsafe {
                    dev.begin_command_buffer(cmd, &bi)
                        .map_err(|e| format!("DKSV render begin_command_buffer: {e:?}"))?;
                    dev.cmd_pipeline_barrier2(cmd, &dep);
                    dev.cmd_begin_rendering(cmd, &ri);
                    dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, rps.pipeline);
                    if rps.reflection.has_push_constants && !push_bytes.is_empty() {
                        let len = push_bytes.len().min(128);
                        let mut aligned = [0u8; 128];
                        aligned[..len].copy_from_slice(&push_bytes[..len]);
                        let padded = (len + 3) & !3;
                        dev.cmd_push_constants(
                            cmd,
                            rps.pipeline_layout,
                            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                            0,
                            &aligned[..padded],
                        );
                    }
                    dev.cmd_set_viewport(cmd, 0, &[vp]);
                    dev.cmd_set_scissor(cmd, 0, &[area]);
                    dev.cmd_draw(cmd, count, inst, start, base_inst);
                    dev.cmd_end_rendering(cmd);
                    if rb_buf != vk::Buffer::null() {
                        let to_src = [vk::ImageMemoryBarrier2::default()
                            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
                            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
                            .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                            .image(img)
                            .subresource_range(sub)];
                        let dep_src = vk::DependencyInfo::default().image_memory_barriers(&to_src);
                        dev.cmd_pipeline_barrier2(cmd, &dep_src);
                        let copy = vk::BufferImageCopy::default()
                            .buffer_offset(0)
                            .buffer_row_length(0)
                            .buffer_image_height(0)
                            .image_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: 1,
                            })
                            .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
                        dev.cmd_copy_image_to_buffer(
                            cmd,
                            img,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            rb_buf,
                            &[copy],
                        );
                    }
                    dev.end_command_buffer(cmd)
                        .map_err(|e| format!("DKSV render end_command_buffer: {e:?}"))?;
                }
                let cbs = [cmd];
                let submit = vk::SubmitInfo::default().command_buffers(&cbs);
                self.device
                    .with_present_queue(|vk_q| unsafe {
                        dev.queue_submit(vk_q, &[submit], vk::Fence::null())?;
                        dev.queue_wait_idle(vk_q)
                    })
                    .map_err(|e| format!("DKSV render queue_submit: {e:?}"))?;
                if rb_buf != vk::Buffer::null() {
                    if let Ok(target_tex) = self.tex(active_pass.color0_id) {
                        if let Ok(ptr) = unsafe {
                            dev.map_memory(rb_mem, 0, rb_bytes, vk::MemoryMapFlags::empty())
                        } {
                            // SAFETY: `rb_mem` is HOST_COHERENT and `queue_wait_idle` finished.
                            let pixels = unsafe {
                                std::slice::from_raw_parts(ptr.cast::<u8>(), rb_bytes as usize)
                            };
                            let region = Region { origin: [0; 3], size: [w, h, 1] };
                            let bpr = u64::from(w) * 4;
                            let _ = target_tex.replace_region(
                                region,
                                0,
                                0,
                                HostBytes::from(pixels),
                                bpr,
                                rb_bytes,
                            );
                            unsafe { dev.unmap_memory(rb_mem) };
                            self.mark(active_pass.color0_id);
                            self.tex_gen_state.borrow_mut().bump(active_pass.color0_id);
                        }
                    }
                }
                Ok(())
            })();
            if rb_buf != vk::Buffer::null() {
                unsafe {
                    dev.destroy_buffer(rb_buf, None);
                    dev.free_memory(rb_mem, None);
                }
            }
            submit_res
        })();
        unsafe {
            dev.destroy_command_pool(cmd_pool, None);
            dev.destroy_image_view(view, None);
            dev.free_memory(mem, None);
            dev.destroy_image(img, None);
        }
        exec_res
    }

    fn compute_command(&self, enc: &mut ComputeCommandEncoder, kind: u32, c: &mut Rd) -> Res<()> {
        let e = |e: metal2vulkan_runtime::Error| e.to_string();
        match kind {
            C_CS_PIPELINE => {
                let id = c.u64();
                match self.objs.get(&id) {
                    Some(Obj::DksvPso(pso)) => {
                        // Direct-SPIR-V DKSV compute pipeline: NEVER skip dispatches!
                        self.skip_draws.set(false);
                        self.dksv_pass.borrow_mut().compute_pso = Some(pso.clone());
                    }
                    Some(Obj::PsoFailed) => {
                        self.dksv_pass.borrow_mut().compute_pso = None;
                        self.skip_draws.set(true);
                    }
                    _ => {
                        self.dksv_pass.borrow_mut().compute_pso = None;
                        self.skip_draws.set(false);
                        enc.set_compute_pipeline_state(self.pso(id)?).map_err(e)?;
                    }
                }
            }
            C_CS_BUFFER => {
                let (b, off, index) = (c.u64(), c.u64(), c.u32());
                let is_dksv = {
                    let mut dp = self.dksv_pass.borrow_mut();
                    if b == 0 {
                        dp.cs_buffers.remove(&u64::from(index));
                    } else {
                        dp.cs_buffers.insert(u64::from(index), (b, off));
                    }
                    dp.compute_pso.is_some()
                };
                if !is_dksv {
                    let b = if b == 0 { None } else { Some(self.buf(b)?) };
                    enc.set_buffer(b, off, index).map_err(e)?;
                }
            }
            C_CS_BUFFER_OFFSET => {
                let (off, index) = (c.u64(), c.u32());
                let is_dksv = {
                    let mut dp = self.dksv_pass.borrow_mut();
                    if let Some(entry) = dp.cs_buffers.get_mut(&u64::from(index)) {
                        entry.1 = off;
                    }
                    dp.compute_pso.is_some()
                };
                if !is_dksv {
                    enc.set_buffer_offset(off, index).map_err(e)?;
                }
            }
            C_CS_STAGE_IN_REGION => {
                let v = [c.u64(), c.u64(), c.u64(), c.u64(), c.u64(), c.u64()];
                let w = |i: usize| u32::try_from(v[i]).unwrap_or(u32::MAX);
                enc.set_stage_in_region(Region { origin: [w(0), w(1), w(2)], size: [w(3), w(4), w(5)] });
            }
            C_CS_BYTES => {
                let (index, len) = (c.u32(), c.u32());
                let bytes = c.bytes(len as usize);
                let is_dksv = {
                    let mut dp = self.dksv_pass.borrow_mut();
                    dp.cs_bytes.insert(u64::from(index), bytes.to_vec());
                    dp.compute_pso.is_some()
                };
                if !is_dksv {
                    enc.set_bytes(bytes, index).map_err(e)?;
                }
            }
            C_CS_TEXTURE => {
                let (t, index) = (c.u64(), c.u32());
                if KNOBS.log_passes {
                    eprintln!("mtlvk: compute texture {t:#x} index {index}");
                }
                let tex = if t == 0 { None } else { Some(self.tex(t)?) };
                if tex.is_some_and(|tex| compute_texture_is_writable(tex.descriptor().usage)) {
                    self.mark(t);
                    self.set_tex_opaque_alpha(t, false);
                    self.tex_gen_state.borrow_mut().bump(t);
                }
                enc.set_texture(tex, index).map_err(e)?;
            }
            C_CS_SAMPLER => {
                let (s, index, has_lod, lmin, lmax) = (c.u64(), c.u32(), c.u32(), c.f32(), c.f32());
                let s = if s == 0 { None } else { Some(self.sampler(s)?) };
                if has_lod != 0 {
                    enc.set_sampler_state_with_lod_clamps(s, lmin, lmax, index).map_err(e)?;
                } else {
                    enc.set_sampler_state(s, index).map_err(e)?;
                }
            }
            C_CS_TGMEM => {
                let (len, index) = (c.u32(), c.u32());
                enc.set_threadgroup_memory_length(len, index).map_err(e)?;
            }
            C_CS_DISPATCH => {
                let (k, _) = (c.u32(), c.u32());
                let grid = origin3(c.u64(), c.u64(), c.u64());
                let group = origin3(c.u64(), c.u64(), c.u64());
                if let Some(dksv_pso) = self.dksv_pass.borrow().compute_pso.clone() {
                    let (gx, gy, gz) = if k == 0 {
                        (
                            grid[0].div_ceil(group[0].max(1)),
                            grid[1].div_ceil(group[1].max(1)),
                            grid[2].div_ceil(group[2].max(1)),
                        )
                    } else {
                        (grid[0], grid[1], grid[2])
                    };
                    self.execute_dksv_compute_dispatch(&dksv_pso, gx, gy, gz)?;
                } else if !self.skip_draws.get() {
                    if k == 0 { enc.dispatch_threads(grid, group) } else { enc.dispatch_threadgroups(grid, group) }.map_err(e)?;
                }
            }
            C_CS_DISPATCH_INDIRECT => {
                let (ib, off) = (c.u64(), c.u64());
                let group = origin3(c.u64(), c.u64(), c.u64());
                if !self.skip_draws.get() {
                    enc.dispatch_threadgroups_with_indirect_buffer(self.buf(ib)?, off, group).map_err(e)?;
                }
            }
            C_CS_BARRIER => {
                // the runtime's barrier covers every scope (buffers, textures, render targets)
                let _scope = c.u64();
                enc.memory_barrier();
            }
            C_CS_USE => {
                let (res, raw_usage, is_tex) = (c.u64(), c.u32(), c.u32());
                if (raw_usage & 2) != 0 {
                    if is_tex != 0 {
                        self.set_tex_opaque_alpha(res, false);
                        self.tex_gen_state.borrow_mut().bump(res);
                    } else {
                        self.invalidate_buf_opaque_alpha(res);
                    }
                }
                let usage = resource_usage(raw_usage);
                let r = if is_tex != 0 { Resource::Texture(self.tex(res)?) } else { Resource::Buffer(self.buf(res)?) };
                enc.use_resource(r, usage).map_err(e)?;
            }
            _ => return Err(format!("unknown compute command {kind}")),
        }
        Ok(())
    }

    /// x86Sim: a draw the runtime refuses (a pipeline whose shader-side stencil this device can't
    /// shadow, ...) records nothing and changes nothing (metal2vulkan-runtime render.rs), so it is
    /// skipped alone, as Metal's driver would draw what it can. Failing the command buffer instead
    /// dropped everything encoded after it: visionOS's Home View icons, rendered later in the same
    /// buffer as a stencil-export draw, went black for good. Logged the first 8 times per message.
    fn drawn(&self, r: Result<(), metal2vulkan_runtime::Error>) {
        if KNOBS.draw_stats {
            static TALLY: std::sync::Mutex<Option<(u64, std::collections::HashMap<String, u64>)>> = std::sync::Mutex::new(None);
            let mut g = TALLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (n, map) = g.get_or_insert_with(Default::default);
            *map.entry(CUR_PSO.with(|c| c.borrow().clone())).or_default() += 1;
            *n += 1;
            if *n % 20000 == 0 {
                let mut v: Vec<_> = map.iter().collect();
                v.sort_by(|a, b| b.1.cmp(a.1));
                eprintln!("mtlvk draw stats after {n} draws:");
                for (k, c) in v.iter().take(30) {
                    eprintln!("  {c:7} {k}");
                }
                map.clear();
            }
        }
        if let Err(e) = r {
            static SEEN: std::sync::Mutex<Option<std::collections::HashMap<String, u32>>> = std::sync::Mutex::new(None);
            let msg = e.to_string();
            let mut g = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let n = g.get_or_insert_with(Default::default).entry(msg.clone()).or_insert(0);
            *n += 1;
            if *n <= 8 {
                eprintln!("mtlvk: draw refused, skipped ({msg}){}", if *n == 8 { "; not logged again" } else { "" });
            }
        }
    }

    fn render_command(
        &self,
        enc: &mut RenderCommandEncoder,
        kind: u32,
        c: &mut Rd,
        active_pass: &mut ActivePass,
        dirty_bufs: &IdSet,
        render_debug: bool,
    ) -> Res<()> {
        let e = |e: metal2vulkan_runtime::Error| e.to_string();
        match kind {
            C_RE_PIPELINE => {
                let id = c.u64();
                active_pass.cur_rps = id;
                if let Some(Obj::DksvRps(rps)) = self.objs.get(&id).cloned() {
                    // Direct-SPIR-V DKSV render pipeline: NEVER skip draws!
                    self.dksv_pass.borrow_mut().render_rps = Some(rps);
                    self.skip_draws.set(false);
                } else {
                    self.dksv_pass.borrow_mut().render_rps = None;
                    let failed = matches!(self.objs.get(&id), Some(Obj::RpsFailed));
                    if render_debug {
                        if KNOBS.log_passes {
                            eprintln!("mtlvk:   pipeline {id:#x}{}", if failed { " (failed: draws skipped)" } else { "" });
                        }
                        if let Some(want) = &KNOBS.dump_sampled_by {
                            let m = PIPE_NAMES.with(|p| p.borrow().get(&id).is_some_and(|n| n == want));
                            SAMPLED_MATCH.with(|c| c.set(m));
                        }
                        let skip_named = SKIP_PASS_RESOLVES.with(|c| c.get())
                            && KNOBS.skip_frag.as_ref().is_some_and(|l| PIPE_NAMES.with(|p| p.borrow().get(&id).is_some_and(|n| l.split(',').any(|x| x == n))));
                        // x86Sim perf: MTLVK_SKIP_PSO=a,b skips the draws of pipelines whose name ("vertex/fragment")
                        // holds any of them (what a pipeline costs the GPU, by leaving it out)
                        let mut skip_pso = false;
                        if let Some(l) = &KNOBS.skip_pso {
                            let name: &str = self.pso_names.get(&id).map_or("?", |s| s);
                            skip_pso = l.split(',').any(|x| !x.is_empty() && name.contains(x));
                        }
                        self.skip_draws.set(failed || SKIP_PASS.with(|c| c.get()) || skip_named || skip_pso);
                    } else {
                        self.skip_draws.set(failed);
                    }
                    if KNOBS.draw_stats {
                        let name: &str = self.pso_names.get(&id).map_or("?", |s| s);
                        CUR_PSO.with(|c| *c.borrow_mut() = name.to_string());
                    }
                    if !failed {
                        enc.set_render_pipeline_state(self.rps(id)?).map_err(e)?;
                    }
                }
            }
            C_RE_BUFFER => {
                let (b, off, stage, index) = (c.u64(), c.u64(), c.u32(), c.u32());
                if stage == 0 && (index as usize) < active_pass.s0_bufs.len() {
                    active_pass.s0_bufs[index as usize] = (b, off);
                    if index == 0 {
                        active_pass.s0_inline0 = None;
                    }
                }
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    if stage < 2 && index < 5 {
                        let slot = (stage as usize) * 5 + (index as usize);
                        diag.bufs[slot] = (b, off);
                        diag.inline_bytes[slot] = None;
                    }
                }
                if render_debug {
                    bound_set(KNOBS.dump_sampled_by.is_some(), stage, index, b, off);
                    if KNOBS.log_passes {
                        eprintln!("mtlvk:   buffer {b:#x} +{off} stage {stage} index {index}");
                    }
                }
                let b = if b == 0 { None } else { Some(self.buf(b)?) };
                if render_debug && SAMPLED_MATCH.with(|c| c.get()) {
                    if let Some((buf, Some(p))) = b.map(|b| (b, b.contents())) {
                        if off < buf.length() {
                            let n = 64.min(buf.length() - off) as usize;
                            // SAFETY: `off < buf.length()` and `n <= buf.length() - off`.
                            let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize) as *const u8, n) };
                            eprintln!("mtlvk:   stage {stage} buffer {index} +{off}: {:02x?}", bytes);
                        } else {
                            eprintln!("mtlvk:   stage {stage} buffer {index} +{off}: offset out of bounds (len={})", buf.length());
                        }
                    } else {
                        eprintln!("mtlvk:   stage {stage} buffer {index} +{off}: not host-visible");
                    }
                }
                if stage == 0 { enc.set_vertex_buffer(b, off, index) } else { enc.set_fragment_buffer(b, off, index) }.map_err(e)?;
            }
            C_RE_BUFFER_OFFSET => {
                let (off, stage, index) = (c.u64(), c.u32(), c.u32());
                if stage == 0 && (index as usize) < active_pass.s0_bufs.len() {
                    active_pass.s0_bufs[index as usize].1 = off;
                    if index == 0 {
                        active_pass.s0_inline0 = None;
                    }
                }
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    if stage < 2 && index < 5 {
                        diag.bufs[(stage as usize) * 5 + (index as usize)].1 = off;
                    }
                }
                if render_debug {
                    bound_offset(KNOBS.dump_sampled_by.is_some(), stage, index, off);
                    if KNOBS.log_passes {
                        eprintln!("mtlvk:   buffer offset +{off} stage {stage} index {index}");
                    }
                }
                if stage == 0 { enc.set_vertex_buffer_offset(off, index) } else { enc.set_fragment_buffer_offset(off, index) }.map_err(e)?;
            }
            C_RE_BYTES => {
                let (stage, index, len, _) = (c.u32(), c.u32(), c.u32(), c.u32());
                let bytes = c.bytes(len as usize);
                if index == 0 {
                    let mut dp = self.dksv_pass.borrow_mut();
                    if dp.render_rps.is_some() {
                        dp.re_push.clear();
                        dp.re_push.extend_from_slice(&bytes[..bytes.len().min(128)]);
                    }
                }
                if stage == 0 && (index as usize) < active_pass.s0_bufs.len() {
                    active_pass.s0_bufs[index as usize] = (0, 0);
                    if index == 0 {
                        active_pass.s0_inline0 = bytes.get(..16).and_then(|s| s.try_into().ok());
                    }
                }
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    if stage < 2 && index < 5 {
                        let slot = (stage as usize) * 5 + (index as usize);
                        diag.bufs[slot] = (0, 0);
                        diag.inline_bytes[slot] = Some(bytes[..bytes.len().min(96)].to_vec());
                    }
                }
                if render_debug && SAMPLED_MATCH.with(|c| c.get()) {
                    eprintln!("mtlvk:   stage {stage} bytes {index}: {:02x?}", &bytes[..bytes.len().min(64)]);
                }
                if stage == 0 { enc.set_vertex_bytes(bytes, index) } else { enc.set_fragment_bytes(bytes, index) }.map_err(e)?;
            }
            C_RE_TEXTURE => {
                let (tid, stage, index) = (c.u64(), c.u32(), c.u32());
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    if stage == 1 {
                        if index == 3 {
                            diag.s1_tex3 = tid;
                        }
                        if (index as usize) < diag.s1_tex.len() {
                            diag.s1_tex[index as usize] = tid;
                        }
                    }
                }
                if render_debug && KNOBS.log_passes {
                    let dims = if tid == 0 {
                        String::new()
                    } else {
                        self.tex(tid).map(|x| format!(" {}x{} f{}", x.descriptor().width, x.descriptor().height, x.descriptor().pixel_format.as_raw())).unwrap_or_default()
                    };
                    eprintln!("mtlvk:   texture {tid:#x} stage {stage} index {index}{dims}");
                }
                let t = if tid == 0 { None } else { Some(self.tex(tid)?) };
                if let Some(t) = t {
                    if compute_texture_is_writable(t.descriptor().usage) {
                        self.mark(tid);
                        if !active_pass.writable_bound_tex.contains(&tid) {
                            active_pass.writable_bound_tex.push(tid);
                        }
                    }
                    if render_debug && SAMPLED_MATCH.with(|c| c.get()) {
                        SAMPLED.with(|v| v.borrow_mut().push((t.clone(), 0)));
                    }
                }
                if stage == 0 { enc.set_vertex_texture(t, index) } else { enc.set_fragment_texture(t, index) }.map_err(e)?;
            }
            C_RE_SAMPLER => {
                let (s, stage, index, has_lod, lmin, lmax) = (c.u64(), c.u32(), c.u32(), c.u32(), c.f32(), c.f32());
                let s = if s == 0 { None } else { Some(self.sampler(s)?) };
                if has_lod != 0 {
                    if stage == 0 { enc.set_vertex_sampler_state_with_lod_clamps(s, lmin, lmax, index) } else { enc.set_fragment_sampler_state_with_lod_clamps(s, lmin, lmax, index) }.map_err(e)?;
                } else if stage == 0 {
                    enc.set_vertex_sampler_state(s, index).map_err(e)?;
                } else {
                    enc.set_fragment_sampler_state(s, index).map_err(e)?;
                }
            }
            C_RE_VIEWPORT => {
                let v = viewport(c);
                active_pass.viewport = Some(v);
                active_pass.multi_viewport = false;
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    diag.viewport = Some(v);
                }
                enc.set_viewport(v).map_err(|x| format!("{x} ({v:?})"))?;
            }
            C_RE_SCISSOR => {
                let s = ScissorRect { x: c.u64(), y: c.u64(), width: c.u64(), height: c.u64() };
                active_pass.multi_scissor = false;
                let x0 = u32::try_from(s.x).unwrap_or(u32::MAX);
                let y0 = u32::try_from(s.y).unwrap_or(u32::MAX);
                let x1 = u32::try_from(s.x.saturating_add(s.width)).unwrap_or(u32::MAX);
                let y1 = u32::try_from(s.y.saturating_add(s.height)).unwrap_or(u32::MAX);
                active_pass.scissor = Some((x0, y0, x1, y1));
                enc.set_scissor_rect(s);
            }
            C_RE_VIEWPORTS => {
                let n = c.u32() as usize;
                c.u32();
                let vs: Vec<Viewport> = (0..n.min(16)).map(|_| viewport(c)).collect();
                if vs.len() == 1 {
                    active_pass.viewport = Some(vs[0]);
                    active_pass.multi_viewport = false;
                } else {
                    active_pass.viewport = None;
                    active_pass.multi_viewport = true;
                }
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    diag.viewport = vs.first().copied();
                }
                enc.set_viewports(&vs).map_err(e)?;
            }
            C_RE_SCISSORS => {
                let n = c.u32() as usize;
                c.u32();
                let rs: Vec<ScissorRect> = (0..n.min(16)).map(|_| ScissorRect { x: c.u64(), y: c.u64(), width: c.u64(), height: c.u64() }).collect();
                if rs.len() == 1 {
                    let s = rs[0];
                    active_pass.multi_scissor = false;
                    let x0 = u32::try_from(s.x).unwrap_or(u32::MAX);
                    let y0 = u32::try_from(s.y).unwrap_or(u32::MAX);
                    let x1 = u32::try_from(s.x.saturating_add(s.width)).unwrap_or(u32::MAX);
                    let y1 = u32::try_from(s.y.saturating_add(s.height)).unwrap_or(u32::MAX);
                    active_pass.scissor = Some((x0, y0, x1, y1));
                } else {
                    active_pass.multi_scissor = true;
                    active_pass.scissor = None;
                }
                enc.set_scissor_rects(&rs).map_err(e)?;
            }
            C_RE_CULL => {
                let raw = c.u32();
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    diag.cull = raw;
                }
                enc.set_cull_mode(CullMode::try_from(raw).map_err(err("cull mode"))?)
            }
            C_RE_WINDING => enc.set_front_facing_winding(Winding::try_from(c.u32()).map_err(err("winding"))?),
            C_RE_FILL => enc.set_triangle_fill_mode(TriangleFillMode::try_from(c.u32()).map_err(err("fill mode"))?).map_err(e)?,
            C_RE_DEPTH_CLIP => enc.set_depth_clip_mode(DepthClipMode::try_from(c.u32()).map_err(err("clip mode"))?).map_err(e)?,
            C_RE_DEPTH_BIAS => {
                let (b, s, cl) = (c.f32(), c.f32(), c.f32());
                enc.set_depth_bias(b, s, cl);
            }
            C_RE_STENCIL_REF => {
                let (f, b) = (c.u32(), c.u32());
                enc.set_stencil_front_back_reference_value(f, b);
            }
            C_RE_BLEND_COLOR => {
                let (r, g, b, a) = (c.f32(), c.f32(), c.f32(), c.f32());
                enc.set_blend_color(r, g, b, a);
            }
            C_RE_DSS => {
                let id = c.u64();
                if let Some(diag) = active_pass.diag.as_deref_mut() {
                    diag.dss = id;
                }
                let s = if id == 0 { None } else { Some(self.dss(id)?) };
                enc.set_depth_stencil_state(s).map_err(e)?;
            }
            C_RE_DRAW => {
                let (p, start, count, inst, base) = (c.u32(), c.u32(), c.u32(), c.u32(), c.u32());
                if render_debug {
                    if KNOBS.log_passes {
                        eprintln!("mtlvk:   draw {count} vertices x{inst}{}", if self.skip_draws.get() { " skipped" } else { "" });
                    }
                    if SAMPLED_MATCH.with(|c| c.get()) {
                        let bound: Vec<((u32, u32), (u64, u64))> = BOUND.with(|m| m.borrow().iter().map(|(k, v)| (*k, *v)).collect());
                        for ((stage, index), (b, off)) in bound {
                            if let Ok(b) = self.buf(b) {
                                if let (Some(p), true) = (b.contents(), off < b.length()) {
                                    let n = 48.min(b.length() - off) as usize;
                                    // SAFETY: `off < b.length()` and `n <= b.length() - off`.
                                    let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr().add(off as usize) as *const u8, n) };
                                    eprintln!("mtlvk:     at draw: stage {stage} buffer {index} +{off}: {:02x?}", bytes);
                                }
                            }
                        }
                    }
                }
                let p = PrimitiveType::try_from(p).map_err(err("primitive"))?;
                if !self.skip_draws.get() {
                    if active_pass.pass_alpha != TexAlphaState::NonOpaque
                        && !self.rps_meta.get(&active_pass.cur_rps).is_some_and(|m| m.preserves_opaque_alpha)
                    {
                        if active_pass.multi_scissor {
                            active_pass.pass_alpha = TexAlphaState::NonOpaque;
                        } else {
                            let eff = active_pass.effective_rect();
                            let tier2_hole = if matches!(p, PrimitiveType::TriangleStrip | PrimitiveType::Triangle)
                                && (3..=6).contains(&count)
                                && inst == 1
                                && base == 0
                                && !active_pass.multi_viewport
                            {
                                self.rps_meta
                                    .get(&active_pass.cur_rps)
                                    .and_then(|m| m.skia_quad)
                                    .and_then(|sq| {
                                        let rt_bytes: Option<&[u8]> = if let Some(inline) = active_pass.s0_inline0.as_ref() {
                                            Some(inline.as_slice())
                                        } else {
                                            let (bid, boff) = active_pass.s0_bufs[0];
                                            self.host_buf_bytes(bid, boff, dirty_bufs)
                                        };
                                        let (vbid, vboff) = active_pass.s0_bufs[sq.vb_slot as usize];
                                        let vb_bytes = self.host_buf_bytes(vbid, vboff, dirty_bufs)?;
                                        let vp = active_pass.viewport.unwrap_or(Viewport {
                                            origin_x: 0.0,
                                            origin_y: 0.0,
                                            width: active_pass.pass_w as f64,
                                            height: active_pass.pass_h as f64,
                                            znear: 0.0,
                                            zfar: 1.0,
                                        });
                                        decode_skia_pixel_quad_hole(
                                            rt_bytes?,
                                            vb_bytes,
                                            sq,
                                            start,
                                            count,
                                            vp,
                                            active_pass.pass_w,
                                            active_pass.pass_h,
                                            eff,
                                        )
                                    })
                            } else {
                                None
                            };
                            let cand = tier2_hole.unwrap_or(eff);
                            active_pass.record_alpha_hole(cand);
                        }
                        if active_pass.diag.is_some() {
                            self.quad_diag_log_alpha_flip(
                                active_pass,
                                active_pass.cur_rps,
                                &format!("draw prim={p:?} start={start} count={count} inst={inst} base={base} alpha={:?}", active_pass.pass_alpha),
                            );
                        }
                    }
                    if active_pass.diag.is_some() {
                        if let Some(&meta) = self.rps_meta.get(&active_pass.cur_rps) {
                            if meta.quad_kind != QuadFastKind::None || meta.fixed_lpf_diag {
                                self.quad_diag_log_draw(
                                    active_pass,
                                    meta,
                                    &format!("draw prim={p:?} start={start} count={count} inst={inst} base={base}"),
                                    None,
                                );
                            }
                        }
                    }
                    if !active_pass.load_proxies.is_empty() {
                        let (x0, y0, x1, y1) = active_pass.effective_rect();
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, x0, y0, x1, y1);
                        }
                    }
                    self.invalidate_pass_writable_textures(active_pass);
                    if let Some(dksv_rps) = self.dksv_pass.borrow().render_rps.clone() {
                        self.execute_dksv_render_draw(&dksv_rps, active_pass, start, count, inst, base)?;
                    } else {
                        self.drawn(enc.draw_primitives(p, start, count, inst, base));
                    }
                }
            }
            C_RE_DRAW_INDEXED => {
                let (p, count, it, inst) = (c.u32(), c.u32(), c.u32(), c.u32());
                if render_debug && KNOBS.log_passes {
                    eprintln!("mtlvk:   draw indexed {count} x{inst}{}", if self.skip_draws.get() { " skipped" } else { "" });
                }
                let (ib, off, base_vertex, base_inst) = (c.u64(), c.u64(), c.i32(), c.u32());
                let p = PrimitiveType::try_from(p).map_err(err("primitive"))?;
                let it = IndexType::try_from(it).map_err(err("index type"))?;
                if !self.skip_draws.get() {
                    if active_pass.pass_alpha != TexAlphaState::NonOpaque
                        && !self.rps_meta.get(&active_pass.cur_rps).is_some_and(|m| m.preserves_opaque_alpha)
                    {
                        if active_pass.multi_scissor {
                            active_pass.pass_alpha = TexAlphaState::NonOpaque;
                        } else {
                            let eff = active_pass.effective_rect();
                            active_pass.record_alpha_hole(eff);
                        }
                        if active_pass.diag.is_some() {
                            self.quad_diag_log_alpha_flip(
                                active_pass,
                                active_pass.cur_rps,
                                &format!("draw_indexed prim={p:?} count={count} it={it:?} inst={inst} bv={base_vertex} bi={base_inst} alpha={:?}", active_pass.pass_alpha),
                            );
                        }
                    }
                    if active_pass.diag.is_some() {
                        if let Some(&meta) = self.rps_meta.get(&active_pass.cur_rps) {
                            if meta.quad_kind != QuadFastKind::None || meta.fixed_lpf_diag {
                                self.quad_diag_log_draw(
                                    active_pass,
                                    meta,
                                    &format!(
                                        "draw_indexed prim={p:?} count={count} it={it:?} inst={inst} bv={base_vertex} bi={base_inst}"
                                    ),
                                    Some((ib, off, it, count)),
                                );
                            }
                        }
                    }
                    if !active_pass.load_proxies.is_empty() {
                        let (x0, y0, x1, y1) = active_pass.effective_rect();
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, x0, y0, x1, y1);
                        }
                    }
                    self.invalidate_pass_writable_textures(active_pass);
                    if let Some(dksv_rps) = self.dksv_pass.borrow().render_rps.clone() {
                        self.execute_dksv_render_draw(&dksv_rps, active_pass, 0, count, inst, base_inst)?;
                    } else {
                        let indices = IndexBuffer { buffer: self.buf(ib)?, offset: off, index_type: it };
                        self.drawn(enc.draw_indexed_primitives(p, count, indices, inst, base_vertex, base_inst));
                    }
                }
            }
            C_RE_DRAW_INDIRECT => {
                let (p, _pad, ib, off) = (c.u32(), c.u32(), c.u64(), c.u64());
                let p = PrimitiveType::try_from(p).map_err(err("primitive"))?;
                if !self.skip_draws.get() {
                    if active_pass.pass_alpha != TexAlphaState::NonOpaque
                        && !self.rps_meta.get(&active_pass.cur_rps).is_some_and(|m| m.preserves_opaque_alpha)
                    {
                        if active_pass.multi_scissor {
                            active_pass.pass_alpha = TexAlphaState::NonOpaque;
                        } else {
                            let eff = active_pass.effective_rect();
                            active_pass.record_alpha_hole(eff);
                        }
                        if active_pass.diag.is_some() {
                            self.quad_diag_log_alpha_flip(
                                active_pass,
                                active_pass.cur_rps,
                                &format!("draw_indirect prim={p:?} ib={ib:#x}+{off} alpha={:?}", active_pass.pass_alpha),
                            );
                        }
                    }
                    if !active_pass.load_proxies.is_empty() {
                        let (x0, y0, x1, y1) = active_pass.effective_rect();
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, x0, y0, x1, y1);
                        }
                    }
                    self.invalidate_pass_writable_textures(active_pass);
                    self.drawn(enc.draw_primitives_indirect(p, self.buf(ib)?, off));
                }
            }
            C_RE_DRAW_INDEXED_INDIRECT => {
                let (p, it, xb, xoff, ib, off) = (c.u32(), c.u32(), c.u64(), c.u64(), c.u64(), c.u64());
                let p = PrimitiveType::try_from(p).map_err(err("primitive"))?;
                let it = IndexType::try_from(it).map_err(err("index type"))?;
                if !self.skip_draws.get() {
                    if active_pass.pass_alpha != TexAlphaState::NonOpaque
                        && !self.rps_meta.get(&active_pass.cur_rps).is_some_and(|m| m.preserves_opaque_alpha)
                    {
                        if active_pass.multi_scissor {
                            active_pass.pass_alpha = TexAlphaState::NonOpaque;
                        } else {
                            let eff = active_pass.effective_rect();
                            active_pass.record_alpha_hole(eff);
                        }
                        if active_pass.diag.is_some() {
                            self.quad_diag_log_alpha_flip(
                                active_pass,
                                active_pass.cur_rps,
                                &format!("draw_indexed_indirect prim={p:?} it={it:?} alpha={:?}", active_pass.pass_alpha),
                            );
                        }
                    }
                    if !active_pass.load_proxies.is_empty() {
                        let (x0, y0, x1, y1) = active_pass.effective_rect();
                        for &root in &active_pass.load_proxies {
                            self.mark_rect(root, x0, y0, x1, y1);
                        }
                    }
                    self.invalidate_pass_writable_textures(active_pass);
                    let indices = IndexBuffer { buffer: self.buf(xb)?, offset: xoff, index_type: it };
                    self.drawn(enc.draw_indexed_primitives_indirect(p, indices, self.buf(ib)?, off));
                }
            }
            C_RE_USE => {
                let (res, raw_usage, is_tex) = (c.u64(), c.u32(), c.u32());
                if (raw_usage & 2) != 0 {
                    if is_tex != 0 {
                        self.set_tex_opaque_alpha(res, false);
                        self.tex_gen_state.borrow_mut().bump(res);
                    } else {
                        self.invalidate_buf_opaque_alpha(res);
                    }
                }
                let usage = resource_usage(raw_usage);
                let r = if is_tex != 0 { Resource::Texture(self.tex(res)?) } else { Resource::Buffer(self.buf(res)?) };
                enc.use_resource(r, usage).map_err(e)?;
            }
            _ => return Err(format!("unknown render command {kind}")),
        }
        Ok(())
    }

    fn pass(&self, c: &mut Rd, render_debug: bool) -> Res<(RenderPassDescriptor, ActivePass)> {
        let track_ids = render_debug && KNOBS.dump_ids.is_some();
        last_pass_ids_clear(track_ids);
        let mut pass = RenderPassDescriptor::default();
        let immediate_marks: RefCell<Vec<u64>> = RefCell::new(Vec::new());
        let load_proxies: RefCell<Vec<u64>> = RefCell::new(Vec::new());
        let min_dims: Cell<Option<(u32, u32)>> = Cell::new(None);
        let note_dims = |t: &Texture, level: u32| {
            let d = t.descriptor();
            let w = d.width.checked_shr(level).unwrap_or(0).max(1);
            let h = d.height.checked_shr(level).unwrap_or(0).max(1);
            min_dims.set(Some(match min_dims.get() {
                Some((mw, mh)) => (mw.min(w), mh.min(h)),
                None => (w, h),
            }));
        };
        let att = |c: &mut Rd| -> Res<Att> {
            let raw = read_att(c);
            last_pass_ids_push(track_ids, raw.tex);
            if render_debug && raw.tex != 0 && KNOBS.log_passes {
                eprintln!(
                    "mtlvk: pass attachment {:#x} level {} slice {} load {} store {} clear {:?} resolve {:#x}",
                    raw.tex, raw.level, raw.slice, raw.load, raw.store, raw.clear, raw.resolve_tex
                );
            }
            if raw.tex != 0 && store_action_writes_attachment(raw.store) {
                let root = *self.proxy_views.get(&raw.tex).unwrap_or(&raw.tex);
                if self.proxies.contains_key(&root) {
                    if raw.load == 1 {
                        // LoadAction::Load: defer dirtying until a draw executes, bounded by scissor.
                        let mut lp = load_proxies.borrow_mut();
                        if !lp.contains(&root) {
                            lp.push(root);
                        }
                    } else {
                        // Clear / DontCare writes the render area even without draws.
                        immediate_marks.borrow_mut().push(root);
                    }
                }
            }
            if raw.resolve_tex != 0 && store_action_writes_resolve(raw.store) {
                let root = *self.proxy_views.get(&raw.resolve_tex).unwrap_or(&raw.resolve_tex);
                if self.proxies.contains_key(&root) {
                    immediate_marks.borrow_mut().push(root);
                }
            }
            let tex = if raw.tex == 0 {
                None
            } else {
                let t = self.tex(raw.tex)?.clone();
                note_dims(&t, raw.level);
                Some(t)
            };
            let resolve = (
                if raw.resolve_tex == 0 {
                    None
                } else {
                    let rt = self.tex(raw.resolve_tex)?.clone();
                    note_dims(&rt, raw.resolve_level);
                    Some(rt)
                },
                raw.resolve_level,
                raw.resolve_slice,
            );
            Ok(Att {
                tex_id: raw.tex,
                tex,
                level: raw.level,
                slice: raw.slice,
                plane: raw.plane,
                load: raw.load,
                store: raw.store,
                clear: raw.clear,
                resolve_id: raw.resolve_tex,
                resolve,
            })
        };
        let colors = decode_color_atts(c, &att)?;
        let (depth, stencil) = (att(c)?, att(c)?);
        let mut color0_id = 0u64;
        let mut color0_writes = false;
        let mut color0_resolve_id = 0u64;
        let mut color0_resolve_writes = false;
        let mut color0_resolve_unorm8 = false;
        let mut pass_alpha = TexAlphaState::NonOpaque;
        let mut pass_load0 = 0u32;
        let mut pass_clear0_a = 0.0f64;
        let mut secondary_written_colors = Vec::new();
        let mut all_written_attachments = Vec::new();
        for (i, at) in colors.into_iter().enumerate() {
            let Some(at) = at else { continue };
            if at.tex.is_none() || i >= pass.color_attachments.len() {
                continue;
            }
            if store_action_writes_attachment(at.store) && at.tex_id != 0 {
                all_written_attachments.push(at.tex_id);
            }
            if store_action_writes_resolve(at.store) && at.resolve_id != 0 {
                all_written_attachments.push(at.resolve_id);
            }
            if i == 0 {
                color0_id = at.tex_id;
                color0_writes = store_action_writes_attachment(at.store);
                color0_resolve_id = at.resolve_id;
                color0_resolve_writes = at.resolve_id != 0 && store_action_writes_resolve(at.store);
                pass_load0 = at.load;
                pass_clear0_a = at.clear[3];
                if let Some(t) = at.tex.as_ref() {
                    let td = t.descriptor();
                    let unorm8_base = at.level == 0
                        && at.slice == 0
                        && at.plane == 0
                        && is_unorm8_rgba_or_bgra(td.pixel_format)
                        && td.swizzle == TextureSwizzleChannels::DEFAULT;
                    pass_alpha = if !unorm8_base {
                        TexAlphaState::NonOpaque
                    } else {
                        match at.load {
                            2 if at.clear[3].is_finite() && at.clear[3] >= 1.0 => TexAlphaState::Opaque,
                            1 => self.tex_alpha_state(at.tex_id),
                            _ => TexAlphaState::NonOpaque,
                        }
                    };
                }
                if let Some(rt) = at.resolve.0.as_ref() {
                    let rtd = rt.descriptor();
                    color0_resolve_unorm8 = at.resolve.1 == 0
                        && at.resolve.2 == 0
                        && is_unorm8_rgba_or_bgra(rtd.pixel_format)
                        && rtd.swizzle == TextureSwizzleChannels::DEFAULT;
                }
            } else {
                if store_action_writes_attachment(at.store) && at.tex_id != 0 {
                    secondary_written_colors.push(at.tex_id);
                }
                if store_action_writes_resolve(at.store) && at.resolve_id != 0 {
                    secondary_written_colors.push(at.resolve_id);
                }
            }
            let a = &mut pass.color_attachments[i];
            a.texture = at.tex;
            a.level = at.level;
            a.slice = at.slice;
            // a 3D texture's depth plane, rendered through a 2D view of that plane (read of no other type)
            a.depth_plane = at.plane;
            a.load_action = load_action(at.load)?;
            a.store_action = store_action(at.store)?;
            a.clear_color = ClearColor::new(at.clear[0], at.clear[1], at.clear[2], at.clear[3]);
            (a.resolve_texture, a.resolve_level, a.resolve_slice) = at.resolve;
        }
        if depth.tex.is_some() {
            if store_action_writes_attachment(depth.store) && depth.tex_id != 0 {
                all_written_attachments.push(depth.tex_id);
            }
            if store_action_writes_resolve(depth.store) && depth.resolve_id != 0 {
                all_written_attachments.push(depth.resolve_id);
            }
            let a = &mut pass.depth_attachment;
            a.texture = depth.tex;
            a.level = depth.level;
            a.slice = depth.slice;
            a.load_action = load_action(depth.load)?;
            a.store_action = store_action(depth.store)?;
            a.clear_depth = depth.clear[0];
            (a.resolve_texture, a.resolve_level, a.resolve_slice) = depth.resolve;
        }
        if stencil.tex.is_some() {
            if store_action_writes_attachment(stencil.store) && stencil.tex_id != 0 {
                all_written_attachments.push(stencil.tex_id);
            }
            if store_action_writes_resolve(stencil.store) && stencil.resolve_id != 0 {
                all_written_attachments.push(stencil.resolve_id);
            }
            let a = &mut pass.stencil_attachment;
            a.texture = stencil.tex;
            a.level = stencil.level;
            a.slice = stencil.slice;
            a.load_action = load_action(stencil.load)?;
            a.store_action = store_action(stencil.store)?;
            a.clear_stencil = stencil.clear[1] as u32;
            (a.resolve_texture, a.resolve_level, a.resolve_slice) = stencil.resolve;
        }
        let (w, h, layers, samples) = (c.u64(), c.u64(), c.u64(), c.u64());
        pass.render_target_width = w as u32;
        pass.render_target_height = h as u32;
        pass.render_target_array_length = layers as u32;
        pass.default_raster_sample_count = samples as u32;
        let (min_w, min_h) = min_dims.get().unwrap_or((pass.render_target_width, pass.render_target_height));
        let pass_w = if pass.render_target_width > 0 { pass.render_target_width.min(min_w) } else { min_w };
        let pass_h = if pass.render_target_height > 0 { pass.render_target_height.min(min_h) } else { min_h };
        let reach_w = pass_w.checked_next_multiple_of(32).unwrap_or(min_w).min(min_w);
        let reach_h = pass_h.checked_next_multiple_of(32).unwrap_or(min_h).min(min_h);
        for root in immediate_marks.into_inner() {
            self.mark_rect(root, 0, 0, reach_w, reach_h);
        }
        let diag = if KNOBS.quad_diag {
            Some(Box::new(QuadDiagState {
                pass_load0,
                pass_clear0_a,
                color0_is_broker: color0_id != 0 && self.broker_planes.contains_key(&color0_id),
                ..QuadDiagState::default()
            }))
        } else {
            None
        };
        let active_pass = ActivePass {
            load_proxies: load_proxies.into_inner(),
            pass_w,
            pass_h,
            scissor: None,
            multi_scissor: false,
            viewport: None,
            multi_viewport: false,
            s0_bufs: [(0, 0); 4],
            s0_inline0: None,
            cur_rps: 0,
            color0_id,
            color0_writes,
            color0_resolve_id,
            color0_resolve_writes,
            color0_resolve_unorm8,
            secondary_written_colors,
            all_written_attachments,
            pending_subpass_cache: None,
            pending_shadow_capture: None,
            writable_bound_tex: Vec::new(),
            pass_alpha,
            diag,
        };
        Ok((pass, active_pass))
    }
}

/// One raw attachment record of C_RENDER_PASS (80 bytes on the wire), before texture lookup.
#[derive(Debug, PartialEq)]
struct RawAtt {
    tex: u64,
    level: u32,
    slice: u32,
    plane: u32,
    load: u32,
    store: u32,
    clear: [f64; 4],
    resolve_tex: u64,
    resolve_level: u32,
    resolve_slice: u32,
}

fn read_att(c: &mut Rd) -> RawAtt {
    let tex = c.u64();
    let (level, slice, plane, load, store, _pad) = (c.u32(), c.u32(), c.u32(), c.u32(), c.u32(), c.u32());
    let clear = [c.f64(), c.f64(), c.f64(), c.f64()];
    let (resolve_tex, resolve_level, resolve_slice) = (c.u64(), c.u32(), c.u32());
    RawAtt { tex, level, slice, plane, load, store, clear, resolve_tex, resolve_level, resolve_slice }
}

/// Decodes all `MAX_COLOR` color attachments onto the stack (eliminating the per-pass `Vec<Att>` heap allocation),
/// preserving exact sequential decoding order and short-circuit error semantics.
fn decode_color_atts<T, F>(c: &mut Rd, mut f: F) -> Res<[Option<T>; MAX_COLOR]>
where
    F: FnMut(&mut Rd) -> Res<T>,
{
    let mut colors: [Option<T>; MAX_COLOR] = [const { None }; MAX_COLOR];
    for slot in &mut colors {
        *slot = Some(f(c)?);
    }
    Ok(colors)
}

/// One attachment record of C_RENDER_PASS, its actions still raw (only an attachment with a texture reads them).
struct Att {
    tex_id: u64,
    tex: Option<Texture>,
    level: u32,
    slice: u32,
    plane: u32,
    load: u32,
    store: u32,
    clear: [f64; 4],
    resolve_id: u64,
    resolve: (Option<Texture>, u32, u32),
}

#[cfg(unix)]
const RECV_BUF_CAP: usize = 64 * 1024;

/// Returns whether a client->server VKMTL frame carries an `SCM_RIGHTS` fd in its wire contract.
#[cfg(unix)]
pub(crate) fn frame_expects_fd(op: u32, payload: &[u8]) -> bool {
    match op {
        BUF_NEW => payload.len() >= 36 && u32::from_le_bytes(payload[32..36].try_into().unwrap()) != 0,
        TEX_BIND_SURFACE => true,
        _ => false,
    }
}

/// Buffered Unix-stream frame reader that coalesces small reads while keeping exact `SCM_RIGHTS` alignment.
///
/// Linux `unix_stream_read_generic()` may coalesce earlier non-fd skbs with at most one `SCM_RIGHTS` skb in a
/// single `recvmsg` span `[msg_start, msg_end)` (and always stops before a second `SCM_RIGHTS` skb). Recording
/// each fd with its `[msg_start, msg_end)` span and matching it after reading `(op, payload)` binds every fd
/// to its exact `BUF_NEW(has_fd!=0)` / `TEX_BIND_SURFACE` frame without breaking coalesced reads.
#[cfg(unix)]
pub(crate) struct RecvBuf {
    fd: RawFd,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    stream_pos: u64,
    stream_end: u64,
    fds: VecDeque<(u64, u64, OwnedFd)>,
}

#[cfg(unix)]
impl RecvBuf {
    pub(crate) fn new(fd: RawFd) -> Self {
        Self { fd, buf: vec![0; RECV_BUF_CAP], pos: 0, len: 0, stream_pos: 0, stream_end: 0, fds: VecDeque::new() }
    }

    fn recv_into(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut iov = libc::iovec { iov_base: dst.as_mut_ptr().cast(), iov_len: dst.len() };
            let mut cbuf = [0u64; 8];
            // SAFETY: zeroed msghdr filled with valid buffers for the duration of recvmsg.
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = std::mem::size_of_val(&cbuf);
            // SAFETY: fd is open for the lifetime of RecvBuf; iov and cbuf are valid.
            let n = unsafe { libc::recvmsg(self.fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let msg_start = self.stream_end;
            self.stream_end += n as u64;
            let msg_end = self.stream_end;
            // SAFETY: walking the control messages written by recvmsg.
            unsafe {
                let mut cm = libc::CMSG_FIRSTHDR(&msg);
                while !cm.is_null() {
                    if (*cm).cmsg_level == libc::SOL_SOCKET && (*cm).cmsg_type == libc::SCM_RIGHTS {
                        let count = ((*cm).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                        let data = libc::CMSG_DATA(cm) as *const RawFd;
                        for i in 0..count {
                            self.fds.push_back((msg_start, msg_end, OwnedFd::from_raw_fd(*data.add(i))));
                        }
                    }
                    cm = libc::CMSG_NXTHDR(&msg, cm);
                }
            }
            return Ok(n as usize);
        }
    }

    pub(crate) fn read_exact(&mut self, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            let avail = self.len - self.pos;
            if avail > 0 {
                let take = avail.min(dst.len());
                dst[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                self.stream_pos += take as u64;
                dst = &mut dst[take..];
                continue;
            }
            self.pos = 0;
            self.len = 0;
            if dst.len() >= RECV_BUF_CAP {
                let n = self.recv_into(dst)?;
                self.stream_pos += n as u64;
                dst = &mut dst[n..];
            } else {
                let mut tmp = std::mem::take(&mut self.buf);
                let res = self.recv_into(&mut tmp);
                self.buf = tmp;
                self.len = res?;
            }
        }
        Ok(())
    }

    /// Reads one 16-byte message header and returns `(hdr, hdr_start_offset)`.
    pub(crate) fn recv_header(&mut self) -> io::Result<([u8; 16], u64)> {
        let hdr_start = self.stream_pos;
        let mut hdr = [0u8; 16];
        self.read_exact(&mut hdr)?;
        Ok((hdr, hdr_start))
    }

    /// Claims the `SCM_RIGHTS` fd belonging to the frame that started at `hdr_start`.
    pub(crate) fn take_fd_for_frame(&mut self, hdr_start: u64, expects_fd: bool) -> Option<OwnedFd> {
        while let Some(&(_, msg_end, _)) = self.fds.front() {
            if msg_end <= hdr_start {
                self.fds.pop_front();
            } else {
                break;
            }
        }
        let at_span_end = self.pos == self.len;
        if !expects_fd && !at_span_end {
            return None;
        }
        let mut passed = None;
        if let Some(&(msg_start, msg_end, _)) = self.fds.front() {
            if hdr_start >= msg_start && hdr_start < msg_end {
                let (_, _, fd) = self.fds.pop_front().unwrap();
                passed = Some(fd);
                while let Some(&(next_start, _, _)) = self.fds.front() {
                    if next_start == msg_start {
                        self.fds.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }
        passed
    }
}

/// The client of a connection: its host pid and program (SO_PEERCRED), "?" where unknown
#[cfg(unix)]
pub(crate) fn peer_of(fd: std::os::fd::RawFd) -> String {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: fd is the connection's socket; cred and len are valid for the call
    let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred as *mut _ as *mut libc::c_void, &mut len) };
    if r != 0 || cred.pid <= 0 {
        return "?".into();
    }
    let prog = std::fs::read(format!("/proc/{}/cmdline", cred.pid))
        .ok()
        .and_then(|c| c.split(|b| *b == 0).next().map(|a| String::from_utf8_lossy(a).rsplit('/').next().unwrap_or("").to_string()))
        .unwrap_or_default();
    format!("pid {} {prog}", cred.pid)
}

// Keep ordinary command streams warm without pinning a connection's largest texture upload.
#[cfg(unix)]
const RETAIN_PAYLOAD: usize = 256 * 1024;

#[cfg(unix)]
fn payload_storage<'a>(cached: &'a mut Vec<u8>, temporary: &'a mut Vec<u8>, size: usize) -> &'a mut [u8] {
    if size > RETAIN_PAYLOAD {
        *temporary = vec![0; size];
        return temporary.as_mut_slice();
    }
    if size > cached.capacity() {
        cached.reserve_exact(size.next_power_of_two() - cached.len());
    }
    if size > cached.len() {
        cached.resize(size, 0);
    }
    &mut cached[..size]
}

// Caller holds the connection writer across the complete frame, including short writes.
#[cfg(unix)]
#[allow(dead_code)]
fn write_frame(writer: &mut impl Write, op: u32, seq: u64, payload: &[u8]) -> io::Result<()> {
    let mut header = [0; 16];
    header[..4].copy_from_slice(&op.to_le_bytes());
    header[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    header[8..].copy_from_slice(&seq.to_le_bytes());
    if payload.is_empty() {
        return writer.write_all(&header);
    }
    let mut parts = [IoSlice::new(&header), IoSlice::new(payload)];
    let mut pending = &mut parts[..];
    while !pending.is_empty() {
        match writer.write_vectored(pending) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut pending, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Serves one logical VKMTL connection over pre-framed message buffers (`[op:u32][size:u32][seq:u64][body]`),
/// used by the Windows `mtlvk.exe stdio-mux` backend for WSL2 hardware GPU acceleration.
#[allow(dead_code)]
pub fn serve_channel<B: AsRef<[u8]>>(
    n: usize,
    device: Device,
    is_cpu: bool,
    peer: String,
    rx: std::sync::mpsc::Receiver<B>,
    out: Sink,
    diag_mode: crate::diag::MtlvkDiagMode,
) {
    let mut state = match State::new_for_gpu(device, out.clone(), is_cpu) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtlvk: conn{n}: {e}");
            return;
        }
    };
    state.conn = n;
    state.peer = peer;
    state.diag_mode = diag_mode;
    state.surface_diag = diag_mode.is_enabled().then(|| Box::new(SurfaceDiag::default()));
    eprintln!("mtlvk: conn{n}: connected ({})", state.peer);
    while let Ok(frame_buf) = rx.recv() {
        let frame = frame_buf.as_ref();
        if frame.len() < 16 {
            eprintln!("mtlvk: conn{n}: short mux frame ({})", frame.len());
            break;
        }
        let op = u32::from_le_bytes(frame[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(frame[4..8].try_into().unwrap()) as usize;
        let seq = u64::from_le_bytes(frame[8..16].try_into().unwrap());
        if frame.len() < 16 + size {
            eprintln!("mtlvk: conn{n}: truncated mux frame ({} < {})", frame.len(), 16 + size);
            break;
        }
        let payload = &frame[16..16 + size];
        if state.log {
            eprintln!("mtlvk: conn{n}: op {op} size {size} seq {seq}");
        }
        let stats_req = STATS_REQ.load(std::sync::atomic::Ordering::Relaxed);
        if stats_req != state.stats_seen {
            state.stats_seen = stats_req;
            state.print_stats();
        }
        if op == TEX_ALLOC_SURFACE {
            if seq != 0 {
                let mut w = Wr::default();
                w.i32(-1).u32(0).u64(0);
                out(op | REPLY, seq, &w.0);
            }
            continue;
        }
        if matches!(op, TEX_SURFACE_LAYOUT | TEX_BIND_SURFACE) && seq == 0 {
            continue;
        }
        let reply = state.handle(op, payload, None);
        if let Some(reply) = reply {
            if seq != 0 {
                out(op | REPLY, seq, &reply);
            }
        }
    }
    eprintln!("mtlvk: conn{n}: closed");
}

/// x86Sim (#300): non-blocking Unix socket writer so completion-handler callbacks (`EV_CB_DONE`,
/// `EV_BUF_DATA`) and synchronous replies never stall the runtime's completion thread on a slow
/// client. Zero-alloc `sendmsg(MSG_DONTWAIT)` fast path when nothing is queued; overflows into a
/// bounded per-connection writer thread (`OUTBOX_MAX = 256 MiB`). `flush_and_call()` drains queued
/// bytes and serializes `SCM_RIGHTS` replies (`surface::send_reply`) so fd-bearing messages never
/// interleave mid-frame with async events.
#[cfg(unix)]
struct Outbox {
    fd: RawFd,
    q: Mutex<OutboxQ>,
    more: std::sync::Condvar,
    drained: std::sync::Condvar,
}

#[cfg(unix)]
#[derive(Default)]
struct OutboxQ {
    queued: VecDeque<Vec<u8>>,
    bytes: usize,
    busy: bool,
    closed: bool,
}

#[cfg(unix)]
const OUTBOX_MAX: usize = 256 << 20;

#[cfg(unix)]
impl Outbox {
    fn new(fd: RawFd) -> Self {
        Self {
            fd,
            q: Mutex::new(OutboxQ::default()),
            more: std::sync::Condvar::new(),
            drained: std::sync::Condvar::new(),
        }
    }

    fn send_frame(&self, conn: usize, op: u32, seq: u64, payload: &[u8]) {
        let mut hdr = [0u8; 16];
        hdr[..4].copy_from_slice(&op.to_le_bytes());
        hdr[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[8..16].copy_from_slice(&seq.to_le_bytes());
        let total = 16 + payload.len();

        let mut q = self.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if q.closed {
            return;
        }
        let mut at = 0usize;
        if !q.busy && q.queued.is_empty() {
            while at < total {
                let mut iovs = [
                    libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 },
                    libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 },
                ];
                let iov_len = if at < 16 {
                    iovs[0] = libc::iovec {
                        iov_base: hdr[at..].as_ptr() as *mut libc::c_void,
                        iov_len: 16 - at,
                    };
                    if payload.is_empty() {
                        1
                    } else {
                        iovs[1] = libc::iovec {
                            iov_base: payload.as_ptr() as *mut libc::c_void,
                            iov_len: payload.len(),
                        };
                        2
                    }
                } else {
                    iovs[0] = libc::iovec {
                        iov_base: payload[at - 16..].as_ptr() as *mut libc::c_void,
                        iov_len: total - at,
                    };
                    1
                };
                // SAFETY: `self.fd` stays open while `Outbox` lives; `iovs` points to stack `hdr` and `payload`.
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = iovs.as_mut_ptr();
                msg.msg_iovlen = iov_len;
                let n = unsafe { libc::sendmsg(self.fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
                if n > 0 {
                    at += n as usize;
                    continue;
                }
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    _ => {
                        q.closed = true;
                        self.drained.notify_all();
                        self.more.notify_one();
                        return;
                    }
                }
            }
            if at == total {
                return;
            }
        }
        let mut rest = Vec::with_capacity(total - at);
        if at < 16 {
            rest.extend_from_slice(&hdr[at..]);
            rest.extend_from_slice(payload);
        } else {
            rest.extend_from_slice(&payload[at - 16..]);
        }
        q.bytes += rest.len();
        q.queued.push_back(rest);
        if q.bytes > OUTBOX_MAX {
            eprintln!("mtlvk: conn{conn}: client read nothing of {} MB sent: cut off", q.bytes >> 20);
            q.closed = true;
            q.queued.clear();
            q.bytes = 0;
            // SAFETY: connection socket stays open until `serve()` returns after joining writer.
            unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
            self.drained.notify_all();
        }
        self.more.notify_one();
    }

    /// Waits until all queued async frames have finished writing, then runs `f` under the queue
    /// lock so `SCM_RIGHTS` frames never interleave with `send_frame()`.
    fn flush_and_call<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let mut q = self.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while (!q.queued.is_empty() || q.busy) && !q.closed {
            q = self.drained.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if q.closed {
            return None;
        }
        Some(f())
    }

    fn close(&self) {
        let mut q = self.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        q.closed = true;
        q.queued.clear();
        q.bytes = 0;
        // SAFETY: connection socket stays open while `Outbox` lives.
        unsafe { libc::shutdown(self.fd, libc::SHUT_RDWR) };
        self.drained.notify_all();
        self.more.notify_one();
    }

    fn write_queued(&self, mut stream: UnixStream, conn: usize) {
        let mut q = self.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            while q.queued.is_empty() && !q.closed {
                q = self.more.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if q.closed {
                self.drained.notify_all();
                return;
            }
            let took: Vec<Vec<u8>> = q.queued.drain(..).collect();
            q.bytes = 0;
            q.busy = true;
            drop(q);
            let t0 = std::time::Instant::now();
            let ok = took.iter().all(|m| stream.write_all(m).is_ok());
            let waited = t0.elapsed();
            if waited.as_secs_f64() >= 1.0 {
                eprintln!(
                    "mtlvk: conn{conn}: client took {:.1} s to read its replies ({})",
                    waited.as_secs_f64(),
                    if ok { "read" } else { "gone" }
                );
            }
            q = self.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            q.busy = false;
            if !ok {
                q.closed = true;
                q.queued.clear();
                q.bytes = 0;
                self.drained.notify_all();
                return;
            }
            if q.queued.is_empty() {
                self.drained.notify_all();
            }
        }
    }
}

#[cfg(unix)]
pub fn serve(
    n: usize,
    device: Device,
    is_cpu: bool,
    stream: UnixStream,
    diag_mode: crate::diag::MtlvkDiagMode,
) {
    let writer_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtlvk: conn{n}: clone stream: {e}");
            return;
        }
    };
    let mut surface_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtlvk: conn{n}: clone stream for surface: {e}");
            return;
        }
    };
    let outbox = Arc::new(Outbox::new(stream.as_raw_fd()));
    let writer_box = Arc::clone(&outbox);
    let writer_thread = match std::thread::Builder::new()
        .name(format!("mtlvk-out-{n}"))
        .spawn(move || writer_box.write_queued(writer_stream, n))
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("mtlvk: conn{n}: outbox thread spawn failed: {e}");
            return;
        }
    };
    struct OutboxGuard {
        outbox: Arc<Outbox>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for OutboxGuard {
        fn drop(&mut self) {
            self.outbox.close();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
    let _outbox_guard = OutboxGuard {
        outbox: Arc::clone(&outbox),
        thread: Some(writer_thread),
    };
    let event_box = Arc::clone(&outbox);
    let out: Sink = Arc::new(move |op, seq, payload: &[u8]| {
        event_box.send_frame(n, op, seq, payload);
    });
    let mut state = match State::new_for_gpu(device, out.clone(), is_cpu) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mtlvk: conn{n}: {e}");
            return;
        }
    };
    state.conn = n;
    state.diag_mode = diag_mode;
    state.surface_diag = diag_mode.is_enabled().then(|| Box::new(SurfaceDiag::default()));
    let fd = stream.as_raw_fd();
    state.peer = peer_of(fd);
    let mut rx = RecvBuf::new(fd);
    let mut cached = Vec::new();
    eprintln!("mtlvk: conn{n}: connected");
    loop {
        let (hdr, hdr_start) = match rx.recv_header() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("mtlvk: conn{n}: closed ({e})");
                return;
            }
        };
        let op = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let seq = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        if size > 256 * 1024 * 1024 {
            eprintln!("mtlvk: conn{n}: oversized frame {size}; closing");
            return;
        }
        let mut temporary = Vec::new();
        let payload = payload_storage(&mut cached, &mut temporary, size);
        if rx.read_exact(payload).is_err() {
            eprintln!("mtlvk: conn{n}: truncated message");
            return;
        }
        let passed = rx.take_fd_for_frame(hdr_start, frame_expects_fd(op, payload));
        if state.log {
            eprintln!("mtlvk: conn{n}: op {op} size {size} seq {seq}{}", if passed.is_some() { " +fd" } else { "" });
        }
        let stats_req = STATS_REQ.load(std::sync::atomic::Ordering::Relaxed);
        if stats_req != state.stats_seen {
            state.stats_seen = stats_req;
            state.print_stats();
        }
        if let Some(result) = surface::dispatch(op, seq, passed.is_some(), || state.alloc_surface(payload)) {
            if seq != 0
                && !matches!(
                    outbox.flush_and_call(|| surface::send_reply(&mut surface_stream, seq, result)),
                    Some(Ok(()))
                )
            {
                return;
            }
            continue;
        }
        if matches!(op, TEX_SURFACE_LAYOUT | TEX_BIND_SURFACE) && seq == 0 {
            continue;
        }
        let reply = state.handle(op, payload, passed);
        if let Some(reply) = reply {
            if seq != 0 {
                out(op | REPLY, seq, &reply);
            }
        }
    }
}

/// Exercises the handlers on this GPU the way metalhostd drives them, with a memfd as the app's memory.
#[cfg(unix)]
pub fn selftest(device: &Device) -> Res<()> {
    let (tx, rx) = std::sync::mpsc::channel::<(u32, Vec<u8>)>();
    let tx = Mutex::new(tx);
    let mut s = State::new(
        device.clone(),
        Arc::new(move |op, _, p| {
            let _ = tx.lock().unwrap().send((op, p.to_vec()));
        }),
    )?;
    s.log = true;
    let h = s.handle(HELLO, &[], None).unwrap();
    let mut r = Rd::new(&h);
    let (reg, _, _, _, nl) = (r.u64(), r.u64(), r.u64(), r.u32(), r.u32());
    println!("hello: registryID {reg:#x} name {}", String::from_utf8_lossy(r.bytes(nl as usize)));

    // the app's buffer: a memfd mapped here (as metalhostd maps it), handed over by fd
    const LEN: usize = 64 * 64 * 4;
    // SAFETY: plain syscalls.
    let memfd = unsafe { libc::memfd_create(c"selftest".as_ptr(), 0) };
    unsafe { libc::ftruncate(memfd, (2 * LEN) as i64) };
    let app = unsafe { libc::mmap(std::ptr::null_mut(), 2 * LEN, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, memfd, 0) } as *mut u8;
    let app = unsafe { std::slice::from_raw_parts_mut(app, 2 * LEN) };
    for (i, b) in app[..LEN].iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let mut w = Wr::default();
    w.u64(1).u64((2 * LEN) as u64).u64(0).u64(0).u32(1).u32(1);
    let rep = s.handle(BUF_NEW, &w.0, Some(unsafe { OwnedFd::from_raw_fd(libc::dup(memfd)) })).unwrap();
    let mut r = Rd::new(&rep);
    let (st, copied) = (r.u32() as i32, r.u32());
    println!("buffer: status {st} copied {copied} mirrored {}", s.mirrors.contains_key(&1));
    if st != 0 {
        return Err("BUF_NEW failed".into());
    }
    // texture 64x64 RGBA8, private, render target
    let mut w = Wr::default();
    w.u64(2).u32(2).u32(70).u64(64).u64(64).u64(1).u32(1).u32(1).u64(1).u64(0x20).u64(0x4 | 0x1).u32(0x05040302).u32(1);
    let rep = s.handle(TEX_NEW, &w.0, None).unwrap();
    if rep[0] != 0 {
        return Err("TEX_NEW failed".into());
    }
    let mut w = Wr::default();
    w.u64(3);
    s.handle(QUEUE_NEW, &w.0, None);
    let mut w = Wr::default();
    w.u64(4).u32(1).u32(0);
    s.handle(EVENT_NEW, &w.0, None);

    // cb: clear texture to (0.25, 0.5, 0.75, 1), copy it into the second half of the buffer, copy the first
    // half's first 16 bytes over its last 16 bytes, signal event 4 = 7
    let mut pass = Wr::default();
    for i in 0..MAX_COLOR {
        pass.u64(if i == 0 { 2 } else { 0 }).u32(0).u32(0).u32(0).u32(2).u32(1).u32(0);
        pass.f64(0.25).f64(0.5).f64(0.75).f64(1.0).u64(0).u32(0).u32(0);
    }
    for _ in 0..2 {
        pass.u64(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).f64(0.0).f64(0.0).f64(0.0).f64(0.0).u64(0).u32(0).u32(0);
    }
    pass.u64(64).u64(64).u64(0).u64(1);
    let mut cmds = Wr::default();
    cmds.u32(C_RENDER_PASS).u32(pass.0.len() as u32).bytes(&pass.0);
    let mut tb = Wr::default();
    tb.u64(2).u32(0).u32(0).u64(0).u64(0).u64(0).u64(64).u64(64).u64(1).u64(1).u64(LEN as u64).u64(256).u64(LEN as u64).u64(0);
    cmds.u32(C_COPY_TB).u32(tb.0.len() as u32).bytes(&tb.0);
    let mut bb = Wr::default();
    bb.u64(1).u64(0).u64(1).u64((LEN - 16) as u64).u64(16);
    cmds.u32(C_COPY_BB).u32(bb.0.len() as u32).bytes(&bb.0);
    let mut sg = Wr::default();
    sg.u64(4).u64(7);
    cmds.u32(C_SIGNAL).u32(sg.0.len() as u32).bytes(&sg.0);
    let mut w = Wr::default();
    w.u64(3).u64(10).u32(4).u32(0).bytes(&cmds.0);
    s.handle(CB_COMMIT, &w.0, None);
    let (op, p) = rx.recv_timeout(std::time::Duration::from_secs(10)).map_err(err("completion"))?;
    let mut r = Rd::new(&p);
    let (cb, status, error) = (r.u64(), r.u32(), r.u32());
    println!("completion: op {op} cb {cb} status {status} error {error}");
    if status != 4 {
        return Err("command buffer failed".into());
    }
    let px = &app[LEN..LEN + 4];
    println!("cleared texel via memfd: {px:?}");
    // the device rounds the clear colour its own way (metal2vulkan-degrade-device-color-conversion): +-1 per channel
    if px.iter().zip([64u8, 128, 191, 255]).any(|(&g, w)| g.abs_diff(w) > 1) {
        return Err(format!("texel {px:?}"));
    }
    if app[LEN - 16..LEN] != app[0..16] {
        return Err("buffer copy not visible".into());
    }
    let mut w = Wr::default();
    w.u64(4);
    let v = u64::from_le_bytes(s.handle(EVENT_GET, &w.0, None).unwrap()[..8].try_into().unwrap());
    println!("event value: {v}");
    if v != 7 {
        return Err("event".into());
    }
    // replaceRegion / getBytes round trip on the private texture
    let src: Vec<u8> = (0..16 * 4).map(|i| i as u8).collect();
    let mut w = Wr::default();
    w.u64(2).u64(8).u64(8).u64(0).u64(4).u64(4).u64(1).u32(0).u32(0).u64(16).u64(64).u64(64).bytes(&src);
    s.handle(TEX_REPLACE, &w.0, None);
    let mut w = Wr::default();
    w.u64(2).u64(8).u64(8).u64(0).u64(4).u64(4).u64(1).u32(0).u32(0).u64(16).u64(64).u64(64);
    let rep = s.handle(TEX_GETBYTES, &w.0, None).unwrap();
    if rep[16..] != src[..] {
        return Err(format!("getBytes {:?}", &rep[16..32]));
    }
    println!("replaceRegion/getBytes round trip ok");

    // x86Sim Speed 1c: IOSurface row pitch must survive VRAM copy-back.
    // Arm64 home is 1206 wide: tight rows are 4824 bytes, IOSurface/ring stride is 4864 (64-byte
    // aligned). A write that uses width*4 into that buffer shows as thin diagonal lines when the
    // ring is read with the real stride (pad/4 = 10 px of shift per row). The x86 device is 1179
    // wide (4716 tight vs 4736 aligned): same class of bug, smaller pad. This probe uses the arm64
    // sizes and checks every row's content and that the 40-byte pad is untouched.
    {
        const W: u64 = 1206;
        const H: u64 = 900; // >= VRAM_MIN_PIXELS (1e6) so the VRAM proxy path runs
        const BPR: u64 = 4864; // align64(1206*4)
        const TIGHT: u64 = W * 4;
        const PAD: u64 = BPR - TIGHT; // 40
        assert_eq!(PAD, 40);
        let bytes = (BPR * H) as usize;
        let memfd = unsafe { libc::memfd_create(c"stride".as_ptr(), 0) };
        unsafe { libc::ftruncate(memfd, bytes as i64) };
        let base = unsafe { libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, memfd, 0) } as *mut u8;
        let surf = unsafe { std::slice::from_raw_parts_mut(base, bytes) };
        surf.fill(0xCD);
        let mut w = Wr::default();
        w.u64(0x101).u64(bytes as u64).u64(0).u64(0).u32(1).u32(1);
        let rep = s.handle(BUF_NEW, &w.0, Some(unsafe { OwnedFd::from_raw_fd(libc::dup(memfd)) })).unwrap();
        if Rd::new(&rep).u32() != 0 {
            return Err("stride BUF_NEW failed".into());
        }
        // TEX_NEW_BUF: id, buffer, texdesc, offset, bytesPerRow, iosurface=1, planar=0
        // BGRA8Unorm=80, Type2D=2, Shared=0, usage RenderTarget|ShaderRead = 0x4|0x1
        let mut w = Wr::default();
        w.u64(0x102).u64(0x101).u32(2).u32(80).u64(W).u64(H).u64(1).u32(1).u32(1).u64(1).u64(0).u64(0x4 | 0x1).u32(0x05040302).u32(1).u64(0).u64(BPR).u32(1).u32(0);
        let rep = s.handle(TEX_NEW_BUF, &w.0, None).unwrap();
        if rep[0] != 0 {
            return Err(format!("stride TEX_NEW_BUF failed: {:?}", &rep[..4.min(rep.len())]));
        }
        if !s.proxies.contains_key(&0x102) {
            return Err("stride: expected VRAM proxy for 1206x900 IOSurface render target".into());
        }
        let mut w = Wr::default();
        w.u64(0x103);
        s.handle(QUEUE_NEW, &w.0, None);
        // Clear the (proxied) texture to opaque red in BGRA = (0, 0, 255, 255)
        let mut pass = Wr::default();
        for i in 0..MAX_COLOR {
            pass.u64(if i == 0 { 0x102 } else { 0 }).u32(0).u32(0).u32(0).u32(2).u32(1).u32(0);
            pass.f64(1.0).f64(0.0).f64(0.0).f64(1.0).u64(0).u32(0).u32(0);
        }
        for _ in 0..2 {
            pass.u64(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).f64(0.0).f64(0.0).f64(0.0).f64(0.0).u64(0).u32(0).u32(0);
        }
        pass.u64(W).u64(H).u64(0).u64(1);
        let mut cmds = Wr::default();
        cmds.u32(C_RENDER_PASS).u32(pass.0.len() as u32).bytes(&pass.0);
        let mut w = Wr::default();
        w.u64(0x103).u64(0x11).u32(1).u32(0).bytes(&cmds.0);
        s.handle(CB_COMMIT, &w.0, None);
        let (op, p) = rx.recv_timeout(std::time::Duration::from_secs(30)).map_err(err("stride completion"))?;
        let mut r = Rd::new(&p);
        let (cb, status, error) = (r.u64(), r.u32(), r.u32());
        println!("stride completion: op {op} cb {cb} status {status} error {error}");
        if status != 4 {
            return Err("stride command buffer failed".into());
        }
        let mut bad_px = 0u64;
        let mut bad_pad = 0u64;
        for y in 0..H {
            let row = (y * BPR) as usize;
            for x in 0..W {
                let o = row + (x * 4) as usize;
                let px = [surf[o], surf[o + 1], surf[o + 2], surf[o + 3]];
                // BGRA clear red; allow +-1 on the converted channel
                if px[0] > 1 || px[1] > 1 || px[2] < 254 || px[3] < 254 {
                    bad_px += 1;
                    if bad_px <= 3 {
                        println!("stride bad texel ({x},{y}) BGRA={px:?}");
                    }
                }
            }
            for p in 0..PAD {
                if surf[row + TIGHT as usize + p as usize] != 0xCD {
                    bad_pad += 1;
                }
            }
        }
        println!("stride 1206x{H} bpr {BPR}: {bad_px} wrong texels, {bad_pad} pad bytes overwritten (want 0, 0)");
        if bad_px != 0 || bad_pad != 0 {
            return Err(format!("stride mismatch: {bad_px} wrong texels, {bad_pad} pad bytes clobbered (tight write into padded IOSurface)"));
        }
        unsafe {
            libc::munmap(base.cast(), bytes);
            libc::close(memfd);
        }
        println!("IOSurface VRAM copy-back stride 1206/4864 ok");
    }

    // darwinkit#98: bounded C_WAIT timeout completes with MTLCommandBufferStatusError (5) /
    // MTLCommandBufferErrorTimeout (2) without mutating the waited event; signaling before the
    // deadline completes with MTLCommandBufferStatusCompleted (4) / 0.
    {
        let mut w = Wr::default();
        w.u64(41).u32(1).u32(0);
        s.handle(EVENT_NEW, &w.0, None);
        let mut wwait = Wr::default();
        wwait.u64(41).u64(1).u64(40); // 40 ms timeout on unsignaled event
        let mut cmds = Wr::default();
        cmds.u32(C_WAIT).u32(wwait.0.len() as u32).bytes(&wwait.0);
        let mut w = Wr::default();
        w.u64(3).u64(9001).u32(1).u32(0).bytes(&cmds.0);
        s.handle(CB_COMMIT, &w.0, None);
        let (op, p) = rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(err("timed wait timeout"))?;
        let mut r = Rd::new(&p);
        let (cb_id, status, error) = (r.u64(), r.u32(), r.u32());
        if op != EV_CB_DONE || cb_id != 9001 || status != 5 || error != 2 {
            return Err(format!("timed wait expected (5, 2), got op={op} cb={cb_id} status={status} error={error}"));
        }
        let mut w = Wr::default();
        w.u64(41);
        let after = u64::from_le_bytes(s.handle(EVENT_GET, &w.0, None).unwrap()[..8].try_into().unwrap());
        if after != 0 {
            return Err(format!("timed wait mutated waited event: got {after}, expected 0"));
        }

        // Now wait with a generous 5000 ms timeout and satisfy via EVENT_SET immediately.
        let mut wwait2 = Wr::default();
        wwait2.u64(41).u64(5).u64(5000);
        let mut cmds2 = Wr::default();
        cmds2.u32(C_WAIT).u32(wwait2.0.len() as u32).bytes(&wwait2.0);
        let mut w = Wr::default();
        w.u64(3).u64(9002).u32(1).u32(0).bytes(&cmds2.0);
        s.handle(CB_COMMIT, &w.0, None);
        let mut w = Wr::default();
        w.u64(41).u64(5);
        s.handle(EVENT_SET, &w.0, None);
        let (op, p) = rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(err("timed wait signaled"))?;
        let mut r = Rd::new(&p);
        let (cb_id, status, error) = (r.u64(), r.u32(), r.u32());
        if op != EV_CB_DONE || cb_id != 9002 || status != 4 || error != 0 {
            return Err(format!("signaled timed wait expected (4, 0), got op={op} cb={cb_id} status={status} error={error}"));
        }
        println!("bounded C_WAIT timeout + signal ok");
    }
    Ok(())
}

/// Stage 4 on this GPU through the handlers: library, functions (with constants), pipelines, compute
/// dispatches over memfd-imported buffers, setBytes, threadgroup memory, a buffer of GPU addresses.
#[cfg(unix)]
pub fn selftest_compute(device: &Device, metallib: &[u8]) -> Res<()> {
    let (tx, rx) = std::sync::mpsc::channel::<(u32, Vec<u8>)>();
    let tx = Mutex::new(tx);
    let mut s = State::new(
        device.clone(),
        Arc::new(move |op, _, p| {
            let _ = tx.lock().unwrap().send((op, p.to_vec()));
        }),
    )?;
    s.log = true;
    let mut w = Wr::default();
    w.u64(100).u64(metallib.len() as u64).bytes(metallib);
    let rep = s.handle(LIB_NEW, &w.0, None).unwrap();
    if rep[0..4] != [0, 0, 0, 0] {
        return Err("LIB_NEW failed".into());
    }
    let func = |s: &mut State, id: u64, name: &str, consts: &[(u32, u32, Vec<u8>)]| -> Res<()> {
        let mut w = Wr::default();
        w.u64(id).u64(100).u32(name.len() as u32).u32(consts.len() as u32).bytes(name.as_bytes());
        for (i, t, b) in consts {
            w.u32(*i).u32(*t).u32(b.len() as u32).u32(0).bytes(b);
        }
        let rep = s.handle(FUNC_NEW, &w.0, None).unwrap();
        if rep[0..4] != [0, 0, 0, 0] {
            return Err(format!("FUNC_NEW {name}"));
        }
        let mut w = Wr::default();
        w.u64(id + 1).u64(id).u32(0).u32(0);
        let rep = s.handle(CPS_NEW, &w.0, None).unwrap();
        let mut r = Rd::new(&rep);
        let (st, tew, max) = (r.u32(), r.u32(), r.u32());
        println!("pipeline {name}: status {st} threadExecutionWidth {tew} maxTotalThreadsPerThreadgroup {max}");
        if st != 0 {
            Err(format!("CPS_NEW {name}"))
        } else {
            Ok(())
        }
    };
    func(&mut s, 200, "vadd", &[])?;
    // MTLDataTypeFloat = 3, Bool = 53, Int = 29
    func(&mut s, 210, "fconst", &[(0, 3, 2.5f32.to_le_bytes().to_vec()), (1, 53, vec![1]), (2, 29, 3i32.to_le_bytes().to_vec())])?;
    func(&mut s, 220, "reduce_sum", &[])?;
    func(&mut s, 230, "via_ptr", &[])?;

    const N: usize = 1024;
    let mk = |s: &mut State, id: u64, n: usize, init: &dyn Fn(usize) -> f32| -> Res<&'static mut [f32]> {
        // SAFETY: plain syscalls; the mapping is leaked for the test.
        let fd = unsafe { libc::memfd_create(c"selftest".as_ptr(), 0) };
        unsafe { libc::ftruncate(fd, (n * 4) as i64) };
        let p = unsafe { libc::mmap(std::ptr::null_mut(), n * 4, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) } as *mut f32;
        let v = unsafe { std::slice::from_raw_parts_mut(p, n) };
        for (i, x) in v.iter_mut().enumerate() {
            *x = init(i);
        }
        let mut w = Wr::default();
        w.u64(id).u64((n * 4) as u64).u64(0).u64(0).u32(1).u32(1);
        let rep = s.handle(BUF_NEW, &w.0, Some(unsafe { OwnedFd::from_raw_fd(fd) })).unwrap();
        if rep[0..4] != [0, 0, 0, 0] {
            return Err("BUF_NEW".into());
        }
        Ok(v)
    };
    let a = mk(&mut s, 301, N, &|i| i as f32)?;
    let b = mk(&mut s, 302, N, &|i| 2.0 * i as f32)?;
    let c = mk(&mut s, 303, N, &|_| -1.0)?;
    let d = mk(&mut s, 304, N, &|_| -1.0)?;
    let e = mk(&mut s, 306, N, &|_| -1.0)?;
    let gpu_of = |s: &State, id: u64| s.buf(id).unwrap().gpu_address();
    let mut w = Wr::default();
    w.u64(400);
    s.handle(QUEUE_NEW, &w.0, None);

    let mut cmds = Wr::default();
    let mut n = 0u32;
    let mut cmd = |k: u32, body: &Wr| {
        cmds.u32(k).u32(body.0.len() as u32).bytes(&body.0);
        n += 1;
    };
    let mut x = Wr::default();
    x.u32(0).u32(0);
    cmd(C_CS_BEGIN, &x);
    let mut x = Wr::default();
    x.u64(201);
    cmd(C_CS_PIPELINE, &x);
    for (i, id) in [301u64, 302, 303].iter().enumerate() {
        let mut x = Wr::default();
        x.u64(*id).u64(0).u32(i as u32).u32(0);
        cmd(C_CS_BUFFER, &x);
    }
    let mut x = Wr::default();
    x.u32(0).u32(0).u64(N as u64).u64(1).u64(1).u64(64).u64(1).u64(1);
    cmd(C_CS_DISPATCH, &x);
    // fconst: d = -(a * 2.5 + 3)
    let mut x = Wr::default();
    x.u64(211);
    cmd(C_CS_PIPELINE, &x);
    let mut x = Wr::default();
    x.u64(301).u64(0).u32(0).u32(0);
    cmd(C_CS_BUFFER, &x);
    let mut x = Wr::default();
    x.u64(304).u64(0).u32(1).u32(0);
    cmd(C_CS_BUFFER, &x);
    let mut x = Wr::default();
    x.u32(0).u32(0).u64(N as u64).u64(1).u64(1).u64(64).u64(1).u64(1);
    cmd(C_CS_DISPATCH, &x);
    // via_ptr through setBytes: {src = gpu(a), dst = gpu(e), count}
    let mut x = Wr::default();
    x.u64(231);
    cmd(C_CS_PIPELINE, &x);
    let mut ptrs = Wr::default();
    ptrs.u64(gpu_of(&s, 301)).u64(gpu_of(&s, 306)).u32(N as u32).u32(0);
    let mut x = Wr::default();
    x.u32(0).u32(ptrs.0.len() as u32).bytes(&ptrs.0);
    cmd(C_CS_BYTES, &x);
    for (id, usage) in [(301u64, 1u32), (306, 2)] {
        let mut x = Wr::default();
        x.u64(id).u32(usage).u32(0);
        cmd(C_CS_USE, &x);
    }
    let mut x = Wr::default();
    x.u32(0).u32(0).u64(N as u64).u64(1).u64(1).u64(64).u64(1).u64(1);
    cmd(C_CS_DISPATCH, &x);
    cmd(C_CS_END, &Wr::default());
    let mut w = Wr::default();
    w.u64(400).u64(500).u32(n).u32(0).bytes(&cmds.0);
    s.handle(CB_COMMIT, &w.0, None);
    let (_, p) = rx.recv_timeout(std::time::Duration::from_secs(20)).map_err(err("completion"))?;
    let mut r = Rd::new(&p);
    let (_, status) = (r.u64(), r.u32());
    if status != 4 {
        return Err(format!("compute command buffer status {status}"));
    }
    let bad_add = (0..N).filter(|&i| c[i] != a[i] + b[i]).count();
    let bad_fc = (0..N).filter(|&i| d[i] != -(a[i] * 2.5 + 3.0)).count();
    let bad_ptr = (0..N).filter(|&i| e[i] != a[i] * 2.0 + 1.0).count();
    println!("vadd: {bad_add} wrong; fconst: {bad_fc} wrong (d[1] = {}); via_ptr: {bad_ptr} wrong (e[1] = {})", d[1], e[1]);
    if bad_add + bad_fc + bad_ptr != 0 {
        return Err("compute results".into());
    }

    // x86Sim (issue #197): sample_tex copies a texture's first 4x4 texels into a buffer through a sampler (nearest,
    // clamped to the edge), after an optional render pass in the same command buffer.
    func(&mut s, 240, "sample_tex", &[])?;
    let mut w = Wr::default();
    w.u64(600).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(1).bytes(&0f32.to_le_bytes()).bytes(&f32::MAX.to_le_bytes()).u32(0).u32(1).u32(0);
    if s.handle(SAMPLER_NEW, &w.0, None).unwrap()[0..4] != [0, 0, 0, 0] {
        return Err("SAMPLER_NEW failed".into());
    }
    let sample = |s: &mut State, pass: Option<&Wr>, tex: u64, out: u64, cb: u64| -> Res<()> {
        let mut cmds = Wr::default();
        let mut n = 0u32;
        let mut cmd = |k: u32, body: &Wr| {
            cmds.u32(k).u32(body.0.len() as u32).bytes(&body.0);
            n += 1;
        };
        if let Some(pass) = pass {
            cmd(C_RENDER_PASS, pass);
        }
        let mut x = Wr::default();
        x.u32(0).u32(0);
        cmd(C_CS_BEGIN, &x);
        let mut x = Wr::default();
        x.u64(241);
        cmd(C_CS_PIPELINE, &x);
        let mut x = Wr::default();
        x.u64(tex).u32(0).u32(0);
        cmd(C_CS_TEXTURE, &x);
        let mut x = Wr::default();
        x.u64(600).u32(0).u32(0).bytes(&0f32.to_le_bytes()).bytes(&0f32.to_le_bytes());
        cmd(C_CS_SAMPLER, &x);
        let mut x = Wr::default();
        x.u64(out).u64(0).u32(0).u32(0);
        cmd(C_CS_BUFFER, &x);
        let mut x = Wr::default();
        x.u32(0).u32(0).u64(4).u64(4).u64(1).u64(4).u64(4).u64(1);
        cmd(C_CS_DISPATCH, &x);
        cmd(C_CS_END, &Wr::default());
        let mut w = Wr::default();
        w.u64(400).u64(cb).u32(n).u32(0).bytes(&cmds.0);
        s.handle(CB_COMMIT, &w.0, None);
        let (_, p) = rx.recv_timeout(std::time::Duration::from_secs(20)).map_err(err("completion"))?;
        let mut r = Rd::new(&p);
        let (_, status) = (r.u64(), r.u32());
        if status != 4 {
            Err(format!("sample_tex command buffer {cb} status {status}"))
        } else {
            Ok(())
        }
    };
    // the 4x4 texels sample_tex wrote for a texture `width` wide that are not `want` (to 1/255)
    let wrong = |out: &[f32], width: usize, want: [f32; 4]| -> usize { (0..16).filter(|i| (0..4).any(|c| (out[((i / 4) * width + i % 4) * 4 + c] - want[c]).abs() > 1.0 / 255.0)).count() };

    // A texture made with a swizzle is read through it: RGBA8Unorm texels (0.2, 0.4, 0.8, 1) through
    // [blue, one, red, alpha] (MTLTextureSwizzle: zero 0, one 1, red 2, green 3, blue 4, alpha 5).
    let mut w = Wr::default();
    w.u64(610).u32(2).u32(70).u64(4).u64(4).u64(1).u32(1).u32(1).u64(1).u64(0x20).u64(0x1).u32(4 | 1 << 8 | 2 << 16 | 5 << 24).u32(1);
    if s.handle(TEX_NEW, &w.0, None).unwrap()[0] != 0 {
        return Err("swizzle TEX_NEW failed".into());
    }
    let mut w = Wr::default();
    w.u64(610).u64(0).u64(0).u64(0).u64(4).u64(4).u64(1).u32(0).u32(0).u64(16).u64(64).u64(64).bytes(&[51u8, 102, 204, 255].repeat(16));
    s.handle(TEX_REPLACE, &w.0, None);
    let o = mk(&mut s, 307, 64, &|_| -1.0)?;
    sample(&mut s, None, 610, 307, 501)?;
    let bad = wrong(o, 4, [0.8, 1.0, 0.2, 1.0]);
    println!("descriptor swizzle [blue, one, red, alpha]: texel {:?}, {bad} wrong", &o[..4]);
    if bad != 0 {
        return Err("a texture descriptor's swizzle is not read through".into());
    }

    // An app's drawable is a render target only; a texture made later over the same surface shares its VRAM
    // texture and is sampled, so it reads what the first one drew.
    const W: u64 = 1206;
    const H: u64 = 900; // >= VRAM_MIN_PIXELS
    const BPR: u64 = 4864;
    // SAFETY: plain syscalls; the surface's pages are only mtlvk's here.
    let fd = unsafe { libc::memfd_create(c"surface".as_ptr(), 0) };
    unsafe { libc::ftruncate(fd, (BPR * H) as i64) };
    let mut w = Wr::default();
    w.u64(700).u64(BPR * H).u64(0).u64(0).u32(1).u32(1);
    if s.handle(BUF_NEW, &w.0, Some(unsafe { OwnedFd::from_raw_fd(fd) })).unwrap()[0..4] != [0, 0, 0, 0] {
        return Err("surface BUF_NEW failed".into());
    }
    // BGRA8Unorm over the surface (iosurface = 1): RenderTarget, then RenderTarget | ShaderRead
    for (id, usage) in [(701u64, 0x4u64), (702, 0x4 | 0x1)] {
        let mut w = Wr::default();
        w.u64(id).u64(700).u32(2).u32(80).u64(W).u64(H).u64(1).u32(1).u32(1).u64(1).u64(0).u64(usage).u32(0x05040302).u32(1);
        w.u64(0).u64(BPR).u32(1).u32(0);
        if s.handle(TEX_NEW_BUF, &w.0, None).unwrap()[0] != 0 {
            return Err(format!("surface TEX_NEW_BUF {id} failed"));
        }
    }
    if !s.proxy_keys.contains_key(&701) || s.proxy_keys.get(&701) != s.proxy_keys.get(&702) {
        return Err("expected the two textures over one surface to share a VRAM texture".into());
    }
    // clear the first to (1, 0, 0, 1), then sample the second
    let mut pass = Wr::default();
    for i in 0..MAX_COLOR {
        pass.u64(if i == 0 { 701 } else { 0 }).u32(0).u32(0).u32(0).u32(2).u32(1).u32(0);
        pass.f64(1.0).f64(0.0).f64(0.0).f64(1.0).u64(0).u32(0).u32(0);
    }
    for _ in 0..2 {
        pass.u64(0).u32(0).u32(0).u32(0).u32(0).u32(0).u32(0).f64(0.0).f64(0.0).f64(0.0).f64(0.0).u64(0).u32(0).u32(0);
    }
    pass.u64(W).u64(H).u64(0).u64(1);
    let o = mk(&mut s, 308, 4 * W as usize * 4, &|_| -1.0)?;
    sample(&mut s, Some(&pass), 702, 308, 502)?;
    let bad = wrong(o, W as usize, [1.0, 0.0, 0.0, 1.0]);
    println!("sampled texture over a render-target-only drawable's surface: texel {:?}, {bad} wrong", &o[..4]);
    if bad != 0 {
        return Err("a texture sharing a render-target-only VRAM texture reads nothing".into());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn reply_frame_writes_original_payload_and_resumes_short_writes() {
        struct ShortWriter<'a> {
            body: &'a [u8],
            bytes: Vec<u8>,
            limit: usize,
            calls: usize,
        }

        impl Write for ShortWriter<'_> {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                panic!("expected vectored frame")
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
                self.calls += 1;
                if self.calls == 1 {
                    assert_eq!(parts.len(), 2);
                    assert_eq!(parts[1].as_ptr(), self.body.as_ptr());
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let start = self.bytes.len();
                for part in parts {
                    let n = part.len().min(self.limit - (self.bytes.len() - start));
                    self.bytes.extend_from_slice(&part[..n]);
                }
                Ok(self.bytes.len() - start)
            }
        }

        let body = [20, 21, 22, 23];
        let op = 0x04030201;
        let seq = 0x100f0e0d0c0b0a09;
        for limit in [1, 15, 16, 17, 20] {
            let mut writer = ShortWriter { body: &body, bytes: Vec::new(), limit, calls: 0 };
            write_frame(&mut writer, op, seq, &body).unwrap();
            assert_eq!(writer.bytes, [1, 2, 3, 4, 4, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 20, 21, 22, 23]);
            if limit == 20 {
                assert_eq!(writer.calls, 2); // interruption followed by one successful write
            }
        }
        let mut stalled = ShortWriter { body: &body, bytes: Vec::new(), limit: 0, calls: 0 };
        assert_eq!(write_frame(&mut stalled, op, seq, &body).unwrap_err().kind(), io::ErrorKind::WriteZero);
        let mut empty = Vec::new();
        write_frame(&mut empty, op, seq, &[]).unwrap();
        assert_eq!(empty, [1, 2, 3, 4, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16]);
    }

    #[test]
    fn payload_storage_reuses_only_the_announced_prefix() {
        let (mut cached, mut temporary) = (Vec::new(), Vec::new());
        let full = payload_storage(&mut cached, &mut temporary, RETAIN_PAYLOAD);
        full.fill(0xac);
        let address = full.as_ptr();
        for size in [0, 3, 4096, RETAIN_PAYLOAD] {
            let body = payload_storage(&mut cached, &mut temporary, size);
            assert_eq!(body.as_ptr(), address);
            assert_eq!(body.len(), size);
            assert!(body.iter().all(|&byte| byte == 0xac));
        }
        payload_storage(&mut cached, &mut temporary, RETAIN_PAYLOAD + 1).fill(0x37);
        assert_eq!(cached.as_ptr(), address);
        assert!(cached.iter().all(|&byte| byte == 0xac));
    }

    #[test]
    #[ignore = "requires the qualification lavapipe ICD"]
    fn receive_reuse_preserves_buffer_write_boundaries() {
        fn send(stream: &mut UnixStream, op: u32, seq: u64, body: &[u8]) {
            let mut frame = Wr::default();
            frame.u32(op).u32(body.len() as u32).u64(seq).bytes(body);
            stream.write_all(&frame.0).unwrap();
        }
        fn reply(stream: &mut UnixStream, op: u32, seq: u64) -> Vec<u8> {
            let mut header = [0; 16];
            stream.read_exact(&mut header).unwrap();
            let mut r = Rd::new(&header);
            assert_eq!(r.u32(), op | REPLY);
            let size = r.u32() as usize;
            assert_eq!(r.u64(), seq);
            let mut bytes = vec![0; size];
            stream.read_exact(&mut bytes).unwrap();
            bytes
        }
        let (device, _) = crate::open_device().unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let worker = std::thread::spawn(move || {
            serve(
                0,
                device,
                false,
                server,
                crate::diag::MtlvkDiagMode::None,
            )
        });
        let mut new = Wr::default();
        new.u64(1).u64(4).u64(0).u64(0).u32(0).u32(0);
        send(&mut client, BUF_NEW, 1, &new.0);
        assert_eq!(&reply(&mut client, BUF_NEW, 1)[..4], &[0; 4]);
        let mut write = Wr::default();
        write.u64(1).u64(0).u64(4).bytes(&[1, 2, 3, 4]);
        send(&mut client, BUF_WRITE, 0, &write.0);
        // BUF_WRITE clips its declared byte count to the data actually in the frame.
        write.0[8] = 1; // write at offset one; consuming stale bytes would alter the tail
        write.0.truncate(25);
        write.0[24] = 9;
        send(&mut client, BUF_WRITE, 0, &write.0);
        write.0[8] = 0;
        send(&mut client, BUF_READ, 2, &write.0[..24]);
        assert_eq!(reply(&mut client, BUF_READ, 2), [0, 0, 0, 0, 0, 0, 0, 0, 1, 9, 3, 4]);
        drop(client);
        worker.join().unwrap();
    }

    /// VKMTL_CPS_NEW's stage input block as metalhostd writes it (vk_put_stage_input): the check
    /// p27-pipeline-layout-descriptors' two floats per thread in x, plus a dynamic-stride layout and an indexed step.
    #[test]
    fn stage_input_block_decodes_as_metalhostd_writes_it() {
        let mut w = Wr::default();
        // has, MTLIndexTypeUInt32, index buffer 4, 2 layouts, 3 attributes, pad
        w.u32(1).u32(1).u32(4).u32(2).u32(3).u32(0);
        w.u32(0).u32(8).u32(5).u32(1); // buffer 0: stride 8, threadPositionInGridX, rate 1
        w.u32(3).u32(u32::MAX).u32(7).u32(2); // buffer 3: MTLBufferLayoutStrideDynamic, x indexed, rate 2
        w.u32(0).u32(28).u32(0).u32(0); // float at 0 of buffer 0
        w.u32(1).u32(28).u32(4).u32(0); // float at 4 of buffer 0
        w.u32(5).u32(9).u32(0).u32(3); // uchar4 normalized at 0 of buffer 3
        let d = stage_input_desc(&mut Rd::new(&w.0)).unwrap().expect("a stage input descriptor");
        assert_eq!(d.index_type, IndexType::UInt32);
        assert_eq!(d.index_buffer_index, 4);
        let l0 = d.layouts[&0];
        assert_eq!((l0.stride, l0.step_function, l0.step_rate), (Some(8), StepFunction::ThreadPositionInGridX, 1));
        let l3 = d.layouts[&3];
        assert_eq!((l3.stride, l3.step_function, l3.step_rate), (None, StepFunction::ThreadPositionInGridXIndexed, 2));
        assert_eq!(d.attributes[&1], StageInputAttributeDescriptor::new(AttributeFormat::Float, 4, 0));
        assert_eq!(d.attributes[&5], StageInputAttributeDescriptor::new(AttributeFormat::UChar4Normalized, 0, 3));
    }

    /// A descriptor without attributes travels as has = 0: the pipeline is built without one, as before.
    #[test]
    fn stage_input_block_without_attributes_is_none() {
        let mut w = Wr::default();
        w.u32(0).u32(0).u32(0).u32(0).u32(0).u32(0);
        assert!(stage_input_desc(&mut Rd::new(&w.0)).unwrap().is_none());
    }

    #[test]
    fn stage_input_block_truncated_or_bad_is_refused() {
        let mut w = Wr::default();
        w.u32(1).u32(0).u32(0).u32(1).u32(0).u32(0).u32(0).u32(8);
        assert!(stage_input_desc(&mut Rd::new(&w.0)).is_err());
        let mut w = Wr::default();
        w.u32(1).u32(0).u32(0).u32(0).u32(1).u32(0).u32(0).u32(999).u32(0).u32(0);
        assert!(stage_input_desc(&mut Rd::new(&w.0)).is_err());
    }

    fn test_indices(tex_end: u32, samp_end: u32) -> Indices {
        Indices {
            texture: IndexPool::from_range(1, tex_end),
            sampler: IndexPool::from_range(1, samp_end),
            constexprs: HashMap::new(),
            next_epoch: 1,
            in_flight: BTreeSet::new(),
        }
    }

    #[test]
    fn index_quarantined_until_all_prior_in_flight_cbs_retire() {
        let mut idx = test_indices(4, 3);
        let a = idx.take_ready(IndexClass::Texture).unwrap();
        assert_eq!(a, 1);

        // Two command buffers start before `a` is released.
        let e1 = idx.begin_flight();
        let e2 = idx.begin_flight();
        idx.release_index(IndexClass::Texture, a);

        // A third command buffer starts after `a` is released (cannot read `a`).
        let e3 = idx.begin_flight();

        // While e1 and e2 are in flight, `a` must not be reused; fresh slots are handed out instead.
        assert_eq!(idx.take_ready(IndexClass::Texture), Some(2));
        assert_eq!(idx.take_ready(IndexClass::Texture), Some(3));
        // Exhausted: must return None rather than overwriting the unretired slot `a`.
        assert_eq!(idx.take_ready(IndexClass::Texture), None);

        // Out-of-order retirement: e2 finishes first, e1 still running -> `a` stays quarantined.
        idx.end_flight(e2);
        assert_eq!(idx.take_ready(IndexClass::Texture), None);

        // Once e1 finishes too, horizon advances to e3 (> barrier e2), so `a` is immediately reusable
        // even though the newer e3 is still running.
        idx.end_flight(e1);
        assert_eq!(idx.take_ready(IndexClass::Texture), Some(a));

        idx.end_flight(e3);
    }

    #[test]
    fn index_reused_immediately_when_idle_or_unused() {
        let mut idx = test_indices(3, 3);
        let a = idx.take_ready(IndexClass::Texture).unwrap();
        // Idle device (no in-flight CBs): released index is immediately safe to reuse.
        idx.release_index(IndexClass::Texture, a);
        assert_eq!(idx.take_ready(IndexClass::Texture), Some(a));

        // Even with a CB in flight, an unused index from a failed creation is immediately reusable.
        let e1 = idx.begin_flight();
        let b = idx.take_ready(IndexClass::Texture).unwrap();
        idx.release_unused_index(IndexClass::Texture, b);
        assert_eq!(idx.take_ready(IndexClass::Texture), Some(b));
        idx.end_flight(e1);
    }

    /// Without MTLVK_DUMP_SAMPLED_BY no render buffer binding is noted; with it BOUND keeps each one and its offset.
    #[test]
    fn render_buffer_bindings_are_noted_only_for_the_sampled_by_dump() {
        BOUND.with(|m| m.borrow_mut().clear());
        bound_set(false, 0, 1, 0xb0, 16);
        bound_offset(false, 0, 1, 32);
        assert!(BOUND.with(|m| m.borrow().is_empty()));
        bound_set(true, 1, 2, 0xb1, 8);
        bound_offset(true, 1, 2, 64);
        // an offset for a slot never bound notes nothing
        bound_offset(true, 0, 9, 4);
        assert_eq!(BOUND.with(|m| m.borrow().clone()), HashMap::from([((1, 2), (0xb1, 64))]));
    }

    /// Multiplicative u64 hasher spreads sequential IDs across both low bits (h1) and top 7 bits (hashbrown h2 tag),
    /// and IdMap supports standard insert/get/overwrite/remove semantics.
    #[test]
    fn id_map_hasher_distributes_h2_tags_and_supports_crud() {
        use std::collections::HashSet;
        use std::hash::BuildHasher;

        let h2_128: HashSet<u8> = (1u64..=128).map(|id| (BuildIdHasher.hash_one(id) >> 57) as u8).collect();
        let h2_256: HashSet<u8> = (1u64..=256).map(|id| (BuildIdHasher.hash_one(id) >> 57) as u8).collect();
        let top8_256: HashSet<u8> = (1u64..=256).map(|id| (BuildIdHasher.hash_one(id) >> 56) as u8).collect();
        let lo8_256: HashSet<u8> = (1u64..=256).map(|id| (BuildIdHasher.hash_one(id) & 0xff) as u8).collect();
        let hi_stride_h2: HashSet<u8> = (1u64..=256).map(|id| (BuildIdHasher.hash_one(id << 32) >> 57) as u8).collect();

        assert!(h2_128.len() >= 100, "sequential 1..=128 h2 diversity too low: {}", h2_128.len());
        assert_eq!(h2_256.len(), 128, "sequential 1..=256 should cover all 128 h2 tags");
        assert!(top8_256.len() >= 200, "top-byte diversity too low: {}", top8_256.len());
        assert_eq!(lo8_256.len(), 256, "odd multiplier must be a bijection on low 8 bits");
        assert!(hi_stride_h2.len() >= 100, "high-bit IDs h2 diversity too low: {}", hi_stride_h2.len());

        let mut map: IdMap<u64> = IdMap::default();
        for id in 1u64..=512 {
            assert_eq!(map.insert(id, id * 10), None);
        }
        assert_eq!(map.len(), 512);
        for id in 1u64..=512 {
            assert_eq!(map.get(&id), Some(&(id * 10)));
        }
        assert_eq!(map.get(&0), None);
        assert_eq!(map.get(&513), None);
        for id in (2u64..=512).step_by(2) {
            assert_eq!(map.insert(id, id * 20), Some(id * 10));
        }
        for id in (1u64..=512).step_by(2) {
            assert_eq!(map.remove(&id), Some(id * 10));
        }
        assert_eq!(map.len(), 256);
        for id in 1u64..=512 {
            let expected = if id % 2 == 0 { Some(id * 20) } else { None };
            assert_eq!(map.get(&id).copied(), expected);
        }
        map.clear();
        assert!(map.is_empty());
    }

    /// Stack-array C_RENDER_PASS attachment decoding preserves exact 80-byte record layout, slot order, and
    /// short-circuit error semantics without allocating a Vec<Att>.
    #[test]
    fn pass_color_attachments_decode_in_order_on_stack() {
        let write_att = |w: &mut Wr, tex: u64, level: u32, slice: u32, plane: u32, load: u32, store: u32, clear: [f64; 4], rt: u64, rl: u32, rs: u32| {
            w.u64(tex).u32(level).u32(slice).u32(plane).u32(load).u32(store).u32(0);
            for c in clear {
                w.f64(c);
            }
            w.u64(rt).u32(rl).u32(rs);
        };

        let mut w = Wr::default();
        for i in 0..MAX_COLOR {
            match i {
                0 => write_att(&mut w, 0x10, 1, 2, 3, 2, 1, [0.25, 0.5, 0.75, 1.0], 0x20, 4, 5),
                3 => write_att(&mut w, 0x30, 0, 1, 0, 1, 3, [0.0, 0.0, 0.0, 0.0], 0x31, 0, 1),
                7 => write_att(&mut w, 0x70, 2, 0, 1, 0, 1, [1.0, 0.0, 0.0, 1.0], 0, 0, 0),
                _ => write_att(&mut w, 0, 0, 0, 0, 0, 0, [0.0; 4], 0, 0, 0),
            }
        }
        write_att(&mut w, 0xd0, 0, 0, 0, 2, 0, [1.0, 0.0, 0.0, 0.0], 0, 0, 0);
        write_att(&mut w, 0xe0, 0, 0, 0, 2, 0, [0.0, 7.0, 0.0, 0.0], 0, 0, 0);
        w.u64(1206).u64(2622).u64(1).u64(4);
        assert_eq!(w.0.len(), 832);

        let mut rd = Rd::new(&w.0);
        let colors = decode_color_atts(&mut rd, |r| Ok(read_att(r))).unwrap();
        let depth = read_att(&mut rd);
        let stencil = read_att(&mut rd);
        let dims = (rd.u64(), rd.u64(), rd.u64(), rd.u64());
        assert!(!rd.short);
        assert_eq!(dims, (1206, 2622, 1, 4));

        assert_eq!(
            colors[0].as_ref().unwrap(),
            &RawAtt { tex: 0x10, level: 1, slice: 2, plane: 3, load: 2, store: 1, clear: [0.25, 0.5, 0.75, 1.0], resolve_tex: 0x20, resolve_level: 4, resolve_slice: 5 }
        );
        assert_eq!(colors[1].as_ref().unwrap().tex, 0);
        assert_eq!(colors[3].as_ref().unwrap().tex, 0x30);
        assert_eq!(colors[3].as_ref().unwrap().resolve_tex, 0x31);
        assert_eq!(colors[7].as_ref().unwrap().tex, 0x70);
        assert_eq!(depth.tex, 0xd0);
        assert_eq!(stencil.tex, 0xe0);

        // Short-circuit on error at slot 3: stops immediately without decoding slots 4..MAX_COLOR.
        let mut rd2 = Rd::new(&w.0);
        let mut seen = 0usize;
        let err = decode_color_atts(&mut rd2, |r| {
            let raw = read_att(r);
            seen += 1;
            if raw.tex == 0x30 {
                return Err("bad tex 0x30".into());
            }
            Ok(raw)
        })
        .unwrap_err();
        assert_eq!(err, "bad tex 0x30");
        assert_eq!(seen, 4);
    }

    /// Without MTLVK_DUMP_IDS, LAST_PASS_IDS is neither cleared nor populated; with it, non-zero attachment IDs are kept.
    #[test]
    fn last_pass_ids_are_recorded_only_when_dump_ids_is_enabled() {
        LAST_PASS_IDS.with(|v| v.borrow_mut().clear());
        last_pass_ids_push(false, 0x51);
        last_pass_ids_push(false, 0x52);
        assert!(LAST_PASS_IDS.with(|v| v.borrow().is_empty()));

        last_pass_ids_clear(true);
        last_pass_ids_push(true, 0);
        last_pass_ids_push(true, 0x51);
        last_pass_ids_push(true, 0x52);
        assert_eq!(LAST_PASS_IDS.with(|v| v.borrow().clone()), vec![0x51, 0x52]);

        // Clearing with track=false leaves existing contents untouched.
        last_pass_ids_clear(false);
        assert_eq!(LAST_PASS_IDS.with(|v| v.borrow().clone()), vec![0x51, 0x52]);

        last_pass_ids_clear(true);
        assert!(LAST_PASS_IDS.with(|v| v.borrow().is_empty()));
    }

    fn sorted_ids(mut v: Vec<u64>) -> Vec<u64> {
        v.sort_unstable();
        v
    }

    fn make_pass_body(color0: (u64, u64), color2: (u64, u64), depth: (u64, u64), stencil: (u64, u64)) -> Vec<u8> {
        let write_att = |w: &mut Wr, tex: u64, resolve_tex: u64| {
            let store = if resolve_tex != 0 { 3u32 } else { 1u32 };
            w.u64(tex).u32(0).u32(0).u32(0).u32(2).u32(store).u32(0);
            w.f64(0.0).f64(0.0).f64(0.0).f64(1.0);
            w.u64(resolve_tex).u32(0).u32(0);
        };
        let mut w = Wr::default();
        for i in 0..MAX_COLOR {
            let (t, r) = match i {
                0 => color0,
                2 => color2,
                _ => (0, 0),
            };
            write_att(&mut w, t, r);
        }
        write_att(&mut w, depth.0, depth.1);
        write_att(&mut w, stencil.0, stencil.1);
        w.u64(64).u64(64).u64(1).u64(1);
        assert_eq!(w.0.len(), 832);
        w.0
    }

    /// Untouched mirrors are absent from both ReadSet and WriteSet and skip both to_gpu and to_host.
    #[test]
    fn buffer_sync_untouched_mirror_skipped_by_both_sets() {
        let tracker = BufferSyncTracker::default();
        let mut mirrors: IdMap<()> = IdMap::default();
        for id in [0x10u64, 0x20, 0x30] {
            mirrors.insert(id, ());
        }

        // Empty CB: zero syncs even with live mirrors.
        let empty = CbBufferAccess::default();
        let (gpu0, host0) = tracker.select_sync_ids(&empty, &mirrors);
        assert!(gpu0.is_empty());
        assert!(host0.is_empty());

        // CB reads 0x10 into non-mirror 0x99: 0x20 and 0x30 remain completely untouched.
        let mut access = CbBufferAccess::default();
        let mut bb = Wr::default();
        bb.u64(0x10).u64(0).u64(0x99).u64(0).u64(64);
        tracker.record_command(&mut access, C_COPY_BB, &bb.0);
        assert!(access.reads.contains(&0x10));
        assert!(!access.reads.contains(&0x20) && !access.reads.contains(&0x30));
        assert!(!access.writes.contains(&0x10) && !access.writes.contains(&0x20) && !access.writes.contains(&0x30));

        let (to_gpu, to_host) = tracker.select_sync_ids(&access, &mirrors);
        assert_eq!(sorted_ids(to_gpu), vec![0x10]);
        assert!(to_host.is_empty());
    }

    /// Strictly GPU-read-only usages (index, indirect, blit src, read-only useResource, sampled-only TexOverBuf)
    /// enter ReadSet and to_gpu ONLY, and never enter WriteSet or to_host.
    #[test]
    fn buffer_sync_read_only_usages_skip_to_host() {
        let mut tracker = BufferSyncTracker::default();
        // Sampled-only buffer-backed textures (shader_writable = false)
        assert!(!texture_shader_writable(TextureUsage::SHADER_READ));
        assert!(!texture_shader_writable(TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET));
        tracker.on_tex_new_buf(0x801, 0x10b, false);
        tracker.on_tex_new_buf(0x802, 0x10c, false);
        tracker.on_tex_new_buf(0x803, 0x10d, false);
        tracker.on_tex_new_buf(0x804, 0x10e, false);
        tracker.on_tex_new_buf(0x805, 0x10f, false);

        let mut access = CbBufferAccess::default();

        // C_COPY_BB src = 0x101 (dst = non-mirror 0x999)
        let mut w = Wr::default();
        w.u64(0x101).u64(0).u64(0x999).u64(0).u64(32);
        tracker.record_command(&mut access, C_COPY_BB, &w.0);

        // C_COPY_BT src = 0x102 (dst = unbacked tex 0x990)
        let mut w = Wr::default();
        w.u64(0x102).u64(0).u64(64).u64(256).u64(4).u64(4).u64(1).u64(0x990).u32(0).u32(0).u64(0).u64(0).u64(0).u64(0);
        tracker.record_command(&mut access, C_COPY_BT, &w.0);

        // C_RE_DRAW_INDEXED indexBuffer = 0x103
        let mut w = Wr::default();
        w.u32(3).u32(6).u32(0).u32(1).u64(0x103).u64(0).i32(0).u32(0);
        tracker.record_command(&mut access, C_RE_DRAW_INDEXED, &w.0);

        // C_RE_DRAW_INDIRECT indirectBuffer = 0x104
        let mut w = Wr::default();
        w.u32(3).u32(0).u64(0x104).u64(0);
        tracker.record_command(&mut access, C_RE_DRAW_INDIRECT, &w.0);

        // C_RE_DRAW_INDEXED_INDIRECT indexBuffer = 0x105, indirectBuffer = 0x106
        let mut w = Wr::default();
        w.u32(3).u32(0).u64(0x105).u64(0).u64(0x106).u64(0);
        tracker.record_command(&mut access, C_RE_DRAW_INDEXED_INDIRECT, &w.0);

        // C_CS_DISPATCH_INDIRECT indirectBuffer = 0x107
        let mut w = Wr::default();
        w.u64(0x107).u64(0).u64(1).u64(1).u64(1);
        tracker.record_command(&mut access, C_CS_DISPATCH_INDIRECT, &w.0);

        // C_RE_USE Read (1) = 0x108, Sample (4) = 0x109; C_CS_USE Read|Sample (5) = 0x10a
        for (kind, id, usage, is_tex) in [
            (C_RE_USE, 0x108u64, 1u32, 0u32),
            (C_RE_USE, 0x109, 4, 0),
            (C_CS_USE, 0x10a, 5, 0),
            (C_RE_USE, 0x805, 1, 1), // read-only useResource on TexOverBuf -> 0x10f
        ] {
            let mut w = Wr::default();
            w.u64(id).u32(usage).u32(is_tex);
            tracker.record_command(&mut access, kind, &w.0);
        }

        // Sampled-only TexOverBuf in C_RE_TEXTURE (0x801 -> 0x10b) and C_CS_TEXTURE (0x802 -> 0x10c)
        let mut w = Wr::default();
        w.u64(0x801).u32(1).u32(0);
        tracker.record_command(&mut access, C_RE_TEXTURE, &w.0);
        let mut w = Wr::default();
        w.u64(0x802).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_TEXTURE, &w.0);

        // C_COPY_TB src TexOverBuf (0x803 -> 0x10d) into non-mirror 0x999
        let mut w = Wr::default();
        w.u64(0x803).u32(0).u32(0).u64(0).u64(0).u64(0).u64(4).u64(4).u64(1).u64(0x999).u64(0).u64(16).u64(64).u64(0);
        tracker.record_command(&mut access, C_COPY_TB, &w.0);

        // C_COPY_TT src TexOverBuf (0x804 -> 0x10e) into unbacked tex 0x990
        let mut w = Wr::default();
        w.u64(0x804).u32(0).u32(0).u64(0).u64(0).u64(0).u64(4).u64(4).u64(1).u64(0x990).u32(0).u32(0).u64(0).u64(0).u64(0);
        tracker.record_command(&mut access, C_COPY_TT, &w.0);

        let expected: Vec<u64> = (0x101u64..=0x10f).collect();
        let mut mirrors: IdMap<()> = IdMap::default();
        for &id in &expected {
            mirrors.insert(id, ());
            assert!(access.reads.contains(&id), "expected {id:#x} in ReadSet");
            assert!(!access.writes.contains(&id), "read-only {id:#x} must not be in WriteSet");
        }
        let (to_gpu, to_host) = tracker.select_sync_ids(&access, &mirrors);
        assert_eq!(sorted_ids(to_gpu), expected);
        assert!(to_host.is_empty(), "read-only usages must never trigger to_host");
    }

    /// Every potentially GPU-written buffer or buffer-backed texture enters WriteSet and is synced in both
    /// to_gpu (for partial-write / row-padding safety) and to_host (without duplicates).
    #[test]
    fn buffer_sync_write_usages_enter_write_set_and_both_sync_lists() {
        let mut tracker = BufferSyncTracker::default();
        assert!(texture_shader_writable(TextureUsage::SHADER_WRITE));
        assert!(texture_shader_writable(TextureUsage::try_from(0u32).unwrap()));
        tracker.on_tex_new_buf(0x901, 0x208, false); // color attachment
        tracker.on_tex_new_buf(0x902, 0x209, false); // resolve attachment
        tracker.on_tex_new_buf(0x903, 0x20a, false); // depth attachment
        tracker.on_tex_new_buf(0x904, 0x20b, false); // stencil attachment
        tracker.on_tex_new_buf(0x905, 0x20c, false); // C_COPY_BT dst
        tracker.on_tex_new_buf(0x906, 0x20d, false); // C_COPY_TT dst
        tracker.on_tex_new_buf(0x907, 0x20e, false); // C_MIPMAPS
        tracker.on_tex_new_buf(0x908, 0x20f, true);  // writable C_CS_TEXTURE
        tracker.on_tex_new_buf(0x909, 0x210, true);  // writable C_RE_TEXTURE
        tracker.on_tex_new_buf(0x90a, 0x211, false); // C_CS_USE Write on texture

        let mut access = CbBufferAccess::default();

        // C_COPY_BB dst = 0x201
        let mut w = Wr::default();
        w.u64(0x999).u64(0).u64(0x201).u64(0).u64(16);
        tracker.record_command(&mut access, C_COPY_BB, &w.0);

        // C_COPY_TB dst = 0x202
        let mut w = Wr::default();
        w.u64(0x990).u32(0).u32(0).u64(0).u64(0).u64(0).u64(4).u64(4).u64(1).u64(0x202).u64(0).u64(16).u64(64).u64(0);
        tracker.record_command(&mut access, C_COPY_TB, &w.0);

        // C_FILL dst = 0x203
        let mut w = Wr::default();
        w.u64(0x203).u64(0).u64(64).u32(0xaa).u32(0);
        tracker.record_command(&mut access, C_FILL, &w.0);

        // C_CS_BUFFER = 0x204
        let mut w = Wr::default();
        w.u64(0x204).u64(0).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_BUFFER, &w.0);

        // C_RE_BUFFER = 0x205
        let mut w = Wr::default();
        w.u64(0x205).u64(0).u32(0).u32(0);
        tracker.record_command(&mut access, C_RE_BUFFER, &w.0);

        // C_RE_USE Write (2) = 0x206, C_CS_USE Read|Write (3) = 0x207, C_CS_USE Write on tex 0x90a = 0x211
        for (kind, id, usage, is_tex) in [
            (C_RE_USE, 0x206u64, 2u32, 0u32),
            (C_CS_USE, 0x207, 3, 0),
            (C_CS_USE, 0x90a, 2, 1),
        ] {
            let mut w = Wr::default();
            w.u64(id).u32(usage).u32(is_tex);
            tracker.record_command(&mut access, kind, &w.0);
        }

        // C_RENDER_PASS: color0=0x901, resolve0=0x902, depth=0x903, stencil=0x904
        let pass = make_pass_body((0x901, 0x902), (0, 0), (0x903, 0), (0x904, 0));
        tracker.record_command(&mut access, C_RENDER_PASS, &pass);

        // C_COPY_BT dst = 0x905 -> 0x20c
        let mut w = Wr::default();
        w.u64(0x999).u64(0).u64(16).u64(64).u64(4).u64(4).u64(1).u64(0x905).u32(0).u32(0).u64(0).u64(0).u64(0).u64(0);
        tracker.record_command(&mut access, C_COPY_BT, &w.0);

        // C_COPY_TT dst = 0x906 -> 0x20d
        let mut w = Wr::default();
        w.u64(0x990).u32(0).u32(0).u64(0).u64(0).u64(0).u64(4).u64(4).u64(1).u64(0x906).u32(0).u32(0).u64(0).u64(0).u64(0);
        tracker.record_command(&mut access, C_COPY_TT, &w.0);

        // C_MIPMAPS = 0x907 -> 0x20e
        let mut w = Wr::default();
        w.u64(0x907);
        tracker.record_command(&mut access, C_MIPMAPS, &w.0);

        // Writable storage TexOverBuf in C_CS_TEXTURE (0x908 -> 0x20f) and C_RE_TEXTURE (0x909 -> 0x210)
        let mut w = Wr::default();
        w.u64(0x908).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_TEXTURE, &w.0);
        let mut w = Wr::default();
        w.u64(0x909).u32(1).u32(0);
        tracker.record_command(&mut access, C_RE_TEXTURE, &w.0);

        let expected: Vec<u64> = (0x201u64..=0x211).collect();
        let mut mirrors: IdMap<()> = IdMap::default();
        for &id in &expected {
            mirrors.insert(id, ());
            assert!(access.writes.contains(&id), "expected {id:#x} in WriteSet");
        }
        let (to_gpu, to_host) = tracker.select_sync_ids(&access, &mirrors);
        assert_eq!(sorted_ids(to_gpu), expected);
        assert_eq!(sorted_ids(to_host), expected);
    }

    /// Texture views over a buffer-backed texture transitively inherit tex_backing (and shader_writable) even
    /// after the parent texture is deleted; views of standalone textures carry no backing buffer.
    #[test]
    fn buffer_sync_texture_view_propagates_backing_buffer_transitively() {
        let mut tracker = BufferSyncTracker::default();
        tracker.on_tex_new_buf(0x400, 0xb1, false);
        tracker.on_tex_view(0x401, 0x400);
        tracker.on_tex_view(0x402, 0x401);
        tracker.on_obj_del(0x400); // delete root texture while chained views stay alive

        // Writable TexOverBuf -> view inherits writable=true
        tracker.on_tex_new_buf(0x410, 0xb2, true);
        tracker.on_tex_view(0x411, 0x410);

        // Standalone texture -> view has no backing buffer
        tracker.on_tex_new(0x420);
        tracker.on_tex_view(0x421, 0x420);
        assert_eq!(tracker.backing_buf(0x421), None);
        assert_eq!(tracker.backing_buf(0x402), Some(0xb1));
        assert_eq!(tracker.backing_buf(0x411), Some(0xb2));

        // Sampled-only chained view in C_RE_TEXTURE -> ReadSet only
        let mut access = CbBufferAccess::default();
        let mut w = Wr::default();
        w.u64(0x402).u32(1).u32(0);
        tracker.record_command(&mut access, C_RE_TEXTURE, &w.0);
        assert!(access.reads.contains(&0xb1));
        assert!(!access.writes.contains(&0xb1));

        // Writable chained view in C_CS_TEXTURE -> both ReadSet and WriteSet
        let mut w = Wr::default();
        w.u64(0x411).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_TEXTURE, &w.0);
        assert!(access.reads.contains(&0xb2) && access.writes.contains(&0xb2));

        // Chained view attached as render target color2 -> WriteSet
        let pass = make_pass_body((0, 0), (0x402, 0), (0, 0), (0, 0));
        tracker.record_command(&mut access, C_RENDER_PASS, &pass);
        assert!(access.writes.contains(&0xb1));
    }

    /// A buffer marked addr_exposed is conservatively included in both to_gpu and to_host even when absent
    /// from the command stream, and never duplicated when also referenced in the command stream.
    #[test]
    fn buffer_sync_addr_exposed_conservatively_syncs_even_when_absent() {
        let mut tracker = BufferSyncTracker::default();
        tracker.mark_addr_exposed(0x301);
        tracker.mark_addr_exposed(0x302); // not in mirrors -> ignored

        let mut mirrors: IdMap<()> = IdMap::default();
        mirrors.insert(0x301, ());
        mirrors.insert(0x303, ()); // unexposed, untouched

        // Empty CB still syncs 0x301 both ways and skips 0x303.
        let empty = CbBufferAccess::default();
        let (to_gpu, to_host) = tracker.select_sync_ids(&empty, &mirrors);
        assert_eq!(to_gpu, vec![0x301]);
        assert_eq!(to_host, vec![0x301]);

        // When 0x301 is also explicitly referenced in both reads and writes, it appears once in each list.
        let mut access = CbBufferAccess::default();
        let mut w = Wr::default();
        w.u64(0x301).u64(0).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_BUFFER, &w.0);
        let (to_gpu2, to_host2) = tracker.select_sync_ids(&access, &mirrors);
        assert_eq!(to_gpu2, vec![0x301]);
        assert_eq!(to_host2, vec![0x301]);
    }

    /// OBJ_DEL cleans up tex_backing and exposed entries without leaking, and MTLStorageModePrivate is
    /// identified solely from bits 4..8 == 2 regardless of cache/hazard option bits.
    #[test]
    fn buffer_sync_obj_del_cleans_up_backing_and_exposed_without_leaks() {
        let mut tracker = BufferSyncTracker::default();
        tracker.on_tex_new_buf(0x501, 0x601, false);
        tracker.on_tex_view(0x502, 0x501);
        tracker.mark_addr_exposed(0x601);
        tracker.mark_addr_exposed(0x602);
        assert_eq!(tracker.tex_backing.len(), 2);
        assert_eq!(tracker.exposed.len(), 2);

        for id in [0x501u64, 0x502, 0x601, 0x602] {
            tracker.on_obj_del(id);
        }
        assert!(tracker.tex_backing.is_empty());
        assert!(tracker.exposed.is_empty());

        // MTLResourceStorageMode: Shared=0, Managed=1, Private=2, Memoryless=3 in bits 4..8.
        assert!(!is_storage_mode_private(0x00));
        assert!(!is_storage_mode_private(0x10));
        assert!(is_storage_mode_private(0x20));
        assert!(is_storage_mode_private(0x20 | 0x200)); // Private | HazardTrackingModeTracked
        assert!(is_storage_mode_private(0x20 | 0x01));  // Private | CPUCacheModeWriteCombined
        assert!(!is_storage_mode_private(0x30));       // Memoryless
        assert_eq!(BUF_ADDR_EXPOSED, 24);
    }

    #[test]
    fn vram_targets_defaults_on_and_honors_env_override() {
        assert!(vram_targets_for(true, None));
        assert!(vram_targets_for(false, None));
        assert!(vram_targets_for(true, Some("1")));
        assert!(!vram_targets_for(true, Some("0")));
        assert!(!vram_targets_for(false, Some("0")));
    }

    #[test]
    fn vram_min_pixels_covers_1x_full_screen_and_excludes_app_icons() {
        let def = vram_min_pixels_for(None);
        assert_eq!(def, 200_000);
        assert!(402 * 874 >= def, "1x iPhone 17 Pro surface must qualify for VRAM proxy");
        assert!(375 * 667 >= def, "1x iPhone SE surface must qualify for VRAM proxy");
        assert!(192 * 192 < def, "iconservicesagent 192x192 icons must stay in host pages");
        assert_eq!(vram_min_pixels_for(Some("1000000")), 1_000_000);
        assert_eq!(vram_min_pixels_for(Some("invalid")), def);
    }

    #[test]
    fn broker_root_reuse_requires_exact_format_type_swizzle_and_single_slice() {
        let root = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 1206, 2622);
        let exact = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 1206, 2622);
        assert!(should_reuse_broker_root(&root, &exact));

        let mut srgb = exact;
        srgb.pixel_format = PixelFormat::BGRA8UnormSRGB;
        assert!(!should_reuse_broker_root(&root, &srgb));

        let mut swizzled = exact;
        swizzled.swizzle = TextureSwizzleChannels::new(
            TextureSwizzle::Blue,
            TextureSwizzle::Green,
            TextureSwizzle::Red,
            TextureSwizzle::Alpha,
        );
        assert!(!should_reuse_broker_root(&root, &swizzled));

        let mut mipped = root;
        mipped.mipmap_level_count = 2;
        assert!(!should_reuse_broker_root(&mipped, &exact));
    }

    #[test]
    fn identity_texture_view_detects_exact_match_and_rejects_mismatches() {
        let mut parent = TextureDescriptor::new(TextureType::Type2D, PixelFormat::BGRA8Unorm, 1206, 2622);
        parent.mipmap_level_count = 1;
        parent.array_length = 1;

        assert!(is_identity_texture_view(&parent, PixelFormat::BGRA8Unorm, TextureType::Type2D, 0, 1, 0, 1, None));
        assert!(is_identity_texture_view(
            &parent,
            PixelFormat::BGRA8Unorm,
            TextureType::Type2D,
            0,
            1,
            0,
            1,
            Some(TextureSwizzleChannels::DEFAULT),
        ));
        // Format mismatch (sRGB view over UNORM root) is NOT identity.
        assert!(!is_identity_texture_view(&parent, PixelFormat::BGRA8UnormSRGB, TextureType::Type2D, 0, 1, 0, 1, None));
        // Non-identity swizzle is NOT identity.
        let swz = TextureSwizzleChannels::new(
            TextureSwizzle::Blue,
            TextureSwizzle::Green,
            TextureSwizzle::Red,
            TextureSwizzle::Alpha,
        );
        assert!(!is_identity_texture_view(&parent, PixelFormat::BGRA8Unorm, TextureType::Type2D, 0, 1, 0, 1, Some(swz)));
        // Type mismatch (2DArray over 2D) is NOT identity.
        assert!(!is_identity_texture_view(&parent, PixelFormat::BGRA8Unorm, TextureType::Type2DArray, 0, 1, 0, 1, None));

        // Multi-mip / multi-slice parent: only full range is identity.
        let mut mipped = TextureDescriptor::new(TextureType::Type2DArray, PixelFormat::RGBA8Unorm, 64, 64);
        mipped.mipmap_level_count = 3;
        mipped.array_length = 4;
        assert!(is_identity_texture_view(&mipped, PixelFormat::RGBA8Unorm, TextureType::Type2DArray, 0, 3, 0, 4, None));
        assert!(!is_identity_texture_view(&mipped, PixelFormat::RGBA8Unorm, TextureType::Type2DArray, 1, 2, 0, 4, None));
        assert!(!is_identity_texture_view(&mipped, PixelFormat::RGBA8Unorm, TextureType::Type2DArray, 0, 3, 0, 1, None));

        // Cube textures have 6 slices per array_length.
        let mut cube = TextureDescriptor::new(TextureType::Cube, PixelFormat::RGBA8Unorm, 32, 32);
        cube.array_length = 1;
        assert!(is_identity_texture_view(&cube, PixelFormat::RGBA8Unorm, TextureType::Cube, 0, 1, 0, 6, None));
        assert!(!is_identity_texture_view(&cube, PixelFormat::RGBA8Unorm, TextureType::Cube, 0, 1, 0, 1, None));
    }

    #[test]
    fn vram_proxy_writeback_gating_respects_store_action_and_compute_usage() {
        // StoreAction: 0=DontCare, 1=Store, 2=MultisampleResolve, 3=StoreAndMultisampleResolve,
        // 4=Unknown, 5=CustomSampleDepthStore.
        assert!(!store_action_writes_attachment(0));
        assert!(store_action_writes_attachment(1));
        assert!(!store_action_writes_attachment(2));
        assert!(store_action_writes_attachment(3));
        assert!(store_action_writes_attachment(4));
        assert!(store_action_writes_attachment(5));

        assert!(!store_action_writes_resolve(0));
        assert!(!store_action_writes_resolve(1));
        assert!(store_action_writes_resolve(2));
        assert!(store_action_writes_resolve(3));
        assert!(store_action_writes_resolve(4));
        assert!(!store_action_writes_resolve(5));

        // Compute texture binding marks writeback only when SHADER_WRITE is declared.
        assert!(!compute_texture_is_writable(TextureUsage::SHADER_READ));
        assert!(!compute_texture_is_writable(TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET));
        assert!(compute_texture_is_writable(TextureUsage::SHADER_WRITE));
        assert!(compute_texture_is_writable(TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE));

        // Uncompressed bytes-per-texel lookup used for direct proxy tex_replace writeback.
        assert_eq!(uncompressed_bpp(PixelFormat::BGRA8Unorm), 4);
        assert_eq!(uncompressed_bpp(PixelFormat::RGBA8Unorm), 4);
        assert_eq!(uncompressed_bpp(PixelFormat::R8Unorm), 1);
        assert_eq!(uncompressed_bpp(PixelFormat::RGBA16Float), 8);
        assert_eq!(uncompressed_bpp(PixelFormat::RGBA32Float), 16);
    }

    #[test]
    fn helper_queue_epoch_tracks_per_queue_and_cleans_up_on_del() {
        let mut queue_epochs = IdMap::default();
        // No async helper blits yet -> no wait encoded.
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 0), None);
        assert!(queue_epochs.is_empty());

        // First commit on queue 1 waits on epoch 2; second commit at same epoch skips wait.
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 2), Some(2));
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 2), None);

        // Independent queue 2 still waits once on epoch 2.
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 2, 2), Some(2));
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 2, 2), None);

        // New async helper blit advances epoch to 3 -> both queues wait once more.
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 3), Some(3));
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 3), None);
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 2, 3), Some(3));

        // OBJ_DEL cleanup resets tracking if the queue ID is later reused.
        queue_epochs.remove(&1);
        assert_eq!(helper_wait_epoch(&mut queue_epochs, 1, 3), Some(3));
    }

    #[test]
    fn dirty_region_clamped_proxy_copy_and_active_pass_bounds() {
        // Union clamps to texture bounds, merges corners, ignores empty rects, preserves Full.
        let r = DirtyRegion::union_rect(None, 10, 20, 50, 60, 100, 100);
        assert_eq!(r, Some(DirtyRegion::Rect { x0: 10, y0: 20, x1: 50, y1: 60 }));
        let r = DirtyRegion::union_rect(r, 40, 5, 150, 40, 100, 100);
        assert_eq!(r, Some(DirtyRegion::Rect { x0: 10, y0: 5, x1: 100, y1: 60 }));
        assert_eq!(DirtyRegion::union_rect(r, 80, 80, 80, 90, 100, 100), r);
        assert_eq!(DirtyRegion::union_rect(Some(DirtyRegion::Full), 1, 1, 2, 2, 100, 100), Some(DirtyRegion::Full));

        // 4B BGRA8 sub-rect uses exact offset + bytes_per_image=0 (no right-edge overflow).
        let sub = clamped_proxy_copy(
            DirtyRegion::Rect { x0: 10, y0: 20, x1: 100, y1: 100 },
            100,
            100,
            4,
            64,
            400,
            64 + 100 * 400,
        )
        .expect("sub-rect copy");
        assert_eq!(sub.0, [10, 20, 0]);
        assert_eq!(sub.1, [90, 80, 1]);
        assert_eq!(sub.2.offset, 64 + 20 * 400 + 10 * 4);
        assert_eq!(sub.2.bytes_per_row, 400);
        assert_eq!(sub.2.bytes_per_image, 0);

        // 1B R8 sub-rect rounds x0 down to 4-texel (4B) alignment.
        let r8 = clamped_proxy_copy(
            DirtyRegion::Rect { x0: 7, y0: 3, x1: 15, y1: 9 },
            32,
            16,
            1,
            0,
            32,
            512,
        )
        .expect("r8 sub-rect");
        assert_eq!(r8.0, [4, 3, 0]);
        assert_eq!(r8.1, [11, 6, 1]);
        assert_eq!(r8.2.offset % 4, 0);

        // Compressed/unknown bpp=0 falls back to full extent.
        let comp = clamped_proxy_copy(
            DirtyRegion::Rect { x0: 4, y0: 4, x1: 12, y1: 12 },
            64,
            64,
            0,
            0,
            256,
            64 * 256,
        )
        .expect("compressed full fallback");
        assert_eq!(comp.0, [0, 0, 0]);
        assert_eq!(comp.1, [64, 64, 1]);

        // Empty dirty rect returns None (writeback skipped).
        assert!(clamped_proxy_copy(DirtyRegion::Rect { x0: 50, y0: 10, x1: 50, y1: 20 }, 64, 64, 4, 0, 256, 64 * 256).is_none());

        // ActivePass effective_rect clamps single scissor and widens multi-scissor to full pass.
        let mut ap = ActivePass {
            load_proxies: vec![1],
            pass_w: 390,
            pass_h: 844,
            scissor: None,
            multi_scissor: false,
            ..ActivePass::default()
        };
        assert_eq!(ap.effective_rect(), (0, 0, 390, 844));
        ap.scissor = Some((12, 24, 500, 120));
        assert_eq!(ap.effective_rect(), (12, 24, 390, 120));
        ap.multi_scissor = true;
        assert_eq!(ap.effective_rect(), (0, 0, 390, 844));
    }

    #[test]
    fn elide_empty_load_pass_and_lookahead_guards() {
        assert!(elide_empty_passes_for(None));
        assert!(elide_empty_passes_for(Some("1")));
        assert!(!elide_empty_passes_for(Some("0")));

        // Drawless pass lookahead finds C_RE_END when only state-setting commands appear.
        let no_draw: Vec<(u32, &[u8])> = vec![
            (C_RENDER_PASS, &[]),
            (C_RE_PIPELINE, &[]),
            (C_RE_VIEWPORT, &[]),
            (C_RE_SCISSOR, &[]),
            (C_RE_END, &[]),
            (C_SIGNAL, &[]),
        ];
        assert_eq!(find_empty_render_pass_end(&no_draw, 0), Some(4));

        // Any draw command disqualifies elision.
        for draw_kind in [C_RE_DRAW, C_RE_DRAW_INDEXED, C_RE_DRAW_INDIRECT, C_RE_DRAW_INDEXED_INDIRECT] {
            let with_draw: Vec<(u32, &[u8])> = vec![
                (C_RENDER_PASS, &[]),
                (C_RE_PIPELINE, &[]),
                (draw_kind, &[]),
                (C_RE_END, &[]),
            ];
            assert_eq!(find_empty_render_pass_end(&with_draw, 0), None);
        }

        // Unclosed render pass (no C_RE_END before next encoder) is never elided.
        let unclosed: Vec<(u32, &[u8])> = vec![(C_RENDER_PASS, &[]), (C_RE_PIPELINE, &[]), (C_SIGNAL, &[])];
        assert_eq!(find_empty_render_pass_end(&unclosed, 0), None);

        // RenderPassDescriptor with no textures is trivially a no-op; test attachment matrix too.
        let pass = RenderPassDescriptor::default();
        assert!(is_elidable_empty_load_pass(&pass));
        assert!(att_is_elidable_empty_load(false, LoadAction::Clear, StoreAction::MultisampleResolve, true));
        assert!(att_is_elidable_empty_load(true, LoadAction::Load, StoreAction::Store, false));
        assert!(att_is_elidable_empty_load(true, LoadAction::Load, StoreAction::DontCare, false));
        assert!(!att_is_elidable_empty_load(true, LoadAction::Clear, StoreAction::Store, false));
        assert!(!att_is_elidable_empty_load(true, LoadAction::DontCare, StoreAction::Store, false));
        assert!(!att_is_elidable_empty_load(true, LoadAction::Load, StoreAction::MultisampleResolve, false));
        assert!(!att_is_elidable_empty_load(true, LoadAction::Load, StoreAction::StoreAndMultisampleResolve, false));
        assert!(!att_is_elidable_empty_load(true, LoadAction::Load, StoreAction::Store, true));
    }

    #[test]
    fn classify_rps_meta_checks_blend_opaque_alpha_and_quad_kinds() {
        // 1. Opaque non-blended VfxU10/TimgXc_Isrc (0x161): OpaqueOverwrite, preserves_opaque_alpha == false.
        let opaque = ColorAttachmentDescriptor::new(PixelFormat::BGRA8Unorm);
        let m1 = classify_rps_meta_parts(&[Some(opaque)], false, 1, false, false, true, "VfxU10/TimgXc_Isrc");
        assert_eq!(m1.quad_kind, QuadFastKind::TimgXcIsrc);
        assert_eq!(m1.blend, RpsBlendKind::OpaqueOverwrite);
        assert!(!m1.preserves_opaque_alpha);
        assert!(m1.single_color_only);

        // 2. PremulSrcOver VfxU10/TimgXc_Isrc (0x1e): PremulSrcOver, preserves_opaque_alpha == true.
        let mut premul = ColorAttachmentDescriptor::new(PixelFormat::BGRA8Unorm);
        premul.blending_enabled = true;
        premul.rgb_blend_operation = BlendOperation::Add;
        premul.source_rgb_blend_factor = BlendFactor::One;
        premul.destination_rgb_blend_factor = BlendFactor::OneMinusSourceAlpha;
        premul.alpha_blend_operation = BlendOperation::Add;
        premul.source_alpha_blend_factor = BlendFactor::One;
        premul.destination_alpha_blend_factor = BlendFactor::OneMinusSourceAlpha;
        let m2 = classify_rps_meta_parts(&[Some(premul)], false, 1, false, false, true, "VfxU10/TimgXc_Isrc");
        assert_eq!(m2.quad_kind, QuadFastKind::TimgXcIsrc);
        assert_eq!(m2.blend, RpsBlendKind::PremulSrcOver);
        assert!(m2.preserves_opaque_alpha);

        // 3. Non-premultiplied SrcAlpha/OneMinusSrcAlpha: Other, preserves_opaque_alpha == false.
        let mut straight = premul;
        straight.source_alpha_blend_factor = BlendFactor::SourceAlpha;
        let m3 = classify_rps_meta_parts(&[Some(straight)], false, 1, false, false, true, "Skia/Frag");
        assert_eq!(m3.quad_kind, QuadFastKind::None);
        assert_eq!(m3.blend, RpsBlendKind::Other);
        assert!(!m3.preserves_opaque_alpha);

        // 4. Write mask excluding ALPHA preserves opaque alpha even without blending.
        let mut rgb_only = ColorAttachmentDescriptor::new(PixelFormat::BGRA8Unorm);
        rgb_only.write_mask = ColorWriteMask::RED | ColorWriteMask::GREEN | ColorWriteMask::BLUE;
        let m4 = classify_rps_meta_parts(&[Some(rgb_only)], false, 1, false, false, true, "Vfx/Xc");
        assert_eq!(m4.quad_kind, QuadFastKind::VfxXc);
        assert_eq!(m4.blend, RpsBlendKind::Other);
        assert!(m4.preserves_opaque_alpha);

        // 5. Depth/stencil or MSAA disqualifies single_color_only and quad_kind.
        let m5 = classify_rps_meta_parts(&[Some(opaque)], true, 1, false, false, true, "Vfx/Xc");
        assert!(!m5.single_color_only);
        assert_eq!(m5.quad_kind, QuadFastKind::None);
        let m6 = classify_rps_meta_parts(&[Some(opaque)], false, 4, false, false, true, "VfxU10/TimgXc_Isrc");
        assert!(!m6.single_color_only);
        assert_eq!(m6.quad_kind, QuadFastKind::None);

        // 6. Sound UNORM8 [0, 1] alpha-preserving rules and strict BlendMode.Clear rejection.
        let mut keep_dst_a = premul;
        keep_dst_a.source_alpha_blend_factor = BlendFactor::Zero;
        keep_dst_a.destination_alpha_blend_factor = BlendFactor::One;
        assert!(classify_rps_meta_parts(&[Some(keep_dst_a)], false, 1, false, false, true, "Skia/Frag").preserves_opaque_alpha);

        let mut max_a = premul;
        max_a.alpha_blend_operation = BlendOperation::Max;
        max_a.source_alpha_blend_factor = BlendFactor::SourceAlpha;
        max_a.destination_alpha_blend_factor = BlendFactor::DestinationAlpha;
        assert!(classify_rps_meta_parts(&[Some(max_a)], false, 1, false, false, true, "Skia/Frag").preserves_opaque_alpha);

        let mut rev_sub = premul;
        rev_sub.alpha_blend_operation = BlendOperation::ReverseSubtract;
        rev_sub.source_alpha_blend_factor = BlendFactor::Zero;
        rev_sub.destination_alpha_blend_factor = BlendFactor::One;
        assert!(classify_rps_meta_parts(&[Some(rev_sub)], false, 1, false, false, true, "Skia/Frag").preserves_opaque_alpha);

        let mut clear_hole = premul;
        clear_hole.source_alpha_blend_factor = BlendFactor::Zero;
        clear_hole.destination_alpha_blend_factor = BlendFactor::Zero;
        assert!(!classify_rps_meta_parts(&[Some(clear_hole)], false, 1, false, false, true, "Skia/Clear").preserves_opaque_alpha);

        let mut dst_out = premul;
        dst_out.source_alpha_blend_factor = BlendFactor::Zero;
        dst_out.destination_alpha_blend_factor = BlendFactor::OneMinusSourceAlpha;
        assert!(!classify_rps_meta_parts(&[Some(dst_out)], false, 1, false, false, true, "Skia/DstOut").preserves_opaque_alpha);

        // Fixed-point UNORM8 clamps blendConstants to [0, 1], so Add + Dst=One preserves dst_a=1.
        let mut blend_color_src = premul;
        blend_color_src.source_alpha_blend_factor = BlendFactor::BlendAlpha;
        blend_color_src.destination_alpha_blend_factor = BlendFactor::One;
        assert!(classify_rps_meta_parts(&[Some(blend_color_src)], false, 1, false, false, true, "Skia/BlendColor").preserves_opaque_alpha);

        let mut rev_sub_1md = premul;
        rev_sub_1md.alpha_blend_operation = BlendOperation::ReverseSubtract;
        rev_sub_1md.source_alpha_blend_factor = BlendFactor::OneMinusDestinationAlpha;
        rev_sub_1md.destination_alpha_blend_factor = BlendFactor::One;
        assert!(classify_rps_meta_parts(&[Some(rev_sub_1md)], false, 1, false, false, true, "Skia/RevSub").preserves_opaque_alpha);
    }

    #[test]
    fn stage_b_f16_clear_fold_and_1to1_blit_decoders() {
        assert!(quad_blit_bypass_for(None));
        assert!(quad_blit_bypass_for(Some("1")));
        assert!(!quad_blit_bypass_for(Some("0")));

        // IEEE-754 binary16 conversion
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert!(f16_to_f32(0x0001) > 0.0 && f16_to_f32(0x0001) < 1e-6);
        assert!(f16_to_f32(0x7c00).is_infinite());
        assert!(f16_to_f32(0x7e00).is_nan());

        fn pack_quad_vb(verts: [([f32; 4], [f32; 2], [u32; 2]); 4]) -> Vec<u8> {
            let mut vb = Vec::with_capacity(4 * 48);
            for (pos, uv, col) in verts {
                for f in pos {
                    vb.extend_from_slice(&f.to_le_bytes());
                }
                for f in uv {
                    vb.extend_from_slice(&f.to_le_bytes());
                }
                vb.extend_from_slice(&0x7fc0_0000u32.to_le_bytes()); // stale NaN padding
                vb.extend_from_slice(&0u32.to_le_bytes());
                vb.extend_from_slice(&col[0].to_le_bytes());
                vb.extend_from_slice(&col[1].to_le_bytes());
                vb.extend_from_slice(&0x7fc0_0000u32.to_le_bytes());
                vb.extend_from_slice(&0u32.to_le_bytes());
            }
            vb
        }

        fn pack_ortho(w: f32, h: f32, m13_bits: u32) -> Vec<u8> {
            let mut m = [0u32; 16];
            m[0] = (2.0f32 / w).to_bits();
            m[5] = (-2.0f32 / h).to_bits();
            m[12] = (-1.0f32).to_bits();
            m[13] = m13_bits;
            m[15] = 1.0f32.to_bits();
            m.iter().flat_map(|w| w.to_le_bytes()).collect()
        }

        let ib16: Vec<u8> = [0u16, 1, 2, 2, 3, 0].iter().flat_map(|i| i.to_le_bytes()).collect();
        let vp804 = Viewport { origin_x: 0.0, origin_y: 0.0, width: 804.0, height: 1748.0, znear: 0.0, zfar: 1.0 };
        // Probe L's exact 1-ULP-below-1.0 m[13] = 0x3f7fffff
        let mat804 = pack_ortho(804.0, 1748.0, 0x3f7f_ffff);

        // 1. Vfx/Xc full-screen opaque black clear-fold on 804x1748.
        let black_col = [0x0000_0000u32, 0x3c00_0000u32]; // half4(0, 0, 0, 1)
        let vb_full = pack_quad_vb([
            ([0.0, 0.0, 0.0, 1.0], [0.0, 0.0], black_col),
            ([804.0, 0.0, 0.0, 1.0], [0.0, 0.0], black_col),
            ([804.0, 1748.0, 0.0, 1.0], [0.0, 0.0], black_col),
            ([0.0, 1748.0, 0.0, 1.0], [0.0, 0.0], black_col),
        ]);
        let clear = decode_fullscreen_clear_quad(
            &vb_full,
            &ib16,
            IndexType::UInt16,
            &mat804,
            vp804,
            Some((0, 0, 804, 1748)),
            804,
            1748,
        )
        .expect("full-screen Vfx/Xc must fold");
        assert_eq!(clear, ClearColor::new(0.0, 0.0, 0.0, 1.0));

        // 1px uncovered edge (805x1749 target with 804x1748 quad) must NOT fold.
        assert!(decode_fullscreen_clear_quad(&vb_full, &ib16, IndexType::UInt16, &mat804, vp804, None, 805, 1749).is_none());
        // Sub-rect scissor must NOT fold.
        assert!(decode_fullscreen_clear_quad(&vb_full, &ib16, IndexType::UInt16, &mat804, vp804, Some((0, 0, 800, 1748)), 804, 1748).is_none());
        // Gradient (non-constant vertex color) must NOT fold.
        let mut vb_grad = vb_full.clone();
        vb_grad[32..36].copy_from_slice(&0x3c00_3c00u32.to_le_bytes());
        assert!(decode_fullscreen_clear_quad(&vb_grad, &ib16, IndexType::UInt16, &mat804, vp804, None, 804, 1748).is_none());

        // 2. TimgXc_Isrc 1:1 padded copy: 832x1792 src at (1,1) -> 804x1748 dst at (0,0).
        let vb_pad = pack_quad_vb([
            ([0.0, 0.0, 0.0, 1.0], [1.0, 1.0], IDENTITY_HALF4),
            ([804.0, 0.0, 0.0, 1.0], [805.0, 1.0], IDENTITY_HALF4),
            ([804.0, 1748.0, 0.0, 1.0], [805.0, 1749.0], IDENTITY_HALF4),
            ([0.0, 1748.0, 0.0, 1.0], [1.0, 1749.0], IDENTITY_HALF4),
        ]);
        let uv_texel: Vec<u8> = [1.0f32 / 832.0, 1.0f32 / 1792.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let (so, do_, ext, full) = decode_1to1_blit_quad(
            &vb_pad,
            &ib16,
            IndexType::UInt16,
            &mat804,
            &uv_texel,
            false,
            vp804,
            Some((0, 0, 804, 1748)),
            832,
            1792,
            804,
            1748,
            200_000,
        )
        .expect("padded 1:1 blit must decode");
        assert_eq!(so, [1, 1, 0]);
        assert_eq!(do_, [0, 0, 0]);
        assert_eq!(ext, [804, 1748, 1]);
        assert!(full);

        // 3. Sub-rect 804x1556 normalized-UV BrokerPlane blit with scissor clipping.
        let vb_sub = pack_quad_vb([
            ([0.0, 0.0, 0.0, 1.0], [0.0, 0.0], IDENTITY_HALF4),
            ([804.0, 0.0, 0.0, 1.0], [1.0, 0.0], IDENTITY_HALF4),
            ([804.0, 1556.0, 0.0, 1.0], [1.0, 1.0], IDENTITY_HALF4),
            ([0.0, 1556.0, 0.0, 1.0], [0.0, 1.0], IDENTITY_HALF4),
        ]);
        let uv_norm: Vec<u8> = [1.0f32, 1.0f32].iter().flat_map(|f| f.to_le_bytes()).collect();
        let (so2, do2, ext2, full2) = decode_1to1_blit_quad(
            &vb_sub,
            &ib16,
            IndexType::UInt16,
            &mat804,
            &uv_norm,
            false,
            vp804,
            Some((4, 10, 804, 1556)),
            804,
            1556,
            804,
            1748,
            65_536,
        )
        .expect("scissored sub-rect blit must decode");
        assert_eq!(so2, [4, 10, 0]);
        assert_eq!(do2, [4, 10, 0]);
        assert_eq!(ext2, [800, 1546, 1]);
        assert!(!full2);

        // 3b. Conservative Vfx/VfxU10 draw bbox decoder for Load+Store render_area scoping
        // (e.g., 256x128 home-indicator pill at (274, 1620) in an 804x1748 pass).
        let vb_pill = pack_quad_vb([
            ([274.0, 1620.0, 0.0, 1.0], [0.0, 0.0], IDENTITY_HALF4),
            ([530.0, 1620.0, 0.0, 1.0], [1.0, 0.0], IDENTITY_HALF4),
            ([530.0, 1748.0, 0.0, 1.0], [1.0, 1.0], IDENTITY_HALF4),
            ([274.0, 1748.0, 0.0, 1.0], [0.0, 1.0], IDENTITY_HALF4),
        ]);
        let pill_rect = decode_vfx_draw_dst_rect(
            &vb_pill,
            Some((&ib16, IndexType::UInt16)),
            0,
            6,
            &mat804,
            vp804,
            None,
            804,
            1748,
        )
        .expect("pill overlay quad must decode dst bbox");
        assert_eq!(pill_rect, (272, 1618, 531, 1748));
        // Scissor further clips the decoded bbox.
        let pill_clipped = decode_vfx_draw_dst_rect(
            &vb_pill,
            Some((&ib16, IndexType::UInt16)),
            0,
            6,
            &mat804,
            vp804,
            Some((280, 1630, 500, 1740)),
            804,
            1748,
        )
        .expect("scissored pill quad must clip");
        assert_eq!(pill_clipped, (280, 1630, 500, 1740));
        // Reject vertex behind camera (m[15] = 0 -> cw = 0).
        let mut bad_mat = mat804.clone();
        bad_mat[60..64].copy_from_slice(&0.0f32.to_le_bytes());
        assert!(decode_vfx_draw_dst_rect(
            &vb_pill,
            Some((&ib16, IndexType::UInt16)),
            0,
            6,
            &bad_mat,
            vp804,
            None,
            804,
            1748,
        )
        .is_none());

        // 4. Reject tinted quad (Dynamic Island black pill half4(0,0,0,1)), scaled quad, and small tile.
        let vb_tinted = pack_quad_vb([
            ([0.0, 0.0, 0.0, 1.0], [0.0, 0.0], black_col),
            ([804.0, 0.0, 0.0, 1.0], [1.0, 0.0], black_col),
            ([804.0, 1556.0, 0.0, 1.0], [1.0, 1.0], black_col),
            ([0.0, 1556.0, 0.0, 1.0], [0.0, 1.0], black_col),
        ]);
        assert!(decode_1to1_blit_quad(&vb_tinted, &ib16, IndexType::UInt16, &mat804, &uv_norm, false, vp804, None, 804, 1556, 804, 1748, 65_536).is_none());
        // 2x scaled (src 402x778 -> dst 804x1556) must be rejected.
        assert!(decode_1to1_blit_quad(&vb_sub, &ib16, IndexType::UInt16, &mat804, &uv_norm, false, vp804, None, 402, 778, 804, 1748, 65_536).is_none());
        // Small tile below min_pixels must be rejected.
        assert!(decode_1to1_blit_quad(&vb_sub, &ib16, IndexType::UInt16, &mat804, &uv_norm, false, vp804, Some((0, 0, 128, 64)), 804, 1556, 804, 1748, 65_536).is_none());
        // Float4 texture_matrix guard (fixed_vert_lpf_spc): requires 16 bytes with ox=0, oy=0.
        let uv_f4_ok: Vec<u8> = [1.0f32, 1.0, 0.0, 0.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        let uv_f4_shifted: Vec<u8> = [1.0f32, 1.0, 0.25, 0.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        assert!(decode_1to1_blit_quad(&vb_sub, &ib16, IndexType::UInt16, &mat804, &uv_norm, true, vp804, None, 804, 1556, 804, 1748, 65_536).is_none());
        assert!(decode_1to1_blit_quad(&vb_sub, &ib16, IndexType::UInt16, &mat804, &uv_f4_shifted, true, vp804, None, 804, 1556, 804, 1748, 65_536).is_none());
        assert!(decode_1to1_blit_quad(&vb_sub, &ib16, IndexType::UInt16, &mat804, &uv_f4_ok, true, vp804, None, 804, 1556, 804, 1748, 65_536).is_some());

        // 5. Render-pass lookahead helpers.
        let cmds: Vec<(u32, &[u8])> = vec![
            (C_RENDER_PASS, &[]),
            (C_RE_PIPELINE, &[]),
            (C_RE_DRAW_INDEXED, &[]),
            (C_RE_SCISSOR, &[]),
            (C_RE_END, &[]),
        ];
        assert_eq!(find_render_pass_end(&cmds, 0), Some(4));
        assert!(has_remaining_draws(&cmds, 1, 4));
        assert!(!has_remaining_draws(&cmds, 3, 4));
    }

    #[test]
    fn stage_b_uniforms_reflection_and_runtime_identity_guards() {
        let valid_members = [
            ("image_arg", 0u64, DataType::Array),
            ("blend_arg", 96, DataType::Array),
            ("edr_factors", 192, DataType::Array),
            ("hdr_scale", 200, DataType::Array),
            ("premultiply", 208, DataType::UChar),
            ("linear_edr", 209, DataType::UChar),
            ("clamp_range", 216, DataType::Float2),
            ("filter_arg", 224, DataType::Array),
            ("coord_arg", 256, DataType::Float4),
        ];
        assert!(verify_ca_uniforms_members(&valid_members).is_ok());

        // Shifted linear_edr offset must be rejected.
        let mut shifted = valid_members;
        shifted[5] = ("linear_edr", 210, DataType::UChar);
        assert!(verify_ca_uniforms_members(&shifted).is_err());

        // Zero-initialized SDR uniforms pass both alpha_is_one=true and false.
        let mut u = [0u8; 384];
        assert!(quad_frag_uniforms_identity(&u, false).is_ok());
        assert!(quad_frag_uniforms_identity(&u, true).is_ok());

        // Unit f32 edr_factors/hdr_scale + [0.0, 1.0] clamp_range + premultiply=1 when alpha_is_one.
        u[192..196].copy_from_slice(&1.0f32.to_le_bytes());
        u[196..200].copy_from_slice(&1.0f32.to_le_bytes());
        u[200..204].copy_from_slice(&1.0f32.to_le_bytes());
        u[204..208].copy_from_slice(&0.0f32.to_le_bytes());
        u[208] = 1;
        u[216..220].copy_from_slice(&0.0f32.to_le_bytes());
        u[220..224].copy_from_slice(&1.0f32.to_le_bytes());
        assert!(quad_frag_uniforms_identity(&u, true).is_ok());
        assert_eq!(quad_frag_uniforms_identity(&u, false), Err("premultiply"));

        // Non-zero linear_edr, tightened clamp_range, and scaled edr_factors must all reject.
        u[209] = 1;
        assert_eq!(quad_frag_uniforms_identity(&u, true), Err("linear_edr"));
        u[209] = 0;
        u[216..220].copy_from_slice(&0.1f32.to_le_bytes());
        assert_eq!(quad_frag_uniforms_identity(&u, true), Err("clamp_range"));
        u[216..220].copy_from_slice(&0.0f32.to_le_bytes());
        u[192..196].copy_from_slice(&2.0f32.to_le_bytes());
        assert_eq!(
            quad_frag_uniforms_identity(&u, true),
            Err("edr_factors")
        );
    }

    #[test]
    fn stage_b_windowed_uniforms_skia_unused_layout_and_1x_keyboard_threshold() {
        // Exact stale 32-byte u[192..224] observed in Probes P & Q (SpringBoard vibrancy bytes in
        // unused edr_factors/hdr_scale/premultiply/linear_edr, zeroed clamp_range@216..224).
        let mut stale = [0u8; 384];
        stale[192..224].copy_from_slice(&[
            0xe8, 0xa8, 0x1e, 0xb0, 0x45, 0x3c, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0xcd, 0xcc, 0xcc, 0x3d,
            0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        assert_eq!(quad_frag_uniforms_identity_window(&stale, true, QuadFragBufCheck::Whole), Err("edr_factors"));
        assert!(quad_frag_uniforms_identity_window(&stale, false, QuadFragBufCheck::Unused).is_ok());
        assert!(quad_frag_uniforms_identity_window(&stale, false, QuadFragBufCheck::Window(216, 224)).is_ok());
        assert_eq!(
            quad_frag_uniforms_identity_window(&stale, true, QuadFragBufCheck::Window(0, 16)),
            Err("unexpected_window")
        );
        // Tightened clamp_range still rejected when [216..224) is live.
        let mut clamped = stale;
        clamped[216..220].copy_from_slice(&0.1f32.to_le_bytes());
        clamped[220..224].copy_from_slice(&0.9f32.to_le_bytes());
        assert_eq!(
            quad_frag_uniforms_identity_window(&clamped, true, QuadFragBufCheck::Window(216, 224)),
            Err("clamp_range")
        );
        // Premultiply/linear_edr window [208..210) validates only those 2 bytes.
        let mut flags = stale;
        flags[208] = 0;
        flags[209] = 0;
        assert!(quad_frag_uniforms_identity_window(&flags, false, QuadFragBufCheck::Window(208, 210)).is_ok());
        flags[208] = 1;
        assert!(quad_frag_uniforms_identity_window(&flags, true, QuadFragBufCheck::Window(208, 210)).is_ok());
        assert_eq!(
            quad_frag_uniforms_identity_window(&flags, false, QuadFragBufCheck::Window(208, 210)),
            Err("premultiply")
        );
        flags[209] = 1;
        assert_eq!(
            quad_frag_uniforms_identity_window(&flags, true, QuadFragBufCheck::Window(208, 210)),
            Err("linear_edr")
        );

        // Unreferenced PerInstance layout must not disqualify a valid Skia PerVertex quad VD.
        let mut vd = VertexDescriptor::new();
        let mut l1 = VertexBufferLayoutDescriptor::new(Some(28));
        l1.step_function = VertexStepFunction::PerVertex;
        vd.layouts.insert(1, l1);
        let mut l2 = VertexBufferLayoutDescriptor::new(Some(16));
        l2.step_function = VertexStepFunction::PerInstance;
        vd.layouts.insert(2, l2);
        vd.attributes.insert(0, VertexAttributeDescriptor::new(VertexFormat::Float2, 0, 1));
        assert_eq!(
            classify_skia_pixel_quad_vd(&vd).unwrap(),
            SkiaPixelQuadLayout { vb_slot: 1, stride: 28, pos_offset: 0 }
        );
        // Referencing the PerInstance layout via an active attribute must reject.
        vd.attributes.insert(1, VertexAttributeDescriptor::new(VertexFormat::Float4, 0, 2));
        assert!(classify_skia_pixel_quad_vd(&vd).is_err());

        // 1x keyboard Compose surface (402x484 = 194,568 px) clears the 131,072 will_split threshold.
        let vp402 = Viewport { origin_x: 0.0, origin_y: 0.0, width: 402.0, height: 874.0, znear: 0.0, zfar: 1.0 };
        let mut mat402 = [0u8; 64];
        let m402: [f32; 16] = [
            2.0 / 402.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 874.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        for (i, f) in m402.iter().enumerate() {
            mat402[i * 4..(i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        let mut vb_kb = [0u8; 4 * 48];
        let kb_corners = [
            ([0.0f32, 0.0, 0.0, 1.0], [0.0f32, 0.0]),
            ([402.0, 0.0, 0.0, 1.0], [1.0, 0.0]),
            ([402.0, 484.0, 0.0, 1.0], [1.0, 1.0]),
            ([0.0, 484.0, 0.0, 1.0], [0.0, 1.0]),
        ];
        for (i, (pos, uv)) in kb_corners.iter().enumerate() {
            let base = i * 48;
            for (j, f) in pos.iter().enumerate() {
                vb_kb[base + j * 4..base + (j + 1) * 4].copy_from_slice(&f.to_le_bytes());
            }
            for (j, f) in uv.iter().enumerate() {
                vb_kb[base + 16 + j * 4..base + 16 + (j + 1) * 4].copy_from_slice(&f.to_le_bytes());
            }
            vb_kb[base + 32..base + 36].copy_from_slice(&IDENTITY_HALF4[0].to_le_bytes());
            vb_kb[base + 36..base + 40].copy_from_slice(&IDENTITY_HALF4[1].to_le_bytes());
        }
        let ib16: Vec<u8> = [0u16, 1, 2, 2, 3, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let uv_norm: Vec<u8> = [1.0f32, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        assert!(decode_1to1_blit_quad(&vb_kb, &ib16, IndexType::UInt16, &mat402, &uv_norm, false, vp402, None, 402, 484, 402, 874, 131_072).is_some());
        assert!(decode_1to1_blit_quad(&vb_kb, &ib16, IndexType::UInt16, &mat402, &uv_norm, false, vp402, None, 402, 484, 402, 874, 200_000).is_none());
    }

    #[test]
    fn inv169_skia_fullscreen_clear_quad_decode_and_guards() {
        let w = 804u32;
        let h = 1748u32;
        let vp = Viewport { origin_x: 0.0, origin_y: 0.0, width: w as f64, height: h as f64, znear: 0.0, zfar: 1.0 };
        let rt: Vec<u8> = [2.0f32 / w as f32, -1.0, -2.0 / h as f32, 1.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let layout = SkiaSolidLayout {
            vb_slot: 1,
            stride: 12,
            pos_offset: 0,
            color_offset: 8,
            color_format: SkiaColorFormat::UChar4Normalized,
            cov_attr: None,
        };
        let pack_vb = |verts: &[([f32; 2], [u8; 4])]| -> Vec<u8> {
            let mut out = Vec::with_capacity(verts.len() * 12);
            for (p, c) in verts {
                out.extend_from_slice(&p[0].to_le_bytes());
                out.extend_from_slice(&p[1].to_le_bytes());
                out.extend_from_slice(c);
            }
            out
        };
        // Full-target opaque TriangleStrip (4 verts) -> folds under both OpaqueOverwrite & PremulSrcOver.
        let strip_vb = pack_vb(&[
            ([0.0, 0.0], [255, 250, 240, 255]),
            ([w as f32, 0.0], [255, 250, 240, 255]),
            ([0.0, h as f32], [255, 250, 240, 255]),
            ([w as f32, h as f32], [255, 250, 240, 255]),
        ]);
        let cc = decode_skia_fullscreen_clear_quad(
            &rt, &strip_vb, None, PrimitiveType::TriangleStrip, 0, 4, layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).unwrap();
        assert!((cc.red - 1.0).abs() < 1e-6 && (cc.green - 250.0 / 255.0).abs() < 1e-6 && (cc.alpha - 1.0).abs() < 1e-6);

        // Non-opaque PremulSrcOver must reject, while OpaqueOverwrite accepts.
        let trans_vb = pack_vb(&[
            ([0.0, 0.0], [10, 20, 30, 128]),
            ([w as f32, 0.0], [10, 20, 30, 128]),
            ([0.0, h as f32], [10, 20, 30, 128]),
            ([w as f32, h as f32], [10, 20, 30, 128]),
        ]);
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &trans_vb, None, PrimitiveType::TriangleStrip, 0, 4, layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_none());
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &trans_vb, None, PrimitiveType::TriangleStrip, 0, 4, layout, RpsBlendKind::OpaqueOverwrite, vp, None, w, h,
        ).is_some());

        // Indexed 6-vertex Triangle quad must fold; duplicate-triangle index buffer must reject.
        let ib_ok: Vec<u8> = [0u16, 1, 2, 1, 3, 2].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &strip_vb, Some((&ib_ok, IndexType::UInt16, 0)), PrimitiveType::Triangle, 0, 6, layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_some());
        let ib_dup: Vec<u8> = [0u16, 1, 2, 0, 1, 2].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &strip_vb, Some((&ib_dup, IndexType::UInt16, 0)), PrimitiveType::Triangle, 0, 6, layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_none());

        // Restrictive scissor and partial quad must reject.
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &strip_vb, None, PrimitiveType::TriangleStrip, 0, 4, layout, RpsBlendKind::PremulSrcOver, vp, Some((0, 0, w - 1, h)), w, h,
        ).is_none());
        let partial_vb = pack_vb(&[
            ([0.0, 0.0], [255, 255, 255, 255]),
            ([(w - 2) as f32, 0.0], [255, 255, 255, 255]),
            ([0.0, h as f32], [255, 255, 255, 255]),
            ([(w - 2) as f32, h as f32], [255, 255, 255, 255]),
        ]);
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &partial_vb, None, PrimitiveType::TriangleStrip, 0, 4, layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_none());

        // Inv 172 (H1-A): 3-attr Skia AA GrQuadPerEdgeAA (pos + color + Float coverage) with 18-index inset+skirt mesh.
        let aa_layout = SkiaSolidLayout {
            vb_slot: 1,
            stride: 16,
            pos_offset: 0,
            color_offset: 8,
            color_format: SkiaColorFormat::UChar4Normalized,
            cov_attr: Some((12, SkiaScalarFormat::Float)),
        };
        let pack_aa_vb = |verts: &[([f32; 2], [u8; 4], f32)]| -> Vec<u8> {
            let mut out = Vec::with_capacity(verts.len() * 16);
            for (p, c, cov) in verts {
                out.extend_from_slice(&p[0].to_le_bytes());
                out.extend_from_slice(&p[1].to_le_bytes());
                out.extend_from_slice(c);
                out.extend_from_slice(&cov.to_le_bytes());
            }
            out
        };
        let aa_ok_vb = pack_aa_vb(&[
            ([0.0, 0.0], [240, 242, 245, 255], 1.0),
            ([w as f32, 0.0], [240, 242, 245, 255], 1.0),
            ([0.0, h as f32], [240, 242, 245, 255], 1.0),
            ([w as f32, h as f32], [240, 242, 245, 255], 1.0),
        ]);
        let ib_aa18: Vec<u8> = [0u16, 1, 2, 1, 3, 2, 0, 1, 2, 0, 1, 2, 0, 1, 2, 0, 1, 2]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &aa_ok_vb, Some((&ib_aa18, IndexType::UInt16, 0)), PrimitiveType::Triangle, 0, 18, aa_layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_some());
        // Partial coverage (< 1.0) must reject fail-closed.
        let aa_low_cov_vb = pack_aa_vb(&[
            ([0.0, 0.0], [240, 242, 245, 255], 0.5),
            ([w as f32, 0.0], [240, 242, 245, 255], 1.0),
            ([0.0, h as f32], [240, 242, 245, 255], 1.0),
            ([w as f32, h as f32], [240, 242, 245, 255], 1.0),
        ]);
        assert!(decode_skia_fullscreen_clear_quad(
            &rt, &aa_low_cov_vb, Some((&ib_aa18, IndexType::UInt16, 0)), PrimitiveType::Triangle, 0, 18, aa_layout, RpsBlendKind::PremulSrcOver, vp, None, w, h,
        ).is_none());
    }

    #[test]
    fn stage_c_tex_alpha_state_atomic_round_trip_and_hole_union() {
        assert_eq!(TexAlphaState::decode_u64(TexAlphaState::NonOpaque.encode_u64()), TexAlphaState::NonOpaque);
        assert_eq!(TexAlphaState::decode_u64(TexAlphaState::Opaque.encode_u64()), TexAlphaState::Opaque);
        let hole = TexAlphaState::OpaqueWithHole(12, 340, 70, 373);
        let raw = hole.encode_u64();
        assert!(raw >= (1u64 << 48));
        assert_eq!(TexAlphaState::decode_u64(raw), hole);
        // Out-of-u16 or empty hole conservatively encodes NonOpaque.
        assert_eq!(TexAlphaState::OpaqueWithHole(0, 0, 70_000, 10).encode_u64(), 0);
        assert_eq!(TexAlphaState::OpaqueWithHole(10, 10, 10, 20).encode_u64(), 0);

        let mut ap = ActivePass {
            pass_w: 402,
            pass_h: 778,
            pass_alpha: TexAlphaState::Opaque,
            ..ActivePass::default()
        };
        ap.record_alpha_hole((320, 410, 380, 445));
        assert_eq!(ap.pass_alpha, TexAlphaState::OpaqueWithHole(320, 410, 380, 445));
        // Second nearby hole still <= 15% of 402*778 = 312,756 -> unions cleanly.
        ap.record_alpha_hole((315, 408, 382, 448));
        assert_eq!(ap.pass_alpha, TexAlphaState::OpaqueWithHole(315, 408, 382, 448));
        // Huge hole (> 15% area) downgrades to NonOpaque.
        ap.record_alpha_hole((0, 0, 402, 778));
        assert_eq!(ap.pass_alpha, TexAlphaState::NonOpaque);
    }

    #[test]
    fn stage_c_skia_pixel_quad_decoder_and_opaque_strips_exact_coverage() {
        let vp = Viewport { origin_x: 0.0, origin_y: 0.0, width: 402.0, height: 778.0, znear: 0.0, zfar: 1.0 };
        let mut rt = [0u8; 16];
        rt[0..4].copy_from_slice(&(2.0f32 / 402.0).to_le_bytes());
        rt[4..8].copy_from_slice(&(-1.0f32).to_le_bytes());
        rt[8..12].copy_from_slice(&(-2.0f32 / 778.0).to_le_bytes());
        rt[12..16].copy_from_slice(&(1.0f32).to_le_bytes());

        // Pack a 4-vertex TriangleStrip at start=1734 with stride=28, pos_offset=0 (58x33 switch).
        let start = 1734u32;
        let stride = 28usize;
        let mut vb = vec![0u8; (start as usize + 4) * stride];
        let corners = [(322.0f32, 412.0f32), (380.0, 412.0), (322.0, 445.0), (380.0, 445.0)];
        for (i, (x, y)) in corners.iter().enumerate() {
            let off = (start as usize + i) * stride;
            vb[off..off + 4].copy_from_slice(&x.to_le_bytes());
            vb[off + 4..off + 8].copy_from_slice(&y.to_le_bytes());
        }
        let layout = SkiaPixelQuadLayout { vb_slot: 1, stride: 28, pos_offset: 0 };
        let hole = decode_skia_pixel_quad_hole(&rt, &vb, layout, start, 4, vp, 402, 778, (0, 0, 402, 778))
            .expect("valid sk_RTAdjust TriangleStrip must decode");
        // f32 `2.0 / 402.0` rounds slightly below exact 322.0 / 412.0, so conservative floor-1
        // yields 320..=321 / 410..=411 while tightly bracketing the 58x33 switch cutout.
        assert!(hole.0 <= 321 && hole.0 >= 320, "unexpected hole.0={}", hole.0);
        assert!(hole.1 <= 411 && hole.1 >= 410, "unexpected hole.1={}", hole.1);
        assert!(hole.2 >= 381 && hole.2 <= 382, "unexpected hole.2={}", hole.2);
        assert!(hole.3 >= 446 && hole.3 <= 447, "unexpected hole.3={}", hole.3);

        // Reject mismatched sk_RTAdjust and NaN vertices.
        let mut bad_rt = rt;
        bad_rt[0..4].copy_from_slice(&(1.0f32).to_le_bytes());
        assert!(decode_skia_pixel_quad_hole(&bad_rt, &vb, layout, start, 4, vp, 402, 778, (0, 0, 402, 778)).is_none());
        let off0 = (start as usize) * stride;
        vb[off0..off0 + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_skia_pixel_quad_hole(&rt, &vb, layout, start, 4, vp, 402, 778, (0, 0, 402, 778)).is_none());

        // Verify compute_opaque_strips covers 100% of dst with zero gaps and zero overlaps across
        // interior, corner, edge-touching, and disjoint holes.
        let dst = (10u32, 20u32, 110u32, 90u32);
        let cases = [
            (30u32, 35u32, 60u32, 55u32), // interior
            (10, 20, 40, 50),             // top-left corner
            (80, 60, 110, 90),            // bottom-right corner
            (10, 40, 110, 60),            // full-width middle band
            (110, 90, 120, 100),          // disjoint outside dst
        ];
        for h in cases {
            let (strips, n) = compute_opaque_strips(dst, h);
            let hx0 = h.0.clamp(dst.0, dst.2);
            let hy0 = h.1.clamp(dst.1, dst.3);
            let hx1 = h.2.clamp(dst.0, dst.2);
            let hy1 = h.3.clamp(dst.1, dst.3);
            let has_hole = hx0 < hx1 && hy0 < hy1;
            let mut rects = Vec::new();
            if has_hole {
                rects.push((hx0, hy0, hx1, hy1));
            }
            for s in strips.iter().take(n).flatten() {
                assert!(s.0 < s.2 && s.1 < s.3);
                rects.push(*s);
            }
            let mut total_area = 0u64;
            for (i, a) in rects.iter().enumerate() {
                assert!(a.0 >= dst.0 && a.1 >= dst.1 && a.2 <= dst.2 && a.3 <= dst.3);
                total_area += (a.2 - a.0) as u64 * (a.3 - a.1) as u64;
                for b in &rects[i + 1..] {
                    let overlap_x = a.0.max(b.0) < a.2.min(b.2);
                    let overlap_y = a.1.max(b.1) < a.3.min(b.3);
                    assert!(!(overlap_x && overlap_y), "overlapping strips {a:?} vs {b:?}");
                }
            }
            assert_eq!(total_area, (dst.2 - dst.0) as u64 * (dst.3 - dst.1) as u64);
        }
    }

    #[test]
    fn encode_cb_done_matches_wire_format() {
        let stack = encode_cb_done(0x1122_3344_5566_7788, 4, 0, 1.25, 2.5);
        let mut w = Wr::default();
        w.u64(0x1122_3344_5566_7788).u32(4).u32(0).f64(1.25).f64(2.5);
        assert_eq!(stack.as_slice(), w.0.as_slice());
    }

    #[test]
    fn obj_del_ids_reads_single_and_batched_payloads() {
        let mut single = Wr::default();
        single.u64(42);
        let mut r1 = Rd::new(&single.0);
        assert_eq!(obj_del_ids(&mut r1).collect::<Vec<_>>(), vec![42]);

        let mut batch = Wr::default();
        batch.u64(10).u64(20).u64(30);
        let mut r3 = Rd::new(&batch.0);
        assert_eq!(obj_del_ids(&mut r3).collect::<Vec<_>>(), vec![10, 20, 30]);

        let mut empty = Rd::new(&[]);
        assert!(obj_del_ids(&mut empty).next().is_none());
    }

    #[test]
    fn recv_buf_preserves_scm_rights_alignment_across_coalesced_frames() {
        fn send_frame(sock: &UnixStream, op: u32, seq: u64, body: &[u8], fd: Option<RawFd>) {
            let mut hdr = [0u8; 16];
            hdr[..4].copy_from_slice(&op.to_le_bytes());
            hdr[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
            hdr[8..].copy_from_slice(&seq.to_le_bytes());
            let mut wire = Vec::with_capacity(16 + body.len());
            wire.extend_from_slice(&hdr);
            wire.extend_from_slice(body);

            let mut off = 0usize;
            let mut fd_pending = fd;
            while off < wire.len() {
                let mut iov = libc::iovec { iov_base: wire[off..].as_ptr() as *mut libc::c_void, iov_len: wire.len() - off };
                let mut cbuf = [0u64; 8];
                // SAFETY: zeroed msghdr with valid stack buffers.
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                if let Some(raw_fd) = fd_pending.take() {
                    msg.msg_control = cbuf.as_mut_ptr().cast();
                    // SAFETY: CMSG_SPACE/CMSG_LEN/CMSG_FIRSTHDR/CMSG_DATA on aligned stack buffer.
                    unsafe {
                        msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
                        let cm = libc::CMSG_FIRSTHDR(&msg);
                        (*cm).cmsg_level = libc::SOL_SOCKET;
                        (*cm).cmsg_type = libc::SCM_RIGHTS;
                        (*cm).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
                        std::ptr::write_unaligned(libc::CMSG_DATA(cm) as *mut RawFd, raw_fd);
                    }
                }
                // SAFETY: valid UnixStream fd and msghdr.
                let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
                assert!(n > 0, "sendmsg failed: {}", io::Error::last_os_error());
                off += n as usize;
            }
        }

        fn make_pipe_with(tag: &[u8]) -> OwnedFd {
            let mut fds = [-1; 2];
            // SAFETY: valid 2-element array for pipe2.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: freshly created pipe fds.
            let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let mut w = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fds[1]) });
            w.write_all(tag).unwrap();
            r
        }

        let (tx, rx_stream) = UnixStream::pair().unwrap();
        let fd2 = make_pipe_with(b"FD2");
        let fd4 = make_pipe_with(b"FD4");
        let mut buf_new_no_fd = Wr::default();
        buf_new_no_fd.u64(1).u64(64).u64(0).u64(0).u32(0).u32(0);
        let mut buf_new_with_fd = Wr::default();
        buf_new_with_fd.u64(2).u64(4096).u64(0).u64(0).u32(1).u32(0);
        let large_body: Vec<u8> = (0..(RECV_BUF_CAP + 4096)).map(|i| (i % 251) as u8).collect();

        // Spawn writer because large_body may exceed default AF_UNIX socket buffer on some kernels.
        let b0 = buf_new_no_fd.0.clone();
        let b1 = buf_new_with_fd.0.clone();
        let large_clone = large_body.clone();
        let writer = std::thread::spawn(move || {
            send_frame(&tx, OBJ_DEL, 11, &[1, 2, 3, 4, 5, 6, 7, 8], None);
            send_frame(&tx, BUF_NEW, 15, &b0, None);
            send_frame(&tx, BUF_NEW, 22, &b1, Some(fd2.as_raw_fd()));
            send_frame(&tx, SYNC, 33, &[], None);
            send_frame(&tx, TEX_BIND_SURFACE, 44, &large_clone, Some(fd4.as_raw_fd()));
            send_frame(&tx, OBJ_DEL, 55, &[9, 8, 7, 6, 5, 4, 3, 2], None);
        });

        let mut rx = RecvBuf::new(rx_stream.as_raw_fd());
        let expected: Vec<(u32, u64, &[u8], Option<&[u8]>)> = vec![
            (OBJ_DEL, 11, &[1, 2, 3, 4, 5, 6, 7, 8], None),
            (BUF_NEW, 15, buf_new_no_fd.0.as_slice(), None),
            (BUF_NEW, 22, buf_new_with_fd.0.as_slice(), Some(b"FD2")),
            (SYNC, 33, &[], None),
            (TEX_BIND_SURFACE, 44, large_body.as_slice(), Some(b"FD4")),
            (OBJ_DEL, 55, &[9, 8, 7, 6, 5, 4, 3, 2], None),
        ];
        for (want_op, want_seq, want_body, want_tag) in expected {
            let (hdr, hdr_start) = rx.recv_header().unwrap();
            let op = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
            let seq = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
            assert_eq!((op, seq, size), (want_op, want_seq, want_body.len()));
            let mut body = vec![0u8; size];
            rx.read_exact(&mut body).unwrap();
            let passed = rx.take_fd_for_frame(hdr_start, frame_expects_fd(op, &body));
            assert_eq!(body.as_slice(), want_body);
            match (passed, want_tag) {
                (Some(fd), Some(tag)) => {
                    let mut f = std::fs::File::from(fd);
                    let mut got = Vec::new();
                    f.read_to_end(&mut got).unwrap();
                    assert_eq!(got.as_slice(), tag);
                }
                (None, None) => {}
                (got, want) => panic!("fd mismatch for op {want_op}: got {}, want {}", got.is_some(), want.is_some()),
            }
        }
        writer.join().unwrap();
    }

    #[test]
    #[ignore = "requires a Vulkan ICD"]
    fn lavapipe_pending_helper_coalesces_private_tex_replace_and_drains_on_readback() {
        let (device, _gpu) = crate::open_device().unwrap();
        let mut s = State::new(device, Arc::new(|_, _, _| {})).unwrap();

        // Create a 4x4 RGBA8 Private texture (id = 10) so TEX_REPLACE hits the async helper staging path.
        let mut td = Wr::default();
        td.u64(10)
            .u32(2) // Type2D
            .u32(70) // RGBA8Unorm
            .u64(4)
            .u64(4)
            .u64(1)
            .u32(1)
            .u32(1)
            .u64(1)
            .u64(0x20) // StorageMode::Private
            .u64(1) // ShaderRead
            .u32(0x05040302)
            .u32(1);
        assert_eq!(&s.handle(TEX_NEW, &td.0, None).unwrap()[..4], &[0; 4]);

        // Issue two disjoint Private TEX_REPLACE uploads — both coalesce into one PendingHelper.
        let row0: Vec<u8> = (0..16).map(|i| 10 + i).collect();
        let row1: Vec<u8> = (0..16).map(|i| 100 + i).collect();
        for (y, bytes) in [(0u64, &row0), (1u64, &row1)] {
            let mut rep = Wr::default();
            rep.u64(10)
                .u64(0).u64(y).u64(0).u64(4).u64(1).u64(1)
                .u32(0).u32(0)
                .u64(16).u64(16).u64(bytes.len() as u64)
                .bytes(bytes);
            assert!(s.handle(TEX_REPLACE, &rep.0, None).is_none());
        }
        assert_eq!(s.helper_epoch, 0, "two Private uploads stay coalesced before flush");
        assert_eq!(s.pending_helper.as_ref().map(|p| p.ops), Some(2));

        // TEX_GETBYTES must flush + drain pending_helper and return both uploaded rows intact.
        let mut get = Wr::default();
        get.u64(10)
            .u64(0).u64(0).u64(0).u64(4).u64(2).u64(1)
            .u32(0).u32(0)
            .u64(16).u64(32).u64(32);
        let reply = s.handle(TEX_GETBYTES, &get.0, None).unwrap();
        assert_eq!(&reply[..4], &[0; 4]);
        assert_eq!(&reply[16..32], row0.as_slice());
        assert_eq!(&reply[32..48], row1.as_slice());
        assert!(s.pending_helper.is_none());
        assert_eq!(s.helper_epoch, 1, "two uploads committed in exactly one helper epoch");
    }

    #[test]
    fn tex_pool_reuses_private_texture_without_new_image_view() {
        let Ok((device, _)) = crate::open_device() else { return };
        let mut s = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();

        let make_tex_req = |id: u64, storage_opts: u64| {
            let mut td = Wr::default();
            td.u64(id)
                .u32(2) // Type2D
                .u32(80) // BGRA8Unorm
                .u64(64)
                .u64(64)
                .u64(1)
                .u32(1)
                .u32(1)
                .u64(1)
                .u64(storage_opts)
                .u64(5) // ShaderRead | RenderTarget
                .u32(0x05040302)
                .u32(1);
            td
        };

        // 1. Create and delete a Private texture -> parks in tex_pool.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(10, 0x20).0, None).unwrap()[..4], &[0; 4]);
        let views_after_first = device.counters().metrics().image_view_creates.count;
        let mut del = Wr::default();
        del.u64(10);
        assert!(s.handle(OBJ_DEL, &del.0, None).is_none());
        assert_eq!(s.tex_pool_parks, 1);
        assert_eq!(s.tex_pool_count, 1);

        // 2. Allocate identical Private texture -> reuses pooled texture with 0 new VkImageViews.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(11, 0x20).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(s.tex_pool_hits, 1);
        assert_eq!(s.tex_pool_count, 0);
        assert_eq!(
            device.counters().metrics().image_view_creates.count,
            views_after_first,
            "reusing a pooled Private texture must not call vkCreateImageView"
        );

        // 3. Non-external Shared textures (used by direct-vkmtl backboardd) also pool independently
        // keyed by storage_mode, without colliding with Private textures.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(12, 0x00).0, None).unwrap()[..4], &[0; 4]);
        let mut del_shared = Wr::default();
        del_shared.u64(12);
        assert!(s.handle(OBJ_DEL, &del_shared.0, None).is_none());
        assert_eq!(s.tex_pool_parks, 2, "non-external Shared textures should park in tex_pool");
        // Allocating Private must NOT hit the parked Shared entry.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(13, 0x20).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(s.tex_pool_hits, 1, "Private allocation must not reuse Shared pool entry");
        let views_before_shared_reuse = device.counters().metrics().image_view_creates.count;
        // Allocating identical Shared texture hits the Shared pool with 0 new VkImageViews.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(14, 0x00).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(s.tex_pool_hits, 2);
        assert_eq!(
            device.counters().metrics().image_view_creates.count,
            views_before_shared_reuse,
            "reusing a pooled Shared texture must not call vkCreateImageView"
        );
        assert_eq!(s.kinds.get(&14).map(|(k, _)| *k), Some(Kind::TexShared));
    }

    #[test]
    fn cpu_premul_format_rejects_srgb() {
        assert!(cpu_premul_format_supported(PixelFormat::BGRA8Unorm));
        assert!(cpu_premul_format_supported(PixelFormat::RGBA8Unorm));
        assert!(!cpu_premul_format_supported(PixelFormat::BGRA8UnormSRGB));
        assert!(!cpu_premul_format_supported(PixelFormat::RGBA8UnormSRGB));
        assert!(!cpu_premul_format_supported(PixelFormat::BGR10A2Unorm));
        assert!(!cpu_premul_format_supported(PixelFormat::RGBA16Float));
    }

    #[test]
    fn cpu_premul_src_over_bit_exact_vs_float32() {
        fn f32_gpu_premul(src: u8, dst: u8, sa: u8) -> u8 {
            let s = (src as f32) / 255.0;
            let d = (dst as f32) / 255.0;
            let a = (sa as f32) / 255.0;
            let out = (s + d * (1.0 - a)).min(1.0) * 255.0;
            out.round_ties_even() as u8
        }

        // 1. Exhaustive verification over all 65,536 (dst, sa) pairs with src=0 + varied src.
        for sa in 0u8..=255 {
            let mut dst_scalar = vec![0u8; 256 * 4];
            let mut src_buf = vec![0u8; 256 * 4];
            for d in 0u8..=255 {
                let i = (d as usize) * 4;
                dst_scalar[i..i + 4].copy_from_slice(&[d, d.wrapping_add(17), d ^ 0x55, 255]);
                let s_val = (d.wrapping_mul(37)) % (sa.max(1));
                src_buf[i..i + 4].copy_from_slice(&[s_val, 0, s_val.min(sa), sa]);
            }
            let mut dst_simd = dst_scalar.clone();
            premul_src_over_row_scalar(&mut dst_scalar, &src_buf);
            premul_src_over_row(&mut dst_simd, &src_buf);
            assert_eq!(dst_simd, dst_scalar, "SIMD/scalar mismatch at sa={sa}");
            for d in 0u8..=255 {
                let i = (d as usize) * 4;
                let s0 = src_buf[i];
                let expected0 = f32_gpu_premul(s0, d, sa);
                assert_eq!(dst_simd[i], expected0, "float32 diff at src={s0} dst={d} sa={sa}");
                let expected1 = f32_gpu_premul(0, d.wrapping_add(17), sa);
                assert_eq!(dst_simd[i + 1], expected1, "float32 diff ch1 at dst={} sa={sa}", d.wrapping_add(17));
            }
        }

        // 2. Verify unaligned tail lengths (1..=19 pixels), all-zero skip, and all-opaque fast-copy.
        for npix in 1..=19usize {
            let mut src = vec![0u8; npix * 4];
            let mut dst_a = vec![0u8; npix * 4];
            for p in 0..npix {
                let i = p * 4;
                src[i..i + 4].copy_from_slice(&[(p * 13) as u8, (p * 29) as u8, (p * 7) as u8, ((p * 41) % 256) as u8]);
                dst_a[i..i + 4].copy_from_slice(&[(p * 53) as u8, (p * 19) as u8, (p * 83) as u8, 255]);
            }
            let mut dst_b = dst_a.clone();
            premul_src_over_row_scalar(&mut dst_a, &src);
            premul_src_over_row(&mut dst_b, &src);
            assert_eq!(dst_b, dst_a, "tail mismatch at npix={npix}");
        }
    }

    #[test]
    fn subpass_elision_tex_gen_lifecycle_and_aba_safety() {
        let mut tg = TexGenState::default();
        // Private root texture + view.
        tg.on_new(100, false);
        assert!(!tg.external.contains(&100));
        let g1 = tg.gen_of_root(100);
        assert_ne!(g1, 0);

        tg.on_view(101, 100);
        assert_eq!(tg.root_of(101), 100);
        let vg1 = tg.view_gen(101);
        assert_ne!(vg1, 0);

        // Mutating through a view bumps the root generation.
        tg.bump(101);
        let g2 = tg.gen_of_root(100);
        assert!(g2 > g1);

        // Cache hit matches only while dst_gen == cur_dst_gen.
        let key = (100u64, 0u32, 0u32);
        tg.subpass_cache.insert(key, CachedSubpass { dst_gen: g2, digest: [11, 22] });
        assert!(tg.subpass_cache.get(&key).is_some_and(|e| e.dst_gen == tg.gen_of_root(100)));

        // Any subsequent mutation invalidates the cached dst_gen.
        tg.bump(100);
        assert!(!tg.subpass_cache.get(&key).is_some_and(|e| e.dst_gen == tg.gen_of_root(100)));

        // View ABA reuse gets a distinct monotonic view_gen without clobbering root.
        tg.on_del(101, true);
        assert!(tg.gen_of_root(100) > g2);
        tg.on_view(101, 100);
        assert_ne!(tg.view_gen(101), vg1);

        // Root deletion + ID reuse clears cache and allocates a fresh generation.
        let g_before_del = tg.gen_of_root(100);
        tg.on_del(100, false);
        assert!(tg.subpass_cache.is_empty());
        tg.on_new(100, true);
        assert!(tg.external.contains(&100));
        assert!(tg.gen_of_root(100) > g_before_del);

        // Non-texture object ABA safety (RPS / Sampler / DSS).
        let og1 = tg.on_obj_new(500);
        tg.on_del(500, false);
        assert_eq!(tg.obj_gen(500), 0);
        let og2 = tg.on_obj_new(500);
        assert!(og2 > og1);
    }

    #[test]
    fn subpass_elision_elides_identical_clear_and_rejects_external_or_load() {
        let Ok((device, _)) = crate::open_device() else { return };
        let mut s = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let make_tex_req = |id: u64, storage_opts: u64| {
            let mut td = Wr::default();
            td.u64(id)
                .u32(2) // Type2D
                .u32(80) // BGRA8Unorm
                .u64(32)
                .u64(32)
                .u64(1)
                .u32(1)
                .u32(1)
                .u64(1)
                .u64(storage_opts)
                .u64(5) // ShaderRead | RenderTarget
                .u32(0x05040302)
                .u32(1);
            td
        };
        // Private texture 200.
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(200, 0x20).0, None).unwrap()[..4], &[0; 4]);
        // Shared texture 201 (not Kind::TexPrivate -> must be rejected).
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(201, 0x00).0, None).unwrap()[..4], &[0; 4]);
        // Queue 1.
        let mut q = Wr::default();
        q.u64(1);
        assert!(s.handle(QUEUE_NEW, &q.0, None).is_none());

        let build_clear_cb_body = |tex_id: u64, load: u32, clear_r: f64| {
            let mut pass_body = Wr::default();
            let write_att = |w: &mut Wr, tid: u64, ld: u32, st: u32, cr: f64| {
                w.u64(tid)
                    .u32(0)
                    .u32(0)
                    .u32(0)
                    .u32(ld)
                    .u32(st)
                    .u32(0)
                    .f64(cr)
                    .f64(0.0)
                    .f64(0.0)
                    .f64(1.0)
                    .u64(0)
                    .u32(0)
                    .u32(0);
            };
            write_att(&mut pass_body, tex_id, load, 1, clear_r); // StoreAction::Store = 1
            for _ in 1..MAX_COLOR {
                write_att(&mut pass_body, 0, 0, 0, 0.0);
            }
            write_att(&mut pass_body, 0, 0, 0, 0.0); // depth
            write_att(&mut pass_body, 0, 0, 0, 0.0); // stencil
            pass_body.u64(32).u64(32).u64(0).u64(1);
            assert_eq!(pass_body.0.len(), 832);

            let mut cb = Wr::default();
            cb.u32(2).u32(0); // count=2, pad
            cb.u32(C_RENDER_PASS).u32(pass_body.0.len() as u32);
            cb.0.extend_from_slice(&pass_body.0);
            cb.u32(C_RE_END).u32(0);
            cb
        };

        // Pass 1: Clear Private tex 200 to red=0.5 -> executes (miss), populates cache.
        s.cb_commit(1, 10, &mut Rd::new(&build_clear_cb_body(200, 2, 0.5).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 0);

        // Pass 2: Identical Clear on Private tex 200 -> ELIDED!
        s.cb_commit(1, 11, &mut Rd::new(&build_clear_cb_body(200, 2, 0.5).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 1);

        // Pass 3: Different clear color (0.25) -> NOT elided (digest differs).
        s.cb_commit(1, 12, &mut Rd::new(&build_clear_cb_body(200, 2, 0.25).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 1);

        // Pass 4: Repeat clear color 0.25 -> ELIDED!
        s.cb_commit(1, 13, &mut Rd::new(&build_clear_cb_body(200, 2, 0.25).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 2);

        // Pass 5: Mutate Private tex 200 via tex_gen bump -> next identical Clear must NOT elide.
        s.tex_gen_state.borrow_mut().bump(200);
        s.cb_commit(1, 14, &mut Rd::new(&build_clear_cb_body(200, 2, 0.25).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 2);

        // Pass 6 & 7: Non-external Shared texture 201 (direct-vkmtl backboardd offscreen target)
        // IS elided on repeated identical clear, while an external texture must NEVER be elided.
        s.cb_commit(1, 15, &mut Rd::new(&build_clear_cb_body(201, 2, 0.5).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 2);
        s.cb_commit(1, 16, &mut Rd::new(&build_clear_cb_body(201, 2, 0.5).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 3);

        // Marking 201 external (IOSurface / BrokerPlane / TexOverBuf) must block same-target elision.
        s.tex_gen_state.borrow_mut().external.insert(201);
        s.cb_commit(1, 17, &mut Rd::new(&build_clear_cb_body(201, 2, 0.5).0)).unwrap();
        assert_eq!(s.unchanged_subpasses_elided.get(), 3);
    }

    #[test]
    fn inv155_scratch_stencil_optimization_and_external_shadow_copy_elision() {
        let Ok((device, _)) = crate::open_device() else {
            return;
        };
        let mut s = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let make_tex_req = |id: u64, fmt: u32, w: u64, h: u64, usage: u64, opts: u64| {
            let mut td = Wr::default();
            td.u64(id)
                .u32(2) // TextureType::Type2D
                .u32(fmt)
                .u64(w)
                .u64(h)
                .u64(1)
                .u32(1)
                .u32(1)
                .u64(1)
                .u64(opts)
                .u64(usage)
                .u32(0x05040302)
                .u32(1);
            td
        };
        // Two 64x64 BGRA8 swapchain drawables (300, 301) marked external, plus a 64x64 Stencil8 (302).
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(300, 80, 64, 64, 5, 0x20).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(301, 80, 64, 64, 5, 0x20).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(&s.handle(TEX_NEW, &make_tex_req(302, 253, 64, 64, 4, 0x20).0, None).unwrap()[..4], &[0; 4]);
        s.tex_gen_state.borrow_mut().external.insert(300);
        s.tex_gen_state.borrow_mut().external.insert(301);

        // Two queues (1 and 2) to verify strict queue isolation.
        let mut q1 = Wr::default();
        q1.u64(1);
        assert!(s.handle(QUEUE_NEW, &q1.0, None).is_none());
        let mut q2 = Wr::default();
        q2.u64(2);
        assert!(s.handle(QUEUE_NEW, &q2.0, None).is_none());

        let build_clear_cb = |tex_id: u64, stencil_id: u64, clear_r: f64| {
            let mut pass_body = Wr::default();
            let write_att = |w: &mut Wr, tid: u64, ld: u32, st: u32, cr: f64| {
                w.u64(tid)
                    .u32(0)
                    .u32(0)
                    .u32(0)
                    .u32(ld)
                    .u32(st)
                    .u32(0)
                    .f64(cr)
                    .f64(0.0)
                    .f64(0.0)
                    .f64(1.0)
                    .u64(0)
                    .u32(0)
                    .u32(0);
            };
            write_att(&mut pass_body, tex_id, 2, 1, clear_r); // Clear, Store
            for _ in 1..MAX_COLOR {
                write_att(&mut pass_body, 0, 0, 0, 0.0);
            }
            write_att(&mut pass_body, 0, 0, 0, 0.0); // depth
            if stencil_id != 0 {
                write_att(&mut pass_body, stencil_id, 2, 0, 0.0); // Clear, DontCare (scratch stencil)
            } else {
                write_att(&mut pass_body, 0, 0, 0, 0.0);
            }
            pass_body.u64(64).u64(64).u64(0).u64(1);
            let mut cb = Wr::default();
            cb.u32(2).u32(0);
            cb.u32(C_RENDER_PASS).u32(pass_body.0.len() as u32);
            cb.0.extend_from_slice(&pass_body.0);
            cb.u32(C_RE_END).u32(0);
            cb
        };

        // 0. Animated stream of distinct frames must NOT allocate or capture any shadow texture (2-strike guard).
        s.cb_commit(1, 98, &mut Rd::new(&build_clear_cb(300, 302, 0.1).0)).unwrap();
        s.cb_commit(1, 99, &mut Rd::new(&build_clear_cb(301, 302, 0.2).0)).unwrap();
        assert!(s.pass_content_shadows.is_empty());
        assert_eq!(s.shadow_passes_copied.get(), 0);

        // 1. First pass of 0.5 on external drawable 300 with scratch stencil 302: strips unused stencil and records key only.
        s.cb_commit(1, 100, &mut Rd::new(&build_clear_cb(300, 302, 0.5).0)).unwrap();
        assert_eq!(s.scratch_stencils_stripped.get(), 3);
        assert!(s.pass_content_shadows.is_empty());
        assert_eq!(s.shadow_passes_copied.get(), 0);
        assert_eq!(s.unchanged_subpasses_elided.get(), 0);

        // 2. Second identical 0.5 pass (repeat confirmed!) captures shadow into slot 0; third hits SHADOW COPY!
        s.cb_commit(1, 101, &mut Rd::new(&build_clear_cb(301, 302, 0.5).0)).unwrap();
        assert_eq!(s.pass_content_shadows.len(), 1);
        assert_eq!(s.shadow_passes_copied.get(), 0);
        s.cb_commit(1, 102, &mut Rd::new(&build_clear_cb(300, 302, 0.5).0)).unwrap();
        assert_eq!(s.shadow_passes_copied.get(), 1);
        assert_eq!(s.unchanged_subpasses_elided.get(), 0);

        // 3. Mutating clear_color to 0.25: 1st occurrence records key only, 2nd captures slot 2, 3rd hits slot 0,
        //    and returning to 0.5 on drawable 300 still hits slot 1!
        s.cb_commit(1, 103, &mut Rd::new(&build_clear_cb(300, 302, 0.25).0)).unwrap();
        assert_eq!(s.pass_content_shadows.len(), 1);
        assert_eq!(s.shadow_passes_copied.get(), 1);
        s.cb_commit(1, 104, &mut Rd::new(&build_clear_cb(301, 302, 0.25).0)).unwrap();
        assert_eq!(s.pass_content_shadows.len(), 2);
        assert_eq!(s.shadow_passes_copied.get(), 1);
        s.cb_commit(1, 105, &mut Rd::new(&build_clear_cb(300, 302, 0.25).0)).unwrap();
        assert_eq!(s.shadow_passes_copied.get(), 2);
        s.cb_commit(1, 106, &mut Rd::new(&build_clear_cb(301, 302, 0.5).0)).unwrap();
        assert_eq!(s.shadow_passes_copied.get(), 3);

        // 4. Different queue (queue 2) must NEVER alias queue 1's shadow texture (fail-closed miss).
        s.cb_commit(2, 107, &mut Rd::new(&build_clear_cb(301, 302, 0.5).0)).unwrap();
        assert_eq!(s.shadow_passes_copied.get(), 3);

        // 6. Verify optimize_scratch_depth_stencil: RPS with stencil format downgrades Clear->DontCare instead of stripping,
        // and active stencil DSS preserves Clear fail-closed; combined depth+stencil works independently.
        let mut pass = RenderPassDescriptor::default();
        pass.depth_attachment.texture = Some(s.tex(302).unwrap().clone());
        pass.depth_attachment.load_action = LoadAction::Clear;
        pass.depth_attachment.store_action = StoreAction::DontCare;
        pass.stencil_attachment.texture = Some(s.tex(302).unwrap().clone());
        pass.stencil_attachment.load_action = LoadAction::Clear;
        pass.stencil_attachment.store_action = StoreAction::DontCare;
        s.rps_has_stencil.insert(500, true);
        s.rps_has_depth.insert(500, false);
        s.dss_uses_stencil.insert(600, false);
        s.dss_uses_depth.insert(600, false);
        s.dss_uses_stencil.insert(601, true);
        s.dss_uses_depth.insert(601, true);
        let mut rps_body = Wr::default();
        rps_body.u64(500);
        let mut dss_off = Wr::default();
        dss_off.u64(600);
        let mut dss_on = Wr::default();
        dss_on.u64(601);
        let mut draw_body = Wr::default();
        draw_body.u32(3).u32(0).u32(3).u32(1).u32(0);

        let cmds_off: Vec<(u32, &[u8])> = vec![
            (C_RENDER_PASS, &[]),
            (C_RE_PIPELINE, &rps_body.0),
            (C_RE_DSS, &dss_off.0),
            (C_RE_DRAW, &draw_body.0),
            (C_RE_END, &[]),
        ];
        assert_eq!(s.optimize_scratch_depth_stencil(&mut pass, &cmds_off, 0, 4), (false, false));
        assert!(pass.depth_attachment.texture.is_none());
        assert!(pass.stencil_attachment.texture.is_some());
        assert_eq!(pass.stencil_attachment.load_action, LoadAction::DontCare);
        assert_eq!(s.scratch_stencils_stripped.get(), 1);
        assert_eq!(s.scratch_stencil_clears_elided.get(), 1);

        pass.depth_attachment.texture = Some(s.tex(302).unwrap().clone());
        pass.depth_attachment.load_action = LoadAction::Clear;
        pass.depth_attachment.store_action = StoreAction::DontCare;
        pass.stencil_attachment.load_action = LoadAction::Clear;
        let cmds_on: Vec<(u32, &[u8])> = vec![
            (C_RENDER_PASS, &[]),
            (C_RE_PIPELINE, &rps_body.0),
            (C_RE_DSS, &dss_on.0),
            (C_RE_DRAW, &draw_body.0),
            (C_RE_END, &[]),
        ];
        assert_eq!(s.optimize_scratch_depth_stencil(&mut pass, &cmds_on, 0, 4), (true, true));
        assert_eq!(pass.depth_attachment.load_action, LoadAction::Clear);
        assert_eq!(pass.stencil_attachment.load_action, LoadAction::Clear);
    }

    #[test]
    fn fixed_lpf_spirv_verifier_accepts_pure_and_rejects_unsafe_specializations() {
        fn inst(op: u16, ops: &[u32]) -> Vec<u32> {
            let mut v = Vec::with_capacity(1 + ops.len());
            v.push((((1 + ops.len()) as u32) << 16) | (op as u32));
            v.extend_from_slice(ops);
            v
        }
        fn module(body: &[Vec<u32>]) -> Vec<u32> {
            let mut w = vec![SpirvView::MAGIC, 0x0001_0500, 0, 100, 0];
            for b in body {
                w.extend_from_slice(b);
            }
            w
        }
        // Standard vertex module: Input(Loc 3, id=10) -> OpLoad(20) -> OpFConvert(21) -> Output(Loc 2, id=11).
        let vert_ok = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 3]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FCONVERT, &[7, 21, 20]),
            inst(SpirvView::OP_STORE, &[11, 21]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        // 1. Pure solid fragment (pso=0xa): Input(Loc 2, id=10) -> OpLoad(20) -> Output(Loc 0, id=11).
        let frag_solid_ok = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_STORE, &[11, 20]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_solid(&vert_ok, &frag_solid_ok, 3).is_ok());

        // 2. Pure 1-tex fragment (pso=0x12) with SpecKey OpPhi reconvergence of two OpImageSample* arms.
        let frag_tex1_ok = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_IMAGE_SAMPLE_EXPLICIT_LOD, &[6, 31, 50, 51]),
            inst(SpirvView::OP_LABEL, &[7]),
            inst(SpirvView::OP_PHI, &[6, 32, 30, 5, 31, 6]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 33, 32, 20]),
            inst(SpirvView::OP_STORE, &[11, 33]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_tex1_ok, Some(3)).is_ok());

        // 3. Reject A8Unorm alpha-broadcast glyph mask (pso=0x1150: .aaaa via OpCompositeConstruct(a,a,a,a)).
        let frag_a8_broadcast = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[8, 31, 30, 3]),
            inst(SpirvView::OP_COMPOSITE_CONSTRUCT, &[6, 32, 31, 31, 31, 31]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 33, 32, 20]),
            inst(SpirvView::OP_STORE, &[11, 33]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_a8_broadcast, Some(3)).is_err());

        // 4. Reject force-opaque a=1.0 (OpCompositeConstruct(s.0, s.1, s.2, Const(1.0))).
        let frag_force_opaque = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[8, 31, 30, 0]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[8, 32, 30, 1]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[8, 33, 30, 2]),
            inst(SpirvView::OP_COMPOSITE_CONSTRUCT, &[6, 34, 31, 32, 33, 99]),
            inst(SpirvView::OP_STORE, &[11, 34]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_force_opaque, Some(3)).is_err());

        // 5. Reject inline premultiply / extra OpFMul + reject OpKill.
        let frag_premul = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_FMUL, &[6, 31, 30, 30]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 32, 31, 20]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_premul, Some(3)).is_err());

        let frag_kill = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_KILL, &[]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_STORE, &[11, 20]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_solid(&vert_ok, &frag_kill, 3).is_err());

        // 6. Inv 151 P0: metal2vulkan widens half4 loads/products to vec4<f32> + OpQuantizeToF16 (116).
        let frag_solid_q16 = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_QUANTIZE_TO_F16, &[6, 21, 20]),
            inst(SpirvView::OP_STORE, &[11, 21]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_solid(&vert_ok, &frag_solid_q16, 3).is_ok());

        let frag_tex1_q16 = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_TYPE_VECTOR, &[6, 99, 4]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_QUANTIZE_TO_F16, &[6, 31, 30]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_QUANTIZE_TO_F16, &[6, 21, 20]),
            inst(SpirvView::OP_FMUL, &[6, 32, 31, 21]),
            inst(SpirvView::OP_QUANTIZE_TO_F16, &[6, 33, 32]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 34, 33, 33, 0, 1, 2, 3]),
            inst(SpirvView::OP_STORE, &[11, 34]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_tex1_q16, Some(3)).is_ok());

        // 7. Reject non-identity OpVectorShuffle (e.g. .aaaa broadcast swizzle).
        let frag_shuffle_swizzle = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 31, 30, 30, 3, 3, 3, 3]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 32, 31, 20]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_swizzle, Some(3)).is_err());

        // 8. Inv 153 P0: Metal struct returns (`struct FragOut { half4 color [[color(0)]]; }`) lowered via
        // OpTypeStruct (30) + OpCompositeInsert (82) / OpCompositeConstruct (80) + OpCompositeExtract (81).
        let frag_solid_struct_insert = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_STRUCT, &[70, 6]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_COMPOSITE_INSERT, &[70, 21, 20, 99, 0]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[6, 22, 21, 0]),
            inst(SpirvView::OP_STORE, &[11, 22]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_solid(&vert_ok, &frag_solid_struct_insert, 3).is_ok());

        // 9. Multi-field struct with OpCompositeInsert(other, s0, 1) wrapping OpCompositeInsert(val, undef, 0).
        let frag_tex1_struct_chain = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_STRUCT, &[70, 6, 6]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 31, 30, 20]),
            inst(SpirvView::OP_QUANTIZE_TO_F16, &[6, 32, 31]),
            inst(SpirvView::OP_COMPOSITE_INSERT, &[70, 33, 32, 99, 0]),
            inst(SpirvView::OP_COMPOSITE_INSERT, &[70, 34, 98, 33, 1]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[6, 35, 34, 0]),
            inst(SpirvView::OP_STORE, &[11, 35]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_tex1_struct_chain, Some(3)).is_ok());

        // 10. OpCompositeConstruct on OpTypeStruct + OpCompositeExtract(s, 0).
        let frag_tex1_struct_construct = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_STRUCT, &[70, 6]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_COMPOSITE_CONSTRUCT, &[70, 31, 30]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[6, 32, 31, 0]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_tex1_struct_construct, None).is_ok());

        // 11. Safety invariant: OpCompositeExtract on an OpTypeVector (not in struct_types) followed by
        // OpCompositeConstruct(vec4, a, a, a, a) (A8 .aaaa broadcast) MUST remain rejected!
        let frag_a8_vector_extract = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[7, 31, 30, 3]),
            inst(SpirvView::OP_COMPOSITE_CONSTRUCT, &[6, 32, 31, 31, 31, 31]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 33, 32, 20]),
            inst(SpirvView::OP_STORE, &[11, 33]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_a8_vector_extract, Some(3)).is_err());

        // 12. Inv 154: SC_FUNCTION pure sample (pso=0x12 pattern: two OpImageSample* stores into
        // Function phi_var -> OpLoad -> OpTypeStruct OpCompositeInsert -> OpCompositeExtract 0 -> Output(0)).
        let frag_fn_var_pure_sample = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_STRUCT, &[70, 6]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_IMAGE_SAMPLE_EXPLICIT_LOD, &[6, 31, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 31]),
            inst(SpirvView::OP_LABEL, &[7]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_COMPOSITE_INSERT, &[70, 33, 32, 99, 0]),
            inst(SpirvView::OP_COMPOSITE_EXTRACT, &[6, 34, 33, 0]),
            inst(SpirvView::OP_STORE, &[11, 34]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_pure_sample, None).is_ok());

        // 13. Inv 154: SC_FUNCTION sample * Input + dense metal2vulkan vertex attr[3] Location(2) (tex1)
        // and Location(1) (solid), plus single-store SC_FUNCTION demoted OpFMul result.
        let vert_dense_loc1 = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 1]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_STORE, &[11, 20]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        let frag_solid_loc0 = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_STORE, &[11, 20]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_solid(&vert_dense_loc1, &frag_solid_loc0, 1).is_ok());
        assert!(verify_fixed_lpf_spirv_solid(&vert_dense_loc1, &frag_solid_loc0, 3).is_err());

        let vert_dense_loc2 = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 2]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_STORE, &[11, 20]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        let frag_fn_var_mul = module(&[
            inst(SpirvView::OP_DECORATE, &[10, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 10, SpirvView::SC_INPUT]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_VARIABLE, &[9, 66, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_LOAD, &[6, 20, 10]),
            inst(SpirvView::OP_FMUL, &[6, 33, 32, 20]),
            inst(SpirvView::OP_STORE, &[66, 33]),
            inst(SpirvView::OP_LABEL, &[7]),
            inst(SpirvView::OP_LOAD, &[6, 34, 66]),
            inst(SpirvView::OP_STORE, &[11, 34]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_dense_loc2, &frag_fn_var_mul, Some(2)).is_ok());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_dense_loc2, &frag_fn_var_mul, None).is_err());

        // 14. Inv 154: Diamond DAG (two branches store the same SSA sample ID into SC_FUNCTION var)
        // must pass via DFS in_stack without false cycle rejection.
        let frag_diamond_dag = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[7]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_diamond_dag, None).is_ok());

        // 15. Inv 154 fail-closed: Tainted SC_FUNCTION partial-lane OpAccessChain (op=65, e.g. color.a = 1.0)
        // MUST be rejected!
        let frag_fn_var_access_chain = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(65, &[9, 66, 65, 98]), // OpAccessChain into fn_var 65
            inst(SpirvView::OP_STORE, &[66, 99]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_access_chain, None).is_err());

        // 16. Inv 154 fail-closed: mixed store (sample + const), initialized SC_FUNCTION variable,
        // self-cycle (store(var, load(var))), and loop accumulator (OpFAdd = op 129) MUST all be rejected!
        let frag_fn_var_mixed = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_STORE, &[65, 99]), // unrecorded const
            inst(SpirvView::OP_LABEL, &[7]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_mixed, None).is_err());

        let frag_fn_var_initialized = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION, 99]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_initialized, None).is_err());

        let frag_fn_var_cycle = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_LOAD, &[6, 32, 65]),
            inst(SpirvView::OP_STORE, &[65, 32]),
            inst(SpirvView::OP_STORE, &[11, 32]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_cycle, None).is_err());

        let frag_fn_var_accum = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 30, 50, 51]),
            inst(SpirvView::OP_STORE, &[65, 30]),
            inst(SpirvView::OP_LABEL, &[6]),
            inst(SpirvView::OP_LOAD, &[6, 31, 65]),
            inst(129, &[6, 32, 31, 30]), // OpFAdd(load(var), sample)
            inst(SpirvView::OP_STORE, &[65, 32]),
            inst(SpirvView::OP_LOAD, &[6, 33, 65]),
            inst(SpirvView::OP_STORE, &[11, 33]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_fn_var_accum, None).is_err());

        // 13. Inv 157: vec_len-checked OpVectorShuffle identity peels (vec1 != vec2 with [0,1,2,3],
        //     [4,5,6,7], or vec1 == vec2 with [0|4, 1|5, 2|6, 3|7]) pass; vec2+vec2 and [0,1,2,7] fail closed.
        let frag_shuffle_two_ops_ok = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_VECTOR, &[6, 99, 4]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 115, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 116, 115, 115, 0, 5, 2, 7]),
            inst(SpirvView::OP_STORE, &[65, 116]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 138, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 139, 138, 116, 0, 1, 2, 3]),
            inst(SpirvView::OP_STORE, &[65, 139]),
            inst(SpirvView::OP_LOAD, &[6, 144, 65]),
            inst(SpirvView::OP_STORE, &[11, 144]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_two_ops_ok, None).is_ok());

        let frag_shuffle_v2_ok = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_VECTOR, &[6, 99, 4]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 115, 50, 51]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 116, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 139, 115, 116, 4, 5, 6, 7]),
            inst(SpirvView::OP_STORE, &[11, 139]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_v2_ok, None).is_ok());

        // Reject vec2+vec2 shuffle even with lanes [0, 1, 2, 3] (not identity!).
        let frag_shuffle_vec2_reject = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_VECTOR, &[6, 99, 4]),
            inst(SpirvView::OP_TYPE_VECTOR, &[7, 99, 2]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[7, 115, 50, 51]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[7, 116, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 139, 115, 116, 0, 1, 2, 3]),
            inst(SpirvView::OP_STORE, &[11, 139]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_vec2_reject, None).is_err());

        // Reject rgb+a mix [0, 1, 2, 7] between two distinct vec4 values.
        let frag_shuffle_rgba_mix_reject = module(&[
            inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
            inst(SpirvView::OP_TYPE_VECTOR, &[6, 99, 4]),
            inst(SpirvView::OP_VARIABLE, &[1, 11, SpirvView::SC_OUTPUT]),
            inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
            inst(SpirvView::OP_LABEL, &[5]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 115, 50, 51]),
            inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[6, 116, 50, 51]),
            inst(SpirvView::OP_VECTOR_SHUFFLE, &[6, 139, 115, 116, 0, 1, 2, 7]),
            inst(SpirvView::OP_STORE, &[11, 139]),
            inst(SpirvView::OP_RETURN, &[]),
            inst(SpirvView::OP_FUNCTION_END, &[]),
        ]);
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_rgba_mix_reject, None).is_err());

        // 14. Inv 158: CoreAnimation fixed_frag_lpf_cpf branch 2 opaque repremultiply roundtrip:
        //     `vec4((s.rgb / NMax(s.a, 0.0005f)) * s.a, s.a)` returns `Ok(true)` (`opaque_only_sample`),
        //     while pure sample returns `Ok(false)`, and eps > 1.0, eps == 0.0, wrong GLSL op, or
        //     swizzled channels fail closed `Err`.
        assert_eq!(verify_fixed_lpf_spirv_tex1(&vert_ok, &frag_shuffle_two_ops_ok, None), Ok(false));
        let build_lpf_repremul = |eps: f32, glsl_op: u32, mul_op: u16, extract_lane: u32| -> Vec<u32> {
            module(&[
                inst(
                    SpirvView::OP_EXT_INST_IMPORT,
                    &[
                        1,
                        u32::from_le_bytes(*b"GLSL"),
                        u32::from_le_bytes(*b".std"),
                        u32::from_le_bytes(*b".450"),
                        0,
                    ],
                ),
                inst(SpirvView::OP_DECORATE, &[11, SpirvView::DEC_LOCATION, 0]),
                inst(SpirvView::OP_TYPE_FLOAT, &[7, 32]),
                inst(SpirvView::OP_TYPE_VECTOR, &[8, 7, 4]),
                inst(SpirvView::OP_TYPE_VECTOR, &[54, 7, 3]),
                inst(SpirvView::OP_TYPE_STRUCT, &[48, 8, 7]),
                inst(SpirvView::OP_CONSTANT, &[7, 53, eps.to_bits()]),
                inst(SpirvView::OP_VARIABLE, &[2, 11, SpirvView::SC_OUTPUT]),
                inst(SpirvView::OP_FUNCTION, &[2, 3, 0, 4]),
                inst(SpirvView::OP_LABEL, &[5]),
                inst(SpirvView::OP_VARIABLE, &[9, 65, SpirvView::SC_FUNCTION]),
                // Exact captured fixed_lpf_branch2[0] sequence:
                inst(SpirvView::OP_IMAGE_SAMPLE_IMPLICIT_LOD, &[8, 112, 96, 111]),
                inst(SpirvView::OP_COPY_OBJECT, &[8, 113, 112]),
                inst(SpirvView::OP_COMPOSITE_CONSTRUCT, &[48, 114, 113, 23]),
                inst(SpirvView::OP_COMPOSITE_EXTRACT, &[8, 115, 114, 0]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[8, 116, 115, 115, 0, 1, 2, 7]),
                inst(SpirvView::OP_STORE, &[65, 116]),
                inst(SpirvView::OP_LABEL, &[129]),
                inst(SpirvView::OP_COMPOSITE_EXTRACT, &[7, 130, 115, extract_lane]),
                inst(SpirvView::OP_EXT_INST, &[7, 131, 1, glsl_op, 130, 53]),
                inst(SpirvView::OP_COMPOSITE_INSERT, &[8, 132, 131, 59, 0]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[8, 133, 132, 59, 0, 0, 0, 0]),
                inst(SpirvView::OP_FDIV, &[8, 134, 116, 133]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[54, 135, 134, 59, 0, 1, 2]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[54, 136, 115, 59, 3, 3, 3]),
                inst(mul_op, &[54, 137, 135, 136]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[8, 138, 137, 60, 0, 1, 2, 0]),
                inst(SpirvView::OP_VECTOR_SHUFFLE, &[8, 139, 138, 116, 0, 1, 2, 7]),
                inst(SpirvView::OP_STORE, &[65, 139]),
                inst(SpirvView::OP_LABEL, &[140]),
                inst(SpirvView::OP_LOAD, &[8, 145, 65]),
                inst(SpirvView::OP_STORE, &[11, 145]),
                inst(SpirvView::OP_RETURN, &[]),
                inst(SpirvView::OP_FUNCTION_END, &[]),
            ])
        };
        // Valid NMax and FMax with 0.0005f -> Ok(true) (`opaque_only_sample = true`).
        assert_eq!(
            verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0005, SpirvView::GLSL_NMAX, SpirvView::OP_FMUL, 3), None),
            Ok(true)
        );
        assert_eq!(
            verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0005, SpirvView::GLSL_FMAX, SpirvView::OP_FMUL, 3), None),
            Ok(true)
        );
        // Fail closed: eps > 1.0, eps == 0.0, NaN, wrong GLSL op (FMin=37), wrong op (OpFAdd=129), wrong lane (2).
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(2.0, SpirvView::GLSL_NMAX, SpirvView::OP_FMUL, 3), None).is_err());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0, SpirvView::GLSL_NMAX, SpirvView::OP_FMUL, 3), None).is_err());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(f32::NAN, SpirvView::GLSL_NMAX, SpirvView::OP_FMUL, 3), None).is_err());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0005, 37, SpirvView::OP_FMUL, 3), None).is_err());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0005, SpirvView::GLSL_NMAX, 129, 3), None).is_err());
        assert!(verify_fixed_lpf_spirv_tex1(&vert_ok, &build_lpf_repremul(0.0005, SpirvView::GLSL_NMAX, SpirvView::OP_FMUL, 2), None).is_err());
    }

    #[test]
    fn empty_cb_fifo_chaining_preserves_order_and_completes_when_idle() {
        let mut queue_tails: HashMap<u64, Arc<std::sync::Mutex<Option<Vec<u64>>>>> = HashMap::new();
        let emitted = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));

        let submit_empty = |tails: &HashMap<u64, Arc<std::sync::Mutex<Option<Vec<u64>>>>>, q: u64, id: u64| {
            let chained = tails.get(&q).is_some_and(|tail| {
                let mut guard = tail.lock().unwrap();
                if let Some(pending) = guard.as_mut() {
                    pending.push(id);
                    true
                } else {
                    false
                }
            });
            if !chained {
                emitted.lock().unwrap().push(id);
            }
        };

        // 1. Idle queue completes immediately.
        submit_empty(&queue_tails, 7, 100);
        assert_eq!(*emitted.lock().unwrap(), vec![100]);

        // 2. While GPU CB 101 is in flight on queue 7, empty CBs 102 and 103 chain behind it.
        let tail = Arc::new(std::sync::Mutex::new(Some(Vec::new())));
        queue_tails.insert(7, tail.clone());
        submit_empty(&queue_tails, 7, 102);
        submit_empty(&queue_tails, 7, 103);
        assert_eq!(*emitted.lock().unwrap(), vec![100]);

        // 3. When GPU CB 101 completes, it emits 101 then drains 102, 103 in exact FIFO order.
        emitted.lock().unwrap().push(101);
        if let Some(ids) = tail.lock().unwrap().take() {
            emitted.lock().unwrap().extend(ids);
        }
        assert_eq!(*emitted.lock().unwrap(), vec![100, 101, 102, 103]);

        // 4. Subsequent empty CB after tail retired completes immediately.
        submit_empty(&queue_tails, 7, 104);
        assert_eq!(*emitted.lock().unwrap(), vec![100, 101, 102, 103, 104]);
    }

    #[test]
    fn coalesce_load_passes_knob_and_budget_guards() {
        assert!(coalesce_load_passes_for(None));
        assert!(coalesce_load_passes_for(Some("1")));
        assert!(!coalesce_load_passes_for(Some("0")));

        // Overlapping / adjacent compositor layers coalesce cleanly.
        assert_eq!(
            State::rect_union_within_budget([0, 0, 804, 1748], [100, 200, 400, 500]),
            Some([0, 0, 804, 1748])
        );
        assert_eq!(
            State::rect_union_within_budget([100, 100, 200, 200], [150, 150, 200, 200]),
            Some([100, 100, 250, 250])
        );
        // Tiny distant strips (status bar at top + home indicator at bottom) do NOT coalesce into full screen.
        assert_eq!(
            State::rect_union_within_budget([0, 0, 804, 40], [250, 1700, 300, 20]),
            None
        );
        // Tightened Inv 165 budget (1.125x + 8 Kpx): two 200x200 tiles separated by 100px (union 500x200=100k > 1.125*80k+8k=98k) reject.
        assert_eq!(
            State::rect_union_within_budget([0, 0, 200, 200], [300, 0, 200, 200]),
            None
        );

        // Inv 166: small overlays (< 65,536 px) can never hit `try_decode_1to1_blit` and skip the blit guard.
        assert!(!State::render_area_can_reach_blit_min_px(Some([10, 20, 200, 60]), 65_536));
        assert!(!State::render_area_can_reach_blit_min_px(Some([0, 0, 255, 256]), 65_536));
        assert!(State::render_area_can_reach_blit_min_px(Some([0, 0, 256, 256]), 65_536));
        assert!(State::render_area_can_reach_blit_min_px(None, 65_536));
        assert!(!State::render_area_can_reach_blit_min_px(Some([0, 0, 128, 127]), 16_384));
        assert!(State::render_area_can_reach_blit_min_px(Some([0, 0, 128, 128]), 16_384));

        let build_rp_body = |color0_tex: u64, load: u32, store: u32, color1_tex: u64, depth_tex: u64, w: u64, h: u64| {
            let mut out = Vec::new();
            let push_att = |buf: &mut Vec<u8>, tex: u64, ld: u32, st: u32| {
                buf.extend_from_slice(&tex.to_le_bytes());
                for v in [0u32, 0, 0, ld, st, 0] {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                for f in [0.0f64; 4] {
                    buf.extend_from_slice(&f.to_le_bytes());
                }
                buf.extend_from_slice(&0u64.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes());
            };
            push_att(&mut out, color0_tex, load, store);
            push_att(&mut out, color1_tex, 0, 0);
            for _ in 2..MAX_COLOR {
                push_att(&mut out, 0, 0, 0);
            }
            push_att(&mut out, depth_tex, 0, 0);
            push_att(&mut out, 0, 0, 0);
            for v in [w, h, 0, 1] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        };

        // Valid same-target LoadAction::Load + StoreAction::Store (both explicit dims and 0/0 default).
        let ok = build_rp_body(0x42, 1, 1, 0, 0, 804, 1748);
        let ok_default_dims = build_rp_body(0x42, 1, 1, 0, 0, 0, 0);
        assert_eq!(State::peek_coalescible_load_pass(&ok, 0x42, 804, 1748, 804, 1748), Ok(()));
        assert_eq!(State::peek_coalescible_load_pass(&ok_default_dims, 0x42, 804, 1748, 804, 1748), Ok(()));
        // Reject LoadAction::Clear (2), different target, secondary color, depth, or different dims.
        assert_eq!(State::peek_coalescible_load_pass(&build_rp_body(0x42, 2, 1, 0, 0, 804, 1748), 0x42, 804, 1748, 804, 1748), Err(1));
        assert_eq!(State::peek_coalescible_load_pass(&build_rp_body(0x99, 1, 1, 0, 0, 804, 1748), 0x42, 804, 1748, 804, 1748), Err(0));
        assert_eq!(State::peek_coalescible_load_pass(&build_rp_body(0x42, 1, 1, 0x77, 0, 804, 1748), 0x42, 804, 1748, 804, 1748), Err(3));
        assert_eq!(State::peek_coalescible_load_pass(&build_rp_body(0x42, 1, 1, 0, 0x88, 804, 1748), 0x42, 804, 1748, 804, 1748), Err(2));
        assert_eq!(State::peek_coalescible_load_pass(&ok, 0x42, 402, 874, 804, 1748), Err(3));
        assert_eq!(State::peek_coalescible_load_pass(&ok_default_dims, 0x42, 402, 874, 804, 1748), Err(3));
    }

    #[test]
    fn in_flight_tracker_waits_for_guard_drop() {
        let tracker = Arc::new(InFlightTracker::new());
        assert_eq!(tracker.count(), 0);
        tracker.wait_zero();
        tracker.inc();
        assert_eq!(tracker.count(), 1);
        let t2 = tracker.clone();
        let done_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done2 = done_flag.clone();
        let handle = std::thread::spawn(move || {
            let _guard = InFlightGuard(t2);
            std::thread::sleep(std::time::Duration::from_millis(15));
            done2.store(true, std::sync::atomic::Ordering::Release);
        });
        tracker.wait_zero();
        assert!(done_flag.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(tracker.count(), 0);
        handle.join().unwrap();
    }

    #[test]
    fn diff_changed_spans_returns_exact_modified_ranges_only() {
        // Identical 256 KiB ring buffer -> empty spans.
        let pre = vec![0x5Au8; 262_144];
        let mut post = pre.clone();
        assert!(diff_changed_spans(&pre, &post).is_empty());

        // Single 256-byte compute output slice inside a 256 KiB ring -> exactly 1 span.
        for b in &mut post[143_616..143_872] {
            *b = 0xA5;
        }
        assert_eq!(diff_changed_spans(&pre, &post), vec![(143_616, 143_872)]);

        // Disjoint second slice + odd tail byte -> exact non-overlapping spans, zero unmodified bytes included.
        post[200_003] = 0x11;
        post[262_143] = 0xFF;
        assert_eq!(
            diff_changed_spans(&pre, &post),
            vec![(143_616, 143_872), (200_003, 200_004), (262_143, 262_144)]
        );

        // Adversarial > MAX_DIFF_SPANS checkerboard collapses to tight bounding box [first..last).
        let pre2 = vec![0u8; 4096];
        let mut post2 = pre2.clone();
        for i in (16..2048).step_by(4) {
            post2[i] = 1;
        }
        assert_eq!(diff_changed_spans(&pre2, &post2), vec![(16, 2045)]);

        // Exercise every alignment offset mod 32 for both forward skip and reverse collapse.
        for off in 0..67usize {
            let mut p = vec![0x33u8; 256];
            let mut q = p.clone();
            q[off] = 0x77;
            q[255 - off] = 0x88;
            let expected = if off == 255 - off {
                vec![(off, off + 1)]
            } else if off + 1 == 255 - off {
                vec![(off, 255 - off + 1)]
            } else {
                vec![(off, off + 1), (255 - off, 255 - off + 1)]
            };
            assert_eq!(diff_changed_spans(&p, &q), expected, "offset {off}");

            // Collapse path (> MAX_DIFF_SPANS) with exact tail byte at every alignment mod 32.
            p.resize(2048, 0);
            let mut q2 = p.clone();
            for k in (off..off + 600).step_by(2) {
                q2[k] = 9;
            }
            let tail = 2047 - off;
            q2[tail] = 5;
            assert_eq!(diff_changed_spans(&p, &q2), vec![(off, tail + 1)], "collapse offset {off}");
        }
    }

    #[test]
    fn premul_src_over_simd_matches_scalar_across_lengths_and_alpha_patterns() {
        // Test lengths spanning scalar tails, AVX2 32-byte blocks, and AVX-512BW 64-byte blocks.
        for n_px in [0usize, 1, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 131] {
            let len = n_px * 4;
            let mut base_dst = vec![0u8; len];
            let mut src = vec![0u8; len];
            for px in 0..n_px {
                base_dst[px * 4] = ((px * 37 + 13) & 0xff) as u8;
                base_dst[px * 4 + 1] = ((px * 53 + 71) & 0xff) as u8;
                base_dst[px * 4 + 2] = ((px * 97 + 19) & 0xff) as u8;
                base_dst[px * 4 + 3] = ((px * 29 + 5) & 0xff) as u8;
                // Mix transparent, opaque, partial, and super-luminous (src > alpha) pixels.
                match px % 5 {
                    0 => src[px * 4..px * 4 + 4].copy_from_slice(&[0, 0, 0, 0]),
                    1 => src[px * 4..px * 4 + 4].copy_from_slice(&[200, 150, 100, 255]),
                    2 => src[px * 4..px * 4 + 4].copy_from_slice(&[30, 40, 50, 0]),
                    3 => src[px * 4..px * 4 + 4].copy_from_slice(&[250, 240, 230, 128]),
                    _ => {
                        let a = ((px * 17 + 1) & 0xff) as u8;
                        src[px * 4] = ((px * 11) & 0xff) as u8;
                        src[px * 4 + 1] = ((px * 23) & 0xff) as u8;
                        src[px * 4 + 2] = ((px * 41) & 0xff) as u8;
                        src[px * 4 + 3] = a;
                    }
                }
            }
            let mut expected = base_dst.clone();
            premul_src_over_row_scalar(&mut expected, &src);

            let mut got = base_dst.clone();
            premul_src_over_row(&mut got, &src);
            assert_eq!(got, expected, "dispatch mismatch for n_px={n_px}");

            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                let mut got_avx2 = base_dst.clone();
                unsafe { premul_src_over_row_avx2(&mut got_avx2, &src) };
                assert_eq!(got_avx2, expected, "avx2 mismatch for n_px={n_px}");
            }
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx512bw") && std::is_x86_feature_detected!("avx2") {
                let mut got_512 = base_dst.clone();
                unsafe { premul_src_over_row_avx512bw(&mut got_512, &src) };
                assert_eq!(got_512, expected, "avx512bw mismatch for n_px={n_px}");
            }
        }
    }

    #[test]
    fn to_host_range_preserves_unmodified_host_words_and_writes_changed_words() {
        let mut host = vec![0xAAu8; 256];
        let mut sent = vec![0x11u8; 256];
        let mut gpu = sent.clone();
        // GPU modifies word at byte 4..8 and odd tail at byte 253.
        gpu[4..8].copy_from_slice(&[1, 2, 3, 4]);
        gpu[253] = 0x99;
        to_host_range(&gpu, &mut sent, host.as_mut_ptr() as usize);
        assert_eq!(&host[0..4], &[0xAA; 4], "untouched word in changed chunk preserved");
        assert_eq!(&host[4..8], &[1, 2, 3, 4], "GPU-modified word written");
        assert_eq!(&host[8..252], &[0xAA; 244], "untouched chunks/words preserved");
        assert_eq!(host[253], 0x99, "GPU-modified tail word written");
        assert_eq!(sent, gpu, "snapshot updated to match GPU buffer");
    }

    #[test]
    fn buffer_sync_tracker_uses_shader_write_masks_and_fails_closed() {
        let mut tracker = BufferSyncTracker::default();
        tracker.set_use_pipe_masks(true);
        tracker.on_pipe_new(0x701, PipeBufWriteMask::NONE);
        tracker.on_pipe_new(
            0x702,
            PipeBufWriteMask { vtx: 0, frag: (1 << 2) | (1 << 3), cs: 0, writes_unbound: false },
        );
        tracker.on_pipe_new(
            0x703,
            PipeBufWriteMask { vtx: 0, frag: 0, cs: 1 << 2, writes_unbound: false },
        );
        tracker.on_pipe_new(
            0x704,
            PipeBufWriteMask { vtx: 0, frag: 0, cs: 0, writes_unbound: true },
        );

        let mut access = CbBufferAccess::default();
        let pass = make_pass_body((0, 0), (0, 0), (0, 0), (0, 0));
        tracker.record_command(&mut access, C_RENDER_PASS, &pass);
        // Bind uniform ring 0x501 BEFORE setting read-only RPS 0x701, then draw.
        let mut w = Wr::default();
        w.u64(0x501).u64(0).u32(1).u32(1);
        tracker.record_command(&mut access, C_RE_BUFFER, &w.0);
        let mut wp = Wr::default();
        wp.u64(0x701);
        tracker.record_command(&mut access, C_RE_PIPELINE, &wp.0);
        let mut wd = Wr::default();
        wd.u32(3).u32(0).u32(6).u32(1).u32(0).u32(0);
        tracker.record_command(&mut access, C_RE_DRAW, &wd.0);

        // Bind 0x502 at frag[2], unbind via C_RE_BYTES, bind 0x503 at frag[3], draw with RPS 0x702.
        let mut w2 = Wr::default();
        w2.u64(0x502).u64(0).u32(1).u32(2);
        tracker.record_command(&mut access, C_RE_BUFFER, &w2.0);
        let mut wb = Wr::default();
        wb.u32(1).u32(2).u32(4).u32(0).u32(0);
        tracker.record_command(&mut access, C_RE_BYTES, &wb.0);
        let mut w3 = Wr::default();
        w3.u64(0x503).u64(0).u32(1).u32(3);
        tracker.record_command(&mut access, C_RE_BUFFER, &w3.0);
        let mut wp2 = Wr::default();
        wp2.u64(0x702);
        tracker.record_command(&mut access, C_RE_PIPELINE, &wp2.0);
        tracker.record_command(&mut access, C_RE_DRAW, &wd.0);
        tracker.record_command(&mut access, C_RE_END, &[]);

        // Compute encoder: 0x504 at slot 0 (RO), 0x505 at slot 2 (RW) with CPS 0x703.
        let mut cbeg = Wr::default();
        cbeg.u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_BEGIN, &cbeg.0);
        let mut cp3 = Wr::default();
        cp3.u64(0x703);
        tracker.record_command(&mut access, C_CS_PIPELINE, &cp3.0);
        let mut cs0 = Wr::default();
        cs0.u64(0x504).u64(0).u32(0).u32(0);
        let mut cs2 = Wr::default();
        cs2.u64(0x505).u64(0).u32(2).u32(0);
        tracker.record_command(&mut access, C_CS_BUFFER, &cs0.0);
        tracker.record_command(&mut access, C_CS_BUFFER, &cs2.0);
        let mut disp = Wr::default();
        disp.u32(1).u32(0).u64(1).u64(1).u64(1).u64(1).u64(1).u64(1);
        tracker.record_command(&mut access, C_CS_DISPATCH, &disp.0);
        tracker.record_command(&mut access, C_CS_END, &[]);

        // Unknown pipeline 0x799 and writes_unbound pipeline 0x704 fail closed.
        tracker.record_command(&mut access, C_CS_BEGIN, &cbeg.0);
        let mut cp_unk = Wr::default();
        cp_unk.u64(0x799);
        tracker.record_command(&mut access, C_CS_PIPELINE, &cp_unk.0);
        let mut cs_unk = Wr::default();
        cs_unk.u64(0x506).u64(0).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_BUFFER, &cs_unk.0);
        tracker.record_command(&mut access, C_CS_DISPATCH, &disp.0);
        tracker.record_command(&mut access, C_CS_END, &[]);

        tracker.record_command(&mut access, C_CS_BEGIN, &cbeg.0);
        let mut cp_unb = Wr::default();
        cp_unb.u64(0x704);
        tracker.record_command(&mut access, C_CS_PIPELINE, &cp_unb.0);
        let mut cs_unb = Wr::default();
        cs_unb.u64(0x507).u64(0).u32(0).u32(0);
        tracker.record_command(&mut access, C_CS_BUFFER, &cs_unb.0);
        tracker.record_command(&mut access, C_CS_DISPATCH, &disp.0);
        tracker.record_command(&mut access, C_CS_END, &[]);

        assert!(access.reads.contains(&0x501) && !access.writes.contains(&0x501));
        assert!(access.reads.contains(&0x502) && !access.writes.contains(&0x502));
        assert!(access.reads.contains(&0x503) && access.writes.contains(&0x503));
        assert!(access.reads.contains(&0x504) && !access.writes.contains(&0x504));
        assert!(access.reads.contains(&0x505) && access.writes.contains(&0x505));
        assert!(access.reads.contains(&0x506) && access.writes.contains(&0x506));
        assert!(access.reads.contains(&0x507) && access.writes.contains(&0x507));
    }

    #[test]
    fn cps_write_mask_cache_miss_and_hit_do_not_deadlock() {
        let cache = Mutex::new(HashMap::<u64, PipeBufWriteMask>::new());
        let expected = PipeBufWriteMask {
            vtx: 0,
            frag: 0,
            cs: 1u32 << 2,
            writes_unbound: false,
        };
        let mut calls = 0usize;
        // Cold miss: must drop lookup guard before calling compute and re-locking to insert.
        let first = cps_write_mask_cache_get_or_insert(&cache, 42u64, || {
            calls += 1;
            // Prove the mutex is NOT held during compute() (try_lock succeeds).
            assert!(cache.try_lock().is_ok(), "mutex must not be held while compiling CPS");
            expected
        });
        assert_eq!(first, expected);
        assert_eq!(calls, 1);

        // Warm hit: returns cached mask without invoking compute() again.
        let second = cps_write_mask_cache_get_or_insert(&cache, 42u64, || {
            calls += 1;
            PipeBufWriteMask::FAIL_CLOSED
        });
        assert_eq!(second, expected);
        assert_eq!(calls, 1);
    }

    #[test]
    fn for_each_cmd_resource_id_extracts_copy_texture_and_render_pass_ids() {
        let mut copy_tt = Wr::default();
        copy_tt.u64(0x101);
        for _ in 0..7 {
            copy_tt.u64(0);
        }
        copy_tt.u64(0x102);

        let mut copy_bt = Wr::default();
        copy_bt.u64(0x201);
        for _ in 0..6 {
            copy_bt.u64(0);
        }
        copy_bt.u64(0x202);

        let mut re_tex = Wr::default();
        re_tex.u64(0x301).u32(0).u32(0);

        let mut rp = Wr::default();
        for i in 0..(MAX_COLOR + 2) {
            // RawAtt wire layout: tex(u64), level/slice/plane/load/store/pad (6*u32),
            // clear(4*f64), resolve_tex(u64), resolve_level(u32), resolve_slice(u32)
            let tex = if i == 0 { 0x401u64 } else { 0u64 };
            let rtex = if i == 0 { 0x402u64 } else { 0u64 };
            rp.u64(tex).u32(0).u32(0).u32(0).u32(0).u32(1).u32(0);
            for _ in 0..4 {
                rp.u64(0);
            }
            rp.u64(rtex).u32(0).u32(0);
        }

        let mut cs_ind = Wr::default();
        cs_ind.u64(0x501).u64(0);

        let mut draw_idx = Wr::default();
        draw_idx.u32(3).u32(6).u32(0).u32(1).u64(0x601).u64(0);

        let mut draw_ind = Wr::default();
        draw_ind.u32(3).u32(0).u64(0x701).u64(0);

        let mut draw_idx_ind = Wr::default();
        draw_idx_ind.u32(3).u32(0).u64(0x801).u64(0).u64(0x802).u64(0);

        let cmds: Vec<(u32, &[u8])> = vec![
            (C_COPY_TT, &copy_tt.0),
            (C_COPY_BT, &copy_bt.0),
            (C_RE_TEXTURE, &re_tex.0),
            (C_RENDER_PASS, &rp.0),
            (C_CS_DISPATCH_INDIRECT, &cs_ind.0),
            (C_RE_DRAW_INDEXED, &draw_idx.0),
            (C_RE_DRAW_INDIRECT, &draw_ind.0),
            (C_RE_DRAW_INDEXED_INDIRECT, &draw_idx_ind.0),
        ];
        let mut seen = Vec::new();
        State::for_each_cmd_resource_id(&cmds, |id| {
            if id != 0 {
                seen.push(id);
            }
        });
        assert_eq!(seen, vec![0x101, 0x102, 0x201, 0x202, 0x301, 0x401, 0x402, 0x501, 0x601, 0x701, 0x801, 0x802]);
    }

    #[test]
    fn parse_c_wait_handles_legacy_16b_and_bounded_24b() {
        assert_eq!(parse_c_wait(&[0u8; 15]), None);

        let mut legacy = Wr::default();
        legacy.u64(11).u64(42);
        assert_eq!(parse_c_wait(&legacy.0), Some((11, 42, None)));

        let mut zero_to = Wr::default();
        zero_to.u64(11).u64(42).u64(0);
        assert_eq!(parse_c_wait(&zero_to.0), Some((11, 42, None)));

        let mut max_to = Wr::default();
        max_to.u64(11).u64(42).u64(u64::MAX);
        assert_eq!(parse_c_wait(&max_to.0), Some((11, 42, None)));

        let mut bounded = Wr::default();
        bounded.u64(11).u64(42).u64(250);
        assert_eq!(parse_c_wait(&bounded.0), Some((11, 42, Some(250))));
    }

    #[test]
    fn wait_timeout_monitor_handles_timeout_signal_and_conn_close() {
        #[derive(Clone)]
        struct FakeEvent(Arc<std::sync::atomic::AtomicU64>);
        impl SignalableEvent for FakeEvent {
            fn signaled_value(&self) -> u64 {
                self.0.load(std::sync::atomic::Ordering::Acquire)
            }
            fn set_signaled_value(&self, v: u64) {
                self.0.store(v, std::sync::atomic::Ordering::Release);
            }
        }
        let mk = || FakeEvent(Arc::new(std::sync::atomic::AtomicU64::new(0)));
        let mon = WaitTimeoutMonitor::<FakeEvent>::spawn();
        let conn_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // 1) Timeout: gate signals to 1, timed_out becomes true, waited event stays 0 (unmutated!).
        let ev1 = mk();
        let gate1 = mk();
        let to1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        mon.register(vec![PendingTimedWait {
            ev: ev1.clone(),
            target: 5,
            gate: gate1.clone(),
            deadline: std::time::Instant::now() + std::time::Duration::from_millis(25),
            timed_out: to1.clone(),
            conn_closed: conn_closed.clone(),
        }]);
        let start = std::time::Instant::now();
        while gate1.signaled_value() == 0 && start.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(gate1.signaled_value(), 1);
        assert!(to1.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(ev1.signaled_value(), 0);

        // 2) Satisfied before deadline: gate signals to 1, timed_out remains false.
        let ev2 = mk();
        let gate2 = mk();
        let to2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        mon.register(vec![PendingTimedWait {
            ev: ev2.clone(),
            target: 7,
            gate: gate2.clone(),
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
            timed_out: to2.clone(),
            conn_closed: conn_closed.clone(),
        }]);
        ev2.set_signaled_value(7);
        mon.notify_progress();
        let start = std::time::Instant::now();
        while gate2.signaled_value() == 0 && start.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(gate2.signaled_value(), 1);
        assert!(!to2.load(std::sync::atomic::Ordering::Acquire));

        // 3) Connection close: unblocks long-deadline wait immediately with timed_out = true.
        let ev3 = mk();
        let gate3 = mk();
        let to3 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        mon.register(vec![PendingTimedWait {
            ev: ev3.clone(),
            target: 9,
            gate: gate3.clone(),
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
            timed_out: to3.clone(),
            conn_closed: conn_closed.clone(),
        }]);
        conn_closed.store(true, std::sync::atomic::Ordering::Release);
        mon.notify_progress();
        let start = std::time::Instant::now();
        while gate3.signaled_value() == 0 && start.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(gate3.signaled_value(), 1);
        assert!(to3.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(ev3.signaled_value(), 0);

        mon.stop();
    }

    #[test]
    fn deleted_shared_event_signals_unawaited_and_retains_in_flight_signaled_events() {
        #[derive(Clone)]
        struct FakeEvent(Arc<std::sync::atomic::AtomicU64>);
        impl SignalableEvent for FakeEvent {
            fn signaled_value(&self) -> u64 {
                self.0.load(std::sync::atomic::Ordering::Acquire)
            }
            fn set_signaled_value(&self, v: u64) {
                self.0.store(v, std::sync::atomic::Ordering::Release);
            }
        }
        let mk = |v| FakeEvent(Arc::new(std::sync::atomic::AtomicU64::new(v)));
        let mut deleted = Vec::new();

        // 1) No in-flight CBs: OBJ_DEL does not mutate or retain.
        let ev_idle = mk(0);
        assert!(!handle_deleted_event(ev_idle.clone(), false, false, &mut deleted));
        assert_eq!(ev_idle.signaled_value(), 0);
        assert!(deleted.is_empty());

        // 2) In-flight CB waiting on ev, NO in-flight CB will signal ev: force-signals immediately!
        let ev_orphan = mk(3);
        assert!(handle_deleted_event(ev_orphan.clone(), true, false, &mut deleted));
        assert_eq!(ev_orphan.signaled_value(), u64::MAX);
        assert!(deleted.is_empty());

        // 3) In-flight CB will signal ev: stays unmutated during normal execution, retained for drop.
        let ev_signaled = mk(5);
        assert!(!handle_deleted_event(ev_signaled.clone(), true, true, &mut deleted));
        assert_eq!(ev_signaled.signaled_value(), 5);
        assert_eq!(deleted.len(), 1);

        // On client disconnect (State::drop), force_signal_deleted_events unblocks waiters immediately.
        force_signal_deleted_events(&mut deleted);
        assert_eq!(ev_signaled.signaled_value(), u64::MAX);
        assert!(deleted.is_empty());
    }

    #[test]
    fn shared_vram_held_index_survives_parent_deletes_until_identity_view_drops() {
        struct TrackedIndex(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for TrackedIndex {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut shared_vram: HashMap<u64, (u32, Option<Arc<TrackedIndex>>)> = HashMap::new();
        let mut proxy_keys: IdMap<u64> = IdMap::default();
        let mut idx: IdMap<Arc<TrackedIndex>> = IdMap::default();

        // id1 creates VRAM proxy for key 77 with HeldIndex.
        idx.insert(1, Arc::new(TrackedIndex(dropped.clone())));
        shared_vram_attach(&mut shared_vram, &mut proxy_keys, &mut idx, 1, 77, 100u32);
        // id2 reuses shared_vram[77] -> MUST receive cloned Arc<TrackedIndex> in idx[2].
        shared_vram_attach(&mut shared_vram, &mut proxy_keys, &mut idx, 2, 77, 100u32);
        assert!(idx.contains_key(&2));
        // id3 is an identity TEX_VIEW of id2 -> inherits cloned Arc from idx[2].
        let view_held = idx.get(&2).cloned().expect("id2 must hold refcounted index for identity views");
        idx.insert(3, view_held);

        // Delete id1 and id2 (all direct proxies of key 77).
        idx.remove(&1);
        let k1 = proxy_keys.remove(&1).unwrap();
        shared_vram_detach(&mut shared_vram, &proxy_keys, k1);
        assert!(shared_vram.contains_key(&77));
        assert!(!dropped.load(std::sync::atomic::Ordering::Acquire));

        idx.remove(&2);
        let k2 = proxy_keys.remove(&2).unwrap();
        shared_vram_detach(&mut shared_vram, &proxy_keys, k2);
        assert!(!shared_vram.contains_key(&77));
        // Descriptor slot MUST remain alive while identity TEX_VIEW id3 is still live!
        assert!(
            !dropped.load(std::sync::atomic::Ordering::Acquire),
            "HeldIndex must not drop while identity TEX_VIEW id3 is still alive"
        );

        // Deleting id3 finally releases the descriptor slot.
        idx.remove(&3);
        assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn wire_dos_loops_reject_truncated_giant_counts_immediately() {
        // 1) stage_input_desc with nl = u32::MAX on a 24-byte header must fail immediately.
        let mut w = Wr::default();
        w.u32(1).u32(0).u32(0).u32(u32::MAX).u32(0).u32(0);
        assert!(stage_input_desc(&mut Rd::new(&w.0)).is_err());

        // Also overflow check: nl = u32::MAX, na = u32::MAX.
        let mut w2 = Wr::default();
        w2.u32(1).u32(0).u32(0).u32(u32::MAX).u32(u32::MAX).u32(0);
        assert!(stage_input_desc(&mut Rd::new(&w2.0)).is_err());

        // 2) FUNC_NEW constant count check rejects u32::MAX on short buffer.
        assert!(check_func_new_const_count(u32::MAX, 32).is_err());
        assert!(check_func_new_const_count(2, 31).is_err());
        assert!(check_func_new_const_count(2, 32).is_ok());

        // 3) BufferSyncTracker::record_command(C_TOUCH) with n = u32::MAX on 16-byte payload.
        let mut touch_dos = Wr::default();
        touch_dos.u32(u32::MAX).u32(0).u64(0x999);
        let tracker = BufferSyncTracker::default();
        let mut access = CbBufferAccess::default();
        tracker.record_command(&mut access, C_TOUCH, &touch_dos.0);
        assert!(access.reads.contains(&0x999));
        assert!(access.writes.contains(&0x999));

        // 4) for_each_cmd_resource_id(C_TOUCH) extracts real IDs and bounds truncated giant counts.
        let mut seen = Vec::new();
        let cmds: Vec<(u32, &[u8])> = vec![(C_TOUCH, &touch_dos.0)];
        State::for_each_cmd_resource_id(&cmds, |id| {
            if id != 0 {
                seen.push(id);
            }
        });
        assert_eq!(seen, vec![0x999]);
    }

    #[cfg(unix)]
    #[test]
    fn buf_new_fd_bounds_rejects_undersized_and_non_regular_fds() {
        use std::os::unix::io::AsRawFd;
        let path = std::env::temp_dir().join(format!("mtlvk-buf-bounds-{}.bin", std::process::id()));
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.set_len(4096).unwrap();
        let fd = f.as_raw_fd();

        assert!(validate_buf_fd_bounds(fd, 0, 4096).is_ok());
        assert!(validate_buf_fd_bounds(fd, 1024, 3072).is_ok());
        assert!(validate_buf_fd_bounds(fd, 0, 0).is_ok());
        assert!(validate_buf_fd_bounds(fd, 0, 4097).is_err());
        assert!(validate_buf_fd_bounds(fd, 4096, 1).is_err());
        // length == 0 at EOF would mmap length.max(1) past EOF -> SIGBUS; must be rejected.
        assert!(validate_buf_fd_bounds(fd, 4096, 0).is_err());
        assert!(validate_buf_fd_bounds(fd, u64::MAX, 1).is_err());
        drop(f);
        let _ = std::fs::remove_file(&path);

        // 0-byte regular file with length == 0 must also be rejected for mmap safety.
        let empty_path = std::env::temp_dir().join(format!("mtlvk-buf-empty-{}.bin", std::process::id()));
        let empty_f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&empty_path)
            .unwrap();
        assert!(validate_buf_fd_bounds(empty_f.as_raw_fd(), 0, 0).is_err());
        drop(empty_f);
        let _ = std::fs::remove_file(&empty_path);

        // Non-regular file (/dev/null) must be rejected before mmap.
        let devnull = std::fs::File::open("/dev/null").unwrap();
        assert!(validate_buf_fd_bounds(devnull.as_raw_fd(), 0, 0).is_err());
    }

    #[test]
    fn wait_cb_conservative_exposed_buf_does_not_block_buf_write_while_direct_and_non_wait_do() {
        let mut counts: IdMap<InFlightBufCount> = IdMap::default();
        let empty: [u64; 0] = [];
        let exposed = [10u64, 20u64];

        // 1) Queue Q1 commits CB1 with unsignaled C_WAIT that directly uses buf 10, while buf 20
        //    is only pulled in conservatively via `sync.exposed`.
        let (blk_cb1, wexp_cb1) = classify_cb_tracked_bufs(true, true, &[10u64], &empty, &exposed, &empty, &empty);
        assert_eq!(blk_cb1, vec![10u64]);
        assert_eq!(wexp_cb1, vec![20u64]);
        inc_in_flight_bufs(&mut counts, &blk_cb1, &wexp_cb1);

        // Direct reference on C_WAIT CB (buf 10) MUST block BUF_WRITE; conservative-only exposed
        // reference on C_WAIT CB (buf 20) MUST NOT block BUF_WRITE (prevents cross-queue SharedEvent
        // deadlock when Q2's signaling CB2 sends BUF_WRITE(20) ahead of CB_COMMIT(CB2)), while
        // still marking buf 20 non-idle for `pre_snapshot` diff elision.
        assert!(buf_has_blocking_in_flight(&counts, 10));
        assert!(buf_has_any_in_flight(&counts, 10));
        assert!(!buf_has_blocking_in_flight(&counts, 20));
        assert!(buf_has_any_in_flight(&counts, 20));

        // 2) A normal non-wait CB2 referencing buf 20 via `sync.exposed` MUST still block BUF_WRITE.
        let (blk_cb2, wexp_cb2) = classify_cb_tracked_bufs(true, false, &empty, &empty, &[20u64], &empty, &empty);
        assert_eq!(blk_cb2, vec![20u64]);
        assert!(wexp_cb2.is_empty());
        inc_in_flight_bufs(&mut counts, &blk_cb2, &wexp_cb2);
        assert!(buf_has_blocking_in_flight(&counts, 20));
        assert!(buf_has_any_in_flight(&counts, 20));

        // 3) Completing CB2 drops buf 20 back to non-blocking wait_exposed only; completing CB1 empties map.
        dec_in_flight_bufs(&mut counts, &blk_cb2, &wexp_cb2);
        assert!(!buf_has_blocking_in_flight(&counts, 20));
        assert!(buf_has_any_in_flight(&counts, 20));
        dec_in_flight_bufs(&mut counts, &blk_cb1, &wexp_cb1);
        assert!(counts.is_empty());
    }

    #[test]
    fn quad_fast_subpass_elision_and_helper_epoch_guards() {
        // 1) OpaqueWithHole (has_hole_dst=true) MUST NOT elide a non-empty pending_clear.
        assert!(!cpu_broker_clear_ok(true, true, true, false, false));
        assert!(!cpu_broker_clear_ok(true, true, true, false, true));
        assert!(cpu_broker_clear_ok(true, true, false, false, false));
        assert!(cpu_broker_clear_ok(false, false, true, false, false));

        // 2) strip_first MUST be false when SCOPED_RENDER_AREA=0 on Clear/DontCare passes,
        //    and true when SCOPED_RENDER_AREA=1 or LoadAction::Load.
        assert!(!should_strip_first(false, true, false, LoadAction::Clear));
        assert!(!should_strip_first(false, true, false, LoadAction::DontCare));
        assert!(should_strip_first(false, true, false, LoadAction::Load));
        assert!(should_strip_first(false, true, true, LoadAction::Clear));
        assert!(!should_strip_first(true, true, true, LoadAction::Clear));

        // 3) elided_between MUST reject any intervening pass reading Pass 0's target_root
        //    even when hoisted_written_roots is empty.
        let empty_hoisted = IdSet::default();
        let mut reads_target = IdSet::default();
        reads_target.insert(42);
        assert!(!subpass_elide_between_safe(42, &empty_hoisted, &reads_target));
        let mut reads_other = IdSet::default();
        reads_other.insert(99);
        assert!(subpass_elide_between_safe(42, &empty_hoisted, &reads_other));
        let mut hoisted = IdSet::default();
        hoisted.insert(99);
        assert!(!subpass_elide_between_safe(42, &hoisted, &reads_other));

        // 4) pending_helper_wait_epoch does NOT mutate queue_epochs on check (failed CB rollback safety).
        let mut queue_epochs = IdMap::default();
        assert_eq!(pending_helper_wait_epoch(&queue_epochs, 7, 3), Some(3));
        assert_eq!(queue_epochs.get(&7), None);
        assert_eq!(pending_helper_wait_epoch(&queue_epochs, 7, 3), Some(3));
        queue_epochs.insert(7, 3);
        assert_eq!(pending_helper_wait_epoch(&queue_epochs, 7, 3), None);

        // 5) tex_bytes uses saturating arithmetic and accounts for >4 bpp formats without overflow.
        let mut d = TextureDescriptor::new(TextureType::Type2D, PixelFormat::RGBA32Float, 16, 16);
        assert_eq!(tex_bytes(&d), 16 * 16 * 16);
        d.width = u32::MAX;
        d.height = u32::MAX;
        assert_eq!(tex_bytes(&d), u64::MAX);
    }

    #[test]
    fn unified_cb_retirement_handles_out_of_order_multi_queue_completion_and_deferred_tex_pool() {
        let tracker = CbRetirementState::new();
        assert_eq!(tracker.safe_retired_seq(), 0);
        assert!(tracker.is_seq_retired(0));

        // Queue 1 submits slow CB seq=1; Queue 2 submits fast CB seq=2; Queue 3 submits CB seq=3.
        let s1 = tracker.begin_cb();
        let s2 = tracker.begin_cb();
        let s3 = tracker.begin_cb();
        assert_eq!((s1, s2, s3), (1, 2, 3));
        assert!(!tracker.is_seq_retired(s1));
        assert!(!tracker.is_seq_retired(s2));

        // Fast CB seq=2 finishes BEFORE slow CB seq=1: safe_retired_seq MUST stay 0 so seq=1 is
        // never prematurely retired!
        tracker.finish_cb(s2);
        assert_eq!(tracker.safe_retired_seq(), 0);
        assert!(!tracker.is_seq_retired(s1));

        // Once slow CB seq=1 finishes, both seq=1 and already-finished seq=2 retire together
        // (minimum active is now seq=3, so safe_retired_seq advances to 2).
        tracker.finish_cb(s1);
        assert_eq!(tracker.safe_retired_seq(), 2);
        assert!(tracker.is_seq_retired(s1));
        assert!(tracker.is_seq_retired(s2));
        assert!(!tracker.is_seq_retired(s3));

        // Finishing seq=3 retires everything up through 3.
        tracker.finish_cb(s3);
        assert_eq!(tracker.safe_retired_seq(), 3);
        assert!(tracker.is_seq_retired(s3));

        // When a Vulkan device is available, verify deferred TexShared retirement under an active
        // pipelined CB parks only after retirement and preserves HeldIndex across the in-flight window.
        let Ok((device, _)) = crate::open_device() else { return };
        let mut s = State::new(device.clone(), Arc::new(|_, _, _| {})).unwrap();
        let make_shared_tex = |id: u64| {
            let mut td = Wr::default();
            td.u64(id)
                .u32(2) // Type2D
                .u32(80) // BGRA8Unorm
                .u64(64)
                .u64(64)
                .u64(1)
                .u32(1)
                .u32(1)
                .u64(1)
                .u64(0x00) // StorageMode::Shared
                .u64(5) // ShaderRead | RenderTarget
                .u32(0x05040302)
                .u32(1);
            td
        };
        assert_eq!(&s.handle(TEX_NEW, &make_shared_tex(501).0, None).unwrap()[..4], &[0; 4]);
        assert_eq!(&s.handle(TEX_NEW, &make_shared_tex(502).0, None).unwrap()[..4], &[0; 4]);

        // Simulate in-flight CB seq=1 touching texture 501 (not 502).
        let inflight = s.cb_retirement.begin_cb();
        s.tex_last_cb_seq.insert(501, inflight);
        // Surface 502 is idle even while CB seq=1 is in flight (M3.2 per-surface broker check!).
        assert!(!s.is_surface_pair_idle_for_cpu_broker(501, 502));
        assert!(s.is_surface_pair_idle_for_cpu_broker(502, 502));

        // Deleting 501 while seq=1 is active defers retirement instead of parking immediately or destroying.
        let mut del = Wr::default();
        del.u64(501);
        assert!(s.handle(OBJ_DEL, &del.0, None).is_none());
        assert_eq!(s.tex_pool_count, 0);
        assert_eq!(s.pending_tex_retirements.len(), 1);
        assert!(s.pending_tex_retirements[0].index.is_some(), "HeldIndex must remain alive until CB retires");

        // Completing CB seq=1 and allocating a matching Shared texture reaps 501 into tex_pool and hits!
        s.cb_retirement.finish_cb(inflight);
        assert_eq!(&s.handle(TEX_NEW, &make_shared_tex(503).0, None).unwrap()[..4], &[0; 4]);
        assert!(s.pending_tex_retirements.is_empty());
        assert_eq!(s.pending_tex_retirement_bytes, 0);
        assert_eq!(s.tex_pool_hits, 1);
        assert_eq!(s.tex_pool_parks, 1);

        // B9: Unbound/bindless CB in flight MUST block immediate TexShared recycling even for
        // textures NOT explicitly stamped in `tex_last_cb_seq` (prevents darwinkit#32 use-after-recycle).
        let unbound_seq = s.cb_retirement.begin_cb();
        s.last_unbound_cb_seq = unbound_seq;
        assert!(!s.is_tex_gpu_idle(502), "in-flight unbound CB must mark unlisted textures busy");
        assert!(!s.is_surface_pair_idle_for_cpu_broker(502, 503));
        let mut del502 = Wr::default();
        del502.u64(502);
        assert!(s.handle(OBJ_DEL, &del502.0, None).is_none());
        assert_eq!(s.pending_tex_retirements.len(), 1, "unlisted texture must defer while unbound CB is active");
        assert!(s.pending_tex_retirement_bytes > 0);
        s.cb_retirement.finish_cb(unbound_seq);
        assert!(s.is_tex_gpu_idle(502));
        s.reap_retired_textures();
        assert!(s.pending_tex_retirements.is_empty());
        assert_eq!(s.pending_tex_retirement_bytes, 0);

        // M2: Byte cap prevents unbounded growth of `pending_tex_retirements`.
        let cap_seq = s.cb_retirement.begin_cb();
        s.last_unbound_cb_seq = cap_seq;
        s.pending_tex_retirement_bytes = MAX_PENDING_TEX_RETIREMENT_BYTES;
        assert_eq!(&s.handle(TEX_NEW, &make_shared_tex(504).0, None).unwrap()[..4], &[0; 4]);
        let mut del504 = Wr::default();
        del504.u64(504);
        assert!(s.handle(OBJ_DEL, &del504.0, None).is_none());
        assert!(
            s.pending_tex_retirements.is_empty(),
            "byte cap must prevent deferring beyond MAX_PENDING_TEX_RETIREMENT_BYTES"
        );
        s.cb_retirement.finish_cb(cap_seq);
        s.pending_tex_retirement_bytes = 0;

        // B9: Buffer-backed texture alias (`sync.textures_backed_by`) is stamped when buffer is referenced.
        s.sync.on_tex_new_buf(505, 900, true);
        let backed = s.sync.textures_backed_by(900);
        assert!(backed.contains(&505));
    }

    #[test]
    fn lib_new_func_new_cps_new_and_dispatch_execute_mtlb_dksv_on_vulkan() {
        let Ok((device, _)) = crate::open_device() else { return };
        let mut s = State::new(device, Arc::new(|_, _, _| {})).unwrap();
        let words_to_bytes = |w: &[u32]| -> Vec<u8> {
            let mut b = Vec::with_capacity(w.len() * 4);
            for &word in w {
                b.extend_from_slice(&word.to_le_bytes());
            }
            b
        };
        // Real vertex SPIR-V 1.3 shader writing gl_Position = vec4(0, 0, 0, 1).
        let vert_spv: Vec<u8> = {
            let mut w: Vec<u32> = vec![
                crate::spirv_cache::SPIRV_MAGIC_U32,
                0x0001_0300,
                0,
                20,
                0,
            ];
            let mut inst = |op: u16, ops: &[u32]| {
                w.push((((1 + ops.len()) as u32) << 16) | u32::from(op));
                w.extend_from_slice(ops);
            };
            inst(17, &[1]); // OpCapability Shader
            inst(14, &[0, 1]); // OpMemoryModel Logical GLSL450
            inst(
                15,
                &[
                    0,
                    14,
                    u32::from_le_bytes(*b"dk_v"),
                    u32::from_le_bytes(*b"ert\0"),
                    8,
                ],
            ); // OpEntryPoint Vertex %14 "dk_vert" %8
            inst(71, &[5, 2]); // OpDecorate %5 Block
            inst(72, &[5, 0, 11, 0]); // OpMemberDecorate %5 0 BuiltIn Position
            inst(19, &[1]); // %1 = void
            inst(33, &[2, 1]); // %2 = fn()->void
            inst(22, &[3, 32]); // %3 = f32
            inst(23, &[4, 3, 4]); // %4 = vec4<f32>
            inst(30, &[5, 4]); // %5 = struct { vec4 }
            inst(32, &[6, 3, 5]); // %6 = *Output %5
            inst(32, &[7, 3, 4]); // %7 = *Output %4
            inst(59, &[6, 8, 3]); // %8 = OpVariable %6 Output
            inst(21, &[9, 32, 0]); // %9 = u32
            inst(43, &[9, 10, 0]); // %10 = 0u
            inst(43, &[3, 11, 0.0f32.to_bits()]); // %11 = 0.0
            inst(43, &[3, 12, 1.0f32.to_bits()]); // %12 = 1.0
            inst(44, &[4, 13, 11, 11, 11, 12]); // %13 = vec4(0,0,0,1)
            inst(54, &[1, 14, 0, 2]); // OpFunction %14
            inst(248, &[15]); // OpLabel %15
            inst(65, &[7, 16, 8, 10]); // %16 = OpAccessChain %7 %8 %10
            inst(62, &[16, 13]); // OpStore %16 %13
            inst(253, &[]); // OpReturn
            inst(56, &[]); // OpFunctionEnd
            words_to_bytes(&w)
        };
        // Real fragment SPIR-V 1.3 shader writing Location 0 = vec4(1, 0, 0, 1).
        let frag_spv: Vec<u8> = {
            let mut w: Vec<u32> = vec![
                crate::spirv_cache::SPIRV_MAGIC_U32,
                0x0001_0300,
                0,
                16,
                0,
            ];
            let mut inst = |op: u16, ops: &[u32]| {
                w.push((((1 + ops.len()) as u32) << 16) | u32::from(op));
                w.extend_from_slice(ops);
            };
            inst(17, &[1]); // OpCapability Shader
            inst(14, &[0, 1]); // OpMemoryModel Logical GLSL450
            inst(
                15,
                &[
                    4,
                    10,
                    u32::from_le_bytes(*b"dk_f"),
                    u32::from_le_bytes(*b"rag\0"),
                    6,
                ],
            ); // OpEntryPoint Fragment %10 "dk_frag" %6
            inst(16, &[10, 7]); // OpExecutionMode %10 OriginUpperLeft
            inst(71, &[6, 30, 0]); // OpDecorate %6 Location 0
            inst(19, &[1]); // %1 = void
            inst(33, &[2, 1]); // %2 = fn()->void
            inst(22, &[3, 32]); // %3 = f32
            inst(23, &[4, 3, 4]); // %4 = vec4<f32>
            inst(32, &[5, 3, 4]); // %5 = *Output %4
            inst(59, &[5, 6, 3]); // %6 = OpVariable %5 Output
            inst(43, &[3, 7, 0.0f32.to_bits()]); // %7 = 0.0
            inst(43, &[3, 8, 1.0f32.to_bits()]); // %8 = 1.0
            inst(44, &[4, 9, 8, 7, 7, 8]); // %9 = vec4(1,0,0,1)
            inst(54, &[1, 10, 0, 2]); // OpFunction %10
            inst(248, &[11]); // OpLabel %11
            inst(62, &[6, 9]); // OpStore %6 %9
            inst(253, &[]); // OpReturn
            inst(56, &[]); // OpFunctionEnd
            words_to_bytes(&w)
        };
        // Real compute SPIR-V shader that writes `0x1357_2468u` into set 0 binding 0 storage buffer.
        let writer_spv: Vec<u8> = {
            let mut w: Vec<u32> = vec![
                crate::spirv_cache::SPIRV_MAGIC_U32,
                0x0001_0300, // SPIR-V 1.3
                0,
                16, // Bound
                0,
            ];
            let mut inst = |op: u16, ops: &[u32]| {
                w.push((((1 + ops.len()) as u32) << 16) | u32::from(op));
                w.extend_from_slice(ops);
            };
            inst(17, &[1]); // OpCapability Shader
            inst(14, &[0, 1]); // OpMemoryModel Logical GLSL450
            inst(15, &[5, 10, u32::from_le_bytes(*b"main"), 0]); // OpEntryPoint GLCompute %10 "main"
            inst(16, &[10, 17, 1, 1, 1]); // LocalSize 1 1 1
            inst(71, &[4, 2]); // OpDecorate %4 Block
            inst(72, &[4, 0, 35, 0]); // OpMemberDecorate %4 0 Offset 0
            inst(71, &[7, 34, 0]); // DescriptorSet 0
            inst(71, &[7, 33, 0]); // Binding 0
            inst(19, &[1]); // %1 = void
            inst(33, &[2, 1]); // %2 = fn()->void
            inst(21, &[3, 32, 0]); // %3 = u32
            inst(30, &[4, 3]); // %4 = struct { u32 }
            inst(32, &[5, 12, 4]); // %5 = *StorageBuffer %4
            inst(32, &[6, 12, 3]); // %6 = *StorageBuffer %3
            inst(59, &[5, 7, 12]); // %7 = OpVariable %5 StorageBuffer
            inst(43, &[3, 8, 0]); // %8 = 0u
            inst(43, &[3, 9, 0x1357_2468]); // %9 = 0x1357_2468u
            inst(54, &[1, 10, 0, 2]); // OpFunction %10
            inst(248, &[11]); // OpLabel %11
            inst(65, &[6, 12, 7, 8]); // %12 = OpAccessChain %6 %7 %8
            inst(62, &[12, 9]); // OpStore %12 %9
            inst(253, &[]); // OpReturn
            inst(56, &[]); // OpFunctionEnd
            words_to_bytes(&w)
        };
        let mtlb = crate::spirv_cache::build_mtlb_with_dksv(&[
            ("dk_vert", crate::spirv_cache::DksvStage::Vertex, &vert_spv),
            ("dk_frag", crate::spirv_cache::DksvStage::Fragment, &frag_spv),
            ("main", crate::spirv_cache::DksvStage::Compute, &writer_spv),
        ])
        .unwrap();

        let mut lib_req = Wr::default();
        lib_req.u64(700).u64(mtlb.len() as u64).bytes(&mtlb);
        let rep = s.handle(LIB_NEW, &lib_req.0, None).expect("LIB_NEW reply");
        let mut r = Rd::new(&rep);
        assert_eq!(r.i32(), 0, "LIB_NEW must accept MTLB+DKSV directly");
        assert_eq!(r.u32(), 3);

        // FUNC_NEW rejects named-only specialization constants instead of silently ignoring them.
        let mut bad_fn = Wr::default();
        bad_fn
            .u64(709)
            .u64(700)
            .u32(4)
            .u32(1)
            .bytes(b"main")
            .u32(u32::MAX)
            .u32(3)
            .u32(4)
            .u32(3)
            .bytes(b"foo")
            .u32(1);
        let bad_rep = s.handle(FUNC_NEW, &bad_fn.0, None).unwrap();
        assert_ne!(Rd::new(&bad_rep).i32(), 0, "named-only spec constant must fail explicitly");

        // FUNC_NEW retrieves `main`, `dk_vert`, and `dk_frag` directly from Obj::DksvLib.
        let mut fn_req = Wr::default();
        fn_req.u64(701).u64(700).u32(4).u32(0).bytes(b"main");
        let frep = s.handle(FUNC_NEW, &fn_req.0, None).expect("FUNC_NEW reply");
        let mut fr = Rd::new(&frep);
        assert_eq!(fr.i32(), 0);
        assert_eq!(fr.u32(), 3); // MTLFunctionTypeKernel

        let mut vfn_req = Wr::default();
        vfn_req.u64(710).u64(700).u32(7).u32(0).bytes(b"dk_vert");
        assert_eq!(Rd::new(&s.handle(FUNC_NEW, &vfn_req.0, None).unwrap()).i32(), 0);
        let mut ffn_req = Wr::default();
        ffn_req.u64(711).u64(700).u32(7).u32(0).bytes(b"dk_frag");
        assert_eq!(Rd::new(&s.handle(FUNC_NEW, &ffn_req.0, None).unwrap()).i32(), 0);

        // RPS_NEW builds a REAL Vulkan 1.3 dynamic-rendering VkPipeline (not RpsFailed / null)!
        let mut rps_req = Wr::default();
        rps_req.u64(712).u64(710).u64(711).u32(80); // BGRA8Unorm
        let rrep = s.handle(RPS_NEW, &rps_req.0, None).expect("RPS_NEW reply");
        assert_eq!(Rd::new(&rrep).i32(), 0);
        match s.objs.get(&712) {
            Some(Obj::DksvRps(rps)) => {
                assert!(rps.pipeline != ash::vk::Pipeline::null(), "must create real graphics VkPipeline");
            }
            _ => panic!("expected Obj::DksvRps with real VkPipeline"),
        }
        let mut del_rps = Wr::default();
        del_rps.u64(712);
        assert!(s.handle(OBJ_DEL, &del_rps.0, None).is_none());

        // CPS_NEW builds a REAL Vulkan compute VkPipeline (not PsoFailed / null)!
        let mut cps_req = Wr::default();
        cps_req.u64(702).u64(701).u32(64).u32(0);
        let crep = s.handle(CPS_NEW, &cps_req.0, None).expect("CPS_NEW reply");
        assert_eq!(Rd::new(&crep).i32(), 0);
        match s.objs.get(&702) {
            Some(Obj::DksvPso(pso)) => {
                assert!(pso.pipeline != ash::vk::Pipeline::null(), "must create real VkPipeline");
            }
            _ => panic!("expected Obj::DksvPso with real VkPipeline"),
        }

        // Allocate output buffer + queue and execute a REAL GPU dispatch via CB_COMMIT!
        let mut b_req = Wr::default();
        b_req.u64(703).u64(64).u64(0).u64(0).u32(0).u32(0);
        assert_eq!(Rd::new(&s.handle(BUF_NEW, &b_req.0, None).unwrap()).i32(), 0);
        let mut q_req = Wr::default();
        q_req.u64(704);
        assert!(s.handle(QUEUE_NEW, &q_req.0, None).is_none());

        let mut cmds = Wr::default();
        cmds.u32(C_CS_BEGIN).u32(4).u32(0);
        cmds.u32(C_CS_PIPELINE).u32(8).u64(702);
        cmds.u32(C_CS_BUFFER).u32(20).u64(703).u64(0).u32(0);
        cmds.u32(C_CS_DISPATCH)
            .u32(56)
            .u32(1)
            .u32(0)
            .u64(1)
            .u64(1)
            .u64(1)
            .u64(1)
            .u64(1)
            .u64(1);
        cmds.u32(C_CS_END).u32(0);

        let mut cb_req = Wr::default();
        cb_req.u64(704).u64(705).u32(5).u32(0).bytes(&cmds.0);
        assert!(s.handle(CB_COMMIT, &cb_req.0, None).is_none());

        // Read back buffer 703 and verify the DKSV Vulkan compute shader actually wrote 0x1357_2468!
        let out_buf = s.buf(703).unwrap();
        let out_ptr = out_buf.contents().expect("host-visible output buffer");
        let got_word = unsafe { u32::from_le_bytes(*(out_ptr.as_ptr() as *const [u8; 4])) };
        assert_eq!(
            got_word, 0x1357_2468,
            "DKSV Vulkan compute pipeline must execute and write real GPU output"
        );

        // Clean OBJ_DEL destroys VkPipeline / VkPipelineLayout / VkDescriptorSetLayout / VkShaderModule.
        let mut del = Wr::default();
        del.u64(702);
        assert!(s.handle(OBJ_DEL, &del.0, None).is_none());
        assert!(!s.objs.contains_key(&702));
    }
}
