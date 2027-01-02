//! x86sim ctl fpsmeter [SECS] [LABEL]: how often simfb publishes frames (`x86sim fps`), polling every 2 ms for SECS
//! (default 10): frames seen and published, the peak 1 s window, frame-gap percentiles and simfb's own statistics.
//! Source: $SIMFB_RING_LINUX's ring if it has frames, else the device's framebuffer.bgra header seq.
use anyhow::{Context, Result};
use std::io::Read;
use std::time::{Duration, Instant};
use x86sim_core::ring;

pub fn main(a: Vec<String>) -> Result<i32> {
    let secs: f64 = a.first().map_or(Ok(10.0), |s| s.parse().with_context(|| format!("fpsmeter: not a number of seconds: {s}")))?;
    anyhow::ensure!(secs.is_finite() && secs >= 0.0, "fpsmeter: seconds must be a finite non-negative number");
    let label = a.get(1).cloned().unwrap_or_default();
    let mut r = ring::Ring::new(&ring::default_path());
    let use_ring = r.seq() > 0;
    let dump = x86sim_core::devlife::configured_device().join("data/framebuffer.bgra");
    let cur = |r: &mut ring::Ring| -> Option<u64> {
        if use_ring {
            return Some(r.seq());
        }
        let mut b = [0u8; 16];
        std::fs::File::open(&dump).ok()?.read_exact(&mut b).ok()?;
        Some(u32::from_le_bytes(b[12..16].try_into().ok()?) as u64)
    };
    let st0 = r.stats().filter(|_| use_ring);
    let mut times: Vec<(Instant, u64)> = vec![];
    let mut last = cur(&mut r);
    let t_end = Instant::now() + x86sim_core::safe_duration_secs(secs, 10.0, 86_400.0);
    while Instant::now() < t_end {
        if let Some(s) = cur(&mut r).filter(|s| Some(*s) != last) {
            times.push((Instant::now(), last.filter(|l| s > *l).map_or(1, |l| s - l)));
            last = Some(s);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let (Some(first), Some(end)) = (times.first(), times.last()) else {
        println!("{label}: no frames");
        return Ok(0);
    };
    let frames: u64 = times.iter().map(|t| t.1).sum();
    let mut gaps: Vec<f64> = times.windows(2).map(|w| 1000.0 * (w[1].0 - w[0].0).as_secs_f64()).collect();
    gaps.sort_by(f64::total_cmp);
    let best = (0..times.len()).map(|i| times[i..].iter().take_while(|t| t.0 < times[i].0 + Duration::from_secs(1)).map(|t| t.1).sum::<u64>()).max().unwrap_or(0);
    let mut extra = String::new();
    if let (Some(a), Some(b)) = (st0, r.stats().filter(|_| use_ring)) {
        // the same simfb process (its pid): the differences over the run
        if a[9] == b[9] {
            let d: Vec<u64> = (0..10).map(|i| b[i].wrapping_sub(a[i])).collect();
            let copied = d[3].max(1) as f64;
            extra = format!(
                "\n    simfb: {} submits ({:.1}/s), {} superseded, {} watchdog, {} copied; GPU wait avg {:.1} ms (max ever {:.1}); copy avg {:.1} ms",
                d[0],
                if secs > 0.0 { d[0] as f64 / secs } else { 0.0 },
                d[1],
                d[2],
                d[3],
                d[5] as f64 / copied / 1e6,
                b[6] as f64 / 1e6,
                d[7] as f64 / copied / 1e6
            );
        }
    }
    let g = |q: f64| gaps.get(((gaps.len() as f64 * q) as usize).min(gaps.len().saturating_sub(1))).copied().unwrap_or(0.0);
    println!(
        "{label} [{}]: {} frames seen ({frames} published) in {:.1} s; peak 1 s window {best} fps; gaps ms p50 {:.1} p90 {:.1} max {:.1}{extra}",
        if use_ring { "ring" } else { "file" },
        times.len(),
        (end.0 - first.0).as_secs_f64(),
        g(0.5),
        g(0.9),
        g(1.0)
    );
    Ok(0)
}
