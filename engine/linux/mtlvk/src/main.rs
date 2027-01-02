//! mtlvk: the native Linux half of x86Sim's Metal stand-in for the iOS simulator.
//!
//! metalhostd (a Darling process running Apple's MTLSimImplementation over our MTLDevice classes) connects
//! here over a Unix socket and forwards Metal objects and command buffers in the VKMTL protocol
//! (host/metalhostd/vkmtl_proto.h). mtlvk executes them on Vulkan through metal2vulkan-runtime. Buffer memory is
//! shared without copying: metalhostd passes the memfd behind each MTLBuffer (Darling syscall 599) and
//! mtlvk maps it and imports the pages into Vulkan (VK_EXT_external_memory_host).
//!
//! Usage: mtlvk [socket path]      (default: var/run/mtlvk.sock, relative to the repo root)
//!        mtlvk selftest           (memfd import, clear, blits on this GPU; no Darling needed)
//!        mtlvk selftest-compute [metallib]  (stage 4: kernels of tests/metal/shaders/probe.metallib)
//!        mtlvk --list-gpus   (every Vulkan device as JSON: name, type, driver, the id MTLVK_DEVICE_ID takes; gpus.rs)

mod bufstate;
mod conn;
mod diag;
#[cfg(target_os = "linux")]
mod dmabuf;
mod foz_cache;
mod gpus;
mod hang;
mod keepalive;
mod memstat;
mod metal3;
mod proto;
mod spirv_cache;
mod udmabuf;
mod video_encode;
#[cfg(windows)]
mod win_host;
#[cfg(unix)]
mod wsl_bridge;

use metal2vulkan_runtime::Device;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;

pub const DEFAULT_SOCKET: &str = "var/run/mtlvk.sock";

#[cfg(unix)]
extern "C" fn on_usr1(_: libc::c_int) {
    conn::STATS_REQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(unix)]
extern "C" fn on_term(_: libc::c_int) {
    SHUTDOWN.store(true, std::sync::atomic::Ordering::Release);
}

/// The tests' device: [`open_device_with`] with diagnostics off (`MtlvkDiagMode::None`).
#[cfg(test)]
pub fn open_device() -> Result<(Device, gpus::Gpu), String> {
    open_device_with(diag::MtlvkDiagMode::None)
}

/// The device mtlvk serves every phone on, among the Vulkan devices above metal2vulkan-runtime's floor:
/// MTLVK_DEVICE_ID's (a GPU's "<deviceUUID>,<vendor>:<device>", or "cpu" for lavapipe; gpus.rs), else MTLVK_DEVICE=<n>'s
/// (the n-th, in the loader's order), else a discrete GPU, an integrated one, the first, a CPU device last.
///
/// Dropped with the new runtime (metal2vulkan-runtime 0.2, upstream's rewrite): the old runtime's x86Sim RAM 2 options.
/// - Ray tracing withheld: the new runtime enables only the floor's extensions and those the consumer names
///   (`DeviceOptions::extensions`); it never asks for VK_KHR_acceleration_structure / ray_query, so NVIDIA's
///   libnvidia-rtcore stays out without a knob (MTLVK_RAYTRACING is gone).
/// - METAL2VULKAN_QUEUES=8: the new runtime takes one VkQueue for its work and a second for presenting, not the
///   family's 16.
/// - The in-memory memo (MTLVK_MEMO_MB): the new runtime keeps the last 1,024 compiled contents by its own rule, and
///   its lowerings on disk in `pipeline_cache_dir` (MTLVK_PIPELINE_CACHE, default $XDG_CACHE_HOME/metal2vulkan-rt;
///   MTLVK_PIPELINE_CACHE_MB caps the lowerings, default the runtime's 128).
fn disable_timestamps_for(gpu_kind: &str, env_val: Option<&str>) -> bool {
    match env_val {
        Some("0") => true,
        Some("1") => false,
        _ => gpu_kind == "cpu",
    }
}

fn texture_pool_bytes_for(env_val: Option<&str>) -> u64 {
    env_val.and_then(|v| v.parse::<u64>().ok()).unwrap_or(128).saturating_mul(1 << 20)
}

fn group_run_nanos_for(_gpu_kind: &str, env_val: Option<&str>) -> u64 {
    env_val
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1_000_000)
}

fn prefer_general_layout_for(gpu_kind: &str, env_val: Option<&str>) -> bool {
    match env_val {
        Some("1") => true,
        Some("0") => false,
        _ => gpu_kind == "cpu",
    }
}

/// Disables `VK_EXT_graphics_pipeline_library` on CPU Vulkan devices (Mesa Lavapipe) by default
/// unless `MTLVK_GPL=1`: Lavapipe GPL keeps 3 `VkPipeline` objects (front/back/linked) resident
/// per render content and skips cross-stage VS/FS LLVM optimization.
fn disable_pipeline_libraries_for(gpu_kind: &str, env_val: Option<&str>) -> bool {
    match env_val {
        Some("1") => false,
        Some("0") => true,
        _ => gpu_kind == "cpu",
    }
}

/// Enables time-based idle Vulkan memory eviction (250 ms, 32 MiB long cap) on CPU Vulkan devices
/// by default unless `MTLVK_COMPACT_IDLE=0`, avoiding 256 MiB / 1024-event host RAM hoarding.
fn compact_idle_memory_for(gpu_kind: &str, env_val: Option<&str>) -> bool {
    match env_val {
        Some("1") => true,
        Some("0") => false,
        _ => gpu_kind == "cpu",
    }
}

/// Compact idle-trim CPU utilization threshold on CPU Vulkan ICDs (25% of one core = 6.25% on a
/// 4-vCPU runner): strictly skips active Lavapipe rendering (~100%–350%) while reliably firing
/// `malloc_trim(0)` at idle Home (~6%–16%) to reclaim cold-boot LLVM compiler arenas.
fn idle_for_malloc_trim(is_cpu: bool, conns: usize, cpu_busy: f64) -> bool {
    !is_cpu || conns == 0 || cpu_busy < 0.25
}

/// Nice value applied to `llvmpipe-*` software-rasterizer worker threads on CPU devices so
/// unprivileged `darlingserver` and foreground app UI/XPC threads keep scheduling priority over
/// background tile shading (MTLVK_LLVMPIPE_NICE, default 5 on CPU devices; 0 disables).
fn llvmpipe_nice_for(gpu_kind: &str, env_val: Option<&str>) -> Option<i32> {
    match env_val {
        Some("0") => None,
        Some(v) => v.parse::<i32>().ok().filter(|&n| (1..=19).contains(&n)),
        None => (gpu_kind == "cpu").then_some(5),
    }
}

/// Default `LP_NUM_THREADS` cap for llvmpipe so software-rasterizer worker threads leave CPU
/// headroom for foreground app, compositor, and darlingserver IPC (3 vCPU -> 2, 4 vCPU -> 3,
/// >4 vCPU -> 4 to prevent 16-thread contention on high-core laptops).
/// Honors an explicit `LP_NUM_THREADS`; `MTLVK_LP_NUM_THREADS=0` disables auto-capping.
fn llvmpipe_threads_for(ncpus: usize, lp_env: Option<&str>, mtlvk_env: Option<&str>) -> Option<usize> {
    if lp_env.is_some() {
        return None;
    }
    match mtlvk_env {
        Some("0") => None,
        Some(v) => v.parse::<usize>().ok().filter(|&n| n >= 1),
        None => match ncpus {
            2..=4 => Some(ncpus - 1),
            n if n > 4 => Some(4),
            _ => None,
        },
    }
}

fn tune_llvmpipe_threads() {
    let ncpus = std::thread::available_parallelism().map(usize::from).unwrap_or(0);
    let lp_env = std::env::var("LP_NUM_THREADS").ok();
    let mtlvk_env = std::env::var("MTLVK_LP_NUM_THREADS").ok();
    if let Some(n) = llvmpipe_threads_for(ncpus, lp_env.as_deref(), mtlvk_env.as_deref()) {
        std::env::set_var("LP_NUM_THREADS", n.to_string());
    }
}

#[cfg(unix)]
fn renice_llvmpipe_workers(nice: i32, reniced: &mut std::collections::HashSet<libc::id_t>) -> usize {
    let mut updated = 0usize;
    let Ok(rd) = std::fs::read_dir("/proc/self/task") else { return 0 };
    let mut live = std::collections::HashSet::new();
    for entry in rd.flatten() {
        let Ok(tid) = entry.file_name().to_string_lossy().parse::<libc::id_t>() else { continue };
        live.insert(tid);
        if reniced.contains(&tid) {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else { continue };
        if comm.trim_end().starts_with("llvmpipe") {
            // SAFETY: raising a thread's own nice value (1..=19) requires no privileges.
            if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, nice) } == 0 {
                reniced.insert(tid);
                updated += 1;
            }
        }
    }
    reniced.retain(|tid| live.contains(tid));
    updated
}

#[cfg(windows)]
fn renice_llvmpipe_workers(_nice: i32, _seen: &mut std::collections::HashSet<u32>) -> usize {
    0
}

fn is_portable_windows_root(root: &std::path::Path) -> bool {
    let norm = root.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
    !norm.contains("\\program files") && !norm.contains("\\windows")
}

/// Resolves ordered candidate directories for `metal2vulkan-runtime`'s on-disk SPIR-V +
/// `VkPipelineCache`. On Windows, prefers `DARWINKIT_HOME\cache` and portable `<install_root>\cache`
/// ahead of `LOCALAPPDATA` so portable `D:\` installs write 0 bytes to `C:\` even with zero env vars.
/// On Linux/Unix, checks `XDG_CACHE_HOME`, `HOME/.cache`, and `X86SIM_SCRATCH` (headless CI fallback).
fn pipeline_cache_candidates(
    explicit: Option<std::ffi::OsString>,
    darwinkit_home: Option<std::ffi::OsString>,
    exe_path: Option<std::path::PathBuf>,
    xdg_cache: Option<std::ffi::OsString>,
    local_appdata: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
    scratch: Option<std::ffi::OsString>,
    is_windows: bool,
) -> Vec<std::path::PathBuf> {
    if let Some(e) = explicit.filter(|v| !v.is_empty()) {
        if e == "0" {
            return Vec::new();
        }
        return vec![std::path::PathBuf::from(e)];
    }
    let mut out = Vec::new();
    let mut push = |p: std::path::PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if is_windows {
        if let Some(h) = darwinkit_home.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(h).join("cache").join("metal2vulkan-rt"));
        }
        if let Some(exe) = exe_path {
            if let Some(bin_dir) = exe.parent() {
                if bin_dir
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("bin"))
                {
                    if let Some(root) = bin_dir.parent() {
                        if is_portable_windows_root(root) {
                            push(root.join("cache").join("metal2vulkan-rt"));
                        }
                    }
                }
            }
        }
        if let Some(x) = xdg_cache.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(x).join("metal2vulkan-rt"));
        }
        if let Some(l) = local_appdata.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(l).join("darwinkit").join("cache").join("metal2vulkan-rt"));
        }
        if let Some(u) = userprofile.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(u).join(".cache").join("metal2vulkan-rt"));
        }
    } else {
        if let Some(x) = xdg_cache.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(x).join("metal2vulkan-rt"));
        }
        if let Some(h) = home.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(h).join(".cache").join("metal2vulkan-rt"));
        }
        if let Some(s) = scratch.filter(|v| !v.is_empty()) {
            push(std::path::PathBuf::from(s).join("metal2vulkan-rt"));
        }
    }
    out
}

fn default_pipeline_cache_dir() -> Option<std::path::PathBuf> {
    let cands = pipeline_cache_candidates(
        std::env::var_os("MTLVK_PIPELINE_CACHE"),
        std::env::var_os("DARWINKIT_HOME"),
        gpus::canonical_current_exe(),
        std::env::var_os("XDG_CACHE_HOME"),
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        std::env::var_os("X86SIM_SCRATCH"),
        cfg!(windows),
    );
    for d in cands {
        if std::fs::create_dir_all(&d).is_ok() {
            return Some(d);
        }
    }
    None
}

fn open_device_with(diag_mode: diag::MtlvkDiagMode) -> Result<(Device, gpus::Gpu), String> {
    use metal2vulkan_runtime::{DeviceOptions, Instance};
    gpus::prepare_loader(false);
    let want = gpus::want();
    let probe = || -> Result<(Instance, Vec<metal2vulkan_runtime::PhysicalDevice>, Vec<gpus::Gpu>), String> {
        let instance = Instance::new(&[]).map_err(|e| format!("Vulkan instance: {e}"))?;
        let physical = instance.physical_devices().map_err(|e| format!("physical devices: {e}"))?;
        let all = gpus::describe(instance.raw().1, &physical);
        Ok((instance, physical, all))
    };
    let mut probed = probe();
    let has_usable = probed
        .as_ref()
        .is_ok_and(|(_, _, all)| gpus::pick(all, &want).is_some_and(|(_, note)| note.is_none()));
    if gpus::should_retry_with_lavapipe(&want, has_usable) && gpus::add_bundled_lavapipe_icd(false) {
        let why = match &probed {
            Err(e) => e.clone(),
            Ok(_) => format!("no usable system Vulkan device matches {want} above metal2vulkan-runtime's floor"),
        };
        eprintln!("mtlvk: {why}; falling back to bundled Lavapipe");
        drop(probed);
        probed = probe();
    }
    let (instance, mut physical, mut all) = probed?;
    for (p, g) in physical.iter().zip(&all) {
        if let Err(e) = p.check() {
            eprintln!("mtlvk: a Vulkan device below the runtime's floor: {} ({}): {e:?}", g.name, g.kind);
        }
    }
    let Some((pick, note)) = gpus::pick(&all, &want) else {
        return Err("no Vulkan device above metal2vulkan-runtime's floor".into());
    };
    if let Some(n) = note {
        eprintln!("mtlvk: {n}");
    }
    let gpu = all.swap_remove(pick);
    eprintln!("mtlvk: GPU {} ({}, {}, {}) id {} [asked: {want}]", gpu.name, gpu.kind, gpu.driver, gpu.pci(), gpu.uuid);
    let physical = physical.swap_remove(pick);
    if let Ok(c) = physical.check() {
        eprintln!("mtlvk: colour attachment reads ([[color(n)]]): {}", fetch_form(&c));
    }
    let vk_inst = instance.raw().1;
    let vk_phys = physical.raw();
    let is_cpu = gpu.kind == "cpu";
    let cpu_sku = foz_cache::CpuIsaSku::detect();
    let gpl_env = std::env::var("MTLVK_GPL").ok();
    let gpl_caps = foz_cache::GplCapabilities::probe(vk_inst, vk_phys, is_cpu, gpl_env.as_deref());

    // Gate optional capability probes (SubgroupCaps, Vulkan Video / VA-API / MF dlopen, DMA-BUF)
    // strictly on `diag_mode.is_verbose()` so `MTLVK_DIAG=none` pays ZERO startup probe overhead.
    if diag_mode.is_verbose() {
        let subgroup_caps = metal3::SubgroupCaps::query(vk_inst, vk_phys);
        let (vk_video_caps, video_backend) = video_encode::detect_best_backend(vk_inst, vk_phys);
        #[cfg(target_os = "linux")]
        let dmabuf_caps = dmabuf::DmaBufCapabilities::probe(vk_inst, vk_phys);
        diag_mode.emit_verbose("mtlvk_device_capabilities", || {
            #[cfg(target_os = "linux")]
            let dmabuf_json = format!(
                ",\"dmabuf_export\":{},\"dmabuf_modifiers\":{}",
                dmabuf_caps.can_export_dmabuf(),
                dmabuf_caps.bgra8_modifiers.len(),
            );
            #[cfg(not(target_os = "linux"))]
            let dmabuf_json = "";
            format!(
                "\"cpu_sku\":{},\"gpl_ext\":{},\"gpl_fast_link\":{},\"gpl_enable\":{},\"subgroup_size\":{},\"metal3_simd\":{},\"vk_video_h264\":{},\"video_backend\":{}{}",
                gpus::json_str(cpu_sku.as_str()),
                gpl_caps.has_gpl_ext,
                gpl_caps.fast_linking,
                gpl_caps.recommended_enable,
                subgroup_caps.subgroup_size,
                subgroup_caps.supports_metal3_simd(),
                vk_video_caps.has_hw_h264(),
                gpus::json_str(video_backend.name()),
                dmabuf_json,
            )
        });
    }

    let mut o = DeviceOptions::default();
    let dir = default_pipeline_cache_dir();
    let _spirv_cache = spirv_cache::init_global_spirv_cache(dir.as_deref());
    let foz_cap = std::env::var("MTLVK_PIPELINE_CACHE_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|mb| mb << 20)
        .unwrap_or(foz_cache::DEFAULT_MAX_CACHE_BYTES);
    let foz_key = foz_cache::FozCacheKey::new(gpu.uuid.clone(), cpu_sku);
    let foz_mgr = std::sync::Arc::new(foz_cache::FozCacheManager::new(
        dir.clone(),
        foz_key,
        foz_cap,
    ));
    // Ensure Mesa's on-disk Fossilize `.foz` shader cache is SKU-isolated (AVX2 vs AVX-512 vs ARM64)
    // and persisted beside MTLVK_PIPELINE_CACHE with a 512M cap.
    if let Some(ref d) = dir {
        eprintln!("mtlvk: pipeline cache {} (sku={}, diag={})", d.display(), cpu_sku.as_str(), diag_mode.as_str());
        foz_mgr.configure_mesa_foz_env(d, is_cpu);
    }
    o.pipeline_cache_dir = dir;
    o.pipeline_cache_cap = std::env::var("MTLVK_PIPELINE_CACHE_MB").ok().and_then(|v| v.parse::<u64>().ok()).map(|mb| mb << 20);
    o.disable_timestamps = disable_timestamps_for(
        gpu.kind,
        std::env::var("MTLVK_TIMESTAMPS").ok().as_deref(),
    );
    if o.disable_timestamps {
        eprintln!("mtlvk: GPU timestamps disabled (MTLVK_TIMESTAMPS=0 or CPU device)");
    }
    o.texture_pool_bytes = texture_pool_bytes_for(std::env::var("MTLVK_TEXTURE_POOL_MB").ok().as_deref());
    if o.texture_pool_bytes > 0 {
        eprintln!("mtlvk: Private 2D texture pool {} MiB (MTLVK_TEXTURE_POOL_MB)", o.texture_pool_bytes >> 20);
    }
    o.group_run_nanos = group_run_nanos_for(
        gpu.kind,
        std::env::var("MTLVK_GROUP_RUN_MS").ok().as_deref(),
    );
    if o.group_run_nanos > 0 {
        eprintln!("mtlvk: queue group-run budget {} ms (MTLVK_GROUP_RUN_MS)", o.group_run_nanos / 1_000_000);
    }
    o.prefer_general_layout = prefer_general_layout_for(
        gpu.kind,
        std::env::var("MTLVK_GENERAL_LAYOUT").ok().as_deref(),
    );
    if o.prefer_general_layout {
        eprintln!("mtlvk: VK_IMAGE_LAYOUT_GENERAL home/transfer layout enabled (MTLVK_GENERAL_LAYOUT or CPU device)");
    }
    o.disable_pipeline_libraries =
        disable_pipeline_libraries_for(gpu.kind, gpl_env.as_deref()) || !gpl_caps.recommended_enable;
    if o.disable_pipeline_libraries {
        eprintln!("mtlvk: graphics pipeline libraries disabled for monolithic LLVM pipelines (MTLVK_GPL=0 or CPU device)");
    } else if gpl_caps.recommended_enable {
        eprintln!("mtlvk: VK_EXT_graphics_pipeline_library fast-linking enabled on hardware GPU");
    }
    o.compact_idle_memory = compact_idle_memory_for(
        gpu.kind,
        std::env::var("MTLVK_COMPACT_IDLE").ok().as_deref(),
    );
    if o.compact_idle_memory {
        eprintln!("mtlvk: compact idle memory eviction enabled (MTLVK_COMPACT_IDLE=1 or CPU device)");
    }
    conn::set_cpu_icd(is_cpu);
    let device = Device::new(&physical, o).map_err(|e| format!("device: {e}"))?;
    let _ = foz_mgr.attach_vk_device(device.clone());
    #[cfg(not(test))]
    foz_cache::register_active_manager(foz_mgr);
    conn::grant_indices(&device)?;
    Ok((device, gpu))
}

/// How the runtime reads a fragment function's colour attachment on a device of capabilities `c`.
fn fetch_form(c: &metal2vulkan_runtime::floor::Capabilities) -> &'static str {
    match (c.tile_image_color_read, c.feedback_loop, c.raster_order) {
        (true, ..) => "coherent tile images, ordered within a draw",
        (_, true, _) => {
            "the feedback loop; list draws drawn one primitive at a time, ordered (layered and multisampled passes: unordered within a draw)"
        }
        (_, _, true) => "render pass objects, in place where the target allows, in rasterization order",
        _ => "render pass objects, in place where the target allows; list draws drawn one primitive at a time, ordered",
    }
}

/// x86Sim RAM 2/8/14: every MTLVK_TRIM_EVERY seconds (default 5; 0 = never), give back what this process holds and
/// does not use: clean file pages (MTLVK_FILETRIM, memstat::FileTrim) and glibc's free arena pages (malloc_trim, after
/// a quiet tick and at least every minute).
///
/// x86Sim RAM 8: compiled contents (compute kernels and render pipelines, with their VkPipelines) no pipeline state's
/// creation looked up for MTLVK_PIPELINE_IDLE seconds (default 300; 0 = never) are forgotten from the device's map
/// (`Device::forget_idle_contents`, x86Sim's addition to the new runtime): the map keeps the last 1,024 for the
/// device's life otherwise, those of every app that ended among them. Each goes once no live state holds it.
///
/// Dropped with the old runtime: Device::trim_idle (spare command pools reset with RELEASE_RESOURCES or destroyed,
/// spare descriptor pools released). The new runtime records into at most 64 idle pools and keeps one descriptor set
/// for every pipeline; after a boot and nine apps NVIDIA's command memory (memstat nvctl-small) stayed at 21 MB, where
/// the old runtime's spares grew it to 126 MB.
#[cfg(unix)]
static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(unix)]
static SHUTDOWN_LOCK: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
#[cfg(unix)]
static SHUTDOWN_CV: std::sync::Condvar = std::sync::Condvar::new();
#[cfg(unix)]
static TRIM_HANDLE: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

#[cfg(unix)]
fn stop_trim() {
    SHUTDOWN.store(true, std::sync::atomic::Ordering::Release);
    let mut done = SHUTDOWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *done = true;
    SHUTDOWN_CV.notify_all();
    drop(done);
    if let Ok(mut g) = TRIM_HANDLE.lock() {
        if let Some(h) = g.take() {
            let _ = h.join();
        }
    }
}

#[cfg(unix)]
fn sleep_or_shutdown(dur: std::time::Duration) -> bool {
    if SHUTDOWN.load(std::sync::atomic::Ordering::Acquire) {
        return true;
    }
    let deadline = std::time::Instant::now() + dur;
    let mut guard = SHUTDOWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    while !*guard && !SHUTDOWN.load(std::sync::atomic::Ordering::Acquire) {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        guard = SHUTDOWN_CV
            .wait_timeout(guard, rem)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    *guard || SHUTDOWN.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(unix)]
fn start_trim(device: Device, llvmpipe_nice: Option<i32>) {
    let every = std::env::var("MTLVK_TRIM_EVERY")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(5.0);
    if every <= 0.0 {
        return;
    }
    let log = std::env::var_os("MTLVK_MEMSTATS").is_some();
    let file_trim_mb = std::env::var("MTLVK_FILETRIM").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(8);
    let pipeline_idle = std::env::var("MTLVK_PIPELINE_IDLE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(300.0);
    let pipeline_idle = (pipeline_idle > 0.0).then(|| std::time::Duration::from_secs_f64(pipeline_idle));
    let interval = std::time::Duration::from_secs_f64(every);
    let is_cpu = llvmpipe_nice.is_some();
    if let Ok(handle) = std::thread::Builder::new().name("trim".into()).spawn(move || {
        let mut last_malloc_trim = std::time::Instant::now();
        let mut ft = memstat::FileTrim::new(file_trim_mb.saturating_mul(1024));
        let mut reniced_tids = std::collections::HashSet::new();
        // Lavapipe lazily spawns its worker threads on first draw/init; catch them promptly at
        // 250ms and 1s instead of waiting the full 5s trim interval during boot.
        if let Some(nice) = llvmpipe_nice {
            for delay_ms in [250u64, 750u64] {
                if sleep_or_shutdown(std::time::Duration::from_millis(delay_ms)) {
                    return;
                }
                let _ = renice_llvmpipe_workers(nice, &mut reniced_tids);
            }
        }
        while !sleep_or_shutdown(interval) {
            if let Some(nice) = llvmpipe_nice {
                let _ = renice_llvmpipe_workers(nice, &mut reniced_tids);
            }
            let mut quiet = false;
            if let Some(idle) = pipeline_idle {
                let forgotten = device.forget_idle_contents(idle);
                if forgotten > 0 {
                    quiet = true;
                    if log {
                        eprintln!("mtlvk trim: {forgotten} idle compiled contents forgotten");
                    }
                }
            }
            let mut cpu_busy = f64::INFINITY;
            if file_trim_mb > 0 {
                if let Some((before, after)) = ft.tick_ex(every, is_cpu, &mut cpu_busy) {
                    quiet = true;
                    if log {
                        eprintln!("mtlvk trim: file pages {} -> {} MB", before >> 10, after >> 10);
                    }
                }
            } else {
                cpu_busy = ft.sample_busy(every);
            }
            // glibc keeps freed pages of its arenas (an app's pipelines and command logs, gone with it); give back
            // free pages when idle (avoiding multi-ms arena lock stalls on active 4-vCPU Lavapipe rendering).
            let idle_for_trim =
                idle_for_malloc_trim(is_cpu, CONNS.load(std::sync::atomic::Ordering::Relaxed), cpu_busy);
            if idle_for_trim && (quiet || last_malloc_trim.elapsed().as_secs() >= 60) {
                last_malloc_trim = std::time::Instant::now();
                // SAFETY: plain libc call.
                let malloc = unsafe { libc::malloc_trim(0) != 0 };
                if log {
                    eprintln!("mtlvk trim: malloc_trim {malloc}");
                }
            }
        }
    }) {
        if let Ok(mut g) = TRIM_HANDLE.lock() {
            *g = Some(handle);
        }
    }
}

/// Client connections being served (metalhostd's, one per phone process that renders).
static CONNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct ConnGuard;
impl ConnGuard {
    fn new() -> Self {
        CONNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ConnGuard
    }
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        CONNS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Darlingservers (running phones) and in-flight `x86sim-boot` processes whose environment names
/// `sock` as their phone's mtlvk (`X86SIM_MTLVK_SOCKET` or `A64_MTLVK_SOCKET`), so `idle-exit`
/// never tears down a shared bridge out from under a newly booting phone during `stop` -> `start`.
#[cfg(unix)]
fn phone_users(sock: &str) -> usize {
    let want_ds = format!("X86SIM_MTLVK_SOCKET={sock}");
    let want_boot = format!("A64_MTLVK_SOCKET={sock}");
    // Load 1: also a path naming the same socket through another root (a symlinked var dir), compared resolved
    let canon = |p: &std::path::Path| -> Option<std::path::PathBuf> {
        std::fs::canonicalize(p)
            .ok()
            .or_else(|| Some(std::fs::canonicalize(p.parent()?).ok()?.join(p.file_name()?)))
    };
    let mine = canon(std::path::Path::new(sock));
    let matches_key = |kv: &[u8], exact: &[u8], prefix: &[u8]| {
        kv == exact
            || kv
                .strip_prefix(prefix)
                .is_some_and(|v| mine.is_some() && canon(std::path::Path::new(std::ffi::OsStr::from_bytes(v))) == mine)
    };
    let rd = |p: &std::path::Path, f: &str| std::fs::read(p.join(f)).unwrap_or_default();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let comm = rd(&e.path(), "comm");
            if comm == b"darlingserver\n" {
                rd(&e.path(), "environ")
                    .split(|b| *b == 0)
                    .any(|kv| matches_key(kv, want_ds.as_bytes(), b"X86SIM_MTLVK_SOCKET="))
            } else if comm == b"x86sim-boot\n" {
                rd(&e.path(), "environ")
                    .split(|b| *b == 0)
                    .any(|kv| matches_key(kv, want_boot.as_bytes(), b"A64_MTLVK_SOCKET="))
            } else {
                false
            }
        })
        .count()
}

/// x86Sim RAM 5: an mtlvk lives as long as its phones. Every stop path (launcher GUI, x86sim-aot, the boot's
/// stop, a phone that crashed or was restarted onto another mtlvk) used to have to find and end it, and a
/// shared one whose last phone stopped through a path that did not look (or a phone that moved to a new mtlvk) stayed
/// up for good (~250-600 MB). Now mtlvk ends itself once it has had no client connection and no running phone naming
/// its socket (a darlingserver's X86SIM_MTLVK_SOCKET) for MTLVK_IDLE_EXIT seconds (default 30; 0 = never; a boot's
/// darlingserver exists ~1 s after mtlvk, and a restart's new darlingserver names the socket before its old one is
/// gone or within seconds). The socket is unlinked first, so a boot that looks for it starts a fresh mtlvk.
#[cfg(unix)]
fn start_idle_exit(sock: String, hard_exit: bool, mut diag_device: Option<Device>) {
    let secs = std::env::var("MTLVK_IDLE_EXIT").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(30.0);
    if secs <= 0.0 {
        return;
    }
    let ino = |p: &str| std::fs::metadata(p).ok().map(|m| std::os::unix::fs::MetadataExt::ino(&m));
    let mine = ino(&sock);
    let _ = std::thread::Builder::new().name("idle-exit".into()).spawn(move || {
        let mut idle_since = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            if CONNS.load(std::sync::atomic::Ordering::SeqCst) > 0 || phone_users(&sock) > 0 {
                idle_since = std::time::Instant::now();
                continue;
            }
            if idle_since.elapsed().as_secs_f64() < secs {
                continue;
            }
            // another mtlvk may have taken the path over: leave its socket alone
            if mine.is_some() && ino(&sock) == mine {
                let _ = std::fs::remove_file(&sock);
                // its buffer state too (bufstate.rs): the launcher reads it as this helper's while the file is there
                let _ = std::fs::remove_file(format!("{sock}.state"));
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            if CONNS.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                eprintln!("mtlvk: no phone and no connection for {secs} s: exiting (MTLVK_IDLE_EXIT)");
                if let Some(device) = diag_device.take() {
                    let m = device.counters().metrics();
                    eprintln!(
                        "{{\"event\":\"mtlvk_surface_over\",\"pid\":{},\"final\":true,\"over_copies\":{},\"over_copy_bytes\":{},\"over_copies_imported\":{},\"over_copy_bytes_imported\":{}}}",
                        std::process::id(), m.over_copies, m.over_copy_bytes, m.over_copies_imported, m.over_copy_bytes_imported
                    );
                    drop(device);
                }
                let _ = foz_cache::flush_active_on_shutdown();
                if hard_exit {
                    std::process::exit(0);
                }
                // Signal main accept loop to exit cleanly so DeviceCore::drop flushes VkPipelineCache.
                SHUTDOWN.store(true, std::sync::atomic::Ordering::Release);
                return;
            }
        }
    });
}

/// x86Sim RAM 8: glibc malloc for a long-lived process whose driver compiles. NVIDIA's compiler takes large
/// short-lived blocks on the threads that make pipelines, beside the pipelines' small long-lived objects; glibc
/// raises its mmap threshold to each large block freed (up to 32 MB), so later ones came from the arenas and left
/// them holed around the long-lived objects (after a gate run: 110 MB free in the arenas, malloc_trim returning
/// little). A fixed threshold (MTLVK_MMAP_THRESHOLD KiB, default 256; 0 = glibc's dynamic one) keeps large blocks
/// in their own mappings, returned at free; MTLVK_ARENA_MAX (default 4; 0 = glibc's 8 per core) bounds the arenas
/// the many short-lived threads (one per off-class compile, the pool's) spread over.
#[cfg(unix)]
fn tune_malloc() {
    let env = |k: &str, d: i32| std::env::var(k).ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(d);
    let threshold = env("MTLVK_MMAP_THRESHOLD", 256);
    let arenas = env("MTLVK_ARENA_MAX", 4);
    // SAFETY: plain libc calls, before any other thread starts.
    unsafe {
        if threshold > 0 {
            libc::mallopt(libc::M_MMAP_THRESHOLD, threshold << 10);
        }
        if arenas > 0 {
            libc::mallopt(libc::M_ARENA_MAX, arenas);
        }
    }
}

#[cfg(windows)]
fn tune_malloc() {}

/// A selftest's verdict on stdout and as the exit code.
/// On Unix, uses `_exit` after flushing stdout/stderr so Vulkan driver worker threads do not race
/// libc atexit destructors (upstream x86sim #467).
fn exit_with(what: &str, r: Result<(), String>) -> ! {
    use std::io::Write;
    let code = match r {
        Ok(()) => {
            println!("{what}: PASS");
            0
        }
        Err(e) => {
            println!("{what}: FAIL: {e}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    // SAFETY: process termination after flushing stdio.
    unsafe {
        libc::_exit(code);
    }
    #[cfg(not(unix))]
    std::process::exit(code)
}

fn main() {
    tune_malloc();
    tune_llvmpipe_threads();
    #[cfg(unix)]
    {
        // x86Sim Speed 7: SIGUSR1 -> per-connection object counts on stderr (next request)
        // SAFETY: the handler only bumps an atomic.
        unsafe { libc::signal(libc::SIGUSR1, on_usr1 as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    let arg = std::env::args().nth(1);
    if matches!(arg.as_deref(), Some("-h" | "--help" | "help")) {
        use std::io::Write;
        let ver = option_env!("DARWINKIT_VERSION")
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let _ = writeln!(
            std::io::stdout(),
            "mtlvk {ver} (Metal-to-Vulkan host GPU daemon)\n\
             Usage: mtlvk [--list-gpus | --floor | selftest | selftest-compute | <bind-addr>]\n\
             \x20      mtlvk --help | --version"
        );
        std::process::exit(0);
    }
    if matches!(arg.as_deref(), Some("-V" | "--version" | "version")) {
        use std::io::Write;
        let ver = option_env!("DARWINKIT_VERSION")
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        let _ = writeln!(std::io::stdout(), "mtlvk {ver}");
        std::process::exit(0);
    }
    if matches!(arg.as_deref(), Some("--list-gpus" | "list-gpus")) {
        std::process::exit(match gpus::list() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mtlvk: {e}");
                1
            }
        });
    }
    if matches!(arg.as_deref(), Some("--floor" | "floor")) {
        std::process::exit(match gpus::floor() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mtlvk: {e}");
                1
            }
        });
    }
    if let Some(flag) = arg.as_deref().filter(|a| a.starts_with('-')) {
        eprintln!("mtlvk: unknown option '{flag}' (try `mtlvk --help`)");
        std::process::exit(2);
    }
    let diag_mode = diag::MtlvkDiagMode::current();
    #[cfg(unix)]
    if arg.as_deref() == Some("stdio-bridge") {
        let sock_path = std::env::args()
            .nth(2)
            .unwrap_or_else(|| DEFAULT_SOCKET.to_string());
        if let Err(e) = wsl_bridge::serve_stdio_bridge(&sock_path) {
            eprintln!("mtlvk: stdio-bridge: {e}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(unix)]
    if !matches!(arg.as_deref(), Some("selftest" | "selftest-compute")) {
        let sock_path = arg.clone().unwrap_or_else(|| DEFAULT_SOCKET.to_string());
        match wsl_bridge::try_serve(&sock_path) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => {
                eprintln!("mtlvk: Windows host GPU bridge error ({e}); falling back to local Linux Vulkan");
            }
        }
    }
    let device_result = open_device_with(diag_mode);
    #[cfg(windows)]
    {
        win_host::install_ctrl_handler();
        match device_result {
            Ok((device, gpu)) => {
                let (name, registry) = win_host::device_identity(&device);
                eprintln!("mtlvk: device {name} (registryID {registry:#x})");
                if arg.as_deref() == Some("selftest") {
                    exit_with("mtlvk selftest", win_host::selftest(&device));
                }
                if arg.as_deref() == Some("wsl-serve") {
                    let wsl_exe = std::env::args().nth(2).unwrap_or_else(|| r"C:\Program Files\WSL\wsl.exe".into());
                    let distro = std::env::args().nth(3).unwrap_or_else(|| "darwinkit-runtime".into());
                    let guest_sock = std::env::args().nth(4).unwrap_or_else(|| "/var/lib/darwinkit/data/var/mtlvk-host.sock".into());
                    hang::start(device.clone());
                    memstat::start(device.clone());
                    if let Err(e) = win_host::serve_wsl_bridge(
                        device,
                        &gpu,
                        &wsl_exe,
                        &distro,
                        &guest_sock,
                        diag_mode,
                    ) {
                        eprintln!("mtlvk: wsl-serve: {e}");
                        std::process::exit(1);
                    }
                    return;
                }
                if arg.as_deref() == Some("stdio-mux") {
                    hang::start(device.clone());
                    memstat::start(device.clone());
                    if let Err(e) = win_host::serve_stdio_mux(
                        device,
                        &gpu,
                        diag_mode,
                    ) {
                        eprintln!("mtlvk: stdio-mux: {e}");
                        std::process::exit(1);
                    }
                    return;
                }
                hang::start(device.clone());
                memstat::start(device.clone());
                let bind = arg.unwrap_or_else(|| "tcp:127.0.0.1:0".to_string());
                if let Err(e) = win_host::serve_tcp(&bind, device, &gpu) {
                    eprintln!("mtlvk: {e}");
                    std::process::exit(1);
                }
                return;
            }
            Err(e) => {
                eprintln!("mtlvk (Windows): metal2vulkan-runtime floor check note: {e}");
                if matches!(arg.as_deref(), Some("stdio-mux" | "wsl-serve")) {
                    eprintln!("mtlvk: {} requires a Vulkan device above metal2vulkan-runtime's floor: {e}", arg.as_deref().unwrap_or("stdio-mux"));
                    std::process::exit(1);
                }
                if arg.as_deref() == Some("selftest") {
                    exit_with("mtlvk selftest (ash)", win_host::selftest_vulkan_ash());
                }
                if let Ok((name, kind, driver, registry_id)) = win_host::fallback_adapter_info() {
                    let bind = arg.unwrap_or_else(|| "tcp:127.0.0.1:0".to_string());
                    if let Err(err) = win_host::serve_tcp_meta(&bind, &name, kind, &driver, registry_id, false) {
                        eprintln!("mtlvk: {err}");
                        std::process::exit(1);
                    }
                    return;
                }
                eprintln!("mtlvk: no Vulkan device: {e}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(unix)]
    let (device, gpu) = match device_result {
        Ok(d) => d,
        Err(e) => {
            eprintln!("mtlvk: no Vulkan device: {e}");
            std::process::exit(1);
        }
    };
    #[cfg(unix)]
    let (name, registry) = conn::device_identity(&device);
    #[cfg(unix)]
    eprintln!("mtlvk: device {name} (registryID {registry:#x})");
    #[cfg(unix)]
    {
        if arg.as_deref() == Some("selftest-compute") {
            let path = std::env::args().nth(2).unwrap_or_else(|| "tests/metal/shaders/probe.metallib".into());
            let data = std::fs::read(&path).unwrap_or_else(|e| {
                eprintln!("mtlvk: {path}: {e}");
                std::process::exit(1);
            });
            exit_with("mtlvk selftest-compute", conn::selftest_compute(&device, &data));
        }
        if arg.as_deref() == Some("selftest") {
            exit_with("mtlvk selftest", conn::selftest(&device));
        }
        let llvmpipe_nice = llvmpipe_nice_for(gpu.kind, std::env::var("MTLVK_LLVMPIPE_NICE").ok().as_deref());
        if let Some(nice) = llvmpipe_nice {
            let mut init_reniced = std::collections::HashSet::new();
            let n = renice_llvmpipe_workers(nice, &mut init_reniced);
            eprintln!("mtlvk: llvmpipe worker nice +{nice} enabled ({n} threads reniced at init, MTLVK_LLVMPIPE_NICE)");
        }
        hang::start(device.clone());
        memstat::start(device.clone());
        start_trim(device.clone(), llvmpipe_nice);
        keepalive::start(device.clone(), &gpu.driver, &CONNS);
        let path = arg.unwrap_or_else(|| DEFAULT_SOCKET.to_string());
        let _ = std::fs::remove_file(&path);
        if let Some(dir) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        gpus::record(&path, &gpu);
        let listener = UnixListener::bind(&path).unwrap_or_else(|e| {
            eprintln!("mtlvk: bind {path}: {e}");
            std::process::exit(1);
        });
        eprintln!("mtlvk: listening on {path}");
        bufstate::init(&path, &name);
        let _ = listener.set_nonblocking(true);
        start_idle_exit(
            path.clone(),
            false,
            diag_mode.is_enabled().then(|| device.clone()),
        );
        use std::os::unix::io::AsRawFd;
        // Install SIGTERM/SIGINT handlers before the accept loop so `x86sim stop` exits cleanly
        // and flushes VkPipelineCache in DeviceCore::drop.
        // SAFETY: async-signal-safe handler storing to a single AtomicBool.
        unsafe {
            libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
        let is_cpu = gpu.kind == "cpu";
        let mut n = 0usize;
        while !SHUTDOWN.load(std::sync::atomic::Ordering::Acquire) {
            let mut pfd = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: valid single pollfd on live listener fd; 250 ms timeout wakes immediately on connect.
            let prc = unsafe { libc::poll(&mut pfd, 1, 250) };
            if prc <= 0 {
                continue;
            }
            match listener.accept() {
                Ok((s, _)) => {
                    let _ = s.set_nonblocking(false);
                    // Tune Unix socket send/recv buffers to 4 MiB so large EV_BUF_DATA / TEX_GETBYTES
                    // replies do not stall GPU completion threads waiting on the peer to drain.
                    let buf_sz: libc::c_int = 4 * 1024 * 1024;
                    let fd = s.as_raw_fd();
                    // SAFETY: valid live Unix socket fd and properly sized c_int option value.
                    unsafe {
                        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, (&buf_sz as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
                        let _ = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, (&buf_sz as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
                    }
                    let id = n;
                    n += 1;
                    let device = device.clone();
                    // counted until the thread ends, a panic included (the guard drops on unwind or if spawn fails)
                    let guard = ConnGuard::new();
                    std::thread::Builder::new()
                        .name(format!("conn{id}"))
                        .spawn(move || {
                            let _g = guard;
                            conn::serve(
                                id,
                                device,
                                is_cpu,
                                s,
                                diag_mode,
                            )
                        })
                        .ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    eprintln!("mtlvk: accept: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
        // Clean shutdown: join background threads holding Device clones so DeviceCore::drop
        // and FozCacheManager persist VkPipelineCache / multi-SKU `.foz` data atomically to disk.
        keepalive::stop();
        conn::shutdown_pipeline_precompile();
        stop_trim();
        hang::stop();
        memstat::stop();
        let _ = foz_cache::detach_active_vk_before_device_drop();
        drop(device);
        let _ = foz_cache::flush_active_on_shutdown();
    }
}

#[cfg(test)]
mod main_tests {
    use super::{
        compact_idle_memory_for, disable_pipeline_libraries_for, disable_timestamps_for,
        group_run_nanos_for, idle_for_malloc_trim, llvmpipe_nice_for, llvmpipe_threads_for,
        pipeline_cache_candidates, prefer_general_layout_for, texture_pool_bytes_for,
    };

    #[test]
    fn pipeline_cache_candidates_prefers_portable_root_on_windows_and_xdg_on_linux() {
        use std::ffi::OsString;
        use std::path::PathBuf;
        // Windows portable install on D:/ with zero env vars avoids C:/LOCALAPPDATA
        let win = pipeline_cache_candidates(
            None,
            None,
            Some(PathBuf::from("D:/darwinkit/bin/mtlvk.exe")),
            None,
            Some(OsString::from("C:/Users/dev/AppData/Local")),
            None,
            Some(OsString::from("C:/Users/dev")),
            None,
            true,
        );
        assert_eq!(win[0], PathBuf::from("D:/darwinkit").join("cache").join("metal2vulkan-rt"));
        // Explicit "0" disables cache on both OSes
        assert!(pipeline_cache_candidates(Some(OsString::from("0")), None, None, None, None, None, None, None, true).is_empty());
        // Linux headless CI fallback uses X86SIM_SCRATCH when HOME & XDG_CACHE_HOME are unset
        let lin = pipeline_cache_candidates(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(OsString::from("/tmp/x86sim-scratch")),
            false,
        );
        assert_eq!(lin, vec![PathBuf::from("/tmp/x86sim-scratch").join("metal2vulkan-rt")]);
    }

    #[test]
    fn disable_timestamps_defaults_on_for_cpu_and_honors_env_override() {
        assert!(disable_timestamps_for("cpu", None));
        assert!(!disable_timestamps_for("discrete", None));
        assert!(!disable_timestamps_for("integrated", None));
        assert!(!disable_timestamps_for("cpu", Some("1")));
        assert!(disable_timestamps_for("discrete", Some("0")));
    }

    #[test]
    fn texture_pool_bytes_defaults_to_64_mib_and_honors_env_override() {
        assert_eq!(texture_pool_bytes_for(None), 128 << 20);
        assert_eq!(texture_pool_bytes_for(Some("0")), 0);
        assert_eq!(texture_pool_bytes_for(Some("64")), 64 << 20);
        assert_eq!(texture_pool_bytes_for(Some("bad")), 128 << 20);
    }

    #[test]
    fn group_run_nanos_defaults_to_runtime_budget_and_honors_env_override() {
        assert_eq!(group_run_nanos_for("cpu", None), 0);
        assert_eq!(group_run_nanos_for("discrete", None), 0);
        assert_eq!(group_run_nanos_for("integrated", None), 0);
        assert_eq!(group_run_nanos_for("cpu", Some("0")), 0);
        assert_eq!(group_run_nanos_for("cpu", Some("48")), 48_000_000);
        assert_eq!(group_run_nanos_for("discrete", Some("32")), 32_000_000);
        assert_eq!(group_run_nanos_for("cpu", Some("bad")), 0);
    }

    #[test]
    fn prefer_general_layout_defaults_on_for_cpu_and_honors_env_override() {
        assert!(prefer_general_layout_for("cpu", None));
        assert!(!prefer_general_layout_for("discrete", None));
        assert!(!prefer_general_layout_for("integrated", None));
        assert!(!prefer_general_layout_for("cpu", Some("0")));
        assert!(prefer_general_layout_for("discrete", Some("1")));
    }

    #[test]
    fn disable_pipeline_libraries_defaults_on_for_cpu_and_honors_env_override() {
        assert!(disable_pipeline_libraries_for("cpu", None));
        assert!(!disable_pipeline_libraries_for("discrete", None));
        assert!(!disable_pipeline_libraries_for("integrated", None));
        assert!(!disable_pipeline_libraries_for("cpu", Some("1")));
        assert!(disable_pipeline_libraries_for("discrete", Some("0")));
    }

    #[test]
    fn compact_idle_memory_defaults_on_for_cpu_and_honors_env_override() {
        assert!(compact_idle_memory_for("cpu", None));
        assert!(!compact_idle_memory_for("discrete", None));
        assert!(!compact_idle_memory_for("integrated", None));
        assert!(!compact_idle_memory_for("cpu", Some("0")));
        assert!(compact_idle_memory_for("discrete", Some("1")));
    }

    #[test]
    fn idle_for_malloc_trim_reclaims_at_idle_home_and_skips_active_rendering() {
        assert!(idle_for_malloc_trim(false, 3, 2.5));
        assert!(idle_for_malloc_trim(true, 0, 0.9));
        assert!(idle_for_malloc_trim(true, 3, 0.16));
        assert!(!idle_for_malloc_trim(true, 3, 0.25));
        assert!(!idle_for_malloc_trim(true, 3, 1.8));
    }

    #[test]
    fn llvmpipe_nice_defaults_to_5_on_cpu_and_honors_env_override() {
        assert_eq!(llvmpipe_nice_for("cpu", None), Some(5));
        assert_eq!(llvmpipe_nice_for("discrete", None), None);
        assert_eq!(llvmpipe_nice_for("cpu", Some("0")), None);
        assert_eq!(llvmpipe_nice_for("cpu", Some("10")), Some(10));
        assert_eq!(llvmpipe_nice_for("cpu", Some("-5")), None);
        assert_eq!(llvmpipe_nice_for("cpu", Some("bad")), None);
    }

    #[test]
    fn llvmpipe_threads_caps_4vcpu_runners_and_honors_env_overrides() {
        assert_eq!(llvmpipe_threads_for(4, None, None), Some(3));
        assert_eq!(llvmpipe_threads_for(3, None, None), Some(2));
        assert_eq!(llvmpipe_threads_for(2, None, None), Some(1));
        assert_eq!(llvmpipe_threads_for(1, None, None), None);
        assert_eq!(llvmpipe_threads_for(8, None, None), Some(4));
        assert_eq!(llvmpipe_threads_for(16, None, None), Some(4));
        assert_eq!(llvmpipe_threads_for(4, Some("4"), None), None);
        assert_eq!(llvmpipe_threads_for(4, None, Some("0")), None);
        assert_eq!(llvmpipe_threads_for(4, None, Some("2")), Some(2));
        assert_eq!(llvmpipe_threads_for(8, None, Some("3")), Some(3));
    }
}
