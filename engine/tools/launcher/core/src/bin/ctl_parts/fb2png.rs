//! x86sim ctl fb2png [SOURCE] [OUT.png] [DIV]: the device's newest frame as an RGB PNG (`x86sim screenshot`), DIV times
//! smaller. SOURCE: a .ring file; `ring` or a framebuffer.bgra path (the default): $SIMFB_RING_LINUX's ring, else the
//! device's dump when it is under 10 s old; else a dump file. A buffer shorter than stride * height or a stride under
//! width * 4 is refused (exit 2): decoding rows at the wrong stride shears the picture.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use x86sim_core::{exit::fail, ring};

pub fn main(a: Vec<String>) -> Result<i32> {
    let src = a.first().map_or_else(dump, PathBuf::from);
    let dst = a.get(1).map_or_else(|| x86sim_core::aot::scratch().join("frame.png"), PathBuf::from);
    let div: u32 = a.get(2).map_or(Ok(1), |d| d.trim().parse().ok().filter(|n| *n >= 1).with_context(|| format!("fb2png: the scale divisor must be a whole number from 1: {d}")))?;
    println!("{}", write(&src, &dst, div, 0)?);
    Ok(0)
}

fn dump() -> PathBuf {
    x86sim_core::devlife::configured_device().join("data/framebuffer.bgra")
}

/// The frame from `src` written to `dst` as PNG, turned by `rot` (a panel's mounting: Frame::png); what was written
pub fn write(src: &Path, dst: &Path, div: u32, rot: u32) -> Result<String> {
    let dump = dump();
    let f = if src.extension().is_some_and(|e| e == "ring") {
        ring::Ring::new(src).latest()
    } else if src == Path::new("ring") || src.file_name().is_some_and(|n| n == "framebuffer.bgra") {
        ring::latest_frame(&ring::default_path(), &dump)
    } else {
        None
    };
    let f = match f {
        Some(f) => f,
        None => {
            let b = std::fs::read(src).with_context(|| format!("fb2png: {}", src.display()))?;
            ring::parse_dump(&b).with_context(|| format!("fb2png: {}: not a frame dump ({} bytes)", src.display(), b.len()))?
        }
    };
    let (need, tight) = (f.stride as u64 * f.h as u64, f.w as u64 * 4);
    if (f.bgra.len() as u64) < need {
        return Err(fail(2, format!("fb2png: pixel buffer {} bytes < stride {} * height {} (= {need}); refusing wrong-stride decode", f.bgra.len(), f.stride, f.h)));
    }
    if (f.stride as u64) < tight {
        return Err(fail(2, format!("fb2png: stride {} < width*4 {tight}", f.stride)));
    }
    std::fs::write(dst, f.png_reduced(rot, div)?).with_context(|| format!("fb2png: {}", dst.display()))?;
    let (ow, oh) = (f.w.div_ceil(div), f.h.div_ceil(div));
    let (ow, oh) = if rot % 180 == 90 { (oh, ow) } else { (ow, oh) };
    Ok(format!("frame {}: {}x{} stride {} (tight {tight}) -> {} ({ow}x{oh})", f.seq, f.w, f.h, f.stride, dst.display()))
}
