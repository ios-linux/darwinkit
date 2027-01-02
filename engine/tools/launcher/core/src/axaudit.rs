//! The accessibility audit (as Xcode's Accessibility Inspector audit / XCUIApplication.performAccessibilityAudit):
//! rules over the full snapshot (axinspect.rs, simax `tree full`) and the screen's pixels.
//!
//! Rules: missing-label (an interactive element or image with no label), label-not-readable (a label that is a file
//! name, an SF Symbol or an identifier), hit-region (a control under 44 x 44 pt; 60 on visionOS), contrast (WCAG ratio
//! of the text's color against what is behind it, sampled from the screenshot), text-clipped (a label cut off now),
//! dynamic-type (with `dynamic_type`: clipped or not growing at the largest accessibility text size, set with the
//! phone's content size for the check and put back), duplicate-label, hidden-interactive (a control or tap target
//! VoiceOver cannot reach), trait-mismatch (looks like a button, has no button trait).
use crate::ax::{self, El, Snapshot};
use crate::axinspect::{self, more};
use crate::instance::Instance;
use anyhow::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const RULES: &[&str] = &[
    "missing-label",
    "label-not-readable",
    "hit-region",
    "contrast",
    "text-clipped",
    "dynamic-type",
    "duplicate-label",
    "hidden-interactive",
    "trait-mismatch",
    "overlapping-frames",
    "zero-size-interactive",
    "rtl-layout",
    "dark-mode-contrast",
];

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Finding {
    pub rule: String,
    /// error, warning or info
    pub severity: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub r: Option<String>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// x, y, width, height in screen points
    pub frame: [f64; 4],
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    pub message: String,
    pub fix: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

/// `x86sim ax-audit --json`, MCP ax_audit: the accessibility audit of the screen
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Report {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    pub platform: String,
    /// the apps audited (bundle ids)
    pub apps: Vec<String>,
    pub screen: (f64, f64),
    pub checked: usize,
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
    pub findings: Vec<Finding>,
    pub rules: Vec<String>,
    /// Whether the simulator locale was live-toggled to RTL during this audit (always `false`
    /// today because iOS `devctl locale` takes effect on the next app launch; RTL checks audit
    /// the current layout & directional symbols honestly).
    pub rtl_toggled: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AuditOpts {
    /// re-check at the largest accessibility text size (changes the phone's content size for a few seconds)
    pub dynamic_type: bool,
    /// check RTL layout invariants (overflow, clipped trailing edges, unmirrored directional icons)
    pub rtl: bool,
    /// re-check contrast in Dark Mode (temporarily toggles simulator appearance to dark, then restores)
    pub dark_mode: bool,
    /// every layer (home screen, SpringBoard, status bar), not only the app in front
    pub all: bool,
    /// only these rules (default: all)
    pub rules: Vec<String>,
}

/// One element change detected by [`semantic_ui_diff`].
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct UiDiffChange {
    pub identity: String,
    pub role: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<String>,
    pub shift_pt: f64,
}

/// Semantic UI diff between two accessibility [`Snapshot`]s (label/value/state changes & layout shifts).
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct UiDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<UiDiffChange>,
    pub layout_shifts: usize,
    pub max_shift_pt: f64,
}

impl UiDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    pub fn text(&self) -> String {
        if self.is_empty() {
            return "ui_diff: no semantic UI changes".into();
        }
        let mut s = format!(
            "ui_diff: +{} added, -{} removed, ~{} changed (layout_shifts={}, max_shift={:.1}pt)\n",
            self.added.len(),
            self.removed.len(),
            self.changed.len(),
            self.layout_shifts,
            self.max_shift_pt
        );
        for a in &self.added {
            s += &format!("  + {a}\n");
        }
        for r in &self.removed {
            s += &format!("  - {r}\n");
        }
        for c in &self.changed {
            s += &format!("  ~ {} ({}): {}\n", c.identity, c.role, c.diffs.join(", "));
        }
        s
    }
}

fn semantic_key(e: &El) -> String {
    if let Some(id) = e.id.as_deref().filter(|s| !s.is_empty()) {
        return format!("{}#id:{id}", e.app);
    }
    if let Some(k) = e.key.as_deref().filter(|s| !s.is_empty()) {
        return format!("{}#key:{k}", e.app);
    }
    let lbl = e.label.as_deref().unwrap_or("").trim();
    if !lbl.is_empty() {
        return format!("{}#{}:{lbl}", e.app, e.role);
    }
    format!("{}#ref:{}", e.app, e.r)
}

/// Computes a semantic diff between `before` and `after`, matching elements by stable identity
/// (`id`, `key`, `(app, role, label)`, fallback `ref`) rather than raw list index.
pub fn semantic_ui_diff(before: &Snapshot, after: &Snapshot) -> UiDiff {
    let mut bmap: HashMap<String, &El> = HashMap::new();
    let mut amap: HashMap<String, &El> = HashMap::new();
    for e in before.elements.iter().filter(|e| !e.offscreen && !e.covered) {
        bmap.entry(semantic_key(e)).or_insert(e);
    }
    for e in after.elements.iter().filter(|e| !e.offscreen && !e.covered) {
        amap.entry(semantic_key(e)).or_insert(e);
    }
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut layout_shifts = 0usize;
    let mut max_shift_pt = 0.0f64;

    let mut keys: Vec<String> = bmap.keys().chain(amap.keys()).cloned().collect();
    keys.sort();
    keys.dedup();

    for k in keys {
        match (bmap.get(&k), amap.get(&k)) {
            (None, Some(a)) => added.push(format!("{k} ({})", a.role)),
            (Some(b), None) => removed.push(format!("{k} ({})", b.role)),
            (Some(b), Some(a)) => {
                let mut diffs = Vec::new();
                if b.label != a.label {
                    diffs.push(format!("label {:?} -> {:?}", b.label, a.label));
                }
                if b.value != a.value {
                    diffs.push(format!("value {:?} -> {:?}", b.value, a.value));
                }
                if b.enabled != a.enabled {
                    diffs.push(format!("enabled {} -> {}", b.enabled, a.enabled));
                }
                if b.selected != a.selected {
                    diffs.push(format!("selected {} -> {}", b.selected, a.selected));
                }
                if b.focused != a.focused {
                    diffs.push(format!("focused {} -> {}", b.focused, a.focused));
                }
                let shift = (0..4)
                    .map(|i| (a.frame[i] - b.frame[i]).abs())
                    .fold(0.0f64, f64::max);
                if shift > 2.0 {
                    layout_shifts += 1;
                    if shift > max_shift_pt {
                        max_shift_pt = shift;
                    }
                    diffs.push(format!(
                        "frame [{:.0},{:.0},{:.0},{:.0}] -> [{:.0},{:.0},{:.0},{:.0}]",
                        b.frame[0], b.frame[1], b.frame[2], b.frame[3],
                        a.frame[0], a.frame[1], a.frame[2], a.frame[3]
                    ));
                }
                if !diffs.is_empty() {
                    changed.push(UiDiffChange {
                        identity: k,
                        role: a.role.clone(),
                        diffs,
                        shift_pt: (shift * 10.0).round() / 10.0,
                    });
                }
            }
            (None, None) => {}
        }
    }
    UiDiff {
        added,
        removed,
        changed,
        layout_shifts,
        max_shift_pt: (max_shift_pt * 10.0).round() / 10.0,
    }
}

fn rect_overlap_area(a: &[f64; 4], b: &[f64; 4]) -> f64 {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    if x1 > x0 && y1 > y0 {
        (x1 - x0) * (y1 - y0)
    } else {
        0.0
    }
}

fn asymmetric_directional_icon(label: &str) -> bool {
    let low = label.trim().to_ascii_lowercase();
    [
        "chevron.left",
        "chevron.right",
        "arrow.left",
        "arrow.right",
        "arrow.backward",
        "arrow.forward",
        "ic_arrow_left",
        "ic_arrow_right",
    ]
    .iter()
    .any(|tok| low.contains(tok))
}

/// The screen in RGB, its size, and points -> pixels
pub struct Pixels {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
    pub sx: f64,
    pub sy: f64,
}

impl Pixels {
    pub fn from_png(png: &[u8], screen: (f64, f64)) -> Option<Pixels> {
        let mut d = png::Decoder::new(std::io::Cursor::new(png)).read_info().ok()?;
        let mut buf = vec![0; d.output_buffer_size()?];
        let info = d.next_frame(&mut buf).ok()?;
        let (w, h) = (info.width as usize, info.height as usize);
        let ch = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return None,
        };
        let mut rgb = Vec::with_capacity(w * h * 3);
        for p in buf[..w * h * ch].chunks(ch) {
            rgb.extend_from_slice(&p[..3]);
        }
        Some(Pixels { w, h, rgb, sx: w as f64 / screen.0.max(1.0), sy: h as f64 / screen.1.max(1.0) })
    }
}

/// WCAG 2 relative luminance
pub fn luminance(c: [u8; 3]) -> f64 {
    let f = |v: u8| {
        let s = v as f64 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2])
}

pub fn ratio(a: [u8; 3], b: [u8; 3]) -> f64 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The contrast of text inside a frame: the background is the most common color there; the text's color is the one
/// the app set (fg, blended over the background by its alpha) or, without it, the strongest of the pixels that differ
/// from the background (90th percentile: anti-aliased edges do not count). None: nothing drawn there that differs.
pub fn contrast_in(px: &Pixels, frame: &[f64; 4], fg: Option<[f64; 4]>) -> Option<(f64, [u8; 3], [u8; 3])> {
    let x0 = ((frame[0] * px.sx).floor().max(0.0) as usize).min(px.w);
    let y0 = ((frame[1] * px.sy).floor().max(0.0) as usize).min(px.h);
    let x1 = (((frame[0] + frame[2]) * px.sx).ceil().max(0.0) as usize).min(px.w);
    let y1 = (((frame[1] + frame[3]) * px.sy).ceil().max(0.0) as usize).min(px.h);
    if x1 <= x0 + 1 || y1 <= y0 + 1 {
        return None;
    }
    let n = (x1 - x0) * (y1 - y0);
    let step = ((n as f64 / 40000.0).sqrt().ceil() as usize).max(1);
    let mut hist: HashMap<u16, (u32, [u32; 3])> = HashMap::new();
    let mut all = Vec::new();
    for y in (y0..y1).step_by(step) {
        for x in (x0..x1).step_by(step) {
            let o = (y * px.w + x) * 3;
            let c = [px.rgb[o], px.rgb[o + 1], px.rgb[o + 2]];
            let k = (c[0] as u16 >> 4) << 8 | (c[1] as u16 >> 4) << 4 | c[2] as u16 >> 4;
            let e = hist.entry(k).or_insert((0, [0; 3]));
            e.0 += 1;
            for (acc, v) in e.1.iter_mut().zip(c) {
                *acc += v as u32;
            }
            all.push(c);
        }
    }
    let (cnt, sum) = hist.values().max_by_key(|v| v.0)?;
    let bg = [(sum[0] / cnt) as u8, (sum[1] / cnt) as u8, (sum[2] / cnt) as u8];
    let mut differ: Vec<(f64, [u8; 3])> = all.iter().map(|c| (ratio(*c, bg), *c)).filter(|(r, _)| *r > 1.15).collect();
    // a few samples of text in a wide frame are text too: a short label across an Apple TV's 1880 pt row covers
    // under 1% of it (the old floor); 0.25% and 8 samples still keep stray pixels out
    if differ.len() * 400 < all.len() || differ.len() < 8 {
        return None;
    }
    if let Some(f) = fg {
        let a = f[3].clamp(0.0, 1.0);
        let c = [0, 1, 2].map(|i| (f[i] * a + bg[i] as f64 * (1.0 - a)).round().clamp(0.0, 255.0) as u8);
        return Some((ratio(c, bg), c, bg));
    }
    differ.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (r, c) = differ[(differ.len() - 1) * 9 / 10];
    Some((r, c, bg))
}

fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

fn interactive(role: &str) -> bool {
    matches!(role, "button" | "link" | "switch" | "adjustable" | "textfield" | "searchfield" | "icon" | "popup" | "checkbox" | "radio")
}

/// A label that reads as a file name, an SF Symbol name or a developer's identifier rather than words
pub fn unreadable_label(l: &str) -> Option<&'static str> {
    let t = l.trim();
    if t.is_empty() || t.contains(' ') && !t.contains('_') {
        return None;
    }
    let lower = t.to_lowercase();
    for ext in [".png", ".jpg", ".jpeg", ".pdf", ".svg", ".heic", ".gif", ".webp", "@2x", "@3x"] {
        if lower.ends_with(ext) || lower.contains(&format!("{ext}.")) {
            return Some("a file name");
        }
    }
    let words: Vec<&str> = t.split('.').collect();
    if words.len() >= 2 && words.iter().all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())) && !t.contains(' ') {
        return Some("an SF Symbol or file name");
    }
    if t.contains('_') && !t.contains(' ') && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Some("an identifier (snake_case)");
    }
    if ["ic_", "icon_", "btn_", "img_", "image_", "button_", "ic-", "icon-", "btn-", "img-"].iter().any(|p| lower.starts_with(p)) {
        return Some("an image or identifier name");
    }
    // camelCase in one token with a lowercase word first: "settingsButton", "imgProfile" (not "iPhone", "macOS", "eBay")
    let first_up = t.find(|c: char| c.is_ascii_uppercase());
    let words_after = first_up.is_some_and(|i| t[i + 1..].chars().any(|c| c.is_ascii_lowercase()));
    if t.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && first_up.is_some_and(|i| i >= 3) && words_after && t.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some("an identifier (camelCase)");
    }
    None
}

fn finding(e: &El, rule: &str, sev: &str, message: String, fix: &str, detail: Value) -> Finding {
    Finding {
        rule: rule.into(),
        severity: sev.into(),
        r: Some(e.r.clone()),
        role: e.role.clone(),
        label: e.label.clone(),
        frame: e.frame,
        app: e.app.clone(),
        class: more(e, "class").and_then(Value::as_str).map(String::from),
        message,
        fix: fix.into(),
        detail,
    }
}

/// The elements an audit looks at: the app in front (or the home screen when no app is), every layer with `all`
pub fn in_scope(snap: &Snapshot, all: bool) -> Vec<&El> {
    let front = snap.front.first().cloned().unwrap_or_default();
    let has_app = snap.elements.iter().any(|e| e.app == front && e.layer == "app");
    snap.elements
        .iter()
        .filter(|e| !e.offscreen && !e.covered && e.role != "webview" && e.role != "key")
        .filter(|e| all || if has_app { e.app == front && e.layer == "app" } else { e.layer == "home" })
        .collect()
}

/// The rules on one snapshot (and its pixels for contrast). Pure: no phone needed (tests use it).
pub fn check(snap: &Snapshot, px: Option<&Pixels>, opts: &AuditOpts) -> (Vec<Finding>, usize) {
    let on = |r: &str| opts.rules.is_empty() || opts.rules.iter().any(|x| x == r);
    let els = in_scope(snap, opts.all);
    let mut out = Vec::new();
    let min_hit = match snap.platform.as_str() {
        "xros" => Some(60.0),
        "tvos" | "watchos" => None,
        _ => Some(44.0),
    };
    for e in &els {
        let label = e.label.as_deref().unwrap_or("").trim();
        let tap = more(e, "tap").and_then(Value::as_str);
        let class = more(e, "class").and_then(Value::as_str).unwrap_or("");
        // missing-label
        if on("missing-label") && label.is_empty() {
            if interactive(&e.role) {
                out.push(finding(
                    e,
                    "missing-label",
                    "error",
                    format!("{} has no accessibility label: VoiceOver says only \"{}\"", e.role, e.role),
                    "set accessibilityLabel (UIKit) / .accessibilityLabel(\"...\") (SwiftUI) to what it does, e.g. \"Add to Favorites\"",
                    Value::Null,
                ));
            } else if e.role == "image" {
                out.push(finding(
                    e,
                    "missing-label",
                    "warning",
                    "image has no description".into(),
                    "describe it with accessibilityLabel, or hide a decorative image (isAccessibilityElement = false / .accessibilityHidden(true))",
                    Value::Null,
                ));
            }
        }
        // label-not-readable
        if on("label-not-readable") && (interactive(&e.role) || e.role == "image") {
            if let Some(why) = unreadable_label(label) {
                out.push(finding(
                    e,
                    "label-not-readable",
                    "warning",
                    format!("label \"{label}\" looks like {why}: VoiceOver reads it as is"),
                    "give it a label in words (accessibilityLabel); an image named after its file gets its file name as the label",
                    Value::Null,
                ));
            }
        }
        // zero-size-interactive: visible enabled interactive control collapsed to <= 0.5 pt
        if on("zero-size-interactive") && interactive(&e.role) && e.enabled && e.layer != "status" && (e.frame[2] <= 0.5 || e.frame[3] <= 0.5) {
            out.push(finding(
                e,
                "zero-size-interactive",
                "error",
                format!("interactive {} has zero/collapsed frame ({:.1} x {:.1} pt)", e.role, e.frame[2], e.frame[3]),
                "give the control a non-zero intrinsic size or explicit minimum frame so users and VoiceOver can activate it",
                json!({"width": e.frame[2], "height": e.frame[3]}),
            ));
        }
        // hit-region
        if let (true, Some(min)) = (on("hit-region"), min_hit) {
            if interactive(&e.role) && e.role != "icon" && e.enabled && e.layer != "status" && e.frame[2] > 0.5 && e.frame[3] > 0.5 && (e.frame[2] < min - 0.5 || e.frame[3] < min - 0.5) {
                out.push(finding(
                    e,
                    "hit-region",
                    "warning",
                    format!("touch target {:.0} x {:.0} pt is smaller than {min:.0} x {min:.0} pt", e.frame[2], e.frame[3]),
                    "make the control (or its tappable area: contentEdgeInsets, a larger frame, .contentShape / .frame(minWidth:minHeight:)) at least 44 x 44 pt",
                    json!({"min": min}),
                ));
            }
        }
        // contrast
        if let (true, Some(px)) = (on("contrast"), px) {
            // controls only where the app's text color is known (a button's title): an image button's pixels are no text
            let fg_known = more(e, "fg").is_some();
            let texty = !label.is_empty() && (matches!(e.role.as_str(), "text" | "heading") || (fg_known && matches!(e.role.as_str(), "button" | "link" | "textfield" | "searchfield")));
            let area = e.frame[2] * e.frame[3];
            if texty && snap.platform != "xros" && area < snap.screen.0 * snap.screen.1 * 0.4 && e.layer != "status" {
                let fg = more(e, "fg").and_then(Value::as_array).map(|a| [0, 1, 2, 3].map(|i| a.get(i).and_then(Value::as_f64).unwrap_or(if i == 3 { 1.0 } else { 0.0 })));
                // text inside a cell: sample the cell where the label is (its frame comes with the label's)
                if let Some((r, c, bg)) = contrast_in(px, &e.frame, fg) {
                    let font = more(e, "font");
                    let size = font.and_then(|f| f["size"].as_f64());
                    let bold = font.and_then(|f| f["bold"].as_bool()).unwrap_or(false);
                    let large = size.map(|s| s >= 18.0 || (s >= 14.0 && bold)).unwrap_or(e.role == "heading");
                    let need = if large { 3.0 } else { 4.5 };
                    // the system tint (iOS 26+ blue #0088FF, older #007AFF) on white: Apple's own buttons, 3.5:1
                    let tint = fg.is_some() && matches!(hex(c).as_str(), "#0088FF" | "#007AFF");
                    if r < need {
                        out.push(finding(
                            e,
                            "contrast",
                            if tint {
                                "info"
                            } else if r < 3.0 {
                                "error"
                            } else {
                                "warning"
                            },
                            format!("contrast {r:.2}:1 ({} on {}) is under {need}:1 for {} text", hex(c), hex(bg), if large { "large" } else { "normal" }),
                            "darken (or lighten) the text or its background; system colors (label, secondaryLabel) adapt and pass",
                            json!({"ratio": (r * 100.0).round() / 100.0, "fg": hex(c), "bg": hex(bg), "need": need, "fg_from": if fg.is_some() { "app" } else { "pixels" }, "font_size": size}),
                        ));
                    }
                }
            }
        }
        // text-clipped (now)
        if on("text-clipped") {
            if let Some(t) = more(e, "truncated").and_then(Value::as_str) {
                out.push(finding(
                    e,
                    "text-clipped",
                    "warning",
                    format!("text is cut off: \"{}\"", t.chars().take(60).collect::<String>()),
                    "let the label wrap (numberOfLines = 0) and its container grow; avoid fixed heights",
                    Value::Null,
                ));
            }
        }
        // trait-mismatch
        if on("trait-mismatch") && !interactive(&e.role) && e.enabled {
            let why = if class == "UIButton" || class.ends_with("Button") && tap.is_some() {
                Some(format!("a {class} without the button trait"))
            } else {
                tap.map(|t| format!("it takes taps ({}) but has no button trait", if t == "control" { "a UIControl" } else { "a tap gesture recognizer" }))
            };
            if let Some(w) = why {
                out.push(finding(
                    e,
                    "trait-mismatch",
                    "warning",
                    format!("looks like a button: {w}; VoiceOver says \"{}\" without \"button\"", if label.is_empty() { &e.role } else { label }),
                    "add the button trait (accessibilityTraits.insert(.button) / .accessibilityAddTraits(.isButton)) or use a Button",
                    Value::Null,
                ));
            }
        }
        // rtl-layout: horizontal screen overflow / clipping and unmirrored directional symbols
        if on("rtl-layout") && opts.rtl && e.layer != "status" && snap.screen.0 > 0.0 {
            let left_clip = e.frame[0] < -1.0;
            let right_clip = e.frame[0] + e.frame[2] > snap.screen.0 + 1.0;
            if left_clip || right_clip {
                out.push(finding(
                    e,
                    "rtl-layout",
                    "warning",
                    format!(
                        "{} overflows screen width {:.0} pt in RTL layout (x={:.0}..{:.0})",
                        e.role,
                        snap.screen.0,
                        e.frame[0],
                        e.frame[0] + e.frame[2]
                    ),
                    "use leading/trailing constraints (leadingAnchor/trailingAnchor, HStack/padding(.leading)) instead of fixed left/right offsets",
                    json!({"screen_w": snap.screen.0, "left_clip": left_clip, "right_clip": right_clip}),
                ));
            }
            if !label.is_empty() && asymmetric_directional_icon(label) {
                out.push(finding(
                    e,
                    "rtl-layout",
                    "info",
                    format!("directional icon label \"{label}\" may need RTL mirroring (imageFlippedForRightToLeftLayoutDirection)"),
                    "prefer semantic directional assets or enable flipsForRightToLeftLayoutDirection",
                    json!({"directional": true}),
                ));
            }
        }
    }
    // overlapping-frames: pairs of visible interactive controls colliding in the same layer/app
    if on("overlapping-frames") {
        let mut inter: Vec<&El> = els
            .iter()
            .copied()
            .filter(|e| interactive(&e.role) && e.enabled && e.layer != "status" && e.frame[2] > 0.5 && e.frame[3] > 0.5)
            .collect();
        inter.sort_by(|a, b| a.frame[1].total_cmp(&b.frame[1]).then(a.frame[0].total_cmp(&b.frame[0])));
        for i in 0..inter.len() {
            let a = inter[i];
            let area_a = a.frame[2] * a.frame[3];
            for b in inter.iter().skip(i + 1) {
                if a.app != b.app || a.layer != b.layer || (!a.oid.is_empty() && a.oid == b.oid) {
                    continue;
                }
                if b.frame[1] >= a.frame[1] + a.frame[3] {
                    break;
                }
                let inter_area = rect_overlap_area(&a.frame, &b.frame);
                if inter_area <= 0.0 {
                    continue;
                }
                let min_area = area_a.min(b.frame[2] * b.frame[3]);
                let frac = inter_area / min_area.max(1.0);
                if frac > 0.20 {
                    let sev = if frac >= 0.50 { "error" } else { "warning" };
                    out.push(finding(
                        a,
                        "overlapping-frames",
                        sev,
                        format!(
                            "overlaps @{} {} by {:.0}% ({:.0} sq pt)",
                            b.r,
                            b.role,
                            frac * 100.0,
                            inter_area
                        ),
                        "separate interactive controls using stack spacing or Auto Layout constraints so touch targets do not collide",
                        json!({"other_ref": b.r, "other_frame": b.frame, "overlap_ratio": (frac * 100.0).round() / 100.0}),
                    ));
                }
            }
        }
    }
    // duplicate-label: interactive elements of one app that VoiceOver names the same
    if on("duplicate-label") {
        let mut groups: HashMap<(String, String, String), Vec<&El>> = HashMap::new();
        for e in els.iter().filter(|e| interactive(&e.role)) {
            if let Some(l) = e.label.as_deref().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()) {
                groups.entry((e.app.clone(), e.role.clone(), l)).or_default().push(e);
            }
        }
        let mut keys: Vec<_> = groups.keys().cloned().collect();
        keys.sort();
        for k in keys {
            let g = &groups[&k];
            if g.len() < 2 {
                continue;
            }
            let refs: Vec<String> = g.iter().map(|e| format!("@{}", e.r)).collect();
            // in different containers (a row's own Delete): still the same words to VoiceOver, but less of a problem
            let containers: std::collections::HashSet<_> = g.iter().map(|e| e.container.clone()).collect();
            let sev = if containers.len() == g.len() && containers.iter().all(|c| c.is_some()) { "info" } else { "warning" };
            for e in g {
                out.push(finding(
                    e,
                    "duplicate-label",
                    sev,
                    format!("{} {}s are labelled \"{}\" ({})", g.len(), k.1, e.label.as_deref().unwrap_or(""), refs.join(", ")),
                    "make each label say what is different (\"Delete Photo 3\"), or add a hint / value",
                    json!({"same": refs}),
                ));
            }
        }
    }
    // hidden-interactive (simax's scan: interactive views out of VoiceOver's reach)
    if on("hidden-interactive") {
        let front = snap.front.first().cloned().unwrap_or_default();
        for h in &snap.hidden {
            let app = h["app"].as_str().unwrap_or("");
            if !opts.all && app != front {
                continue;
            }
            let f = ax::rect4(&h["frame"]);
            out.push(Finding {
                rule: "hidden-interactive".into(),
                severity: "error".into(),
                r: None,
                role: h["kind"].as_str().unwrap_or("view").into(),
                label: h["label"].as_str().map(String::from),
                frame: f,
                app: app.into(),
                class: h["class"].as_str().map(String::from),
                message: format!(
                    "{} {} at ({:.0},{:.0}) {:.0}x{:.0} takes taps but VoiceOver cannot reach it: {}",
                    if h["kind"] == "control" { "control" } else { "view with a tap gesture" },
                    h["class"].as_str().unwrap_or(""),
                    f[0],
                    f[1],
                    f[2],
                    f[3],
                    h["why"].as_str().unwrap_or("")
                ),
                fix: "make it an accessibility element with a label and the button trait (isAccessibilityElement = true), or remove accessibilityElementsHidden".into(),
                detail: json!({"controller": h["controller"], "oid": h["oid"]}),
            });
        }
    }
    let n = els.len();
    (out, n)
}

fn content_size(inst: &Instance, value: Option<&str>) -> Result<String> {
    let mut a = vec!["content_size".to_string()];
    a.extend(value.map(String::from));
    let t = crate::devctl::run_captured(&inst.dir, "ui", &a, &|| false).map_err(|e| anyhow::anyhow!("content_size: {e}"))?;
    Ok(t.trim().lines().last().unwrap_or("").to_string())
}

fn appearance(inst: &Instance, value: Option<&str>) -> Result<String> {
    let mut a = vec!["appearance".to_string()];
    a.extend(value.map(String::from));
    let t = crate::devctl::run_captured(&inst.dir, "ui", &a, &|| false).map_err(|e| anyhow::anyhow!("appearance: {e}"))?;
    Ok(t.trim().lines().last().unwrap_or("").to_string())
}

/// Dark Mode contrast pass: temporarily switches simulator appearance to dark, runs contrast audit, and restores.
fn dark_mode_contrast(inst: &Instance, opts: &AuditOpts) -> Result<Vec<Finding>> {
    let was = appearance(inst, None).unwrap_or_else(|_| "light".into());
    let was = if was.is_empty() { "light".to_string() } else { was };
    let need_switch = !was.eq_ignore_ascii_case("dark");
    if need_switch {
        appearance(inst, Some("dark"))?;
        ax::settle(inst, Duration::from_millis(500), Duration::from_secs(5));
    }
    let res = (|| -> Result<Vec<Finding>> {
        let snap = axinspect::inspect(inst, false)?;
        let div = inst.scale.round().max(1.0) as u32;
        let px = ax::screenshot(inst, div).ok().and_then(|(png, _, _)| Pixels::from_png(&png, snap.screen));
        let sub_opts = AuditOpts {
            all: opts.all,
            rules: vec!["contrast".into()],
            ..Default::default()
        };
        let (mut fs, _) = check(&snap, px.as_ref(), &sub_opts);
        for f in &mut fs {
            f.rule = "dark-mode-contrast".into();
            f.message = format!("[dark mode] {}", f.message);
        }
        Ok(fs)
    })();
    if need_switch {
        let _ = appearance(inst, Some(&was));
        ax::settle(inst, Duration::from_millis(400), Duration::from_secs(4));
    }
    res
}

pub const LARGEST: &str = "accessibility-extra-extra-extra-large";

/// The audit of the phone's screen now
pub fn audit(inst: &Instance, opts: &AuditOpts) -> Result<Report> {
    let t0 = Instant::now();
    let snap = axinspect::inspect(inst, false)?;
    let mut notes = Vec::new();
    let on = |r: &str| opts.rules.is_empty() || opts.rules.iter().any(|x| x == r);
    let px = if on("contrast") && snap.platform != "xros" {
        ax::settle(inst, Duration::from_millis(150), Duration::from_millis(1500));
        let div = inst.scale.round().max(1.0) as u32;
        ax::screenshot(inst, div).ok().and_then(|(png, _, _)| Pixels::from_png(&png, snap.screen))
    } else {
        None
    };
    if snap.platform == "xros" {
        notes.push("Vision Pro: frames are window points (no contrast check: the window's place on the display is not known)".into());
    }
    if matches!(snap.platform.as_str(), "tvos" | "watchos") {
        notes.push(format!("{}: no hit-region check (the focus engine / the watch's own sizes)", snap.platform));
    }
    let (mut findings, checked) = check(&snap, px.as_ref(), opts);
    if opts.rtl && on("rtl-layout") {
        notes.push(
            "rtl-layout: audited current frames and directional symbols without live RTL locale restart (rtl_toggled=false; set RTL via 'x86sim locale --language ar --locale ar_SA' and relaunch the app for full UIKit/SwiftUI mirroring)".into(),
        );
    }
    if opts.dark_mode && on("dark-mode-contrast") && snap.platform != "xros" {
        match dark_mode_contrast(inst, opts) {
            Ok(mut f) => findings.append(&mut f),
            Err(e) => notes.push(format!("dark mode contrast check failed: {e:#}")),
        }
    }
    if opts.dynamic_type && on("dynamic-type") {
        match dynamic_type(inst, &snap, opts) {
            Ok(mut f) => findings.append(&mut f),
            Err(e) => notes.push(format!("dynamic type check failed: {e:#}")),
        }
    } else if on("dynamic-type") {
        notes.push("dynamic type: only text cut off now was checked (dynamic_type=true re-checks at the largest accessibility text size)".into());
    }
    if snap.elements.iter().any(|e| more(e, "class").and_then(Value::as_str).is_some_and(|c| c.contains("SwiftUI"))) {
        notes.push("SwiftUI views: text color, font and truncation are read from UIKit labels only (contrast from pixels)".into());
    }
    let rank = |s: &str| match s {
        "error" => 0,
        "warning" => 1,
        _ => 2,
    };
    findings.sort_by(|a, b| rank(&a.severity).cmp(&rank(&b.severity)).then(a.frame[1].total_cmp(&b.frame[1])).then(a.frame[0].total_cmp(&b.frame[0])));
    let mut apps: Vec<String> = in_scope(&snap, opts.all).iter().map(|e| e.app.clone()).collect();
    apps.sort();
    apps.dedup();
    let count = |s: &str| findings.iter().filter(|f| f.severity == s).count();
    Ok(Report {
        schema: Default::default(),
        phone: inst.name.clone(),
        platform: snap.platform.clone(),
        apps,
        screen: snap.screen,
        checked,
        errors: count("error"),
        warnings: count("warning"),
        infos: count("info"),
        rules: RULES.iter().filter(|r| on(r)).map(|r| r.to_string()).collect(),
        rtl_toggled: false,
        findings,
        notes,
        ms: t0.elapsed().as_millis() as u64,
    })
}

/// Dynamic Type: the screen again at the largest accessibility size (the phone's setting, put back after)
fn dynamic_type(inst: &Instance, before: &Snapshot, opts: &AuditOpts) -> Result<Vec<Finding>> {
    let was = content_size(inst, None)?;
    let was = if was.is_empty() { "large".to_string() } else { was };
    content_size(inst, Some(LARGEST))?;
    // apps relayout on the notification: wait for the screen to settle
    ax::settle(inst, Duration::from_millis(600), Duration::from_secs(6));
    let big = axinspect::inspect(inst, false);
    let restore = content_size(inst, Some(&was));
    ax::settle(inst, Duration::from_millis(400), Duration::from_secs(4));
    let big = big?;
    restore?;
    let old: HashMap<&str, &El> = before.elements.iter().map(|e| (e.r.as_str(), e)).collect();
    let mut out = Vec::new();
    for e in in_scope(&big, opts.all) {
        let prev = old.get(e.r.as_str());
        if let Some(t) = more(e, "truncated").and_then(Value::as_str) {
            if prev.is_none_or(|p| more(p, "truncated").is_none()) {
                out.push(finding(
                    e,
                    "dynamic-type",
                    "warning",
                    format!("text is cut off at the largest text size: \"{}\"", t.chars().take(60).collect::<String>()),
                    "let the label wrap (numberOfLines = 0), grow its container (self-sizing cells, no fixed heights) and stack side-by-side content vertically at accessibility sizes",
                    json!({"content_size": LARGEST}),
                ));
            }
        }
        // the font did not grow
        if let (Some(p), Some(f1)) = (prev, more(e, "font").and_then(|f| f["size"].as_f64())) {
            if let Some(f0) = more(p, "font").and_then(|f| f["size"].as_f64()) {
                if (f1 - f0).abs() < 0.5 && more(e, "dynamic_type").and_then(Value::as_bool) == Some(false) {
                    out.push(finding(
                        e,
                        "dynamic-type",
                        "warning",
                        format!("text stays {f0:.0} pt at the largest text size (Dynamic Type not supported)"),
                        "use a text style font (UIFont.preferredFont(forTextStyle:) / UIFontMetrics) and adjustsFontForContentSizeCategory = true; SwiftUI: .font(.body)",
                        json!({"size": f0, "content_size": LARGEST}),
                    ));
                }
            }
        }
    }
    Ok(out)
}

impl Report {
    pub fn text(&self) -> String {
        let mut s = format!(
            "accessibility audit of {} on {}: {} error{}, {} warning{}, {} info ({} elements, {} ms)\n",
            if self.apps.is_empty() { "?".into() } else { self.apps.join(", ") },
            self.phone,
            self.errors,
            if self.errors == 1 { "" } else { "s" },
            self.warnings,
            if self.warnings == 1 { "" } else { "s" },
            self.infos,
            self.checked,
            self.ms
        );
        for f in &self.findings {
            let at = format!("({:.0},{:.0} {:.0}x{:.0})", f.frame[0], f.frame[1], f.frame[2], f.frame[3]);
            let who = match &f.r {
                Some(r) => format!("@{r} {}", f.role),
                None => f.class.clone().unwrap_or_else(|| f.role.clone()),
            };
            s += &format!("{:7} {:18} {who} {at}: {}\n        fix: {}\n", f.severity, f.rule, f.message, f.fix);
        }
        for n in &self.notes {
            s += &format!("note: {n}\n");
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(r: &str, role: &str, label: Option<&str>, frame: [f64; 4]) -> El {
        El { r: r.into(), role: role.into(), label: label.map(String::from), frame, enabled: true, app: "a".into(), layer: "app".into(), ..Default::default() }
    }

    #[test]
    fn labels_that_are_names() {
        assert!(unreadable_label("ic_star_fill").is_some());
        assert!(unreadable_label("star.fill").is_some());
        assert!(unreadable_label("profile@2x.png").is_some());
        assert!(unreadable_label("settingsButton").is_some());
        assert!(unreadable_label("Settings").is_none());
        assert!(unreadable_label("Add to Favorites").is_none());
        assert!(unreadable_label("Wi-Fi").is_none());
        assert!(unreadable_label("iPhone").is_none());
        assert!(unreadable_label("macOS").is_none());
        assert!(unreadable_label("imgProfile").is_some());
    }

    #[test]
    fn wcag_ratio() {
        assert!((ratio([0, 0, 0], [255, 255, 255]) - 21.0).abs() < 0.01);
        assert!((ratio([118, 118, 118], [255, 255, 255]) - 4.54).abs() < 0.05);
    }

    #[test]
    fn rules_on_a_snapshot() {
        let mut snap = Snapshot { platform: "ios".into(), screen: (390.0, 844.0), front: vec!["a".into()], ..Default::default() };
        snap.elements = vec![
            el("e1", "button", None, [10.0, 10.0, 30.0, 30.0]),
            el("e2", "button", Some("ic_close"), [100.0, 10.0, 50.0, 50.0]),
            el("e3", "button", Some("Save"), [10.0, 100.0, 100.0, 44.0]),
            el("e4", "button", Some("Save"), [10.0, 200.0, 100.0, 44.0]),
            El { more: Some(json!({"tap": "gesture", "class": "UIImageView"})), ..el("e5", "image", Some("Profile"), [10.0, 300.0, 60.0, 60.0]) },
        ];
        snap.hidden = vec![json!({"app": "a", "kind": "gesture", "class": "UIImageView", "frame": [0, 400, 50, 50], "why": "x"})];
        let (f, n) = check(&snap, None, &AuditOpts::default());
        assert_eq!(n, 5);
        let has = |rule: &str, r: Option<&str>| f.iter().any(|x| x.rule == rule && x.r.as_deref() == r);
        assert!(has("missing-label", Some("e1")));
        assert!(has("hit-region", Some("e1")));
        assert!(has("label-not-readable", Some("e2")));
        assert!(has("duplicate-label", Some("e3")) && has("duplicate-label", Some("e4")));
        assert!(has("trait-mismatch", Some("e5")));
        assert!(has("hidden-interactive", None));
        assert!(!has("hit-region", Some("e3")));
    }

    #[test]
    fn contrast_from_pixels() {
        // white background, a grey bar of "text" (#AAAAAA: 2.3:1)
        let (w, h) = (100usize, 40usize);
        let mut rgb = vec![255u8; w * h * 3];
        for y in 15..25 {
            for x in 10..60 {
                let o = (y * w + x) * 3;
                rgb[o..o + 3].copy_from_slice(&[0xAA, 0xAA, 0xAA]);
            }
        }
        let px = Pixels { w, h, rgb, sx: 1.0, sy: 1.0 };
        let (r, fg, bg) = contrast_in(&px, &[0.0, 0.0, 100.0, 40.0], None).unwrap();
        assert_eq!(bg, [255, 255, 255]);
        assert_eq!(fg, [0xAA, 0xAA, 0xAA]);
        assert!((r - 2.32).abs() < 0.05, "{r}");
    }

    #[test]
    fn full_matrix_overlap_zero_size_rtl_and_semantic_ui_diff() {
        let mut snap = Snapshot {
            platform: "ios".into(),
            screen: (390.0, 844.0),
            front: vec!["a".into()],
            ..Default::default()
        };
        snap.elements = vec![
            el("e1", "button", Some("Buy"), [10.0, 100.0, 100.0, 44.0]),
            el("e2", "button", Some("Cancel"), [40.0, 105.0, 100.0, 44.0]),
            el("e3", "button", Some("Collapsed"), [10.0, 200.0, 0.0, 44.0]),
            el("e4", "button", Some("chevron.left"), [350.0, 300.0, 60.0, 44.0]),
        ];
        let opts = AuditOpts {
            rtl: true,
            ..Default::default()
        };
        let (f, _) = check(&snap, None, &opts);
        assert!(f.iter().any(|x| x.rule == "overlapping-frames" && x.r.as_deref() == Some("e1")));
        assert!(f.iter().any(|x| x.rule == "zero-size-interactive" && x.r.as_deref() == Some("e3") && x.severity == "error"));
        assert!(f.iter().any(|x| x.rule == "rtl-layout" && x.r.as_deref() == Some("e4") && x.message.contains("overflows")));
        assert!(f.iter().any(|x| x.rule == "rtl-layout" && x.r.as_deref() == Some("e4") && x.message.contains("mirroring")));

        // Semantic UI diff detects added, removed, value change, and layout shift
        let mut after = snap.clone();
        after.elements.retain(|e| e.r != "e3");
        after.elements[0].frame[1] += 24.0;
        after.elements[0].enabled = false;
        after.elements.push(el("e5", "text", Some("Error banner"), [10.0, 500.0, 300.0, 30.0]));
        let diff = semantic_ui_diff(&snap, &after);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.removed.len(), 1);
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.layout_shifts, 1);
        assert!((diff.max_shift_pt - 24.0).abs() < 0.01);
        assert!(diff.text().contains("layout_shifts=1"));
    }

    #[test]
    fn contrast_short_text_in_wide_frame() {
        // "Low contrast text" on an Apple TV: #BBBBBB glyphs over 120 of the frame's 1880 points (0.7% of its pixels)
        let (w, h) = (1880usize, 24usize);
        let mut rgb = vec![255u8; w * h * 3];
        for y in 10..14 {
            for x in (0..120).filter(|x| x % 3 != 0) {
                let o = (y * w + x) * 3;
                rgb[o..o + 3].copy_from_slice(&[0xBB, 0xBB, 0xBB]);
            }
        }
        let px = Pixels { w, h, rgb, sx: 1.0, sy: 1.0 };
        let (r, _, bg) = contrast_in(&px, &[0.0, 0.0, 1880.0, 24.0], Some([187.0, 187.0, 187.0, 1.0])).unwrap();
        assert_eq!(bg, [255, 255, 255]);
        assert!(r < 2.0, "{r}");
    }
}
