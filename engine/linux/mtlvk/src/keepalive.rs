//! x86Sim: keeps the GPU from powering down between frames where waking it stalls the screen.
//!
//! Under WSL 2 (Dozen, Direct3D 12 through the host's GPU paravirtualization) the GPU starts to power down about
//! 50 ms after its queue goes idle, and the transition takes about half a second: work submitted during it waits for
//! it to end and then for the wake (~48 ms).
//!
//! While a client is connected, a tiny command buffer (a 4-byte fill) is committed every MTLVK_GPU_KEEPALIVE_MS
//! (default 10 on Dozen, off on every other driver; 0 = off), at most one in flight. On clean daemon shutdown,
//! [`stop`] signals and joins the thread so its `Device` clone drops before `VkPipelineCache` persistence.

use metal2vulkan_runtime::{Buffer, Device, MemoryClass};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
static HANDLE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// The period for a device whose driver is `driver` (gpus::Gpu::driver, "Dozen Mesa 27.0.0-devel (...)"):
/// MTLVK_GPU_KEEPALIVE_MS, else 10 ms on Dozen and none elsewhere.
pub fn period(driver: &str, knob: Option<&str>) -> Option<Duration> {
    let ms = match knob {
        Some(v) => v.trim().parse::<u64>().ok()?,
        None if driver.starts_with("Dozen") => 10,
        None => 0,
    };
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// Starts the keepalive thread for `device` (driver `driver`) if its period is not zero; it submits only while
/// `conns` (the connections being served) is above zero.
#[cfg(unix)]
pub fn start(device: Device, driver: &str, conns: &'static AtomicUsize) {
    let Some(every) = period(driver, std::env::var("MTLVK_GPU_KEEPALIVE_MS").ok().as_deref()) else {
        return;
    };
    STOP.store(false, Ordering::Release);
    let setup = || -> Result<(metal2vulkan_runtime::CommandQueue, Buffer), String> {
        let queue = device.new_command_queue(4).map_err(|e| format!("queue: {e}"))?;
        let block = device.take_block(MemoryClass::Shared, 4).map_err(|e| format!("take_block: {e}"))?;
        let buf = device.new_buffer(block.id, 0, 4, Some(0)).map_err(|e| format!("new_buffer: {e}"))?;
        Ok((queue, buf))
    };
    let (queue, buf) = match setup() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("mtlvk: GPU keepalive off: {e}");
            return;
        }
    };
    eprintln!(
        "mtlvk: GPU keepalive every {} ms while a client is connected (MTLVK_GPU_KEEPALIVE_MS)",
        every.as_millis()
    );
    if let Ok(h) = std::thread::Builder::new().name("gpu-keepalive".into()).spawn(move || loop {
        std::thread::sleep(every);
        if STOP.load(Ordering::Acquire) {
            return;
        }
        if conns.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let tick = || -> Result<(), metal2vulkan_runtime::Error> {
            let cb = queue.command_buffer()?;
            let mut enc = cb.blit_command_encoder()?;
            let r = enc.fill_buffer(&buf, 0..4, 0);
            enc.end_encoding();
            r?;
            cb.commit()?;
            // one in flight: while the GPU is waking this waits, and no ticks pile up behind it
            cb.wait_until_completed()
        };
        if let Err(e) = tick() {
            eprintln!("mtlvk: GPU keepalive stopped: {e}");
            return;
        }
    }) {
        *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
    }
}

/// Signals the keepalive thread to exit and joins it so its `Device` clone is dropped cleanly.
#[cfg(unix)]
pub fn stop() {
    STOP.store(true, Ordering::Release);
    if let Some(h) = HANDLE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::period;
    use std::time::Duration;

    #[test]
    fn on_for_dozen_off_elsewhere_and_the_knob_wins() {
        assert_eq!(period("Dozen", None), Some(Duration::from_millis(10)));
        assert_eq!(period("Dozen Mesa 27.0.0-devel (git-66277bac0e)", None), Some(Duration::from_millis(10)));
        assert_eq!(period("RADV", None), None);
        assert_eq!(period("NVIDIA", Some("25")), Some(Duration::from_millis(25)));
        assert_eq!(period("Dozen", Some("0")), None);
        assert_eq!(period("Dozen", Some("soon")), None);
    }
}
