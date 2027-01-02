//! The host-side services a phone's boot starts (the boot, `x86sim ctl <tool>`), each one long-running process
//! with threads and blocking sockets, plus the cross-platform Wave S virtual hardware controller (`simhw`).
#[cfg(unix)]
pub mod dns;
#[cfg(unix)]
pub mod fmrelay;
#[cfg(unix)]
pub mod jetsam;
#[cfg(unix)]
pub mod mdns;
#[cfg(unix)]
pub mod prefetch;
#[cfg(unix)]
pub mod simaudio;
pub mod simhw;

#[cfg(unix)]
use std::process::{Child, ExitStatus};
#[cfg(unix)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// seconds since the epoch
#[cfg(unix)]
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// the local time now as HH:MM:SS, for log lines
#[cfg(unix)]
pub fn hms() -> String {
    crate::capture::local_time(now())[11..].to_string()
}

#[cfg(unix)]
fn realpath(p: &str) -> String {
    crate::devlife::realpath(p.as_ref()).to_string_lossy().into_owned()
}

/// the child's exit status if it ends within `d`
#[cfg(unix)]
pub fn wait_timeout(c: &mut Child, d: Duration) -> Option<ExitStatus> {
    let t0 = Instant::now();
    loop {
        match c.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) if t0.elapsed() < d => std::thread::sleep(Duration::from_millis(10)),
            _ => return None,
        }
    }
}
