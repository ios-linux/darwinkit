//! x86sim ctl fbring: simfb's frame ring ($SIMFB_RING_LINUX, core ring.rs), for people and for the measuring tools in
//! tests/ (perf.py, simrecord.py, kblat.py). SIGINT / SIGTERM, or the parent's end, stop a follow or a capture.
use super::{catch, stopped};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::Write;
use std::time::{Duration, Instant};
use x86sim_core::ring;

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// "<w> <h>" of the ring's screen (exit 1: no ring)
    Size,
    /// One line "<seq> <time_ns> <age_us>" per published frame (the slots' frames first), until SECS or stopped
    Follow { secs: Option<f64> },
    /// Every published frame (and the one on screen at the start) to OUT for SECS: per frame u64 time_ns, u32 w, u32 h,
    /// then w*h*3 bytes RGB, cropped (device pixels), every SCALE-th pixel of every SCALE-th row. Prints {"frames", "out"}.
    Capture {
        out: String,
        secs: f64,
        #[arg(default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..))]
        scale: u32,
        /// X0,Y0,X1,Y1
        #[arg(long, value_parser = crop)]
        crop: Option<[usize; 4]>,
    },
}

fn crop(s: &str) -> Result<[usize; 4], String> {
    s.split(',').map(|x| x.trim().parse::<usize>()).collect::<Result<Vec<_>, _>>().ok().and_then(|v| v.try_into().ok()).ok_or_else(|| "X0,Y0,X1,Y1".into())
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let path = ring::default_path();
    let mut r = ring::Ring::new(&path);
    let cmd = super::parse::<Args>("x86sim ctl fbring", a).cmd;
    if cmd.as_ref().is_some_and(|c| !matches!(c, Cmd::Size)) {
        // SAFETY: plain libc call: a test tool that exits without stopping us ends us too
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) };
        catch(&[libc::SIGINT, libc::SIGTERM]);
    }
    match cmd {
        None => match r.latest() {
            None => println!("no ring at {}", path.display()),
            Some(f) => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
                println!("ring {}: frame {} {}x{} stride {}, {:.3} s old", path.display(), f.seq, f.w, f.h, f.stride, now - f.t_ns as f64 / 1e9);
            }
        },
        Some(Cmd::Size) => match r.size().filter(|(w, h)| *w > 0 && *h > 0) {
            Some((w, h)) => println!("{w} {h}"),
            None => return Ok(1),
        },
        Some(Cmd::Follow { secs }) => follow(&mut r, secs),
        Some(Cmd::Capture { out, secs, scale, crop }) => {
            let n = capture(&mut r, &out, secs, scale as usize, crop).with_context(|| format!("fbring capture: {out}"))?;
            println!("{}", serde_json::json!({"frames": n, "out": out}));
        }
    }
    Ok(0)
}

fn follow(r: &mut ring::Ring, secs: Option<f64>) {
    let end = secs.map(|s| Instant::now() + x86sim_core::safe_duration_secs(s, 0.0, 86_400.0));
    let mut seen = std::collections::BTreeSet::new();
    let mut out = std::io::stdout().lock();
    let mut last = 0;
    loop {
        let lines: String = r.slots().into_iter().filter(|s| seen.insert(s.0)).map(|(seq, t, age)| format!("{seq} {t} {age}\n")).collect();
        // (the slots hold the last few frames: older seqs are never seen again)
        while seen.len() > 4096 {
            seen.pop_first();
        }
        let left = end.map(|e| e.saturating_duration_since(Instant::now()));
        if out.write_all(lines.as_bytes()).and_then(|_| out.flush()).is_err() || stopped() || left.is_some_and(|l| l.is_zero()) {
            return;
        }
        last = r.wait(last, left.unwrap_or(Duration::MAX).min(Duration::from_millis(200)));
    }
}

fn capture(r: &mut ring::Ring, out: &str, secs: f64, scale: usize, crop: Option<[usize; 4]>) -> std::io::Result<u64> {
    if !secs.is_finite() || secs < 0.0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "secs must be finite and non-negative"));
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    let end = Instant::now() + x86sim_core::safe_duration_secs(secs, 0.0, 86_400.0);
    let (mut last, mut n) = (r.seq(), 0u64);
    // the current frame first, as the "before" picture
    let mut fr = r.latest();
    while Instant::now() < end && !stopped() {
        if let Some(fm) = fr.take() {
            let (w, h, stride) = (fm.w as usize, fm.h as usize, fm.stride as usize);
            let [x0, y0, x1, y1] = crop.unwrap_or([0, 0, w, h]);
            let (x1, y1) = (x1.min(w), y1.min(h));
            let (x0, y0) = (x0.min(x1), y0.min(y1));
            let (ow, oh) = ((x1 - x0).div_ceil(scale), (y1 - y0).div_ceil(scale));
            let mut px = Vec::with_capacity(16 + ow * oh * 3);
            px.extend(fm.t_ns.to_le_bytes().into_iter().chain((ow as u32).to_le_bytes()).chain((oh as u32).to_le_bytes()));
            for y in (y0..y1).step_by(scale) {
                for o in (x0..x1).step_by(scale).map(|x| y * stride + x * 4) {
                    px.extend([fm.bgra[o + 2], fm.bgra[o + 1], fm.bgra[o]]);
                }
            }
            f.write_all(&px)?;
            (n, last) = (n + 1, fm.seq);
        }
        let cur = r.wait(last, end.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(10), Duration::from_millis(500)));
        fr = if cur != last { r.latest() } else { None };
    }
    f.flush()?;
    Ok(n)
}
