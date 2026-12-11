//! Screen compare (x86sim compare, MCP screen_compare): a device's screen, or a PNG, against a baseline PNG.
//! - Per pixel: changed when any of R, G, B differs by more than `tolerance` (0..255).
//! - Pass when the changed pixels are at most the threshold: a count, or a percentage of the pixels compared.
//! - Masks are left out of the comparison: rectangles in the baseline's pixels, and elements of the device's current
//!   screen (ax::resolve targets: @ref, id:..., text) turned into pixels by the screen's scale.
//! - The diff image: the baseline faded to grey, changed pixels red, masked areas blue.
//!   The device's screen is taken upright at full size, as the MCP screenshot tool (scale 1) takes it; make baselines
//!   with --record-missing (record_missing) so they match pixel for pixel.
use crate::ax;
use crate::instance::Instance;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// How many changed pixels pass
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum Threshold {
    Pixels(u64),
    Percent(f64),
}

impl Threshold {
    /// "0.1%" or "250" (pixels)
    pub fn parse(s: &str) -> Result<Threshold> {
        let s = s.trim();
        if let Some(p) = s.strip_suffix('%') {
            let v: f64 = p.trim().parse().with_context(|| format!("threshold {s}: a number of pixels or a percentage (0.1%)"))?;
            anyhow::ensure!((0.0..=100.0).contains(&v), "threshold {s}: 0% .. 100%");
            return Ok(Threshold::Percent(v));
        }
        Ok(Threshold::Pixels(s.parse().with_context(|| format!("threshold {s}: a number of pixels or a percentage (0.1%)"))?))
    }

    fn allows(&self, changed: u64, compared: u64) -> bool {
        match *self {
            Threshold::Pixels(n) => changed <= n,
            Threshold::Percent(p) => compared == 0 || changed as f64 * 100.0 / compared as f64 <= p + 1e-9,
        }
    }

    fn text(&self) -> String {
        match self {
            Threshold::Pixels(n) => format!("{n} px"),
            Threshold::Percent(p) => format!("{p}%"),
        }
    }
}

pub const DEFAULT_TOLERANCE: u8 = 8;
pub const DEFAULT_THRESHOLD: Threshold = Threshold::Percent(0.1);

#[derive(Debug, Clone)]
pub struct Opts {
    pub baseline: PathBuf,
    /// compare this PNG instead of the device's screen
    pub image: Option<PathBuf>,
    pub tolerance: u8,
    pub threshold: Threshold,
    /// x, y, width, height in the baseline's pixels
    pub masks: Vec<[u32; 4]>,
    /// elements of the device's screen (resolved now, on the running device)
    pub mask_elements: Vec<String>,
    pub diff: Option<PathBuf>,
    /// no baseline yet: save the screen as the baseline and pass
    pub record_missing: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { baseline: PathBuf::new(), image: None, tolerance: DEFAULT_TOLERANCE, threshold: DEFAULT_THRESHOLD, masks: vec![], mask_elements: vec![], diff: None, record_missing: false }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct MaskUsed {
    pub source: String,
    /// x, y, width, height in pixels
    pub rect: [u32; 4],
}

/// `x86sim compare --json`, MCP screen_compare: the screen (or an image) against a baseline PNG
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Outcome {
    pub schema: crate::json::Schema<1>,
    /// the device whose screen was compared (none: an image)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    pub pass: bool,
    pub baseline: String,
    pub image: String,
    pub width: u32,
    pub height: u32,
    /// pixels compared (not masked)
    pub compared: u64,
    pub changed: u64,
    pub changed_pct: f64,
    /// largest per-channel difference seen in the compared pixels
    pub max_delta: u8,
    pub tolerance: u8,
    pub threshold: String,
    /// x, y, width, height around every changed pixel
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_box: Option<[u32; 4]>,
    pub masks: Vec<MaskUsed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// no baseline was there: the screen was saved as it (record_missing)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub recorded: bool,
    /// why it failed when not for changed pixels (different sizes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Outcome {
    pub fn text(&self) -> String {
        if self.recorded {
            return format!("RECORDED {} ({}x{}): no baseline was there; this screen is it now", self.baseline, self.width, self.height);
        }
        if let Some(r) = &self.reason {
            return format!("FAIL {r}");
        }
        let mut s = format!(
            "{} {} of {} pixels changed ({:.3}%; threshold {}, tolerance {}, largest difference {})",
            if self.pass { "PASS" } else { "FAIL" },
            self.changed,
            self.compared,
            self.changed_pct,
            self.threshold,
            self.tolerance,
            self.max_delta
        );
        if let Some([x, y, w, h]) = self.changed_box {
            s += &format!("\n  changes within x={x} y={y} {w}x{h}");
        }
        if !self.masks.is_empty() {
            s += &format!("\n  masked: {}", self.masks.iter().map(|m| format!("{} {:?}", m.source, m.rect)).collect::<Vec<_>>().join(", "));
        }
        if let Some(d) = &self.diff {
            s += &format!("\n  diff image: {d}");
        }
        s
    }
}

/// RGB8 pixels of a PNG (any color type / depth: expanded, 16-bit stripped, alpha dropped)
pub fn read_png(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    let f = std::fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let mut d = png::Decoder::new(std::io::BufReader::new(f));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().with_context(|| format!("{}: not a PNG", path.display()))?;
    let mut buf = vec![0; r.output_buffer_size().context("PNG too large")?];
    let info = r.next_frame(&mut buf).with_context(|| format!("{}: unreadable PNG", path.display()))?;
    let (w, h) = (info.width, info.height);
    let n = (w * h) as usize;
    let rgb = match info.color_type {
        png::ColorType::Rgb => buf[..n * 3].to_vec(),
        png::ColorType::Rgba => buf[..n * 4].as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect(),
        png::ColorType::Grayscale => buf[..n].iter().flat_map(|&g| [g, g, g]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..n * 2].as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0]]).collect(),
        png::ColorType::Indexed => bail!("{}: indexed PNG not expanded", path.display()),
    };
    Ok((rgb, w, h))
}

pub fn write_png(path: &Path, rgb: &[u8], w: u32, h: u32) -> Result<()> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let f = std::fs::File::create(path).with_context(|| format!("{}", path.display()))?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(rgb)?;
    Ok(())
}

/// Pixel rectangles of elements of the device's screen, for an image `w` pixels wide
fn element_masks(inst: &Instance, targets: &[String], w: u32, h: u32) -> Result<Vec<MaskUsed>> {
    let mut out = vec![];
    for t in targets {
        let (e, snap) = ax::resolve(inst, t).with_context(|| format!("mask element {t}"))?;
        let f = w as f64 / snap.screen.0.max(1.0);
        let [x, y, ew, eh] = e.frame;
        let x0 = ((x * f).floor().max(0.0) as u32).min(w);
        let y0 = ((y * f).floor().max(0.0) as u32).min(h);
        let x1 = (((x + ew) * f).ceil().max(0.0) as u32).min(w);
        let y1 = (((y + eh) * f).ceil().max(0.0) as u32).min(h);
        out.push(MaskUsed { source: format!("{t} (@{})", e.r), rect: [x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)] });
    }
    Ok(out)
}

/// The comparison itself, on two RGB images of the same size
pub fn diff_rgb(base: &[u8], img: &[u8], w: u32, h: u32, tolerance: u8, masks: &[[u32; 4]]) -> (u64, u64, u8, Option<[u32; 4]>, Vec<u8>) {
    let (wu, hu) = (w as usize, h as usize);
    let mut masked = vec![false; wu * hu];
    for &[mx, my, mw, mh] in masks {
        for y in (my as usize).min(hu)..((my + mh) as usize).min(hu) {
            for x in (mx as usize).min(wu)..((mx + mw) as usize).min(wu) {
                masked[y * wu + x] = true;
            }
        }
    }
    let (mut compared, mut changed, mut max_delta) = (0u64, 0u64, 0u8);
    let (mut bx0, mut by0, mut bx1, mut by1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let mut out = vec![0u8; wu * hu * 3];
    for i in 0..wu * hu {
        let (b, p) = (&base[i * 3..i * 3 + 3], &img[i * 3..i * 3 + 3]);
        let grey = ((b[0] as u32 * 3 + b[1] as u32 * 6 + b[2] as u32) / 10 / 3 + 170) as u8;
        let o = &mut out[i * 3..i * 3 + 3];
        if masked[i] {
            o.copy_from_slice(&[grey / 2, grey / 2, 200]);
            continue;
        }
        compared += 1;
        let d = (0..3).map(|c| b[c].abs_diff(p[c])).max().unwrap_or(0);
        max_delta = max_delta.max(d);
        if d > tolerance {
            changed += 1;
            o.copy_from_slice(&[255, 0, 0]);
            let (x, y) = ((i % wu) as u32, (i / wu) as u32);
            bx0 = bx0.min(x);
            by0 = by0.min(y);
            bx1 = bx1.max(x);
            by1 = by1.max(y);
        } else {
            o.copy_from_slice(&[grey, grey, grey]);
        }
    }
    let bbox = (changed > 0).then(|| [bx0, by0, bx1 - bx0 + 1, by1 - by0 + 1]);
    (compared, changed, max_delta, bbox, out)
}

/// Compare the device's screen (or o.image) against o.baseline. `inst` is needed for the screen and for element masks.
pub fn compare(inst: Option<&Instance>, o: &Opts) -> Result<Outcome> {
    let (img, iw, ih, img_name) = match &o.image {
        Some(p) => {
            let (b, w, h) = read_png(p)?;
            (b, w, h, p.display().to_string())
        }
        None => {
            let inst = inst.context("no device for the screen (or give an image)")?;
            let snap_rot = ax::front_space(inst).rot;
            let (rgb, w, h, seq) = ax::upright_frame(inst, snap_rot, 1)?;
            (rgb, w as u32, h as u32, format!("{} screen (frame {seq})", inst.name))
        }
    };
    if !o.baseline.exists() {
        anyhow::ensure!(o.record_missing, "{}: no baseline (record_missing / --record-missing saves this screen as it)", o.baseline.display());
        write_png(&o.baseline, &img, iw, ih)?;
        return Ok(Outcome {
            phone: inst.map(|i| i.name.clone()),
            pass: true,
            baseline: o.baseline.display().to_string(),
            image: img_name,
            width: iw,
            height: ih,
            tolerance: o.tolerance,
            threshold: o.threshold.text(),
            recorded: true,
            ..Default::default()
        });
    }
    let (base, bw, bh) = read_png(&o.baseline)?;
    let mut out = Outcome {
        phone: inst.map(|i| i.name.clone()),
        baseline: o.baseline.display().to_string(),
        image: img_name,
        width: bw,
        height: bh,
        tolerance: o.tolerance,
        threshold: o.threshold.text(),
        ..Default::default()
    };
    if (bw, bh) != (iw, ih) {
        out.reason = Some(format!("sizes differ: baseline {bw}x{bh}, screen {iw}x{ih} (another model, scale or orientation?)"));
        return Ok(out);
    }
    let mut masks: Vec<MaskUsed> = o.masks.iter().map(|r| MaskUsed { source: "rect".into(), rect: *r }).collect();
    if !o.mask_elements.is_empty() {
        let inst = inst.context("element masks need the device (its screen's elements)")?;
        masks.extend(element_masks(inst, &o.mask_elements, bw, bh)?);
    }
    let rects: Vec<[u32; 4]> = masks.iter().map(|m| m.rect).collect();
    let (compared, changed, max_delta, bbox, diff) = diff_rgb(&base, &img, bw, bh, o.tolerance, &rects);
    out.compared = compared;
    out.changed = changed;
    out.changed_pct = if compared == 0 { 0.0 } else { changed as f64 * 100.0 / compared as f64 };
    out.max_delta = max_delta;
    out.changed_box = bbox;
    out.masks = masks;
    out.pass = o.threshold.allows(changed, compared);
    if let Some(d) = &o.diff {
        write_png(d, &diff, bw, bh)?;
        out.diff = Some(d.display().to_string());
    }
    Ok(out)
}

/// "x,y,w,h" -> a rectangle
pub fn parse_rect(s: &str) -> Result<[u32; 4]> {
    let v: Vec<u32> = s.split(',').map(|x| x.trim().parse::<u32>()).collect::<Result<_, _>>().map_err(|_| anyhow::anyhow!("mask {s}: X,Y,W,H in pixels"))?;
    anyhow::ensure!(v.len() == 4, "mask {s}: X,Y,W,H in pixels");
    Ok([v[0], v[1], v[2], v[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds() {
        assert_eq!(Threshold::parse("0.5%").unwrap(), Threshold::Percent(0.5));
        assert_eq!(Threshold::parse("12").unwrap(), Threshold::Pixels(12));
        assert!(Threshold::parse("abc").is_err());
        assert!(Threshold::parse("101%").is_err());
        assert!(Threshold::Pixels(2).allows(2, 100));
        assert!(!Threshold::Pixels(2).allows(3, 100));
        assert!(Threshold::Percent(1.0).allows(1, 100));
        assert!(!Threshold::Percent(1.0).allows(2, 100));
    }

    #[test]
    fn diff_and_masks() {
        let (w, h) = (4u32, 3u32);
        let base = vec![100u8; (w * h * 3) as usize];
        let mut img = base.clone();
        // (1,1) changes a lot, (3,2) a little (under tolerance 8), (0,0) a lot but masked
        img[(w + 1) as usize * 3] = 200;
        img[(2 * w + 3) as usize * 3 + 1] = 105;
        img[0] = 0;
        let (compared, changed, maxd, bbox, diff) = diff_rgb(&base, &img, w, h, 8, &[[0, 0, 1, 1]]);
        assert_eq!(compared, 11);
        assert_eq!(changed, 1);
        assert_eq!(maxd, 100);
        assert_eq!(bbox, Some([1, 1, 1, 1]));
        assert_eq!(&diff[(w + 1) as usize * 3..(w + 1) as usize * 3 + 3], &[255, 0, 0]);
        assert_eq!(diff[2], 200);
        assert_eq!(parse_rect("1, 2,3,4").unwrap(), [1, 2, 3, 4]);
        assert!(parse_rect("1,2,3").is_err());
    }

    #[test]
    fn files() {
        let d = std::env::temp_dir().join(format!("x86sim-compare-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (a, b, diff) = (d.join("a.png"), d.join("b.png"), d.join("d.png"));
        let mut px = vec![10u8; 8 * 8 * 3];
        write_png(&a, &px, 8, 8).unwrap();
        px[0] = 250;
        write_png(&b, &px, 8, 8).unwrap();
        let mut o = Opts { baseline: a.clone(), image: Some(b.clone()), threshold: Threshold::Pixels(0), diff: Some(diff.clone()), ..Default::default() };
        let r = compare(None, &o).unwrap();
        assert!(!r.pass);
        assert_eq!(r.changed, 1);
        assert!(diff.exists());
        o.masks = vec![[0, 0, 1, 1]];
        assert!(compare(None, &o).unwrap().pass);
        // a missing baseline: an error, or recorded
        o.baseline = d.join("new.png");
        assert!(compare(None, &o).is_err());
        o.record_missing = true;
        assert!(compare(None, &o).unwrap().recorded);
        assert!(d.join("new.png").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
