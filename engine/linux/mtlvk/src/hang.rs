//! x86Sim (issue #37): command buffers that take too long, named in mtlvk.log.
//!
//! A GPU job that runs past the kernel's timeout is ended by the driver (amdgpu: "ring gfx_0.0.0 timeout", the
//! process and thread named are mtlvk's m2v-submit, which only submitted it), and the log then showed nothing of
//! what that job was. Every committed command buffer is noted here with a one-line summary of what it carries (render
//! passes and their target sizes, draws, dispatches, blits, the pipelines' function names, its event waits and
//! signals); a watchdog thread logs each one still not complete MTLVK_HANG_SECS (default 1; 0 = off) after its commit,
//! once, before amdgpu's ~10 s timeout fires, with whether each of its event waits is met (a wait not met is held on
//! the host by the runtime and never reaches the GPU), and how long it finally took. The device's first loss
//! (`Device::loss`: the Vulkan call, its result and the driver's fault report, where VK_EXT_device_fault gave one) is
//! logged once, as are the Vulkan driver and its version at startup.

use metal2vulkan_runtime::{Device, SharedEvent};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Maximum number of render-pass target sizes kept per command buffer summary.
pub const MAX_SUMMARY_TARGETS: usize = 6;
/// Maximum number of distinct pipeline names kept per command buffer summary.
pub const MAX_SUMMARY_PIPELINES: usize = 8;

/// What one committed command buffer carries, built while its commands are decoded.
#[derive(Default)]
pub struct Summary {
    pub passes: u32,
    /// The first colour (or depth) target size of each render pass, up to [`MAX_SUMMARY_TARGETS`].
    targets: [(u32, u32); MAX_SUMMARY_TARGETS],
    targets_len: u8,
    pub draws: u32,
    pub indirect_draws: u32,
    /// The most vertices (or indices) x instances of one direct draw.
    pub max_draw: u64,
    pub dispatches: u32,
    pub indirect_dispatches: u32,
    /// The most threads of one direct dispatch.
    pub max_threads: u64,
    pub blits: u32,
    /// Function names of the pipelines bound, in order, without repeats (up to [`MAX_SUMMARY_PIPELINES`]).
    /// A `None` slot inside `0..pipelines_len` stands for an unnamed pipeline (`"?"`).
    pipelines: [Option<Arc<str>>; MAX_SUMMARY_PIPELINES],
    pipelines_len: u8,
    /// (event id, value): the event waits and signals it encodes.
    pub waits: Vec<(u64, SharedEvent, u64)>,
    pub signals: Vec<(u64, u64)>,
    pub proxy_copies: usize,
}

impl Summary {
    #[inline]
    pub fn can_add_target(&self) -> bool {
        (self.targets_len as usize) < self.targets.len()
    }

    pub fn push_target(&mut self, w: u32, h: u32) {
        let n = self.targets_len as usize;
        if n < self.targets.len() {
            self.targets[n] = (w, h);
            self.targets_len = (n + 1) as u8;
        }
    }

    pub fn pipeline(&mut self, name: Option<&Arc<str>>) {
        let n = self.pipelines_len as usize;
        if n >= self.pipelines.len() {
            return;
        }
        let want: &str = match name {
            Some(s) => s,
            None => "?",
        };
        if self.pipelines[..n].iter().any(|p| p.as_deref().unwrap_or("?") == want) {
            return;
        }
        self.pipelines[n] = name.cloned();
        self.pipelines_len = (n + 1) as u8;
    }

    fn line(&self) -> String {
        let mut s = format!("{} pass(es)", self.passes);
        if self.targets_len > 0 {
            let t: Vec<String> = self.targets[..self.targets_len as usize].iter().map(|(w, h)| format!("{w}x{h}")).collect();
            s += &format!(" [{}]", t.join(" "));
        }
        s += &format!(", {} draw(s) (+{} indirect, largest {})", self.draws, self.indirect_draws, self.max_draw);
        s += &format!(", {} dispatch(es) (+{} indirect, largest {} threads)", self.dispatches, self.indirect_dispatches, self.max_threads);
        s += &format!(", {} blit(s), {} VRAM-target copy-back(s)", self.blits, self.proxy_copies);
        if self.pipelines_len > 0 {
            let names: Vec<&str> = self.pipelines[..self.pipelines_len as usize].iter().map(|p| p.as_deref().unwrap_or("?")).collect();
            s += &format!(", functions: {}", names.join(" "));
        }
        for (id, ev, v) in &self.waits {
            let now = ev.signaled_value();
            s += &format!(", waits event {id:#x} for {v} (now {now}{})", if now >= *v { ", met" } else { ", NOT met: held on the host" });
        }
        for (id, v) in &self.signals {
            s += &format!(", signals event {id:#x} to {v}");
        }
        s
    }
}

struct Flight {
    conn: usize,
    cb: u64,
    at: Instant,
    summary: Option<Summary>,
    reported: bool,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static FLIGHT: Mutex<BTreeMap<u64, Flight>> = Mutex::new(BTreeMap::new());
static ON: AtomicBool = AtomicBool::new(false);
static SUMMARY_ON: AtomicBool = AtomicBool::new(false);

fn secs() -> f64 {
    std::env::var("MTLVK_HANG_SECS").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0)
}

fn summary_flag(env_val: Option<&str>) -> bool {
    env_val.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether late-command-buffer hang capture is enabled (`MTLVK_HANG_SECS > 0`, set by [`start`]).
#[inline]
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Whether per-command hang summary capture is enabled (`MTLVK_HANG_SUMMARY=1` while [`enabled`]).
/// Default-off on the hot path so `cb_commit` skips scanning every command unless requested.
#[inline]
pub fn summary_enabled() -> bool {
    SUMMARY_ON.load(Ordering::Relaxed)
}

/// Notes a command buffer as it is committed; the token goes to [`done`] from its completed handler.
/// Returns `0` when hang capture is off so [`done`] skips the global lock.
pub fn committed(conn: usize, cb: u64, summary: Option<Summary>) -> u64 {
    if !enabled() {
        return 0;
    }
    let token = NEXT.fetch_add(1, Ordering::Relaxed);
    let f = Flight { conn, cb, at: Instant::now(), summary, reported: false };
    FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).insert(token, f);
    token
}

/// The command buffer of `token` completed (`ok`) or failed.
pub fn done(token: u64, ok: bool) {
    if token == 0 {
        return;
    }
    let Some(f) = FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).remove(&token) else { return };
    if f.reported || !ok {
        eprintln!("mtlvk hang: conn{} cb {:#x} {} after {:.1} s", f.conn, f.cb, if ok { "completed" } else { "FAILED" }, f.at.elapsed().as_secs_f64());
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static WATCH_HANDLE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Stops the watchdog thread and joins it so its `Device` clone drops cleanly on shutdown
/// (allowing `DeviceCore::drop` to flush `VkPipelineCache` to disk).
pub fn stop() {
    STOP.store(true, Ordering::Release);
    if let Ok(mut g) = WATCH_HANDLE.lock() {
        if let Some(h) = g.take() {
            let _ = h.join();
        }
    }
}

/// Logs the Vulkan driver once, and starts the watchdog: the device's loss always (issue #39: MTLVK_HANG_SECS=0 hid it
/// too), late command buffers unless MTLVK_HANG_SECS=0.
pub fn start(device: Device) {
    STOP.store(false, Ordering::Release);
    log_driver(&device);
    let limit = secs();
    let late_on = limit.is_finite() && limit > 0.0;
    ON.store(late_on, Ordering::Relaxed);
    let summary_on = late_on && summary_flag(std::env::var("MTLVK_HANG_SUMMARY").ok().as_deref());
    SUMMARY_ON.store(summary_on, Ordering::Relaxed);
    let limit = Duration::from_secs_f64(if late_on { limit } else { 0.0 });
    if late_on {
        eprintln!(
            "mtlvk: command buffers not complete {:.1} s after commit are logged (MTLVK_HANG_SECS; per-command summary {})",
            limit.as_secs_f64(),
            if summary_on { "on" } else { "off, set MTLVK_HANG_SUMMARY=1 to enable" }
        );
    }
    if let Ok(handle) = std::thread::Builder::new().name("hang-watch".into()).spawn(move || {
        let mut loss_logged = false;
        while !STOP.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(250));
            if STOP.load(Ordering::Acquire) {
                break;
            }
            if !loss_logged {
                if let Some(loss) = device.loss() {
                    loss_logged = true;
                    // The runtime ends every command buffer the loss reaches DeviceLost. Recreating the device is not
                    // done: every guest Metal object of every phone on this mtlvk lives on it, and metalhostd does
                    // not reconnect, so those phones keep their last frame until they are restarted.
                    eprintln!("mtlvk hang: DEVICE LOST at {} ({:?}): every phone on this mtlvk keeps its last frame until it is restarted", loss.call, loss.result);
                    match &loss.fault {
                        Some(f) => {
                            eprintln!("mtlvk hang: driver fault report: {:?}", f.description);
                            for a in f.accesses.iter().chain(&f.instructions) {
                                eprintln!("mtlvk hang:   {a:?}");
                            }
                            for p in &f.places {
                                eprintln!("mtlvk hang:   {p}");
                            }
                            for (d, code, data) in &f.vendor {
                                eprintln!("mtlvk hang:   vendor {d:?} code {code:#x} data {data:#x}");
                            }
                        }
                        None => eprintln!("mtlvk hang: no driver fault report (VK_EXT_device_fault absent or empty)"),
                    }
                }
            }
            if !late_on {
                if loss_logged {
                    return;
                }
                continue;
            }
            // Snapshot late command buffers under lock, mark reported, and drop `FLIGHT` BEFORE
            // formatting summaries or doing stderr I/O so active commits/completions never stall.
            let (total, late_total, samples) = {
                let mut flight = FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
                let total = flight.len();
                let late_keys: Vec<u64> = flight
                    .iter()
                    .filter(|(_, f)| !f.reported && f.at.elapsed() >= limit)
                    .map(|(t, _)| *t)
                    .collect();
                let mut samples: Vec<(usize, u64, f64, Option<Summary>)> = Vec::new();
                for (i, t) in late_keys.iter().enumerate() {
                    if let Some(f) = flight.get_mut(t) {
                        f.reported = true;
                        if i < 6 {
                            samples.push((f.conn, f.cb, f.at.elapsed().as_secs_f64(), f.summary.take()));
                        }
                    }
                }
                (total, late_keys.len(), samples)
            };
            if late_total == 0 {
                continue;
            }
            eprintln!("mtlvk hang: {late_total} command buffer(s) not complete after {:.1} s ({total} in flight):", limit.as_secs_f64());
            for (conn, cb, age_s, summary) in samples {
                let detail = summary
                    .as_ref()
                    .map_or_else(|| "(summary off; set MTLVK_HANG_SUMMARY=1)".to_string(), Summary::line);
                eprintln!("mtlvk hang:   conn{conn} cb {cb:#x}, committed {age_s:.1} s ago: {detail}");
            }
            if late_total > 6 {
                eprintln!("mtlvk hang:   ... and {} more", late_total - 6);
            }
        }
    }) {
        if let Ok(mut g) = WATCH_HANDLE.lock() {
            *g = Some(handle);
        }
    }
}

fn log_driver(device: &Device) {
    let raw = device.raw();
    let mut driver = ash::vk::PhysicalDeviceDriverProperties::default();
    let mut props = ash::vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
    // SAFETY: a query of the device's own physical device (Vulkan 1.2 is in the runtime's floor).
    unsafe { raw.instance.get_physical_device_properties2(raw.physical_device, &mut props) };
    let p = props.properties;
    let name = driver.driver_name_as_c_str().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    let info = driver.driver_info_as_c_str().map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    eprintln!(
        "mtlvk: Vulkan driver {name} (id {}) {info}, API {}.{}.{}, vendor {:#06x} device {:#06x}",
        driver.driver_id.as_raw(),
        ash::vk::api_version_major(p.api_version),
        ash::vk::api_version_minor(p.api_version),
        ash::vk::api_version_patch(p.api_version),
        p.vendor_id,
        p.device_id
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_pipelines_and_targets_dedup_cap_and_format() {
        let mut sum = Summary::default();
        sum.passes = 2;
        sum.draws = 5;
        sum.max_draw = 120;
        for i in 0..8u32 {
            assert_eq!(sum.can_add_target(), (i as usize) < MAX_SUMMARY_TARGETS);
            sum.push_target(100 + i, 200 + i);
        }
        assert_eq!(sum.targets_len as usize, MAX_SUMMARY_TARGETS);

        let p0: Arc<str> = Arc::from("vs0/fs0");
        sum.pipeline(Some(&p0));
        sum.pipeline(Some(&p0));
        assert_eq!(sum.pipelines_len, 1);
        // Shared Arc<str> ref instead of allocating a per-CB String copy.
        assert_eq!(Arc::strong_count(&p0), 2);

        // None and explicit "?" deduplicate against each other.
        sum.pipeline(None);
        sum.pipeline(None);
        let q: Arc<str> = Arc::from("?");
        sum.pipeline(Some(&q));
        assert_eq!(sum.pipelines_len, 2);

        // Cap at MAX_SUMMARY_PIPELINES distinct entries.
        for i in 2..12 {
            let name: Arc<str> = Arc::from(format!("vs{i}/fs{i}"));
            sum.pipeline(Some(&name));
        }
        assert_eq!(sum.pipelines_len as usize, MAX_SUMMARY_PIPELINES);

        let line = sum.line();
        assert!(line.starts_with("2 pass(es) [100x200 101x201 102x202 103x203 104x204 105x205]"), "line={line}");
        assert!(line.ends_with(", functions: vs0/fs0 ? vs2/fs2 vs3/fs3 vs4/fs4 vs5/fs5 vs6/fs6 vs7/fs7"), "line={line}");
    }

    #[test]
    fn disabled_hang_tracking_skips_flight_table() {
        assert!(!enabled());
        assert!(!summary_enabled());
        assert!(!summary_flag(None));
        assert!(!summary_flag(Some("")));
        assert!(!summary_flag(Some("0")));
        assert!(summary_flag(Some("1")));
        let token = committed(1, 0x42, Some(Summary::default()));
        assert_eq!(token, 0);
        assert!(FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        done(0, true);
        done(0, false);
    }
}
