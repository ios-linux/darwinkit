//! Permission prompts answered as a tester would (x86sim dismiss, tests/apps/run.sh): the screen read by tesseract
//! (also inverted, for light text on a dark alert), the allowing button tapped. Preference: the location prompt's
//! "Allow While Using App", then a lone "Allow" (notifications, TCC).
use std::path::Path;
use std::process::Command;

/// The button to tap: (rank, x, y, the words of its line), x/y in the frame's pixels. rank 2: "Allow While Using
/// App", 1: a lone "Allow", 0.5: the mirror image of "Don't Allow" (the left button of a two-button prompt) when OCR
/// missed the right one.
#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    pub rank: f64,
    pub x: f64,
    pub y: f64,
    pub text: String,
}

struct Word {
    text: String,
    left: f64,
    top: f64,
    width: f64,
    height: f64,
}

/// Picks the button from tesseract TSV outputs (one per image read) of a screen `w` pixels wide
pub fn pick(tsvs: &[String], w: f64) -> Option<Button> {
    // words grouped by (image, block, paragraph, line), in the order lines first appear
    let mut keys: Vec<(usize, i64, i64, i64)> = vec![];
    let mut lines: std::collections::HashMap<(usize, i64, i64, i64), Vec<Word>> = Default::default();
    for (k, out) in tsvs.iter().enumerate() {
        for line in out.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() != 12 || f[11].trim().is_empty() || f[2].is_empty() || !f[2].chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let n = |i: usize| f[i].trim().parse::<i64>().ok();
            let (Some(b), Some(p), Some(l), Some(left), Some(top), Some(wd), Some(ht)) = (n(2), n(3), n(4), n(6), n(7), n(8), n(9)) else { continue };
            let key = (k, b, p, l);
            lines
                .entry(key)
                .or_insert_with(|| {
                    keys.push(key);
                    vec![]
                })
                .push(Word { text: f[11].trim().to_string(), left: left as f64, top: top as f64, width: wd as f64, height: ht as f64 });
        }
    }
    let mut best: Option<Button> = None;
    for key in keys {
        let ws = lines.get_mut(&key).unwrap();
        ws.sort_by(|a, b| a.left.total_cmp(&b.left));
        let all = ws.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
        for (i, wd) in ws.iter().enumerate() {
            if wd.text.trim_matches(['.', ',']) != "Allow" {
                continue;
            }
            if i > 0 && ws[i - 1].text.to_lowercase().starts_with("don") {
                // "Don't Allow": its mirror image is "Allow", in case OCR missed that one
                let mid = wd.left + wd.width / 2.0;
                if mid < w / 2.0 && best.as_ref().is_none_or(|b| b.rank < 0.5) {
                    best = Some(Button { rank: 0.5, x: w - mid, y: wd.top + wd.height / 2.0, text: format!("(mirror of) {all}") });
                }
                continue;
            }
            let nxt = ws.get(i + 1).map(|w| w.text.as_str()).unwrap_or("");
            if i == 0 && ws.len() > 1 && !matches!(nxt, "While" | "Full") {
                continue; // "Allow “Maps” to use ..." (the title) or "Allow Once"
            }
            let rank = if nxt == "While" { 2.0 } else { 1.0 };
            let right = match ws.get(i + 2) {
                Some(w2) if rank == 2.0 => w2.left + w2.width,
                _ => wd.left + wd.width,
            };
            let x = (wd.left + right) / 2.0;
            let y = wd.top + wd.height / 2.0;
            // a lone "Allow": the right-hand one (notification prompts put "Don't Allow" on the left, and OCR can drop
            // the "Don't")
            if best.as_ref().is_none_or(|b| rank > b.rank || (rank == b.rank && x > b.x)) {
                best = Some(Button { rank, x, y, text: all.clone() });
            }
        }
    }
    best
}

/// The newest frame read by tesseract (and its inverse); None without a frame, tesseract or a button. `scratch`: where
/// the PNGs go (simtouch-dismiss.png) and where a tessdata/eng.traineddata is used if the system has none.
pub fn find_allow_button(ring: &Path, dump: &Path, scratch: &Path) -> Option<Button> {
    let f = crate::ring::latest_frame(ring, dump)?;
    if (f.stride as usize) < f.w as usize * 4 || f.bgra.len() < f.stride as usize * f.h as usize {
        return None;
    }
    let _ = std::fs::create_dir_all(scratch);
    let png = scratch.join("simtouch-dismiss.png");
    let inv = scratch.join("simtouch-dismiss.png.inv.png");
    std::fs::write(&png, f.png(0).ok()?).ok()?;
    let mut neg = f.bgra.clone();
    for (i, b) in neg.iter_mut().enumerate() {
        if i % 4 != 3 {
            *b = 255 - *b;
        }
    }
    let _ = std::fs::write(&inv, crate::ring::Frame { bgra: neg, ..f }.png(0).ok()?);
    let td = scratch.join("tessdata");
    let ocr = |p: &Path| -> String {
        let mut c = Command::new("tesseract");
        c.arg(p).args(["stdout", "-c", "tessedit_create_tsv=1"]).stderr(std::process::Stdio::null());
        if td.join("eng.traineddata").exists() {
            c.env("TESSDATA_PREFIX", &td);
        }
        c.output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    };
    let outs = [ocr(&png), ocr(&inv)];
    pick(&outs, f.w as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tsv(words: &[(i64, i64, &str, i64, i64, i64)]) -> String {
        // (block, line, text, left, width, top)
        let mut s = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n".to_string();
        for (i, (b, l, t, left, w, top)) in words.iter().enumerate() {
            s += &format!("5\t1\t{b}\t1\t{l}\t{}\t{left}\t{top}\t{w}\t40\t95.0\t{t}\n", i + 1);
        }
        s
    }

    #[test]
    fn location_prompt_prefers_while_using() {
        let t = tsv(&[
            (1, 1, "Allow", 100, 80, 50),
            (1, 1, "“Maps”", 190, 90, 50),
            (2, 1, "Allow", 300, 80, 900),
            (2, 1, "Once", 390, 80, 900),
            (3, 1, "Allow", 300, 80, 1000),
            (3, 1, "While", 390, 80, 1000),
            (3, 1, "Using", 480, 80, 1000),
            (4, 1, "Don't", 300, 80, 1100),
            (4, 1, "Allow", 390, 80, 1100),
        ]);
        let b = pick(&[t], 1206.0).unwrap();
        assert_eq!((b.rank, b.x, b.y), (2.0, (300.0 + 560.0) / 2.0, 1020.0));
        assert_eq!(b.text, "Allow While Using");
    }

    #[test]
    fn lone_allow_and_mirror() {
        // notification prompt: "Don't Allow" left, "Allow" right (the rightmost lone Allow wins)
        let t = tsv(&[(1, 1, "Don't", 200, 80, 1500), (1, 1, "Allow", 290, 80, 1500), (1, 1, "Allow", 800, 80, 1500)]);
        let b = pick(&[t], 1206.0).unwrap();
        assert_eq!((b.rank, b.x), (1.0, 840.0));
        // OCR missed the right button: the mirror of "Don't Allow"
        let t = tsv(&[(1, 1, "Don't", 200, 80, 1500), (1, 1, "Allow", 290, 80, 1500)]);
        let b = pick(&["".into(), t], 1206.0).unwrap();
        assert_eq!((b.rank, b.x, b.y), (0.5, 1206.0 - 330.0, 1520.0));
        assert_eq!(b.text, "(mirror of) Don't Allow");
        assert!(pick(&[tsv(&[(1, 1, "Cancel", 10, 10, 10)])], 1206.0).is_none());
    }
}
