//! Coarse checks of a device's newest frame, for boot waits and smoke tests (`x86sim wait home`, `x86sim ctl
//! framecheck`, the launcher's sim status), on a 118x256 grid of samples:
//! - home: not the boot logo (~98% dark) and either colourful wallpaper (mean saturation > 25) or enough bright pixels
//!   (icons / dock, > 5%) for a black wallpaper; tvOS: the dim grey shelf, under 90% dark;
//! - app: a light-mode app page (> 60% bright) and, with a reference `stats`, different from it (mean abs diff > 20).
//!
//! `wait home` also waits for the device's input (crate::health).
use crate::ring::{self, Frame};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GW: usize = 118;
const GH: usize = 256;

/// The frame `stats` reads: the given ring's newest, else (no ring given) the default ring's or a fresh
/// framebuffer.bgra dump of the device
pub fn frame(ring_path: Option<&Path>, device: &Path) -> Option<Frame> {
    match ring_path {
        Some(r) => ring::Ring::new(r).latest(),
        None => ring::latest_frame(&ring::default_path(), &device.join("data/framebuffer.bgra")),
    }
}

/// The dark / bright fractions (luma < 30 / > 200), mean saturation (max - min) and every 7th sample's luma
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stats {
    pub seq: u64,
    pub dark: f64,
    pub bright: f64,
    pub sat: f64,
    pub grid: Vec<i64>,
}

/// The sampled grid's statistics over a raw BGRA slice; None for a frame too small for its stride / rows
pub(crate) fn stats_slice(w: u32, h: u32, stride: u32, seq: u64, bgra: &[u8]) -> Option<Stats> {
    let (w, h, stride) = (w as usize, h as usize, stride as usize);
    if w == 0 || h == 0 || stride < w.checked_mul(4)? || bgra.len() < stride.checked_mul(h)? {
        return None;
    }
    let (mut dark, mut bright, mut sat, mut grid) = (0usize, 0usize, 0u64, Vec::new());
    for j in 0..GH {
        let row = ((2 * j + 1) * h / (2 * GH)) * stride;
        for i in 0..GW {
            let o = row + ((2 * i + 1) * w / (2 * GW)) * 4;
            let p = bgra.get(o..o + 3)?;
            let (b, g, r) = (p[0] as u32, p[1] as u32, p[2] as u32);
            let sum = r + g + b;
            // (r + g + b) / 3 < 30 and > 200, in integers: sum < 90, sum > 600
            dark += (sum < 90) as usize;
            bright += (sum > 600) as usize;
            sat += (r.max(g).max(b) - r.min(g).min(b)) as u64;
            if (j * GW + i).is_multiple_of(7) {
                // round((r+g+b)/3): a third is never a tie
                grid.push(((sum as f64) / 3.0).round() as i64);
            }
        }
    }
    let n = (GW * GH) as f64;
    Some(Stats { seq, dark: dark as f64 / n, bright: bright as f64 / n, sat: sat as f64 / n, grid })
}

/// The sampled grid's statistics; None for a frame too small for its stride / rows
pub fn stats(f: &Frame) -> Option<Stats> {
    stats_slice(f.w, f.h, f.stride, f.seq, &f.bgra)
}

/// Shared Home-screen pixel verdict used by `framecheck::check`, `Ring::home_frame`, `Monitor::poll`, and `bootwatch`.
pub(crate) fn is_home_stats(st: &Stats, tvos: bool) -> bool {
    if tvos {
        st.dark < 0.9
    } else {
        st.dark < 0.95 && (st.sat > 25.0 || st.bright > 0.05)
    }
}

/// Is the device on a tvOS runtime (its `runtime` file)?
pub fn is_tvos(device: &Path) -> bool {
    std::fs::read_to_string(device.join("runtime")).is_ok_and(|r| r.starts_with("tvos"))
}

/// A check's verdict and the line it prints: the stats without the grid, floats rounded to 3 places (`diff` added
/// for an app check against a reference)
pub fn check(st: Option<Stats>, kind: &str, reference: Option<&Value>, tvos: bool) -> (bool, String) {
    let Some(st) = st else { return (false, "no frame".into()) };
    let mut diff = None;
    let ok = if kind == "home" {
        is_home_stats(&st, tvos)
    } else {
        let mut ok = st.bright > 0.6;
        if ok {
            if let Some(r) = reference {
                let g2: Vec<f64> = r["grid"].as_array().into_iter().flatten().map(|v| v.as_f64().unwrap_or(0.0)).collect();
                // (zip: as far as the shorter grid goes)
                let sum: f64 = st.grid.iter().zip(&g2).map(|(a, b)| (*a as f64 - b).abs()).sum();
                let d = sum / st.grid.len().max(1) as f64;
                diff = Some(d);
                ok = d > 20.0;
            }
        }
        ok
    };
    let r3 = |v: f64| (v * 1000.0).round() / 1000.0;
    let mut d = json!({"seq": st.seq, "dark": r3(st.dark), "bright": r3(st.bright), "sat": r3(st.sat)});
    if let Some(x) = diff {
        d["diff"] = json!(r3(x));
    }
    (ok, d.to_string())
}

/// What the checks read: an explicit ring, else the default ring / the device's dump; the device (tvOS, its input)
#[derive(Debug, Clone)]
pub struct Source {
    pub ring: Option<PathBuf>,
    pub device: PathBuf,
}

impl Source {
    /// A ring's checks on the device that draws into it (its platform picks the home check); no ring, or a ring of no
    /// device: the configured device. With the configured device for every ring, an Apple TV's home screen was
    /// judged as an iPhone's and never passed.
    pub fn new(ring: Option<PathBuf>) -> Source {
        let device = ring.as_deref().and_then(device_of_ring).unwrap_or_else(crate::devlife::configured_device);
        Source { ring, device }
    }

    pub fn stats(&self) -> Option<Stats> {
        frame(self.ring.as_deref(), &self.device).as_ref().and_then(stats)
    }

    pub fn check(&self, kind: &str, reference: Option<&Value>) -> (bool, String) {
        check(self.stats(), kind, reference, is_tvos(&self.device))
    }

    /// `wait home|app <secs>`: polls every 2 s until the check passes, the device's input too for `home` (for the rest
    /// of the time, at least 30 s: it comes up with backboardd, before home). The verdict and the line to print.
    pub fn wait(&self, kind: &str, secs: f64, reference: Option<&Value>) -> (bool, String) {
        let end = Instant::now() + crate::safe_duration_secs(secs, 0.0, 86_400.0);
        loop {
            let (ok, info) = self.check(kind, reference);
            if ok && kind == "home" {
                let left = end.saturating_duration_since(Instant::now()).max(Duration::from_secs(30));
                let inp = crate::health::wait_input(&crate::instance::load(&self.device), left);
                if !inp.ready() && !matches!(inp, crate::health::InputState::None(_)) {
                    return (false, format!("{info}; input {}", inp.describe()));
                }
                // Stamp .home-reached immediately on verified Home + input readiness (including launchd_sim PID
                // so devlife::launchd_pid's O(1) fast path hits without a full /proc scan), then synchronously
                // finish any pending first-boot AX reconciliation before `wait home` returns so callers see
                // converged settings and bootwatch cannot race post-wait-home `x86sim ui` calls (darwinkit#96, #102).
                if self.device.join("sim.env").exists() {
                    crate::devlife::write_home_marker(&self.device, crate::devlife::launchd_pid(&self.device));
                    let fixed = crate::devctl::reconcile_preboot_ax(&self.device);
                    if !fixed.is_empty() {
                        tracing::info!(component = "boot", "reconciled pre-boot accessibility settings after first-boot migration: {}", fixed.join(", "));
                    }
                }
            }
            if ok || Instant::now() > end {
                if !ok && kind == "home" {
                    let alive = crate::devlife::running(&self.device);
                    if let Some((_, why)) = crate::bootwatch::last_restart(&self.device) {
                        eprintln!("x86sim wait home: timed out after {secs:.0}s (launchd_alive={alive}; last bootwatch restart: {why}; last frame: {info})");
                    } else if std::env::var("A64_BOOTWATCH").as_deref() == Ok("0") {
                        eprintln!("x86sim wait home: timed out after {secs:.0}s with A64_BOOTWATCH=0 (launchd_alive={alive}; boot stall auto-recovery disabled; last frame: {info})");
                    } else if !alive && secs >= 30.0 {
                        eprintln!("x86sim wait home: timed out after {secs:.0}s (launchd_sim is not running; last frame: {info})");
                    }
                }
                return (ok, info);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

/// The device whose frame ring `ring` is (its sim.env's, or the one a start from here gives it), links resolved
pub fn device_of_ring(ring: &Path) -> Option<PathBuf> {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let want = real(ring);
    crate::instance::list().into_iter().find(|i| real(&i.ring) == want || real(&crate::instance::ring_for(&i.id)) == want).map(|i| i.dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Frame {
        let stride = w * 4 + 8;
        let mut bgra = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = f(x, y);
                let o = (y * stride + x * 4) as usize;
                bgra[o..o + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        Frame { w, h, stride, seq: 9, t_ns: 0, bgra }
    }

    #[test]
    fn checks() {
        let black = stats(&solid(300, 600, |_, _| [0, 0, 0])).unwrap();
        assert_eq!((black.dark, black.bright, black.sat), (1.0, 0.0, 0.0));
        assert_eq!(check(Some(black.clone()), "home", None, false), (false, r#"{"bright":0.0,"dark":1.0,"sat":0.0,"seq":9}"#.into()));
        // a white top tenth on black: home on iOS (bright > 5%) and on tvOS (< 90% dark)
        let mixed = stats(&solid(300, 600, |_, y| if y < 60 { [250, 250, 250] } else { [5, 5, 5] })).unwrap();
        assert!(check(Some(mixed.clone()), "home", None, false).0);
        assert!(check(Some(mixed), "home", None, true).0);
        let white = stats(&solid(300, 600, |_, _| [240, 240, 240])).unwrap();
        assert!(check(Some(white.clone()), "app", None, false).0);
        let r = serde_json::to_value(&black).unwrap();
        let (ok, line) = check(Some(white.clone()), "app", Some(&r), false);
        assert!(ok);
        assert_eq!(line, r#"{"bright":1.0,"dark":0.0,"diff":240.0,"sat":0.0,"seq":9}"#);
        // the same page: no change
        let same = serde_json::to_value(&white).unwrap();
        assert!(!check(Some(white), "app", Some(&same), false).0);
        assert_eq!(check(None, "home", None, false), (false, "no frame".into()));
    }
}
