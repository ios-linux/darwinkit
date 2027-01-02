//! Agents' view of a phone: the screen as text (accessibility elements with stable refs) and actions on elements.
//!
//! The guest side is host/simax (libsimax.dylib, dlopened by libsimshim in every process with UIKit): each application
//! listens on `<ring dir>/x86sim-ax-<udid>-<pid>.sock` and keeps `<...>.fg` while it is on screen, so a snapshot asks
//! only the processes on screen (front app(s), SpringBoard, view services), in parallel, and never waits on a
//! suspended app. Protocol: docs/protocols/SIMAX.md.
//!
//! Refs (`@e12`) are kept per phone in `<state dir>/ax-refs.json`: an element keeps its ref across snapshots (and
//! across CLI invocations) while it is the same element (same object, else same app + role + id / label), so an agent
//! can act on a ref it saw several steps ago. Actions (tap, type, scroll, ...) settle on the frame ring (no new frame
//! for a moment) and answer with the screen that follows.
use crate::hid::{self, Hid};
use crate::instance::Instance;
use crate::json::Schema;
use crate::ring::Ring;
use anyhow::{anyhow, bail, Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const SPRINGBOARD: &str = "com.apple.springboard";
const INPUT_UI: &str = "com.apple.InputUI";
/// The system shells that are not apps, per platform: SpringBoard (iOS / iPadOS), PineBoard (tvOS's SpringBoard:
/// alerts), Carousel (watchOS: the app grid, the time over apps), visionOS's SurfBoard; the homes that are apps of
/// their own: tvOS's HeadBoard (TVSystemUIService: its clock corner), a watch face (com.apple.clockface), visionOS's
/// Home View (RealityLauncher; RealityHUD: the Home / Control Center buttons)
pub(crate) const SHELLS: &[&str] = &[SPRINGBOARD, "com.apple.PineBoard", "com.apple.Carousel", "com.apple.SurfBoard"];
const TV_HOME: &str = "com.apple.HeadBoard";
const WATCH_FACE: &str = "com.apple.clockface";
const XR_HOME: &str = "com.apple.RealityLauncher";
const XR_HUD: &str = "com.apple.RealityHUD";
const TV_SYSTEM_UI: &str = "com.apple.TVSystemUIService";

fn is_shell(bundle: &str) -> bool {
    SHELLS.contains(&bundle) || [TV_HOME, TV_SYSTEM_UI, WATCH_FACE, XR_HOME, XR_HUD].contains(&bundle) || is_wallpaper(bundle)
}

/// A wallpaper's process: iOS 27's home and lock screen poster extensions (com.apple.MercuryPoster, PosterBoard, the
/// photo / emoji / gradient posters) draw under SpringBoard with a foreground scene of their own; never the app in front
fn is_wallpaper(bundle: &str) -> bool {
    bundle.contains("Poster")
}

/// Out-of-process Apple ExtensionKit / ViewService pickers (Photos, Contacts, DocumentManager, FileProvider,
/// Sharing) hosted inside another app's scene: their process often stays `state="active"` while presented or briefly
/// after dismissal, so they must never outrank a real foreground app in `snap.front[0]` or `front_space`.
fn is_remote_service(bundle: &str) -> bool {
    bundle.starts_with("com.apple.DocumentManager")
        || bundle.starts_with("com.apple.FileProvider")
        || bundle.starts_with("com.apple.CloudDocs")
        || bundle.starts_with("com.apple.mobileslideshow.photospicker")
        || bundle.starts_with("com.apple.Photos.PhotosPicker")
        || bundle.starts_with("com.apple.PhotosUI")
        || bundle.starts_with("com.apple.ContactsUI")
        || bundle.starts_with("com.apple.Sharing")
        || (bundle.starts_with("com.apple.")
            && (bundle.ends_with("ViewService") || bundle.ends_with(".photospicker")))
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_true(b: &bool) -> bool {
    *b
}
fn yes() -> bool {
    true
}
fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// One element on screen. Frames are in screen points (UIKit's, of the current interface orientation).
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct El {
    #[serde(rename = "ref")]
    pub r: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub href: Option<String>,
    /// x, y, width, height
    pub frame: [f64; 4],
    #[serde(skip_serializing_if = "is_true", default = "yes")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub selected: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub focused: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub offscreen: bool,
    /// under another app's window (iPadOS windowed apps / Stage Manager): not visible, a touch there hits that window
    #[serde(skip_serializing_if = "is_false", default)]
    pub covered: bool,
    #[serde(skip_serializing_if = "is_false", default)]
    pub web: bool,
    /// the app (bundle id) whose process draws it
    pub app: String,
    pub pid: u32,
    /// where it is: "app", "system" (SpringBoard over everything: alerts, banners, Control Center, app switcher),
    /// "window" (SpringBoard's chrome of iPadOS app windows: window controls, resize grabbers, the windows behind),
    /// "home" (home screen, dock, App Library), "status" (status bar)
    pub layer: String,
    /// the window it is in (class name)
    pub window: String,
    /// the process-local object (simax's oid): the same object keeps its ref
    pub oid: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub container: Option<String>,
    /// the inspector's extras (SnapOpts::full; simax `more`): language, custom actions, rotors, view / controller
    /// class, container path, text font / color / truncation (axinspect.rs, axaudit.rs)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub more: Option<Value>,
    /// what stays the same while the object behind it may not (simax): a table / collection cell's index path
    /// ("<list>:<section>.<row>/<role><n>"), a DOM node's identity ("dom:<document tag>.<n>"); refs follow it
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub key: Option<String>,
    /// the interface orientation of its window as a turn of the panel (0, 90, 180, 270; hid::orientation_rot's
    /// convention): its frame is in that orientation's coordinates
    #[serde(skip_serializing_if = "is_zero", default)]
    pub rot: u32,
    /// web content of an iframe: the frame's URL
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub frame_url: Option<String>,
    /// text read from the pixels (OCR: ocr.rs), not an accessibility element
    #[serde(skip_serializing_if = "is_false", default)]
    pub ocr: bool,
    /// a table / collection view on screen that shows no cell (yet): its rows are usually still loading
    #[serde(skip_serializing_if = "is_false", default)]
    pub empty: bool,
}

impl El {
    pub fn center(&self, screen: (f64, f64)) -> (f64, f64) {
        // the visible part's center (a cell half under the toolbar is tapped where it shows)
        let [x, y, w, h] = self.frame;
        let (x0, y0) = (x.max(0.0), y.max(0.0));
        let (x1, y1) = ((x + w).min(screen.0), (y + h).min(screen.1));
        if x1 > x0 && y1 > y0 {
            ((x0 + x1) / 2.0, (y0 + y1) / 2.0)
        } else {
            (x + w / 2.0, y + h / 2.0)
        }
    }

    /// One line: `@e3 button "General" id=com.apple.settings.general (201,319)`
    pub fn line(&self, screen: (f64, f64)) -> String {
        let mut s = format!("@{} {}", self.r, self.role);
        if let Some(l) = &self.label {
            s += &format!(" {}", quote(l));
        }
        if let Some(v) = &self.value {
            if Some(v) != self.label.as_ref() {
                s += &format!(" value={}", quote(v));
            }
        }
        if let Some(i) = &self.id {
            if Some(i) != self.label.as_ref() {
                s += &format!(" id={i}");
            }
        }
        for (on, f) in [
            (!self.enabled, "disabled"),
            (self.selected, "selected"),
            (self.focused, "focused"),
            (self.offscreen, "offscreen"),
            (self.covered, "covered"),
            (self.ocr, "ocr"),
            (self.empty, "no cells yet"),
        ] {
            if on {
                s += &format!(" [{f}]");
            }
        }
        let (cx, cy) = self.center(screen);
        s += &format!(" ({:.0},{:.0})", cx, cy);
        s
    }

    /// `@e3 button "General"`: how actions name the element they acted on
    pub fn brief(&self) -> String {
        format!("@{} {} {}", self.r, self.role, self.label.as_deref().map(quote).unwrap_or_default())
    }
}

/// x, y, width, height of a JSON array (missing numbers 0)
pub(crate) fn rect4(v: &Value) -> [f64; 4] {
    [0, 1, 2, 3].map(|i| v[i].as_f64().unwrap_or(0.0))
}

pub(crate) fn quote(s: &str) -> String {
    let t: String = s.chars().take(160).collect();
    let t = t.replace('\n', " ").replace('"', "\\\"");
    if s.chars().count() > 160 {
        format!("\"{t}…\"")
    } else {
        format!("\"{t}\"")
    }
}

/// `x86sim snapshot --json`, MCP snapshot: what is on screen, every element with a ref
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct Snapshot {
    #[serde(default)]
    pub schema: Schema<1>,
    pub phone: String,
    /// ios, tvos, watchos, xros
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub platform: String,
    /// screen size in points (the interface orientation's)
    pub screen: (f64, f64),
    /// apps on screen (bundle ids), front-most first; SpringBoard means the home screen
    pub front: Vec<String>,
    /// SpringBoard shows something over the apps (an alert, a banner, Control Center, the app switcher)
    pub overlay: bool,
    /// the device is locked: the Lock Screen (Cover Sheet) is up and apps are behind it
    #[serde(skip_serializing_if = "is_false", default)]
    pub locked: bool,
    pub elements: Vec<El>,
    /// processes on screen that did not answer in time (busy main thread)
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub busy: Vec<String>,
    /// At least one foreground tree was unavailable or partial during this collection.
    #[serde(skip)]
    pub foreground_incomplete: bool,
    /// Constant ASCII diagnostic code naming the first condition that marked `foreground_incomplete`.
    #[serde(skip)]
    pub incomplete_reason: Option<String>,
    /// the front app's interface orientation as a turn of the panel (0 portrait, 90, 180, 270): `screen` and points
    /// given to tap / swipe are in it
    #[serde(skip_serializing_if = "is_zero", default)]
    pub rot: u32,
    /// a two-screen phone: which screen is in use ("inner" unfolded, "outer" folded)
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub display: Option<String>,
    /// how long the snapshot took
    pub ms: u64,
    /// an app was in the middle of an animation (a push, a sheet coming up) when it answered
    #[serde(skip_serializing_if = "is_false", default)]
    pub animating: bool,
    /// where the focus engine's focus is (tvOS: what the remote's select acts on), x, y, width, height
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub focus: Option<[f64; 4]>,
    /// a process turned accessibility on for this request (its elements may lack labels yet): snapshot() asks again
    #[serde(skip)]
    pub ax_fresh: bool,
    /// SnapOpts::full: interactive views VoiceOver cannot reach (simax `hidden`, with `app` and `pid` added)
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub hidden: Vec<Value>,
    /// text read from the frame (OCR): which frame, how long it took, what was read
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ocr: Option<crate::ocr::OcrInfo>,
    /// a signature of what is on screen: the same elements in the same places give the same `rev`, so a caller can
    /// tell "did the screen change" without comparing two snapshots (see `Snapshot::signature`)
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub rev: String,
}

impl Snapshot {
    /// FNV-1a 64 bit over each element's ref, role, label, value and frame (rounded to whole points). The status bar
    /// (its clock changes every minute) and OCR text are left out. Hex, 16 digits.
    pub fn signature(&self) -> String {
        let mut h = crate::key::Fnv64::new();
        for e in self.elements.iter().filter(|e| e.layer != "status" && !e.ocr) {
            let f = e.frame.map(|v| v.round() as i64);
            h.bytes(format!("{}|{}|{}|{}|{},{},{},{}\n", e.r, e.role, e.label.as_deref().unwrap_or(""), e.value.as_deref().unwrap_or(""), f[0], f[1], f[2], f[3]).as_bytes());
        }
        format!("{:016x}", h.finish())
    }

    /// The JSON for agents that pay per byte: the most common `app`, `pid`, `window` and `layer` move to the top level and
    /// only elements with another one keep theirs; each element loses `oid`, `key` and `more` (refs stand for the first
    /// two) and its frame is in whole points. `compact: true` marks it; `schema` and `rev` are unchanged.
    pub fn compact(&self) -> Result<Value> {
        let mut v = serde_json::to_value(self)?;
        let els = v["elements"].as_array_mut().map(std::mem::take).unwrap_or_default();
        let mut els: Vec<serde_json::Map<String, Value>> = els
            .into_iter()
            .filter_map(|e| match e {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .collect();
        for k in ["app", "pid", "window", "layer"] {
            let mut n: Vec<(Value, usize)> = vec![];
            for x in els.iter().filter_map(|e| e.get(k)) {
                match n.iter_mut().find(|(y, _)| y == x) {
                    Some((_, c)) => *c += 1,
                    None => n.push((x.clone(), 1)),
                }
            }
            if let Some((x, _)) = n.into_iter().max_by_key(|(_, c)| *c) {
                els.iter_mut().filter(|e| e.get(k) == Some(&x)).for_each(|e| drop(e.remove(k)));
                v[k] = x;
            }
        }
        for e in &mut els {
            for k in ["oid", "key", "more"] {
                e.remove(k);
            }
            if let Some(f) = e.get_mut("frame").and_then(Value::as_array_mut) {
                f.iter_mut().for_each(|x| *x = json!(x.as_f64().unwrap_or(0.0).round() as i64));
            }
        }
        v["elements"] = Value::Array(els.into_iter().map(Value::Object).collect());
        v["compact"] = Value::Bool(true);
        Ok(v)
    }

    /// Fill `rev` once the snapshot is final.
    fn finish(&mut self) {
        self.rev = self.signature();
    }

    pub fn get(&self, r: &str) -> Option<&El> {
        let r = r.trim_start_matches('@');
        self.elements.iter().find(|e| e.r == r)
    }

    /// The element the focus engine's focus is on (tvOS): a focused element at the focus's place (a text field being
    /// edited is focused too, while the remote's focus is on a key); without a focus engine, the front app's first
    /// focused one
    pub fn focused_el(&self) -> Option<&El> {
        let overlap = |a: &[f64; 4], b: &[f64; 4]| {
            let (x0, y0, x1, y1) = (a[0].max(b[0]), a[1].max(b[1]), (a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
            let i = if x1 > x0 && y1 > y0 { (x1 - x0) * (y1 - y0) } else { 0.0 };
            i / (a[2] * a[3] + b[2] * b[3] - i).max(1.0)
        };
        let fs = self.elements.iter().filter(|e| e.focused && !e.offscreen);
        if let Some(f) = self.focus {
            // none there: the focus is on something no element stands for (tvOS's keyboard), not on the text field
            return fs.clone().filter(|e| overlap(&e.frame, &f) > 0.5).max_by(|a, b| overlap(&a.frame, &f).total_cmp(&overlap(&b.frame, &f)));
        }
        fs.min_by_key(|x| self.front.iter().position(|a| *a == x.app).unwrap_or(usize::MAX))
    }

    /// The compact text form an agent reads.
    pub fn text(&self) -> String {
        let mut out = format!(
            "device {} · {}{}{} · front {}{}\n",
            self.phone,
            if self.platform == "xros" {
                // windows float in the room: no display coordinates (tap acts through accessibility)
                "Vision Pro: (x,y) are points in each app's own window".to_string()
            } else {
                format!("{:.0}x{:.0} pt", self.screen.0, self.screen.1)
            },
            self.display.as_deref().map(|d| format!(" · {d} screen")).unwrap_or_default(),
            match self.rot {
                0 => "",
                90 | 270 => " · landscape",
                _ => " · upside down",
            },
            if self.front.is_empty() { "?".into() } else { self.front.join(", ") },
            if self.overlay { " · system overlay on top" } else { "" }
        );
        if self.locked {
            out += "locked: the Lock Screen is up (press home or swipe up from the bottom edge to unlock)\n";
        }
        let layer_rank = |l: &str| match l {
            "system" => 0,
            "window" => 1,
            "app" => 2,
            "home" => 3,
            _ => 4,
        };
        let mut groups: Vec<(String, String)> = Vec::new();
        for e in &self.elements {
            let k = (e.layer.clone(), e.app.clone());
            if !groups.contains(&k) {
                groups.push(k);
            }
        }
        // apps front-most first (iPadOS windows: the top window's app)
        let front_rank = |app: &str| self.front.iter().position(|f| f == app).unwrap_or(usize::MAX);
        groups.sort_by_key(|g| (layer_rank(&g.0), front_rank(&g.1)));
        for (layer, app) in groups {
            let els: Vec<&El> = self.elements.iter().filter(|e| e.layer == layer && e.app == app).collect();
            if layer == "status" {
                let parts: Vec<String> = els
                    .iter()
                    .map(|e| match (&e.label, &e.value) {
                        (Some(l), Some(v)) => format!("{l}: {v}"),
                        (Some(l), None) => l.clone(),
                        (None, Some(v)) => v.clone(),
                        _ => String::new(),
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                out += &format!("status bar: {}\n", parts.join(" | "));
                continue;
            }
            out += &match layer.as_str() {
                "system" => format!("system ({}) on top:\n", els.first().map(|e| e.window.as_str()).unwrap_or("")),
                "window" => "app windows (SpringBoard: window controls, windows behind the front one):\n".to_string(),
                "home" => "home screen:\n".to_string(),
                _ => format!("app {app}:\n"),
            };
            for e in els {
                out += &e.line(self.screen);
                out.push('\n');
            }
        }
        if !self.busy.is_empty() {
            out += &format!("busy (no answer): {}\n", self.busy.join(", "));
        }
        if let Some(o) = &self.ocr {
            out += &o.line();
        }
        if let Some(f) = self.focus {
            // tvOS: name what has the focus (an element above shows [focused]; else where it is)
            match self.focused_el() {
                Some(e) => out += &format!("focus: {}\n", e.brief()),
                None => out += &format!("focus: ({:.0},{:.0}) {:.0}x{:.0}, no element there\n", f[0] + f[2] / 2.0, f[1] + f[3] / 2.0, f[2], f[3]),
            }
        }
        out
    }

    /// What changed since `prev`: `+` new elements, `-` gone ones, `~` a changed label / value / state.
    pub fn diff(&self, prev: &Snapshot) -> String {
        let old: HashMap<&str, &El> = prev.elements.iter().map(|e| (e.r.as_str(), e)).collect();
        let new: HashSet<&str> = self.elements.iter().map(|e| e.r.as_str()).collect();
        let mut out = String::new();
        if self.front != prev.front {
            out += &format!("front {} -> {}\n", prev.front.join(", "), self.front.join(", "));
        }
        for e in &self.elements {
            if e.role == "securefield" || old.get(e.r.as_str()).is_some_and(|o| o.role == "securefield") {
                continue;
            }
            match old.get(e.r.as_str()) {
                None => out += &format!("+ {}\n", e.line(self.screen)),
                Some(o) => {
                    let mut ch = Vec::new();
                    if o.label != e.label {
                        ch.push(format!("label {} -> {}", quote(o.label.as_deref().unwrap_or("")), quote(e.label.as_deref().unwrap_or(""))));
                    }
                    if o.value != e.value {
                        ch.push(format!("value {} -> {}", quote(o.value.as_deref().unwrap_or("")), quote(e.value.as_deref().unwrap_or(""))));
                    }
                    for (a, b, n) in [
                        (o.enabled, e.enabled, "enabled"),
                        (o.selected, e.selected, "selected"),
                        (o.focused, e.focused, "focused"),
                        (o.offscreen, e.offscreen, "offscreen"),
                        (o.covered, e.covered, "covered"),
                    ] {
                        if a != b {
                            ch.push(format!("{n} {a} -> {b}"));
                        }
                    }
                    if !ch.is_empty() {
                        out += &format!("~ @{} {} {}\n", e.r, e.role, ch.join(", "));
                    }
                }
            }
        }
        for e in &prev.elements {
            if e.role != "securefield" && !new.contains(e.r.as_str()) {
                out += &format!("- {}\n", e.line(prev.screen));
            }
        }
        if out.is_empty() {
            out = "no change\n".into();
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Talking to the guest

/// A process's reader: its socket and whether it is on screen (its .fg marker)
pub(crate) struct Endpoint {
    pub sock: PathBuf,
    pub fg: bool,
}

pub(crate) fn endpoints(inst: &Instance) -> Vec<Endpoint> {
    let dir = inst.ring.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/tmp"));
    let pre = format!("x86sim-ax-{}-", if inst.udid.is_empty() { "phone" } else { &inst.udid });
    let mut v = Vec::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(rest) = n.strip_prefix(&pre).and_then(|r| r.strip_suffix(".sock")) {
            let fg = dir.join(format!("{pre}{rest}.fg")).exists();
            v.push(Endpoint { sock: e.path(), fg });
        }
    }
    v
}

/// connect() that never blocks: a suspended process never accepts, and once its backlog is full a blocking connect
/// would wait forever (EAGAIN here instead)
fn connect_nb(sock: &Path) -> std::io::Result<UnixStream> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let b = sock.as_os_str().as_bytes();
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if b.len() >= a.sun_path.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "socket path too long"));
    }
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in a.sun_path.iter_mut().zip(b) {
        *d = *s as libc::c_char;
    }
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = UnixStream::from_raw_fd(fd);
        if libc::connect(fd, &a as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        s.set_nonblocking(false)?;
        Ok(s)
    }
}

enum AskReply {
    Value(Value),
    ConnectUnavailable,
    ClosedEmpty,
}

fn guest_timeout_secs(timeout: Duration) -> f64 {
    let secs = timeout.as_secs_f64();
    if secs > 0.5 {
        (secs - 0.3).max(0.2)
    } else {
        (secs * 0.6).max(0.05)
    }
}

fn ask_reply(sock: &Path, req: &Value, timeout: Duration) -> Result<AskReply> {
    let mut s = match connect_nb(sock) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            return Ok(AskReply::ConnectUnavailable);
        }
        Err(e) => return Err(e.into()),
    };
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut r = req.clone();
    // the guest answers "busy" strictly before our socket read deadline expires
    r["timeout"] = json!(guest_timeout_secs(timeout));
    s.write_all(format!("{r}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).context("no answer")?;
    if line.is_empty() {
        return Ok(AskReply::ClosedEmpty);
    }
    Ok(AskReply::Value(serde_json::from_str(&line)?))
}

/// One request to one process; Ok(None): the socket was unavailable or the peer closed without replying
pub(crate) fn ask(sock: &Path, req: &Value, timeout: Duration) -> Result<Option<Value>> {
    match ask_reply(sock, req, timeout)? {
        AskReply::Value(v) => Ok(Some(v)),
        AskReply::ConnectUnavailable | AskReply::ClosedEmpty => Ok(None),
    }
}

// Enumerate the markers themselves, so a missing socket cannot hide an owner.
fn foreground_sockets(inst: &Instance) -> Result<HashSet<PathBuf>> {
    let dir = inst.ring.parent().unwrap_or(Path::new("/tmp"));
    let prefix = format!("x86sim-ax-{}-", if inst.udid.is_empty() { "phone" } else { &inst.udid });
    let mut sockets = HashSet::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".fg") {
            sockets.insert(entry.path().with_extension("sock"));
        }
    }
    Ok(sockets)
}

/// Non-blocking connect that stays `O_NONBLOCK` for single-threaded `poll()` multiplexing in `ask_fg`.
/// Returns `(stream, already_connected)`.
fn connect_nb_async(sock: &Path) -> std::io::Result<(UnixStream, bool)> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let b = sock.as_os_str().as_bytes();
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if b.len() >= a.sun_path.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "socket path too long"));
    }
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in a.sun_path.iter_mut().zip(b) {
        *d = *s as libc::c_char;
    }
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = UnixStream::from_raw_fd(fd);
        if libc::connect(fd, &a as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t) != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINPROGRESS) {
                return Ok((s, false));
            }
            return Err(err);
        }
        Ok((s, true))
    }
}

/// The same request to every process on screen, in parallel, using single-threaded non-blocking `poll()`.
///
/// A process FrontBoard suspended can keep its `.fg` marker (e.g. MercuryPoster wallpaper renderer or a
/// closed view service). Unlike spawning detached threads that stay blocked on `read_line` for 6 s after
/// SpringBoard reports `suspended`, polling all FDs directly lets us close and drop every suspended peer
/// immediately with zero leaked threads or lingering sockets.
fn ask_fg(inst: &Instance, req: &Value, timeout: Duration, stuck: &HashSet<u32>) -> Result<Vec<(PathBuf, u64, Result<Value>, bool)>> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    const MAX_REPLY_BYTES: usize = 32 << 20;

    enum PeerState {
        Connecting,
        Writing(usize),
        Reading(Vec<u8>),
    }
    struct Peer {
        sock: PathBuf,
        pid: u32,
        stream: UnixStream,
        started: Instant,
        deadline: Instant,
        payload: Vec<u8>,
        state: PeerState,
    }

    let sockets = foreground_sockets(inst)?;
    let t_start = Instant::now();
    let global_deadline = t_start + timeout + Duration::from_millis(250);
    let mut out: Vec<(PathBuf, u64, Result<Value>, bool)> = Vec::with_capacity(sockets.len());
    let mut peers: Vec<Peer> = Vec::with_capacity(sockets.len());

    for sock in sockets {
        let pid = pid_of_sock(&sock);
        let t = if stuck.contains(&pid) { Duration::from_millis(80) } else { timeout };
        let started = Instant::now();
        match connect_nb_async(&sock) {
            Ok((stream, connected)) => {
                let mut r = req.clone();
                r["timeout"] = json!(guest_timeout_secs(t));
                let payload = format!("{r}\n").into_bytes();
                let state = if connected { PeerState::Writing(0) } else { PeerState::Connecting };
                peers.push(Peer { sock, pid, stream, started, deadline: started + t, payload, state });
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
                out.push((sock, started.elapsed().as_millis() as u64, Err(anyhow!("missing foreground reply")), true));
            }
            Err(e) => {
                out.push((sock, started.elapsed().as_millis() as u64, Err(e.into()), false));
            }
        }
    }

    let mut suspended: Option<HashSet<u32>> = None;
    let finish_value = |sock: PathBuf, ms: u64, line: &[u8], suspended: &mut Option<HashSet<u32>>, out: &mut Vec<(PathBuf, u64, Result<Value>, bool)>| {
        if line.is_empty() {
            out.push((sock, ms, Err(anyhow!("missing foreground reply")), false));
            return;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(v) => {
                if v["bundle"] == SPRINGBOARD && v["pid"].as_u64() == Some(u64::from(pid_of_sock(&sock))) {
                    if let Some(a) = v["suspended"].as_array() {
                        *suspended = Some(a.iter().filter_map(Value::as_u64).map(|p| p as u32).collect());
                    }
                }
                out.push((sock, ms, Ok(v), false));
            }
            Err(e) => out.push((sock, ms, Err(e.into()), false)),
        }
    };

    // Opportunistically flush writes for sockets that connected synchronously before the first poll.
    let mut i = 0;
    while i < peers.len() {
        if let PeerState::Writing(off) = peers[i].state {
            let mut cur = off;
            let mut err_res: Option<std::io::Error> = None;
            while cur < peers[i].payload.len() {
                match peers[i].stream.write(&peers[i].payload[cur..]) {
                    Ok(0) => {
                        err_res = Some(std::io::Error::new(std::io::ErrorKind::WriteZero, "write zero"));
                        break;
                    }
                    Ok(n) => cur += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        err_res = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = err_res {
                let p = peers.swap_remove(i);
                out.push((p.sock, p.started.elapsed().as_millis() as u64, Err(e.into()), false));
                continue;
            }
            if cur == peers[i].payload.len() {
                peers[i].state = PeerState::Reading(Vec::new());
            } else {
                peers[i].state = PeerState::Writing(cur);
            }
        }
        i += 1;
    }

    let mut chunk = [0u8; 8192];
    while !peers.is_empty() {
        if let Some(sus) = &suspended {
            if peers.iter().all(|p| sus.contains(&p.pid)) {
                for p in peers.drain(..) {
                    out.push((p.sock, 0, Err(anyhow!("suspended foreground process")), false));
                }
                break;
            }
        }
        let now = Instant::now();
        if now >= global_deadline {
            let elapsed_ms = t_start.elapsed().as_millis() as u64;
            for p in peers.drain(..) {
                out.push((p.sock, elapsed_ms, Err(anyhow!("overall ask_fg deadline exceeded")), false));
            }
            break;
        }
        let mut i = 0;
        let mut next_dl = global_deadline;
        while i < peers.len() {
            if now >= peers[i].deadline {
                let p = peers.swap_remove(i);
                out.push((p.sock, p.started.elapsed().as_millis() as u64, Err(anyhow!("no answer")), false));
            } else {
                if peers[i].deadline < next_dl {
                    next_dl = peers[i].deadline;
                }
                i += 1;
            }
        }
        if peers.is_empty() {
            break;
        }

        let mut pfds: Vec<libc::pollfd> = peers
            .iter()
            .map(|p| libc::pollfd {
                fd: p.stream.as_raw_fd(),
                events: match p.state {
                    PeerState::Connecting | PeerState::Writing(_) => libc::POLLOUT,
                    PeerState::Reading(_) => libc::POLLIN,
                },
                revents: 0,
            })
            .collect();
        let wait_ms = next_dl.saturating_duration_since(Instant::now()).as_millis().clamp(1, 200) as libc::c_int;
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            for p in peers.drain(..) {
                out.push((p.sock, p.started.elapsed().as_millis() as u64, Err(anyhow!("poll failed")), false));
            }
            break;
        }
        if rc == 0 {
            continue;
        }

        // Iterate backward so `swap_remove` never invalidates earlier indices.
        for idx in (0..peers.len()).rev() {
            let rev = pfds[idx].revents;
            if rev == 0 {
                continue;
            }
            let mut done_err: Option<(anyhow::Error, bool)> = None;
            let mut done_line: Option<Vec<u8>> = None;

            if matches!(peers[idx].state, PeerState::Connecting) {
                let mut so_err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let g = unsafe { libc::getsockopt(peers[idx].stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_ERROR, &mut so_err as *mut _ as *mut libc::c_void, &mut len) };
                if g != 0 || so_err != 0 {
                    let e = if g != 0 { std::io::Error::last_os_error() } else { std::io::Error::from_raw_os_error(so_err) };
                    let unavail = matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound);
                    done_err = Some((if unavail { anyhow!("missing foreground reply") } else { e.into() }, unavail));
                } else {
                    peers[idx].state = PeerState::Writing(0);
                }
            }

            if done_err.is_none() {
                if let PeerState::Writing(mut cur) = peers[idx].state {
                    while cur < peers[idx].payload.len() {
                        match peers[idx].stream.write(&peers[idx].payload[cur..]) {
                            Ok(0) => {
                                done_err = Some((anyhow!("write zero"), false));
                                break;
                            }
                            Ok(n) => cur += n,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) => {
                                done_err = Some((e.into(), false));
                                break;
                            }
                        }
                    }
                    if done_err.is_none() {
                        if cur == peers[idx].payload.len() {
                            peers[idx].state = PeerState::Reading(Vec::new());
                        } else {
                            peers[idx].state = PeerState::Writing(cur);
                        }
                    }
                }
            }

            if done_err.is_none() {
                if let PeerState::Reading(ref mut buf) = peers[idx].state {
                    loop {
                        match peers[idx].stream.read(&mut chunk) {
                            Ok(0) => {
                                done_line = Some(std::mem::take(buf));
                                break;
                            }
                            Ok(n) => {
                                if buf.len().saturating_add(n) > MAX_REPLY_BYTES {
                                    done_err = Some((anyhow!("simax reply exceeded {MAX_REPLY_BYTES} bytes"), false));
                                    break;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                                    buf.truncate(nl);
                                    done_line = Some(std::mem::take(buf));
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) => {
                                done_err = Some((e.into(), false));
                                break;
                            }
                        }
                    }
                }
            }

            if let Some((e, unavail)) = done_err {
                let p = peers.swap_remove(idx);
                out.push((p.sock, p.started.elapsed().as_millis() as u64, Err(e), unavail));
            } else if let Some(line) = done_line {
                let p = peers.swap_remove(idx);
                let ms = p.started.elapsed().as_millis() as u64;
                finish_value(p.sock, ms, &line, &mut suspended, &mut out);
            }
        }
    }
    Ok(out)
}

/// One request to one process of the phone (its reader's socket by pid): the inspector's actions
pub fn ask_pid(inst: &Instance, pid: u32, req: &Value, timeout: Duration) -> Result<Value> {
    let sock = sock_of_pid(inst, pid).ok_or_else(|| anyhow!("process {pid} is gone"))?;
    ask(&sock, req, timeout)?.ok_or_else(|| anyhow!("process {pid} did not answer"))
}

pub(crate) fn foreground_socket(inst: &Instance, pid: u32) -> Option<PathBuf> {
    let mut sockets = endpoints(inst).into_iter().filter(|e| e.fg && pid_of_sock(&e.sock) == pid);
    let socket = sockets.next()?.sock;
    sockets.next().is_none().then_some(socket)
}

pub(crate) fn pid_of_sock(p: &Path) -> u32 {
    p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.rsplit('-').next()).and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn sock_of_pid(inst: &Instance, pid: u32) -> Option<PathBuf> {
    endpoints(inst).into_iter().map(|e| e.sock).find(|s| pid_of_sock(s) == pid)
}

// ---------------------------------------------------------------------------------------------------------------------
// Refs

#[derive(Serialize, Deserialize, Default)]
struct RefState {
    next: u32,
    /// the phone's boot (refs of another boot mean nothing)
    #[serde(default)]
    boot: String,
    last: Snapshot,
    /// processes on screen that did not answer last time (an extension RunningBoard suspended keeps its .fg: its
    /// threads never run); they get a short timeout until they answer again
    #[serde(default)]
    stuck: HashSet<u32>,
    /// the text elements the last whole-screen OCR read (snapshot ocr=true): a later one gives them their refs again
    #[serde(default)]
    ocr_prev: Vec<El>,
    /// elements of earlier snapshots the last one did not list (newest first, at most GONE_KEEP): an element seen in
    /// a snapshot all=true far out of view, then scrolled in, keeps that ref (the default snapshots in between leave
    /// such elements out); a row that scrolled away and back too
    #[serde(default)]
    gone: Vec<El>,
}

const GONE_KEEP: usize = 400;

fn refs_path(inst: &Instance) -> PathBuf {
    inst.state_dir.join("ax-refs.json")
}

pub(crate) fn boot_id(inst: &Instance) -> String {
    // the frame ring is made anew at every boot (its ctime moves with every frame: inode and birth time)
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(&inst.ring).map(|m| format!("{}.{:?}", m.ino(), m.created().ok())).unwrap_or_default()
}

fn refs_lock_path(inst: &Instance) -> PathBuf {
    inst.state_dir.join("ax-refs.lock")
}

struct RefsLock(Option<std::fs::File>);

impl RefsLock {
    fn acquire(inst: &Instance) -> Self {
        use std::os::fd::AsRawFd;
        let _ = std::fs::create_dir_all(&inst.state_dir);
        let Ok(f) = std::fs::OpenOptions::new().create(true).write(true).open(refs_lock_path(inst)) else {
            return Self(None);
        };
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        Self(Some(f))
    }
}

impl Drop for RefsLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        if let Some(f) = self.0.take() {
            let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn load_refs(inst: &Instance) -> RefState {
    let st: RefState = std::fs::read(refs_path(inst)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if st.boot != boot_id(inst) {
        return RefState { next: 1, boot: boot_id(inst), ..Default::default() };
    }
    st
}

fn save_refs(inst: &Instance, st: &RefState) {
    let Ok(bytes) = serde_json::to_vec(st) else {
        return;
    };
    let _ = std::fs::create_dir_all(&inst.state_dir);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = inst.state_dir.join(format!("ax-refs.{}.{seq}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, refs_path(inst)).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Gives each element of `cur` the ref it had in `prev` when it is the same element:
/// 1. the same key in the same process (simax's `key`: a DOM node's identity, a cell's index path; a cell's element
///    also needs its label, identifier or object to be the same, else the rows moved), or the same object (pid + oid)
///    still with the same role and label or id;
/// 2. else the only previous element of the same app with the same role and id, else the nearest one with the same
///    role and label (recreated cells, a relaunched app). Two keyed elements of one process with different keys are
///    different elements: they never trade refs on a label they share ("by", "|" on every row of a web page) unless
///    the label is unique on both sides.
///
/// New elements get new numbers.
fn assign_refs(cur: &mut [El], prev: &[El], next: &mut u32) {
    let mut used: HashSet<String> = HashSet::new();
    let key_obj = |e: &El| format!("{}|{}", e.pid, e.oid);
    let key_key = |e: &El| e.key.as_ref().map(|k| format!("{}|{}|{}", e.pid, e.role, k));
    let by_obj: HashMap<String, &El> = prev.iter().filter(|e| !e.web).map(|e| (key_obj(e), e)).collect();
    let by_key: HashMap<String, &El> = prev.iter().filter_map(|e| key_key(e).map(|k| (k, e))).collect();
    let mut pending = Vec::new();
    for (i, e) in cur.iter_mut().enumerate() {
        let same_content = |p: &El| p.label == e.label || (p.id.is_some() && p.id == e.id);
        let hit = match key_key(e).and_then(|k| by_key.get(&k).copied()) {
            // a DOM node is itself whatever it says now; a cell's row only while it shows the same thing
            Some(p) if p.web == e.web && (e.web || same_content(p) || p.oid == e.oid) => Some(p),
            Some(_) => None,
            None => match by_obj.get(&key_obj(e)) {
                Some(p) if !e.web && p.role == e.role && same_content(p) && (p.key.is_none() || e.key.is_none() || p.key == e.key) => Some(*p),
                _ => None,
            },
        };
        match hit {
            Some(p) if !used.contains(&p.r) => {
                e.r = p.r.clone();
                used.insert(p.r.clone());
            }
            _ => pending.push(i),
        }
    }
    // Precompute keyed-label frequencies and (app, role, web) buckets once in O(N + M) instead of O(N^3).
    let mut prev_keyed_counts: HashMap<(u32, &str, Option<&str>), usize> = HashMap::new();
    let mut prev_by_group: HashMap<(&str, &str, bool), Vec<&El>> = HashMap::new();
    for p in prev {
        if p.key.is_some() {
            *prev_keyed_counts.entry((p.pid, p.role.as_str(), p.label.as_deref())).or_insert(0) += 1;
        }
        prev_by_group.entry((p.app.as_str(), p.role.as_str(), p.web)).or_default().push(p);
    }
    let mut cur_keyed_counts: HashMap<(u32, &str, Option<&str>), usize> = HashMap::new();
    for e in cur.iter() {
        if e.key.is_some() {
            *cur_keyed_counts.entry((e.pid, e.role.as_str(), e.label.as_deref())).or_insert(0) += 1;
        }
    }
    let unique = |cands: Vec<&El>| -> Option<String> {
        if cands.len() == 1 {
            Some(cands[0].r.clone())
        } else {
            None
        }
    };
    let mut still = Vec::new();
    for i in pending {
        let e = &cur[i];
        let e_keyed_cnt = if e.key.is_some() {
            cur_keyed_counts.get(&(e.pid, e.role.as_str(), e.label.as_deref())).copied().unwrap_or(0)
        } else {
            0
        };
        let free: Vec<&El> = prev_by_group
            .get(&(e.app.as_str(), e.role.as_str(), e.web))
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .copied()
            .filter(|p| !used.contains(&p.r))
            .filter(|p| {
                p.key.is_none()
                    || e.key.is_none()
                    || p.pid != e.pid
                    || (e_keyed_cnt == 1 && prev_keyed_counts.get(&(p.pid, p.role.as_str(), p.label.as_deref())).copied().unwrap_or(0) == 1)
            })
            .collect();
        let r = e.id.as_ref().and_then(|id| unique(free.iter().copied().filter(|p| p.id.as_ref() == Some(id)).collect())).or_else(|| {
            // the same label; when several, the nearest one
            // (two identifiers that differ are two elements: a back button named after the cell it came from)
            let same: Vec<&El> = free.iter().copied().filter(|p| p.label == e.label && p.label.is_some() && (p.id.is_none() || e.id.is_none() || p.id == e.id) && p.href == e.href).collect();
            let d = |p: &El| (p.frame[0] - e.frame[0]).abs() + (p.frame[1] - e.frame[1]).abs();
            same.into_iter().min_by(|a, b| d(a).total_cmp(&d(b))).map(|p| p.r.clone())
        });
        match r {
            Some(r) => {
                used.insert(r.clone());
                cur[i].r = r;
            }
            None => still.push(i),
        }
    }
    for i in still {
        cur[i].r = format!("e{next}");
        *next += 1;
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Snapshot

#[derive(Clone, Copy, Default)]
pub struct SnapOpts {
    /// the inspector's view: El::more and Snapshot::hidden (slower: the audit and the inspector ask for it)
    pub full: bool,
    /// also elements scrolled out of view (in scroll views the app has loaded)
    pub all: bool,
    /// per process answer timeout
    pub timeout_ms: u64,
    /// also read the text of the whole screen from its pixels (OCR) and add what no element says; without it only
    /// large views with no elements inside (Metal, OpenGL, games, a web page's canvas) are read
    pub ocr: bool,
    /// disable OCR completely for this snapshot (even for large views with no accessibility elements)
    pub no_ocr: bool,
}

fn layer_of(bundle: &str, window: &str, class: &str, id: &str) -> &'static str {
    // (a watch's time over an app: Carousel's CSLStatusBarContextTimeLabel)
    if class.starts_with("STUIStatusBar") || class.starts_with("UIStatusBar") || class.contains("StatusBar") || window.contains("StatusBar") {
        return "status";
    }
    // visionOS: the Home View is RealityLauncher's; RealityHUD's Control Center / Home buttons are its status corner
    if bundle == XR_HOME {
        return "home";
    }
    if bundle == XR_HUD {
        return "status";
    }
    // watchOS: the watch face (com.apple.clockface) and Carousel's app grid / list (its CSLSecureWindow) are home
    if bundle == WATCH_FACE || (bundle == "com.apple.Carousel" && window == "CSLSecureWindow") {
        return "home";
    }
    // tvOS: the Home Screen is its own app; the clock / network / user corner is TVSystemUIService's
    if bundle == TV_HOME {
        return "home";
    }
    if bundle == TV_SYSTEM_UI {
        return if id.starts_with("com.apple.TVSystemUIService.status") { "status" } else { "system" };
    }
    if !SHELLS.contains(&bundle) {
        return "app";
    }
    if window.contains("HomeScreen") || window.contains("Wallpaper") || window.contains("FloatingDock") || window.contains("Dock") {
        "home"
    } else {
        "system"
    }
}

/// Unity's reader (simax_unity.m) skips a control's own Text / TMP_Text child by asking the engine for the text's
/// parent control, a call code stripping can remove from a real build: then each button's caption came twice, as the
/// button's label and as a text element. A Unity text element whose label is a control's label or value, centered
/// inside that control, is the control's caption: it goes.
fn drop_engine_captions(els: &mut Vec<El>) {
    let unity = |e: &El| e.key.as_deref().is_some_and(|k| k.starts_with("unity:"));
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let controls: Vec<(u32, [f64; 4], String, String)> =
        els.iter().filter(|e| unity(e) && actionable(&e.role)).map(|e| (e.pid, e.frame, norm(e.label.as_deref().unwrap_or("")), norm(e.value.as_deref().unwrap_or("")))).collect();
    if controls.is_empty() {
        return;
    }
    els.retain(|e| {
        if !unity(e) || e.role != "text" {
            return true;
        }
        let l = norm(e.label.as_deref().unwrap_or(""));
        let (cx, cy) = (e.frame[0] + e.frame[2] / 2.0, e.frame[1] + e.frame[3] / 2.0);
        !controls.iter().any(|(pid, f, cl, cv)| *pid == e.pid && !l.is_empty() && (l == *cl || l == *cv) && cx >= f[0] && cx <= f[0] + f[2] && cy >= f[1] && cy <= f[1] + f[3])
    });
}

/// iPadOS windowed apps (Windowed Apps, Stage Manager): SpringBoard draws each window's chrome in SBMainSwitcherWindow
/// (the front window's "window-controls:<bundle>" and its resize grabber, a "card:<bundle>:..." over each window behind
/// it, back to front). Those are the "window" layer, not a system overlay (the app switcher has no window controls).
/// Answers each windowed app's stacking order (higher: nearer the front); empty when no app is in a window.
fn windows_z(snap: &mut Snapshot) -> HashMap<String, i32> {
    let mut z = HashMap::new();
    let chrome = |e: &El| e.app == SPRINGBOARD && e.window == "SBMainSwitcherWindow";
    let windowed = snap.elements.iter().any(|e| chrome(e) && e.id.as_deref().is_some_and(|i| i.starts_with("window-controls:") || i == "resize-grabber"));
    if !windowed {
        return z;
    }
    let mut n = 0;
    for e in snap.elements.iter_mut().filter(|e| chrome(e)) {
        e.layer = "window".into();
        let id = e.id.as_deref().unwrap_or("");
        if let Some(b) = id.strip_prefix("card:").and_then(|r| r.split(':').next()) {
            z.entry(b.to_string()).or_insert(n);
            n += 1;
        }
    }
    for e in snap.elements.iter().filter(|e| chrome(e)) {
        if let Some(b) = e.id.as_deref().and_then(|i| i.strip_prefix("window-controls:")) {
            z.insert(b.to_string(), 10_000);
        }
    }
    snap.overlay = snap.elements.iter().any(|e| e.layer == "system");
    z
}

/// Elements of a window behind another app's window: fully covered ones are marked, partly covered ones keep the
/// part that shows (so a tap lands on them, not on the window in front)
fn cover(els: &mut [El], rects: &HashMap<String, [f64; 4]>, z: &HashMap<String, i32>) {
    for e in els.iter_mut().filter(|e| e.layer == "app") {
        let mine = z.get(&e.app).copied().unwrap_or(-1);
        for (b, r) in rects {
            if *b == e.app || z.get(b).copied().unwrap_or(-1) <= mine {
                continue;
            }
            let [x, y, w, h] = e.frame;
            let (rx0, ry0, rx1, ry1) = (r[0], r[1], r[0] + r[2], r[1] + r[3]);
            let (x1, y1) = (x + w, y + h);
            if rx1 <= x || rx0 >= x1 || ry1 <= y || ry0 >= y1 {
                continue;
            }
            if rx0 <= x && rx1 >= x1 && ry0 <= y && ry1 >= y1 {
                e.covered = true;
                break;
            }
            // a cover across the whole height (or width) leaves one side
            if ry0 <= y && ry1 >= y1 {
                if rx0 > x {
                    e.frame[2] = rx0 - x;
                } else {
                    e.frame = [rx1, y, x1 - rx1, h];
                }
            } else if rx0 <= x && rx1 >= x1 {
                if ry0 > y {
                    e.frame[3] = ry0 - y;
                } else {
                    e.frame = [x, ry1, w, y1 - ry1];
                }
            }
        }
    }
}

/// The screen in use and how a process's coordinates sit on its panel (simax's `display`, `fixed`, `fixed_size`)
struct Geometry {
    /// simfb's name of the display in use (x86Sim-main-display, x86Sim-display-<id>); None on a one-screen phone
    display: Option<String>,
    /// the panel's turn as mounted (an inner screen's nativeRotation) and its framebuffer size in points
    native: u32,
    fb: (f64, f64),
}

impl Geometry {
    fn of(inst: &Instance) -> Geometry {
        let sc = inst.scale.max(1.0) as f64;
        match &inst.inner {
            Some(d) if inst.inner_active() => Geometry { display: Some(format!("x86Sim-display-{}", d.id)), native: d.rotation, fb: (d.size.0 as f64 / sc, d.size.1 as f64 / sc) },
            Some(_) => Geometry { display: Some("x86Sim-main-display".into()), native: 0, fb: panel(inst).1 },
            None => Geometry { display: None, native: 0, fb: panel(inst).1 },
        }
    }

    /// The space of a window (or of a process's primary window: the same keys at the top of its answer), None when it
    /// is on another display than the one in use. Its turn comes from where the screen's coordinate space puts the
    /// unit x vector in the screen's fixed space (`fixed`), else from the interface orientation (older readers).
    fn space(&self, w: &Value) -> Option<Space> {
        if let (Some(want), Some(d)) = (&self.display, w["display"].as_str()) {
            if want != d {
                return None;
            }
        }
        let sc = w["screen"].as_array()?;
        let size = (sc.first()?.as_f64()?, sc.get(1)?.as_f64()?);
        if size.0 <= 0.0 {
            return None;
        }
        let rot = match w["fixed"].as_array().map(|f| (f.first().and_then(Value::as_f64).unwrap_or(1.0), f.get(1).and_then(Value::as_f64).unwrap_or(0.0))) {
            Some(f) => {
                let r = fixed_rot(f);
                // a fixed space in the framebuffer's orientation (not the panel's upright picture): Hid adds the mount
                // turn, so take it off here
                let fixed = &w["fixed_size"];
                let fb_like = fixed.is_array() && (fixed[0].as_f64().unwrap_or(0.0) > fixed[1].as_f64().unwrap_or(0.0)) == (self.fb.0 > self.fb.1);
                if self.native % 180 == 90 && fb_like {
                    (r + 360 - self.native) % 360
                } else {
                    r
                }
            }
            None => w["orient"].as_u64().map(interface_rot).unwrap_or(0),
        };
        Some(Space { size, rot })
    }
}

/// Where a screen's coordinate space puts the unit x vector in its fixed space, as the turn of the picture (hid's
/// convention: hid::unrotate(x, y, 90) = (1 - y, x), so x runs down the fixed space at 90)
pub fn fixed_rot(x: (f64, f64)) -> u32 {
    match (x.0.round() as i64, x.1.round() as i64) {
        (0, 1) => 90,
        (-1, 0) => 180,
        (0, -1) => 270,
        _ => 0,
    }
}

/// UIInterfaceOrientation (1 portrait, 2 upside down, 3 landscape left, 4 landscape right) as the panel's turn in
/// hid::orientation_rot's convention (measured: host/indigohid's "landscapeLeft" turns Safari to interface 3, whose
/// picture stands upright with the viewer's 90)
pub fn interface_rot(o: u64) -> u32 {
    match o {
        2 => 180,
        3 => 90,
        4 => 270,
        _ => 0,
    }
}

/// The bundle id a process's `.fg` marker names (simax writes it), for messages about a process that did not answer
pub(crate) fn fg_bundle(sock: &Path) -> String {
    std::fs::read_to_string(sock.with_extension("fg")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into())
}

fn s(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

pub fn snapshot(inst: &Instance, opt: SnapOpts) -> Result<Snapshot> {
    let mut s = snapshot_once(inst, opt)?;
    if s.ax_fresh {
        // a process just turned accessibility on for this request and answered before its accessibility bundles were
        // in (simax waits for them, up to half the request's time; a runtime without UIKit's bundle loader answers at
        // once): a fresh phone's first snapshot then listed no home-screen icons. Re-take cleanly once bundles load
        // without poisoning the fresh snapshot with stale incompleteness from the pre-load probe.
        settle(inst, Duration::from_millis(300), Duration::from_secs(2));
        s = snapshot_once(inst, opt)?;
    }
    s.finish();
    Ok(s)
}

fn sanitized_partial_reason(v: &Value) -> &'static str {
    match v["partial_reason"].as_str() {
        Some("budget") => "budget",
        Some("depth") => "depth",
        Some("elements_ex") => "elements_ex",
        Some("count_ex") => "count_ex",
        Some("count_max") => "count_max",
        Some("elem_ex") => "elem_ex",
        Some("elem_nil") => "elem_nil",
        Some("frame_ex") => "frame_ex",
        Some("attr_ex") => "attr_ex",
        Some("leaf_ex") => "leaf_ex",
        Some("modal_ex") => "modal_ex",
        Some("editor_ex") => "editor_ex",
        Some("no_editor") => "no_editor",
        Some("walk") => "walk",
        _ => "other",
    }
}

fn mark_incomplete(snap: &mut Snapshot, reason: impl Into<String>) {
    snap.foreground_incomplete = true;
    if snap.incomplete_reason.is_none() {
        snap.incomplete_reason = Some(reason.into());
    }
}

fn valid_receiver_elements(v: &Value) -> bool {
    v.as_array().is_some_and(|rows| rows.iter().all(|e| {
        ["role", "oid"].iter().all(|k| e[*k].as_str().is_some_and(|s| !s.is_empty()))
            && e["focused"].is_boolean()
            && ["enabled", "web", "offscreen"].iter().all(|k| e.get(*k).is_none_or(Value::is_boolean))
            && e["frame"].as_array().is_some_and(|r| r.len() == 4 && r.iter().all(Value::is_number))
    }))
}

#[derive(Debug, PartialEq, Eq)]
enum UnresponsiveFg {
    Suspended,
    Dead { unlink: bool },
    LiveIncomplete,
}

fn live_guest_states(inst: &Instance) -> HashMap<u32, char> {
    let procs = crate::appstate::scan();
    let mut states = HashMap::new();
    for host_pid in crate::appstate::phone_pids(inst, &procs) {
        if let Some(row) = procs.get(&host_pid) {
            states.insert(crate::appstate::ns_pid(host_pid), row.state);
        }
    }
    states
}

fn classify_unresponsive_fg(
    pid: u32,
    bundle: &str,
    connect_unavailable: bool,
    suspended: &HashSet<u32>,
    live_guest: &HashMap<u32, char>,
) -> UnresponsiveFg {
    if suspended.contains(&pid) {
        return UnresponsiveFg::Suspended;
    }
    // Fail closed when the kernel process table for this simulator instance is unavailable.
    if live_guest.is_empty() {
        return UnresponsiveFg::LiveIncomplete;
    }
    match live_guest.get(&pid).copied() {
        None | Some('Z') => UnresponsiveFg::Dead { unlink: connect_unavailable },
        Some('T' | 't') if is_wallpaper(bundle) => UnresponsiveFg::Suspended,
        _ => UnresponsiveFg::LiveIncomplete,
    }
}

fn snapshot_once(inst: &Instance, opt: SnapOpts) -> Result<Snapshot> {
    snapshot_once_with_guest_states(inst, opt, None)
}

fn snapshot_once_with_guest_states(
    inst: &Instance,
    opt: SnapOpts,
    mut live_guest: Option<HashMap<u32, char>>,
) -> Result<Snapshot> {
    let t0 = Instant::now();
    let req = json!({"op": "tree", "fg": true, "all": opt.all, "full": opt.full});
    let timeout = Duration::from_millis(if opt.timeout_ms > 0 { opt.timeout_ms } else { 6000 });
    let mut new_stuck: HashSet<u32> = HashSet::new();
    let was_stuck = load_refs(inst).stuck;
    let t_ask0 = Instant::now();
    let answers = ask_fg(inst, &req, timeout, &was_stuck)?;
    let answered: HashSet<PathBuf> = answers.iter().map(|a| a.0.clone()).collect();
    let ask_ms = t_ask0.elapsed().as_millis() as u64;
    let timing_on = std::env::var_os("X86SIM_AX_TIMING").is_some() || std::env::var_os("X86SIM_AX_DEBUG").is_some();
    let mut ep_timings: Vec<String> = Vec::new();
    let mut snap = Snapshot { phone: inst.name.clone(), platform: inst.platform.clone(), ..Default::default() };
    if !foreground_sockets(inst)?.is_subset(&answered) {
        mark_incomplete(&mut snap, "fg_missing");
    }
    let mut fronts: Vec<(u32, String, bool)> = Vec::new();
    // each app's main window on the display (simax offsets an iPadOS window by its scene's place)
    let mut app_rects: HashMap<String, [f64; 4]> = HashMap::new();
    // the space of each process that answered, on the screen in use: (rank: 0 an app on screen, 1 SpringBoard, 2 other
    // (a helper such as the keyboard's, which can lag behind a rotation), its bundle, space)
    let mut spaces: Vec<(u8, String, Space)> = Vec::new();
    let geo = Geometry::of(inst);
    let mut silent: Vec<String> = Vec::new();
    // views that draw their own pixels (simax `pixels`): OCR reads those with no elements inside
    let mut pixels: Vec<crate::ocr::Region> = Vec::new();
    let n_answers = answers.len();
    // SpringBoard's word on the device: locked, and the processes FrontBoard suspended
    let sb = answers.iter().find_map(|(sock, _, result, _)| result.as_ref().ok().filter(|v| v["bundle"] == SPRINGBOARD && v["pid"].as_u64() == Some(u64::from(pid_of_sock(sock)))));
    snap.locked = sb.and_then(|v| v["locked"].as_bool()).unwrap_or(false);
    let suspended: HashSet<u32> = sb.and_then(|v| v["suspended"].as_array()).into_iter().flatten().filter_map(|p| p.as_u64()).map(|p| p as u32).collect();
    for (sock, ep_ms, r, connect_unavailable) in answers {
        let v = match r {
            Ok(v) => {
                if timing_on {
                    let b = v["bundle"].as_str().unwrap_or("?");
                    let p = v["pid"].as_u64().unwrap_or(pid_of_sock(&sock) as u64);
                    ep_timings.push(format!("{b}({p})={ep_ms}ms"));
                }
                v
            }
            Err(e) => {
                let pid = pid_of_sock(&sock);
                let fg_b = fg_bundle(&sock);
                if timing_on {
                    ep_timings.push(format!("{fg_b}({pid})=ERR({ep_ms}ms)"));
                }
                let class = if suspended.contains(&pid) {
                    UnresponsiveFg::Suspended
                } else {
                    let live = live_guest.get_or_insert_with(|| live_guest_states(inst));
                    classify_unresponsive_fg(pid, &fg_b, connect_unavailable, &suspended, live)
                };
                match class {
                    UnresponsiveFg::Suspended => continue,
                    UnresponsiveFg::Dead { unlink } => {
                        if unlink {
                            let _ = std::fs::remove_file(&sock);
                            let _ = std::fs::remove_file(sock.with_extension("fg"));
                        }
                        continue;
                    }
                    UnresponsiveFg::LiveIncomplete => {}
                }
                // no answer at all: hung, or suspended (an extension RunningBoard suspended keeps its .fg: it draws
                // nothing either). Keep live non-wallpaper foreground apps out of the 80 ms stuck fast-fail set so a
                // slow cold-launching app can recover on the next full-timeout snapshot instead of getting trapped.
                mark_incomplete(&mut snap, "fg_timeout");
                let live_fg_app = !is_wallpaper(&fg_b)
                    && live_guest.as_ref().is_some_and(|states| matches!(states.get(&pid), Some('R' | 'S' | 'D')));
                if !live_fg_app {
                    new_stuck.insert(pid);
                }
                let who =
                    format!("{fg_b} (pid {pid}: {})", if was_stuck.contains(&pid) { "still no answer".to_string() } else { format!("no answer in {:.1} s", timeout.as_secs_f64()) });
                if std::env::var_os("X86SIM_AX_DEBUG").is_some() {
                    eprintln!("ax: {who}: {e:#}");
                }
                if !was_stuck.contains(&pid) {
                    snap.busy.push(who.clone());
                }
                silent.push(who);
                continue;
            }
        };
        let bundle = v["bundle"].as_str().unwrap_or("").to_string();
        if let Some(e) = v["error"].as_str() {
            mark_incomplete(&mut snap, "fg_error");
            snap.busy.push(format!("{bundle} (pid {}: {e})", v["pid"].as_u64().unwrap_or(0)));
            continue;
        }
        if let Some(n) = v["web_pending"].as_u64() {
            if n != 0 {
                mark_incomplete(&mut snap, "fg_web_pending");
                snap.busy.push(format!("{bundle} web content ({n} frame(s) did not answer in time; their elements are missing)"));
            }
        }
        if v["animating"].as_bool().unwrap_or(false) {
            snap.animating = true;
        }
        if v["ax_fresh"].as_bool().unwrap_or(false) {
            snap.ax_fresh = true;
        }
        if bundle.is_empty() || v["pid"].as_u64() != Some(u64::from(pid_of_sock(&sock))) {
            mark_incomplete(&mut snap, "fg_pid");
        }
        let state = v["state"].as_str().unwrap_or("");
        if state != "active" && state != "inactive" {
            if !matches!(state, "background" | "none") {
                mark_incomplete(&mut snap, "fg_state");
            }
            continue;
        }
        if !valid_receiver_elements(&v["elements"]) {
            mark_incomplete(&mut snap, "fg_invalid_els");
        }
        if v["partial"].as_bool() != Some(false) {
            mark_incomplete(&mut snap, format!("fg_partial_{}", sanitized_partial_reason(&v)));
        }
        if v.get("web_pending").is_some_and(|n| n.as_u64() != Some(0)) {
            mark_incomplete(&mut snap, "fg_web_pending");
        }
        let proc_space = geo.space(&v);
        let pid = v["pid"].as_u64().unwrap_or(0) as u32;
        // the focus (tvOS): the active process's focused item
        // (not a whole-screen item: a process whose focus sits on a window or a full-screen container)
        if v["focus_item"]["frame"].is_array() {
            let f = rect4(&v["focus_item"]["frame"]);
            let whole = v["screen"].as_array().map(|sc| f[2] * f[3] >= 0.9 * sc[0].as_f64().unwrap_or(1.0) * sc[1].as_f64().unwrap_or(1.0)).unwrap_or(false);
            if !whole && (snap.focus.is_none() || state == "active") {
                snap.focus = Some(f);
            }
        }
        if bundle != SPRINGBOARD && v["windows"][0]["frame"].is_array() {
            app_rects.insert(bundle.clone(), rect4(&v["windows"][0]["frame"]));
        }
        let windows = v["windows"].as_array().map(Vec::as_slice).unwrap_or_default();
        let wins: Vec<String> = windows.iter().map(|w| w["class"].as_str().unwrap_or("").to_string()).collect();
        // per window: its space, None when it is on a screen not in use (a two-screen phone's other screen)
        let win_space: Vec<Option<Space>> = windows.iter().map(|w| geo.space(w)).collect();
        // an element's window (class) and turn; None: on the screen not in use
        let place = |x: &Value| -> Option<(String, u32)> {
            let win = x["win"].as_u64().unwrap_or(0) as usize;
            let rot = match win_space.get(win) {
                Some(Some(sp)) => sp.rot,
                Some(None) => return None,
                None => proc_space.map(|s| s.rot).unwrap_or(0),
            };
            Some((wins.get(win).cloned().unwrap_or_default(), rot))
        };
        let mut has_app_content = false;
        for e in v["elements"].as_array().into_iter().flatten() {
            let Some((window, rot)) = place(e) else { continue };
            let class = e["class"].as_str().unwrap_or("");
            let layer = layer_of(&bundle, &window, class, e["id"].as_str().unwrap_or("")).to_string();
            if layer == "app" || layer == "home" {
                has_app_content = true;
            }
            if layer == "system" {
                snap.overlay = true;
            }
            snap.elements.push(El {
                r: String::new(),
                role: e["role"].as_str().unwrap_or("element").to_string(),
                label: s(&e["label"]),
                value: (e["role"] != "securefield").then(|| s(&e["value"])).flatten(),
                id: s(&e["id"]),
                hint: s(&e["hint"]),
                href: s(&e["href"]),
                frame: rect4(&e["frame"]),
                enabled: e["enabled"].as_bool().unwrap_or(true),
                selected: e["selected"].as_bool().unwrap_or(false),
                focused: e["focused"].as_bool().unwrap_or(false),
                offscreen: e["offscreen"].as_bool().unwrap_or(false),
                covered: false,
                web: e["web"].as_bool().unwrap_or(false),
                app: bundle.clone(),
                pid,
                layer,
                window,
                oid: e["oid"].as_str().unwrap_or("").to_string(),
                container: s(&e["in"]),
                more: e.get("more").cloned(),
                key: s(&e["key"]),
                rot,
                frame_url: s(&e["frame_url"]),
                ocr: false,
                empty: e["empty"].as_bool().unwrap_or(false),
            });
        }
        for p in v["pixels"].as_array().into_iter().flatten() {
            // an app that only draws pixels (a game) is still the app in front
            has_app_content |= !SHELLS.contains(&bundle.as_str());
            let Some((window, rot)) = place(p) else { continue };
            let class = p["class"].as_str().unwrap_or("").to_string();
            pixels.push(crate::ocr::Region {
                frame: rect4(&p["frame"]),
                layer: layer_of(&bundle, &window, &class, "").to_string(),
                kind: p["kind"].as_str().unwrap_or("").to_string(),
                class,
                app: bundle.clone(),
                pid,
                window,
                rot,
            });
        }
        for h in v["hidden"].as_array().into_iter().flatten() {
            let mut h = h.clone();
            h["app"] = json!(bundle);
            h["pid"] = json!(pid);
            h["window"] = json!(wins.get(h["win"].as_u64().unwrap_or(0) as usize).cloned().unwrap_or_default());
            snap.hidden.push(h);
        }
        if !is_shell(&bundle) && bundle != INPUT_UI && has_app_content {
            fronts.push((pid, bundle.clone(), state == "active"));
        }
        if let Some(sp) = proc_space {
            let rank = if bundle != SPRINGBOARD && !is_wallpaper(&bundle) && bundle != INPUT_UI && has_app_content && state == "active" {
                if is_remote_service(&bundle) { 1 } else { 0 }
            } else if bundle == SPRINGBOARD {
                2
            } else {
                3
            };
            spaces.push((rank, bundle.clone(), sp));
        }
    }
    if n_answers == 0 {
        if let Some(off) = device_off(inst) {
            bail!("{off}");
        }
        bail!("{}: no app answers (is the device running and booted to the home screen? its reader is host/simax)", inst.name);
    }
    if snap.elements.is_empty() && !silent.is_empty() && spaces.is_empty() {
        bail!("{}: no process on screen answered: {}", inst.name, silent.join("; "));
    }
    if inst.inner.is_some() {
        snap.display = Some(if inst.inner_active() { "inner" } else { "outer" }.into());
    }
    // a game engine's control and the caption inside it, read as two elements: the control says it
    drop_engine_captions(&mut snap.elements);
    // watchOS: Carousel's app grid covers the watch face (which stays active under it)
    if snap.elements.iter().any(|e| e.app == "com.apple.Carousel" && e.layer == "home") {
        snap.elements.retain(|e| e.app != WATCH_FACE);
    }
    // iPadOS windowed apps: SpringBoard's window chrome is not an overlay, and gives the windows' stacking order
    let z = windows_z(&mut snap);
    // top window first, then real apps before remote picker/view services, then active before inactive (an app under an alert)
    fronts.sort_by_key(|f| (std::cmp::Reverse(z.get(&f.1).copied().unwrap_or(-1)), is_remote_service(&f.1), !f.2));
    if !z.is_empty() {
        // what shows of an element is inside its window (a web page wider than the window): taps land there
        for e in snap.elements.iter_mut().filter(|e| e.layer == "app" && !e.offscreen) {
            if let Some(r) = app_rects.get(&e.app) {
                let [x, y, w, h] = e.frame;
                let (x0, y0, x1, y1) = (x.max(r[0]), y.max(r[1]), (x + w).min(r[0] + r[2]), (y + h).min(r[1] + r[3]));
                if x1 > x0 && y1 > y0 {
                    e.frame = [x0, y0, x1 - x0, y1 - y0];
                }
            }
        }
        cover(&mut snap.elements, &app_rects, &z);
    }
    snap.front = fronts.into_iter().map(|f| f.1).collect();
    // the screen as the front app sees it (the top window's app on an iPad; a portrait-only app on a sideways phone
    // keeps its portrait points), else SpringBoard's
    let front_space = snap.front.first().and_then(|b| spaces.iter().find(|s| s.0 == 0 && s.1 == *b));
    if let Some((_, _, sp)) = front_space.or_else(|| spaces.iter().min_by_key(|s| s.0)) {
        snap.screen = sp.size;
        snap.rot = sp.rot;
    }
    if snap.front.is_empty() {
        // the home screen: the platform's (tvOS HeadBoard, a watch's Carousel, ...)
        let home = snap.elements.iter().find(|e| e.layer == "home").map(|e| e.app.clone());
        snap.front.push(home.unwrap_or_else(|| SPRINGBOARD.into()));
    }
    if snap.screen.0 <= 0.0 {
        snap.screen = panel(inst).1;
    }
    // reading order on the home screen: rows, then columns (SpringBoard lists icons by page model)
    let idx: Vec<usize> = (0..snap.elements.len()).filter(|&i| snap.elements[i].layer == "home").collect();
    let mut home: Vec<El> = idx.iter().map(|&i| std::mem::take(&mut snap.elements[i])).collect();
    home.sort_by(|a, b| ((a.frame[1] / 20.0).round(), a.frame[0]).partial_cmp(&((b.frame[1] / 20.0).round(), b.frame[0])).unwrap_or(std::cmp::Ordering::Equal));
    for (i, e) in idx.into_iter().zip(home) {
        snap.elements[i] = e;
    }
    // text in pixels (views with no elements, the whole screen with ocr)
    let t_ocr0 = Instant::now();
    crate::ocr::augment(inst, &mut snap, pixels, opt.ocr, opt.no_ocr);
    let ocr_ms = t_ocr0.elapsed().as_millis() as u64;
    let t_refs0 = Instant::now();
    // Serialize ref assignment & persistence across concurrent snapshots under an exclusive flock after ask_fg finishes.
    let _refs_lock = RefsLock::acquire(inst);
    let mut st = load_refs(inst);
    st.stuck = new_stuck;
    let mut next = st.next.max(1);
    let last_els = std::mem::take(&mut st.last.elements);
    let mut have: HashSet<String> = last_els.iter().map(|e| e.r.clone()).collect();
    let ocr_prev: Vec<El> = st.ocr_prev.iter().filter(|o| !have.contains(&o.r)).cloned().collect();
    have.extend(ocr_prev.iter().map(|o| o.r.clone()));
    // the recently gone ones first: assign_refs's maps keep the later entry, so the last snapshot's own win a key
    let mut pool: Vec<El> = st.gone.iter().filter(|g| !have.contains(&g.r)).cloned().collect();
    pool.extend(last_els.iter().cloned());
    pool.extend(ocr_prev);
    assign_refs(&mut snap.elements, &pool, &mut next);
    let now: HashSet<&str> = snap.elements.iter().map(|e| e.r.as_str()).collect();
    let mut gone: Vec<El> = last_els
        .into_iter()
        .filter(|e| !now.contains(e.r.as_str()) && !e.ocr)
        .map(|mut e| {
            e.more = None;
            e
        })
        .collect();
    let kept: HashSet<String> = gone.iter().map(|g| g.r.clone()).collect();
    gone.extend(std::mem::take(&mut st.gone).into_iter().filter(|e| !now.contains(e.r.as_str()) && !kept.contains(&e.r)).map(|mut e| {
        e.more = None;
        e
    }));
    gone.truncate(GONE_KEEP);
    st.gone = gone;
    if opt.ocr {
        st.ocr_prev = snap.elements.iter().filter(|e| e.ocr).cloned().collect();
    }
    snap.ms = t0.elapsed().as_millis() as u64;
    snap.finish();
    st.next = next;
    // the full picture is remembered (an --all snapshot's off-screen elements keep their refs too)
    st.last = snap.clone();
    save_refs(inst, &st);
    drop(_refs_lock);
    let refs_ms = t_refs0.elapsed().as_millis() as u64;
    let total_ms = t0.elapsed().as_millis() as u64;
    if timing_on {
        eprintln!(
            "[ax-timing] total={}ms snap_ms={}ms ask_fg={}ms ocr={}ms refs={}ms els={} busy={} endpoints=[{}]",
            total_ms,
            snap.ms,
            ask_ms,
            ocr_ms,
            refs_ms,
            snap.elements.len(),
            snap.busy.len(),
            ep_timings.join(", ")
        );
    }
    Ok(snap)
}

/// The refs the last whole-screen OCR gave (text read from pixels)
pub(crate) fn ocr_refs(inst: &Instance) -> Vec<String> {
    load_refs(inst).ocr_prev.into_iter().map(|e| e.r).collect()
}

/// The last snapshot taken of the phone (for diffs and refs), if it is of this boot
pub fn last(inst: &Instance) -> Option<Snapshot> {
    let st = load_refs(inst);
    (!st.last.elements.is_empty()).then_some(st.last)
}

// ---------------------------------------------------------------------------------------------------------------------
// Finding elements

/// What an agent names: `@e3` / `e3` (a ref), `id:xyz` (an accessibility identifier), `x,y` / `x y` (a point), or
/// text (a label: exact, then prefix, then substring, case-insensitive; also matches values and identifiers), or
/// `<role>:text` (`icon:Siri`, `button:"Save"`, `control:Siri`): text matched only by elements of that role
pub enum Target {
    Ref(String),
    Id(String),
    Point(f64, f64),
    Text(String),
    Role(String, String),
}

impl Target {
    /// text, with or without a role: what is matched against labels
    pub fn text(&self) -> Option<&str> {
        match self {
            Target::Text(t) | Target::Role(_, t) => Some(t),
            _ => None,
        }
    }
}

/// The roles a target may name before a colon (the snapshot's roles, docs/protocols/SIMAX.md), and the groups:
/// `field` (textfield, searchfield), `control` (anything that acts: not text, heading, image, element, webview)
pub const TARGET_ROLES: &[&str] = &[
    "icon",
    "button",
    "link",
    "switch",
    "adjustable",
    "slider",
    "textfield",
    "searchfield",
    "securefield",
    "field",
    "key",
    "tabbar",
    "tab",
    "cell",
    "heading",
    "image",
    "text",
    "node",
    "element",
    "list",
    "control",
];

/// Whether an element of `role` is one a `<want>:` target names
pub fn role_is(role: &str, want: &str) -> bool {
    match want {
        "field" => matches!(role, "textfield" | "searchfield" | "securefield" | "textview" | "textbox" | "searchbox"),
        "slider" => role == "adjustable",
        "tab" => matches!(role, "tab" | "tabbar" | "button"),
        "control" => actionable(role),
        w => role == w,
    }
}

/// Text as label matching compares it: composed (NFC: Foundation-backed labels such as the Files app's file names come
/// decomposed, "e" + U+0301, while typed text is "\u{e9}"), every kind of space a plain one, case kept
pub(crate) fn canon(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfc().map(|c| if c.is_whitespace() { ' ' } else { c }).collect()
}

/// canon, case-blind
pub(crate) fn fold(s: &str) -> String {
    canon(s).to_lowercase()
}

pub fn parse_target(t: &str) -> Target {
    let t = t.trim();
    if let Some(r) = t.strip_prefix('@') {
        return Target::Ref(r.to_string());
    }
    if t.len() > 1 && t.starts_with('e') && t[1..].chars().all(|c| c.is_ascii_digit()) {
        return Target::Ref(t.to_string());
    }
    if let Some(i) = t.strip_prefix("id:").or_else(|| t.strip_prefix("id=")) {
        return Target::Id(i.to_string());
    }
    if let Some((r, rest)) = t.split_once(':') {
        let r = r.trim().to_lowercase();
        let rest = rest.trim();
        let rest = rest.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(rest);
        if TARGET_ROLES.contains(&r.as_str()) && !rest.is_empty() {
            return Target::Role(r, rest.to_string());
        }
    }
    let nums: Vec<f64> = t.split([',', ' ']).filter(|s| !s.is_empty()).filter_map(|s| s.parse::<f64>().ok().filter(|v| v.is_finite())).collect();
    if nums.len() == 2 && t.split([',', ' ']).filter(|s| !s.is_empty()).count() == 2 {
        return Target::Point(nums[0], nums[1]);
    }
    Target::Text(t.to_string())
}

fn layer_rank(l: &str) -> u8 {
    match l {
        "system" => 0,
        "app" => 1,
        "window" => 2,
        "home" => 3,
        _ => 4,
    }
}

fn actionable(role: &str) -> bool {
    !matches!(role, "text" | "heading" | "image" | "element" | "webview" | "list")
}

/// Every element matching a target, best first: on screen, top layer (SpringBoard's alerts over the app), how well
/// the text matches, controls before text.
pub fn find_all<'a>(snap: &'a Snapshot, target: &Target) -> Vec<&'a El> {
    find_all_q(snap, target, u8::MAX)
}

/// find_all, text matches no worse than `worst` (0 exact label, 1 exact id / value, 2 label prefix, 3 substring)
pub fn find_all_q<'a>(snap: &'a Snapshot, target: &Target, worst: u8) -> Vec<&'a El> {
    let mut v: Vec<(u8, bool, &El)> = Vec::new();
    // the label exactly as written, case and all: "Sign Up" is the button scrolled out of view, not the title "Sign
    // up" on screen (case-blind, both were exact matches and the one on screen won)
    let as_written = target.text().map(canon);
    let folded = target.text().map(fold).unwrap_or_default();
    for e in &snap.elements {
        let q = match target {
            Target::Ref(r) => (e.r == *r).then_some(0),
            Target::Id(i) => (e.id.as_deref() == Some(i.as_str())).then_some(0),
            Target::Point(..) => None,
            Target::Role(r, _) if !role_is(&e.role, r) => None,
            Target::Text(_) | Target::Role(..) => {
                // case, space and normalization blind: labels carry no-break spaces ("Apple\u{a0}TV", "8:14\u{202f}AM")
                // and decomposed accents (file names)
                let t = folded.as_str();
                let l = fold(e.label.as_deref().unwrap_or(""));
                let val = fold(e.value.as_deref().unwrap_or(""));
                let id = fold(e.id.as_deref().unwrap_or(""));
                if l == t {
                    Some(0)
                } else if id == t || val == t {
                    Some(1)
                } else if !l.is_empty() && holds_at(&l, t, true) {
                    Some(2)
                } else if holds_at(&l, t, false) {
                    Some(3)
                } else if holds_at(&val, t, false) {
                    Some(4)
                } else if e.ocr && crate::ocr::near(&l, t) {
                    // text read from pixels: a letter or two read wrong
                    Some(2)
                } else {
                    None
                }
            }
        };
        if let Some(q) = q.filter(|q| *q <= worst) {
            let exact_case = q == 0 && as_written.as_deref().is_some_and(|w| e.label.as_deref().map(canon).as_deref() == Some(w));
            v.push((q, exact_case, e));
        }
    }
    // the front-most app's element wins a tie (iPadOS: two windows with a Back button each)
    let front_rank = |app: &str| snap.front.iter().position(|f| f == app).unwrap_or(usize::MAX);
    // among the good matches (the label, an id or value), controls before plain text: a stray "Siri" text is not the
    // Siri icon
    v.sort_by_key(|(q, exact_case, e)| (!*exact_case, e.offscreen || e.covered, *q >= 2, !actionable(&e.role), layer_rank(&e.layer), *q, front_rank(&e.app), e.role == "webview"));
    v.into_iter().map(|x| x.2).collect()
}

/// `hay` holds `needle` (at its start with `prefix`), and not as a part of a longer number: "Score: 1" is not in
/// "Score: 10" (a counter a wait is for), "Item 2" not in "Item 12"
pub(crate) fn holds_at(hay: &str, needle: &str, prefix: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    let digit_at = |s: &str, end: bool| if end { s.chars().next_back() } else { s.chars().next() }.is_some_and(|c| c.is_ascii_digit());
    let (n0, n1) = (digit_at(needle, false), digit_at(needle, true));
    let mut from = 0;
    while let Some(i) = hay[from..].find(needle).map(|i| i + from) {
        if prefix && i > 0 {
            return false;
        }
        let j = i + needle.len();
        if !(n0 && digit_at(&hay[..i], true)) && !(n1 && digit_at(&hay[j..], false)) {
            return true;
        }
        from = i + hay[i..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub fn find<'a>(snap: &'a Snapshot, target: &str) -> Result<&'a El> {
    let t = parse_target(target);
    find_all(snap, &t).into_iter().next().ok_or_else(|| {
        if matches!(t, Target::Ref(_)) {
            anyhow!("no element {target} on screen now (refs come from the last snapshot; take a new one)")
        } else {
            // the home screen shows one page of icons: the app may be on another
            let page = snap.elements.iter().find(|e| e.id.as_deref() == Some("spotlight-pill")).and_then(|e| e.value.clone()).filter(|v| v.starts_with("Page ") && !v.starts_with("Page 1 of 1"));
            match page {
                Some(p) => anyhow!(
                    "nothing on screen matches {target:?} (the home screen shows {p}: icons on other pages are not listed; {})",
                    if p.starts_with("Page 1 ") { "swipe left for the next page" } else { "press home for page 1, or swipe" }
                ),
                None => anyhow!("nothing on screen matches {target:?}"),
            }
        }
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// Acting

/// The panel in use: an unfolded two-screen phone's inner screen (its simfb display id and the turn it is mounted
/// at), else the main screen; and its upright size in points
fn panel(inst: &Instance) -> (Option<(u32, u32)>, (f64, f64)) {
    let sc = inst.scale.max(1.0) as f64;
    match inst.inner.as_ref().filter(|_| inst.inner_active()) {
        Some(d) => {
            let (w, h) = d.upright();
            (Some((d.id, d.rotation)), (w as f64 / sc, h as f64 / sc))
        }
        None => (None, (inst.screen.0 as f64 / sc, inst.screen.1 as f64 / sc)),
    }
}

/// Where points are: the screen size (points) and the interface orientation's turn of the panel they are given in.
/// UIKit's screen coordinates turn with the interface, not with the device: a portrait-only app on a phone held
/// landscape keeps portrait coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Space {
    pub size: (f64, f64),
    pub rot: u32,
}

impl Space {
    /// the same screen in another interface orientation
    pub fn turned(&self, rot: u32) -> Space {
        let d = (rot + 360 - self.rot % 360) % 180;
        Space { size: if d == 90 { (self.size.1, self.size.0) } else { self.size }, rot }
    }

    /// a point in this space -> normalized upright coordinates of the interface's picture (Hid turns them to the panel)
    pub fn norm(&self, x: f64, y: f64) -> (f32, f32) {
        ((x / self.size.0.max(1.0)) as f32, (y / self.size.1.max(1.0)) as f32)
    }
}

impl Snapshot {
    /// the space its points are in (the front app's)
    pub fn space(&self) -> Space {
        Space { size: self.screen, rot: self.rot }
    }

    /// the space an element's frame is in (its own window's orientation: SpringBoard's status bar can be turned
    /// another way than a portrait-only app under it)
    pub fn space_of(&self, e: &El) -> Space {
        self.space().turned(e.rot)
    }
}

/// The touch / key channel to the phone for points in a space: the panel in use (an unfolded phone's inner screen)
/// and the turn from the interface's picture to the panel
pub(crate) fn hid_for(inst: &Instance, sp: Space) -> Hid {
    let mut h = Hid::new(&inst.sock);
    match panel(inst).0 {
        Some((id, native)) => h.display = Some((id, (native + sp.rot) % 360)),
        None => h.main_rot = sp.rot % 360,
    }
    h
}

/// The front app's space now: a quick `info` of the processes on screen (no walk), else the last snapshot's, else the
/// device orientation's
pub fn front_space(inst: &Instance) -> Space {
    let answers = ask_fg(inst, &json!({"op": "info"}), Duration::from_millis(1500), &load_refs(inst).stuck).unwrap_or_default();
    let geo = Geometry::of(inst);
    let front = last(inst).map(|s| s.front).unwrap_or_default();
    let mut best: Option<((u8, usize), Space)> = None;
    for (_, _, r, _) in answers {
        let Ok(v) = r else { continue };
        let st = v["state"].as_str().unwrap_or("");
        if !matches!(st, "active" | "inactive") || v["error"].is_string() {
            continue;
        }
        let Some(sp) = geo.space(&v) else { continue };
        // the app the last snapshot had in front (view services and the keyboard host are active too; of two iPad
        // windows, the top one), else SpringBoard
        let bundle = v["bundle"].as_str().unwrap_or("");
        let pos = front.iter().position(|f| f == bundle);
        let rank = match pos {
            Some(i) if bundle != SPRINGBOARD && st == "active" => (0, i),
            _ if bundle == SPRINGBOARD => (1, 0),
            _ => (2, 0),
        };
        if best.is_none_or(|b| rank < b.0) {
            best = Some((rank, sp));
        }
    }
    if let Some((_, sp)) = best {
        return sp;
    }
    if let Some(s) = last(inst).filter(|s| s.screen.0 > 0.0) {
        return s.space();
    }
    let rot = inst.orientation().as_deref().and_then(hid::orientation_rot).unwrap_or(0);
    Space { size: panel(inst).1, rot: 0 }.turned(rot)
}

/// The frame ring of the screen in use (an unfolded two-screen phone draws on its inner screen's ring)
pub fn screen_ring(inst: &Instance) -> PathBuf {
    match inst.inner.as_ref().filter(|_| inst.inner_active()) {
        Some(d) => d.ring.clone(),
        None => inst.ring.clone(),
    }
}

/// The newest frame's number, to settle on what a change draws (settle_since)
pub fn frame_seq(inst: &Instance) -> u64 {
    Ring::new(&screen_ring(inst)).seq()
}

/// After a change made when the newest frame was `seq0`: waits up to `first` for it to draw anything (a setting can
/// take a second before its first frame), then until the screen has been still for `quiet`, at most `max` in all
pub fn settle_since(inst: &Instance, seq0: u64, first: Duration, quiet: Duration, max: Duration) {
    let t0 = Instant::now();
    let mut ring = Ring::new(&screen_ring(inst));
    if ring.seq() == seq0 {
        ring.wait(seq0, first);
    }
    settle(inst, quiet, max.saturating_sub(t0.elapsed()));
}

/// Waits until the screen has been still for `quiet` (no new frame), at most `max`
pub fn settle(inst: &Instance, quiet: Duration, max: Duration) {
    let mut ring = Ring::new(&screen_ring(inst));
    let end = Instant::now() + max;
    let mut seq = ring.seq();
    // the first frame of a reaction can take a moment to come (a slow app under the translator)
    let mut q = quiet.max(Duration::from_millis(600));
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let n = ring.wait(seq, q.min(left));
        if n == seq {
            return;
        }
        seq = n;
        q = quiet;
    }
}

/// A touch at a point (screen points of `sp`), held `hold_ms` (80: a tap; 600+: a long press)
pub fn touch_at(inst: &Instance, sp: Space, x: f64, y: f64, hold_ms: u64) {
    let (nx, ny) = sp.norm(x, y);
    let mut h = hid_for(inst, sp);
    h.touch("down", nx, ny, None);
    if hold_ms > 200 {
        // a still finger keeps reporting (a digitizer does at its scan rate)
        let end = Instant::now() + Duration::from_millis(hold_ms);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            h.touch("move", nx, ny, None);
        }
    } else {
        std::thread::sleep(Duration::from_millis(hold_ms));
    }
    h.touch("up", nx, ny, None);
}

/// A drag from (x1, y1) to (x2, y2) in points over `ms`; `hold_ms` still at the end (no fling: a precise scroll)
pub fn drag(inst: &Instance, sp: Space, from: (f64, f64), to: (f64, f64), ms: u64, hold_ms: u64) {
    let scr = sp.size;
    let (a, b) = (sp.norm(from.0, from.1), sp.norm(to.0, to.1));
    let mut h = hid_for(inst, sp);
    let edge = hid::edge_at(a.0, a.1, scr.0 as u32, scr.1 as u32);
    // ease out into a hold, so UIKit sees the finger stop (no momentum)
    h.swipe(a, b, ms as f64, hold_ms as f64, edge);
}

/// Resolves a target to an element of a fresh snapshot (a ref: of the last one, checked against the screen now)
pub fn resolve(inst: &Instance, target: &str) -> Result<(El, Snapshot)> {
    let snap = snapshot(inst, SnapOpts::default())?;
    let err = match find(&snap, target) {
        Ok(e) => {
            // text that matched only case-blind ("Sign up" for "Sign Up"): an element out of view with the label as
            // written is what was meant (the default snapshot leaves far ones out)
            if let Some(t) = parse_target(target).text().map(String::from) {
                if e.label.as_deref().map(canon) != Some(canon(&t)) && e.label.as_deref().is_some_and(|l| fold(l) == fold(&t)) {
                    if let Ok(s2) = snapshot(inst, SnapOpts { all: true, ..Default::default() }) {
                        if let Some(x) = find_all(&s2, &parse_target(target)).into_iter().next().filter(|x| x.label.as_deref().map(canon) == Some(canon(&t))) {
                            return Ok((x.clone(), s2));
                        }
                    }
                }
            }
            return Ok((e.clone(), snap));
        }
        Err(e) => e,
    };
    // a ref from snapshot all=true: an element scrolled far out of view, which the default snapshot leaves out (the
    // action scrolls it in, as for one just out of view)
    if matches!(parse_target(target), Target::Ref(_)) {
        if let Ok(s2) = snapshot(inst, SnapOpts { all: true, ..Default::default() }) {
            if let Ok(e) = find(&s2, target) {
                return Ok((e.clone(), s2));
            }
        }
    }
    // text no element says, or a ref a whole-screen OCR gave: read the screen's pixels too
    if crate::ocr::worth_a_look(inst, &parse_target(target)) {
        let s2 = snapshot(inst, SnapOpts { ocr: true, ..Default::default() })?;
        if let Ok(e) = find(&s2, target) {
            return Ok((e.clone(), s2));
        }
    }
    Err(err)
}

/// `x86sim find TARGET --json`: the elements a target matches, best first
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct Found {
    pub schema: Schema<1>,
    pub phone: String,
    pub elements: Vec<El>,
}

/// What an action (tap, type, scroll ...) answers: `--json` on the command line
#[derive(Debug, Clone, Serialize, Default, JsonSchema)]
pub struct Outcome {
    pub schema: Schema<1>,
    /// what was done, one line
    pub did: String,
    /// the screen after it settled (None when the action asked for none)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

/// What an action answers with: the screen after it (full), only the changes (diff), or nothing (none)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum After {
    Full,
    Diff,
    None,
}

impl After {
    pub fn parse(s: Option<&str>) -> After {
        match s {
            Some("diff") => After::Diff,
            Some("none") => After::None,
            _ => After::Full,
        }
    }
}

pub fn outcome(inst: &Instance, did: String, before: Option<Snapshot>, after: After) -> Outcome {
    if after == After::None {
        return Outcome { did, ..Default::default() };
    }
    let t0 = Instant::now();
    settle(inst, Duration::from_millis(350), Duration::from_millis(4000));
    let mut snap = snapshot(inst, SnapOpts::default());
    // still animating (a transition can pause drawing for longer than the quiet window): again, a few times
    while matches!(&snap, Ok(s) if s.animating) && t0.elapsed() < Duration::from_secs(6) {
        settle(inst, Duration::from_millis(200), Duration::from_millis(1500));
        snap = snapshot(inst, SnapOpts::default());
    }
    match snap {
        Ok(s) => {
            let diff = (after == After::Diff).then(|| before.map(|b| s.diff(&b)).unwrap_or_else(|| s.text()));
            Outcome { did, screen: Some(s), diff, ..Default::default() }
        }
        Err(e) => Outcome { did: format!("{did}; then no snapshot: {e:#}"), ..Default::default() },
    }
}

impl Outcome {
    pub fn text(&self) -> String {
        let mut s = self.did.clone();
        s.push('\n');
        if let Some(d) = &self.diff {
            s += d;
        } else if let Some(sc) = &self.screen {
            s += &sc.text();
        }
        s
    }
}

/// Tap an element (ref, id:, text) or a point ("x y"). On an Apple TV (no touchscreen: the Siri Remote moves a focus)
/// the focus is moved onto the element with the remote's arrows and select is pressed, as XCUIRemote does.
pub fn tap(inst: &Instance, target: &str, hold_ms: u64, after: After) -> Result<Outcome> {
    tap_checked(inst, target, hold_ms, after, &mut || Ok(()))
}

fn tap_checked(inst: &Instance, target: &str, hold_ms: u64, after: After, check: &mut impl FnMut() -> Result<()>) -> Result<Outcome> {
    if inst.platform == "tvos" {
        check()?;
        return tv_select(inst, target, hold_ms, after);
    }
    if inst.platform == "xros" {
        check()?;
        return xr_activate(inst, target, hold_ms, after);
    }
    let (x, y, what, is_icon, before, sp) = match parse_target(target) {
        Target::Point(x, y) => (x, y, format!("({x:.0},{y:.0})"), false, last(inst), front_space(inst)),
        _ => {
            let (mut e, mut snap) = resolve(inst, target)?;
            if e.offscreen {
                bring_into_view(inst, &e)?;
                let s2 = snapshot(inst, SnapOpts::default())?;
                e = find(&s2, &format!("@{}", e.r)).cloned().or_else(|_| find(&s2, target).cloned())?;
                snap = s2;
            }
            if e.covered {
                // iPadOS: under another app's window; a touch there would hit that window
                let front = snap.front.first().cloned().unwrap_or_default();
                bail!("@{} is under {front}'s window: bring {} to the front first (tap a part of its window that shows, or its icon in the dock)", e.r, e.app);
            }
            let sp = snap.space_of(&e);
            let (x, y) = e.center(sp.size);
            (x, y, e.brief(), e.role == "icon", Some(snap), sp)
        }
    };
    anyhow::ensure!(simhid_up(inst), "{}: its touch input (host/indigohid) does not answer (is the device still starting?)", inst.name);
    check()?;
    touch_at(inst, sp, x, y, hold_ms);
    let verb = if hold_ms >= 500 { "long-pressed" } else { "tapped" };
    let mut did = format!("{verb} {what} at ({x:.0},{y:.0})");
    if hold_ms < 500 && is_icon && after != After::None {
        // an app icon: the answer is the app, once it is in front (its first frames can take seconds to come). On a
        // phone just booted the home screen can still be settling (icons flying in, a page laid out again) and the
        // touch lands between icons: when nothing opened, the icon is looked up again and tapped once more.
        let front0 = before.as_ref().map(|b| b.front.clone()).unwrap_or_default();
        if !wait_front_change(inst, front0.clone(), Duration::from_secs(6)) {
            if let Ok((e, snap)) = resolve(inst, target) {
                // only when the screen shows the same things (an icon that opened a folder or a menu did something)
                let items = |s: &Snapshot| {
                    let mut v: Vec<(String, String)> = s.elements.iter().filter(|e| e.layer != "status").map(|e| (e.role.clone(), e.label.clone().unwrap_or_default())).collect();
                    v.sort();
                    v
                };
                let same = before.as_ref().is_some_and(|b| items(b) == items(&snap));
                if e.role == "icon" && snap.front == front0 && same {
                    let sp = snap.space_of(&e);
                    let (x2, y2) = e.center(sp.size);
                    touch_at(inst, sp, x2, y2, hold_ms);
                    did += &format!("; nothing opened, tapped again at ({x2:.0},{y2:.0})");
                    wait_front_change(inst, front0, Duration::from_secs(10));
                }
            }
        }
    }
    Ok(outcome(inst, did, before, after))
}

// ---------------------------------------------------------------------------------------------------------------------
// tvOS: the focus engine

fn center_of(f: &[f64; 4]) -> (f64, f64) {
    (f[0] + f[2] / 2.0, f[1] + f[3] / 2.0)
}

/// The element a target names on an Apple TV: a point picks the element under it (front layer first)
fn tv_find(snap: &Snapshot, target: &str) -> Result<El> {
    if let Target::Point(x, y) = parse_target(target) {
        let mut hits: Vec<&El> = snap.elements.iter().filter(|e| !e.offscreen && e.frame[0] <= x && x <= e.frame[0] + e.frame[2] && e.frame[1] <= y && y <= e.frame[1] + e.frame[3]).collect();
        hits.sort_by(|a, b| {
            (layer_rank(&a.layer), !actionable(&a.role), a.frame[2] * a.frame[3])
                .partial_cmp(&(layer_rank(&b.layer), !actionable(&b.role), b.frame[2] * b.frame[3]))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        return hits.first().map(|e| (*e).clone()).ok_or_else(|| anyhow!("no element at ({x:.0},{y:.0})"));
    }
    find(snap, target).cloned()
}

/// Moves the tvOS focus onto a target with the remote's arrows (keyboard arrows: the same focus moves), checking the
/// focus after every press: the larger distance first, the other axis when the focus does not move. Answers the
/// element (now focused) and the snapshot that shows it.
pub fn tv_focus(inst: &Instance, target: &str) -> Result<(El, Snapshot, u32)> {
    let mut snap = snapshot(inst, SnapOpts::default())?;
    let first = tv_find(&snap, target)?;
    let mut h = Hid::new(&inst.sock); // remote keys: no touch space
    let mut presses = 0;
    let mut blocked: HashSet<u32> = HashSet::new();
    let mut last_focus: Option<[f64; 4]> = None;
    let mut last_key = 0;
    let mut same = 0;
    for _ in 0..60 {
        // the same element: its ref (refs follow the element as the focus scales it), else the target again
        let e = find(&snap, &format!("@{}", first.r)).cloned().or_else(|_| tv_find(&snap, target))?;
        if e.focused && snap.focused_el().map(|x| x.r == e.r).unwrap_or(true) {
            return Ok((e, snap, presses));
        }
        // the focused element (the front app's first), else where the focus engine says it is
        let fel = snap.focused_el().map(|x| x.frame);
        let Some(f) = fel.or(snap.focus) else {
            bail!("nothing has the focus on screen (an app that takes no remote focus?): cannot move it to @{}", e.r);
        };
        if last_focus == Some(f) && last_key != 0 {
            // that press did not move the focus: that way is closed from here. A focus on a container that moves its
            // own highlight (tvOS's keyboard: the focus is the whole keyboard) stays put for a few presses first.
            same += 1;
            if fel.is_some() || same >= 6 {
                blocked.insert(last_key);
            }
        } else {
            blocked.clear();
            same = 0;
        }
        last_focus = Some(f);
        let (fx, fy) = center_of(&f);
        let (tx, ty) = center_of(&e.frame);
        let (dx, dy) = (tx - fx, ty - fy);
        // in the same row / column: along it; else the larger distance first
        let same_row = (e.frame[1] < f[1] + f[3]) && (f[1] < e.frame[1] + e.frame[3]);
        let same_col = (e.frame[0] < f[0] + f[2]) && (f[0] < e.frame[0] + e.frame[2]);
        let horiz = if dx.abs() < 1.0 {
            0
        } else if dx > 0.0 {
            0x4f
        } else {
            0x50
        };
        let vert = if dy.abs() < 1.0 {
            0
        } else if dy > 0.0 {
            0x51
        } else {
            0x52
        };
        let order = if same_row {
            [horiz, vert]
        } else if same_col {
            [vert, horiz]
        } else if dx.abs() > dy.abs() {
            [horiz, vert]
        } else {
            [vert, horiz]
        };
        if std::env::var_os("X86SIM_AX_DEBUG").is_some() {
            eprintln!("tv_focus: focus {f:?} target @{} {:?} blocked {blocked:?} order {order:?}", e.r, e.frame);
        }
        let Some(k) = order.into_iter().find(|k| *k != 0 && !blocked.contains(k)) else {
            bail!("the focus cannot reach @{} {} from where it is (tried {}): it may not be focusable", e.r, e.label.as_deref().map(quote).unwrap_or_default(), presses);
        };
        let seq = frame_seq(inst);
        h.key_tap(k, 40);
        presses += 1;
        last_key = k;
        // the focus animates (scale, parallax): wait for it to settle before reading where it is
        settle_since(inst, seq, Duration::from_millis(700), Duration::from_millis(150), Duration::from_millis(1500));
        snap = snapshot(inst, SnapOpts::default())?;
    }
    bail!("the focus did not reach {target:?} in {presses} presses")
}

fn tv_select(inst: &Instance, target: &str, hold_ms: u64, after: After) -> Result<Outcome> {
    let before = last(inst);
    let (e, _, presses) = tv_focus(inst, target)?;
    // select: the remote's click (held: a long press, e.g. to rearrange the Home Screen)
    Hid::new(&inst.sock).press_for("select", hold_ms.max(80));
    let verb = if hold_ms >= 500 { "long-pressed select on" } else { "selected" };
    let did = format!("{verb} {} (focus moved with {presses} remote press{})", e.brief(), if presses == 1 { "" } else { "es" });
    Ok(outcome(inst, did, before, after))
}

// ---------------------------------------------------------------------------------------------------------------------
// visionOS: windows float in a rendered room. An element's frame is in its window's own points, and where that window
// is on the display depends on its place in 3D and the eyes' pose, so a point on the display cannot be computed from
// it. Elements are acted on through accessibility instead (what VoiceOver does): accessibilityActivate for a tap,
// the scroll view's offset for a scroll. sim_pointer still drives the system pointer by display position.

fn xr_activate(inst: &Instance, target: &str, hold_ms: u64, after: After) -> Result<Outcome> {
    if matches!(parse_target(target), Target::Point(..)) {
        bail!(
            "Vision Pro: a point is in a window's own coordinates, not the display's: tap an element (@ref, id:, text), or move the system pointer with sim_pointer (at x y on the display) and click"
        );
    }
    anyhow::ensure!(hold_ms < 500, "Vision Pro: no long press through accessibility (use sim_pointer down / up)");
    let (mut e, mut snap) = resolve(inst, target)?;
    if e.offscreen {
        scroll_into_view(inst, &e)?;
        snap = snapshot(inst, SnapOpts::default())?;
        e = find(&snap, &format!("@{}", e.r)).cloned().or_else(|_| find(&snap, target).cloned())?;
    }
    anyhow::ensure!(!e.web, "Vision Pro: web content cannot be activated through accessibility yet (sim_pointer)");
    let sock = sock_of_pid(inst, e.pid).ok_or_else(|| anyhow!("{} is gone", e.app))?;
    let r = ask(&sock, &json!({"op": "activate", "oid": e.oid, "tap": true}), Duration::from_secs(4))?.ok_or_else(|| anyhow!("{} is gone", e.app))?;
    if let Some(err) = r["error"].as_str() {
        bail!("cannot activate @{}: {err}", e.r);
    }
    let did = if r["tapped"].as_bool() == Some(true) {
        format!("activated {} (Vision Pro: a tap made in the app at its activation point, as VoiceOver does when accessibilityActivate is not enough)", e.brief())
    } else if r["ok"].as_bool() == Some(true) {
        format!("activated {} (Vision Pro: accessibilityActivate, as VoiceOver)", e.brief())
    } else {
        format!("{} did not take accessibilityActivate (nothing happened; try sim_pointer)", e.brief())
    };
    let before = Some(snap);
    if did.starts_with("activated") && (e.role == "icon" || e.app == "com.apple.RealityLauncher") {
        wait_front_change(inst, before.as_ref().map(|b| b.front.clone()).unwrap_or_default(), Duration::from_secs(10));
    }
    Ok(outcome(inst, did, before, after))
}

/// visionOS: scroll the front app's main scroll view (simax scrollby)
fn xr_scroll(inst: &Instance, direction: &str, amount: f64, after: After) -> Result<Outcome> {
    let before = last(inst);
    let snap = snapshot(inst, SnapOpts::default())?;
    let front = snap.front.first().cloned().unwrap_or_default();
    let pid = snap.elements.iter().find(|e| e.app == front).map(|e| e.pid).ok_or_else(|| anyhow!("no app in front to scroll"))?;
    let sock = sock_of_pid(inst, pid).ok_or_else(|| anyhow!("{front} is gone"))?;
    let r = ask(&sock, &json!({"op": "scrollby", "dir": direction, "amount": amount.clamp(0.05, 2.0)}), Duration::from_secs(3))?.ok_or_else(|| anyhow!("{front} is gone"))?;
    if let Some(err) = r["error"].as_str() {
        bail!("cannot scroll {direction}: {err}");
    }
    let moved = r["moved"].as_bool().unwrap_or(false);
    Ok(outcome(inst, format!("scrolled {front}'s {} {direction}{}", r["view"].as_str().unwrap_or("scroll view"), if moved { "" } else { " (already at the end)" }), before, after))
}

/// Waits (on new frames) until a snapshot meets `done`; false when none did in time
fn wait_screen(inst: &Instance, timeout: Duration, done: impl Fn(&Snapshot) -> bool) -> bool {
    let t0 = Instant::now();
    let mut ring = Ring::new(&screen_ring(inst));
    while t0.elapsed() < timeout {
        let seq = ring.seq();
        if snapshot(inst, SnapOpts::default()).is_ok_and(|s| done(&s)) {
            return true;
        }
        ring.wait(seq, Duration::from_millis(500));
    }
    false
}

/// Waits until `bundle` is in front, showing something
fn wait_front_is(inst: &Instance, bundle: &str, timeout: Duration) {
    wait_screen(inst, timeout, |s| s.front.first().map(|f| f.as_str()) == Some(bundle) && s.elements.iter().any(|e| e.app == bundle && e.layer == "app"));
}

/// Waits until the apps in front differ from `front`; false when they did not in time
fn wait_front_change(inst: &Instance, front: Vec<String>, timeout: Duration) -> bool {
    wait_screen(inst, timeout, |s| s.front != front && s.elements.iter().any(|e| e.layer == "app"))
}

/// `scroll_into_view`, and when the element is still out of view after it (simax's scroll did not move a SwiftUI
/// Form: a button far down stayed at y 1098 and tap said its ref was gone), swipes toward it as scroll_to does
pub(crate) fn bring_into_view(inst: &Instance, e: &El) -> Result<()> {
    let first = scroll_into_view(inst, e);
    let target = format!("@{}", e.r);
    let shown = |s: &Snapshot| find_all_q(s, &parse_target(&target), 0).into_iter().any(|x| !x.offscreen);
    if snapshot(inst, SnapOpts::default()).is_ok_and(|s| shown(&s)) {
        return Ok(());
    }
    let screen_h = last(inst).map(|s| s.screen.1).unwrap_or(0.0);
    let dir = if e.frame[1] < 0.0 {
        "up"
    } else if e.frame[0] < 0.0 {
        "left"
    } else if screen_h > 0.0 && e.frame[1] >= screen_h {
        "down"
    } else if e.frame[0] > 0.0 && e.frame[1] < screen_h {
        "right"
    } else {
        "down"
    };
    match scroll_to(inst, &target, dir, 10, After::None) {
        Ok(_) => Ok(()),
        Err(e2) => first.and(Err(e2)),
    }
}

pub(crate) fn scroll_into_view(inst: &Instance, e: &El) -> Result<()> {
    let sock = sock_of_pid(inst, e.pid).ok_or_else(|| anyhow!("{} is gone", e.app))?;
    let r = ask(&sock, &json!({"op": "scroll", "oid": e.oid}), Duration::from_secs(3))?.ok_or_else(|| anyhow!("{} is gone", e.app))?;
    if let Some(err) = r["error"].as_str() {
        bail!("cannot scroll to @{}: {err}", e.r);
    }
    settle(inst, Duration::from_millis(200), Duration::from_millis(1500));
    Ok(())
}

/// Types text into the focused field as the software keyboard does (insertText: of its UIKeyInput: any Unicode, no
/// lost keys); `clear` empties it first, `submit` ends with return. `keys`: hardware key presses instead (US layout).
pub fn type_text(inst: &Instance, text: &str, clear: bool, submit: bool, keys: bool, after: After) -> Result<Outcome> {
    crate::axact::type_into(inst, None, text, clear, submit, keys, after)
}

pub(crate) fn type_text_checked(inst: &Instance, text: &str, clear: bool, submit: bool, keys: bool, after: After,
                                mut check: impl FnMut() -> Result<()>) -> Result<Outcome> {
    let before = last(inst);
    if keys {
        // clear: the field emptied by the app first (as without keys), then the key presses
        if clear {
            type_in_app(inst, &json!({"op": "type", "text": "", "clear": true, "submit": false}))?;
        }
        let mut h = Hid::new(&inst.sock);
        for c in text.chars() {
            let crate::keymap::Stroke { usage: u, shift } = crate::keymap::us_stroke(c).ok_or_else(|| anyhow!("no US key for {c:?} (type without keys)"))?;
            check()?;
            h.checked_stroke(u, shift)?;
            std::thread::sleep(Duration::from_millis(20));
        }
        if submit {
            check()?;
            h.checked_stroke(0x28, false)?;
        }
        return Ok(outcome(inst, format!("typed {} keys", text.chars().count()), before, after));
    }
    // Return goes as a key press: insertText:"\n" is a space in a SwiftUI TextField (onSubmit never runs) and does not
    // submit a web form; the Return key submits a single-line field and is a newline in a text view, as on a keyboard
    let mut v = Value::Null;
    let mut returns = 0;
    let mut h: Option<Hid> = None;
    let steps = type_steps(text, clear, submit);
    for (i, st) in steps.iter().enumerate() {
        match st {
            TypeStep::Text { text, clear } => {
                v = type_in_app(inst, &json!({"op": "type", "text": text, "clear": clear, "submit": false}))?;
            }
            TypeStep::Return => {
                returns += 1;
                // the software keyboard's own return key when it is up, as a person presses it: a hardware Return key
                // press makes UIKit take a hardware keyboard as in use, and the software keyboard then never showed
                // again on this device (not even after a relaunch), so every later form laid out without it
                if let Some(k) = snapshot(inst, SnapOpts::default()).ok().and_then(|s| software_return_key(&s).cloned()) {
                    let mut refused = None;
                    let tapped = tap_checked(inst, &format!("@{}", k.r), 60, After::None, &mut || {
                        if let Err(err) = check() {
                            refused = Some(err);
                            bail!("key destination changed");
                        }
                        Ok(())
                    });
                    if let Some(err) = refused { return Err(err); }
                    if tapped.is_ok() {
                        std::thread::sleep(Duration::from_millis(if i + 1 < steps.len() { 600 } else { 400 }));
                        continue;
                    }
                }
                let h = h.get_or_insert_with(|| Hid::new(&inst.sock));
                check()?;
                h.checked_stroke(0x28, false)?;
                // the Return goes through backboardd to the app's event queue and the next text through simax to its
                // main queue: the app handles the key (~0.1 s, ~0.25 s on a busy host) before the next text or the
                // screen after it, with room for a slow app
                std::thread::sleep(Duration::from_millis(if i + 1 < steps.len() { 1200 } else { 1000 }));
            }
        }
    }
    let did = format!(
        "typed {} into {}{}{}",
        quote(text),
        v["field"].as_str().unwrap_or("the focused field"),
        v["value"].as_str().map(|s| format!(" (now {})", quote(s))).unwrap_or_default(),
        match returns {
            0 => String::new(),
            1 => ", Return pressed".into(),
            n => format!(", Return pressed {n} times"),
        }
    );
    Ok(outcome(inst, did, before, after))
}

#[derive(Debug, PartialEq)]
pub(crate) enum TypeStep<'a> {
    /// insertText: into the focused field (clear: empty it first)
    Text { text: &'a str, clear: bool },
    /// the Return key (HID usage 0x28)
    Return,
}

/// What `type` does: the text's lines through the app (insertText:), a Return key press between them, and one at the
/// end for `submit`. `clear` goes with the first insert (an empty one when the text starts with a newline).
pub(crate) fn type_steps(text: &str, clear: bool, submit: bool) -> Vec<TypeStep<'_>> {
    let mut v = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            v.push(TypeStep::Return);
        }
        if !line.is_empty() || (i == 0 && clear) {
            v.push(TypeStep::Text { text: line, clear: i == 0 && clear });
        }
    }
    if submit {
        v.push(TypeStep::Return);
    }
    if v.is_empty() {
        // nothing to type: still asked, so "no focused text field" comes back as before
        v.push(TypeStep::Text { text: "", clear });
    }
    v
}

/// A type request to the process with the focused text field: apps first, SpringBoard (Spotlight, alerts' fields)
/// last. Answers that process's answer. No focused field yet: asked again for up to 3 s (a tap on an Apple Watch text
/// field brings up the input sheet, QuickboardViewService, a second later in its own process).
fn type_in_app(inst: &Instance, req: &Value) -> Result<Value> {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let mut eps: Vec<PathBuf> = endpoints(inst).into_iter().filter(|e| e.fg).map(|e| e.sock).collect();
        let sb_pid = last(inst).and_then(|s| s.elements.iter().find(|e| e.app == SPRINGBOARD).map(|e| e.pid));
        eps.sort_by_key(|p| Some(pid_of_sock(p)) == sb_pid);
        let mut why = String::from("no app on screen");
        for p in eps {
            match ask(&p, req, Duration::from_secs(4)) {
                Ok(Some(v)) if v["error"].is_null() => return Ok(v),
                Ok(Some(v)) => why = v["error"].as_str().unwrap_or("").to_string(),
                _ => {}
            }
        }
        if Instant::now() >= until || !why.starts_with("no focused text field") {
            bail!("cannot type: {why}")
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A named key (return, tab, escape, delete, space, up/down/left/right, home/end/pageup/pagedown) or a usage number
pub fn key_named(name: &str) -> Option<u32> {
    let n = name.to_lowercase();
    Some(match n.as_str() {
        "return" | "enter" => 0x28,
        "escape" | "esc" => 0x29,
        "delete" | "backspace" => 0x2a,
        "tab" => 0x2b,
        "space" => 0x2c,
        "right" => 0x4f,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "home" => 0x4a,
        "end" => 0x4d,
        "pageup" => 0x4b,
        "pagedown" => 0x4e,
        "forwarddelete" => 0x4c,
        _ => {
            if n.chars().count() == 1 {
                return crate::keymap::us_stroke(n.chars().next()?).map(|k| k.usage);
            }
            return n.strip_prefix("0x").map(|h| u32::from_str_radix(h, 16).ok()).unwrap_or_else(|| n.parse().ok());
        }
    })
}

/// A key press with modifiers ("cmd+a", "shift+tab", "return")
pub fn key(inst: &Instance, combo: &str, after: After) -> Result<Outcome> {
    let before = last(inst);
    let parts: Vec<&str> = combo.split('+').collect();
    let (mods, k) = parts.split_at(parts.len() - 1);
    let mut mu = Vec::new();
    for m in mods {
        mu.push(match m.to_lowercase().as_str() {
            "cmd" | "command" | "meta" => 0xe3,
            "shift" => 0xe1,
            "ctrl" | "control" => 0xe0,
            "alt" | "option" | "opt" => 0xe2,
            o => bail!("unknown modifier {o} (cmd shift ctrl alt)"),
        });
    }
    let u = key_named(k[0]).ok_or_else(|| anyhow!("unknown key {:?}", k[0]))?;
    let mut h = Hid::new(&inst.sock);
    for m in &mu {
        h.key(true, *m);
    }
    h.key(true, u);
    std::thread::sleep(Duration::from_millis(30));
    h.key(false, u);
    for m in mu.iter().rev() {
        h.key(false, *m);
    }
    Ok(outcome(inst, format!("pressed key {combo}"), before, after))
}

/// Scroll the content: `direction` is where the content goes into view (down = see what is below; the finger moves
/// up), `amount` in screens (1 = most of a screen), from the middle of the screen or of an element. No fling.
pub fn scroll(inst: &Instance, direction: &str, amount: f64, at: Option<&str>, after: After) -> Result<Outcome> {
    let before = last(inst);
    if inst.platform == "xros" {
        return xr_scroll(inst, direction, amount, after);
    }
    if inst.platform == "tvos" {
        // an Apple TV scrolls by moving the focus: arrow presses (about 4 per screen), from the focus, not a point
        let k = tv_arrow(direction)?;
        let n = (amount.clamp(0.05, 2.0) * 4.0).round().max(1.0) as u32;
        let mut h = Hid::new(&inst.sock); // remote keys: no touch space
        for _ in 0..n {
            h.key_tap(k, 40);
            std::thread::sleep(Duration::from_millis(250));
        }
        return Ok(outcome(inst, format!("moved the focus {direction} {n} time(s) (Apple TV: the remote's arrows)"), before, after));
    }
    let (sp, cx, cy, area) = match at {
        Some(t) => {
            let (e, s) = resolve(inst, t)?;
            let sp = s.space_of(&e);
            let c = e.center(sp.size);
            (sp, c.0, c.1, (e.frame[2].min(sp.size.0), e.frame[3].min(sp.size.1)))
        }
        None => {
            let sp = front_space(inst);
            (sp, sp.size.0 / 2.0, sp.size.1 / 2.0, sp.size)
        }
    };
    let scr = sp.size;
    let amount = amount.clamp(0.05, 2.0);
    let (dx, dy) = match direction {
        "down" => (0.0, -area.1 * 0.6 * amount),
        "up" => (0.0, area.1 * 0.6 * amount),
        "right" => (-area.0 * 0.6 * amount, 0.0),
        "left" => (area.0 * 0.6 * amount, 0.0),
        o => bail!("direction {o:?}: up, down, left or right"),
    };
    // centred on the point, kept off the screen edges (an edge touch is a system gesture). Load 1: and inside the content
    // band (15-85% of the height: below a navigation bar, above a bottom search field or tab bar, away from the status
    // bar / Dynamic Island and the home indicator); a scroll longer than the band is several drags. A 2-screen scroll
    // used to be one drag clamped to 6% of the *width* (24 pt) from the edges: it started on the Dynamic Island (whose
    // zero-delay long press re-ran SpringBoard's whole island preference stack every frame: ~23% of SpringBoard's CPU,
    // none on Apple's simulator) or on Settings' navigation bar / search field, and the list did not move at all.
    let m = 0.06 * scr.0;
    let my = (0.15 * scr.1).max(m);
    let (lo, hi) = ((m, my), (scr.0 - m, scr.1 - my));
    let band = if dy != 0.0 { hi.1 - lo.1 } else { hi.0 - lo.0 };
    let len = dx.abs().max(dy.abs());
    let n = (len / band.max(1.0)).ceil().clamp(1.0, 4.0);
    let (sx, sy) = (dx / n, dy / n);
    // the centre of each drag, so that both its ends stay in the band
    let mid = |v: f64, lo: f64, hi: f64, s: f64| {
        let (a, b) = (lo + s.abs() / 2.0, hi - s.abs() / 2.0);
        if a <= b {
            v.clamp(a, b)
        } else {
            (lo + hi) / 2.0
        }
    };
    let c = (mid(cx, lo.0, hi.0, sx), mid(cy, lo.1, hi.1, sy));
    for i in 0..n as u32 {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(120));
        }
        drag(inst, sp, (c.0 - sx / 2.0, c.1 - sy / 2.0), (c.0 + sx / 2.0, c.1 + sy / 2.0), 400, 150);
    }
    Ok(outcome(inst, format!("scrolled {direction} {amount}"), before, after))
}

/// A swipe: a quick flick (momentum, page turns, dismissing) from one point to another, or in a direction from the
/// middle; a swipe that starts at a screen edge is a system gesture (bottom edge up: home)
pub fn swipe(inst: &Instance, from: (f64, f64), to: (f64, f64), ms: u64, after: After) -> Result<Outcome> {
    let before = last(inst);
    drag(inst, front_space(inst), from, to, ms.max(50), 0);
    Ok(outcome(inst, format!("swiped ({:.0},{:.0}) -> ({:.0},{:.0})", from.0, from.1, to.0, to.1), before, after))
}

/// Two fingers on the screen around (cx, cy) in points: their half-spacing goes from r1 to r2 (r2 > r1 zooms in)
/// while the line through them turns by `rotate_deg` (clockwise; a two-finger rotation), over `ms`
pub fn pinch(inst: &Instance, center: Option<&str>, at: Option<(f64, f64)>, (r1, r2): (f64, f64), rotate_deg: f64, ms: u64, after: After) -> Result<Outcome> {
    anyhow::ensure!(!matches!(inst.platform.as_str(), "tvos" | "watchos" | "xros"), "{}: pinch needs a touch screen (iPhone, iPad)", inst.name);
    anyhow::ensure!([r1, r2, rotate_deg].iter().all(|v| v.is_finite()) && r1 >= 1.0 && r2 >= 1.0, "radius and to_radius: half the distance between the fingers in points, at least 1");
    let before = last(inst);
    let (cx, cy, what, sp) = match (center, at) {
        (Some(t), _) => {
            let (e, snap) = resolve(inst, t)?;
            let sp = snap.space_of(&e);
            let (x, y) = e.center(sp.size);
            (x, y, format!("@{} {} ", e.r, e.role), sp)
        }
        (None, Some((x, y))) => (x, y, String::new(), front_space(inst)),
        (None, None) => {
            let sp = front_space(inst);
            (sp.size.0 / 2.0, sp.size.1 / 2.0, String::new(), sp)
        }
    };
    let (w, h) = sp.size;
    let a0 = 0f64;
    let a1 = rotate_deg.to_radians();
    let fingers = |r: f64, ang: f64| ((cx - r * ang.cos(), cy - r * ang.sin()), (cx + r * ang.cos(), cy + r * ang.sin()));
    for (r, ang) in [(r1, a0), (r2, a1)] {
        let ((x1, y1), (x2, y2)) = fingers(r, ang);
        for (x, y) in [(x1, y1), (x2, y2)] {
            anyhow::ensure!((0.0..=w).contains(&x) && (0.0..=h).contains(&y), "a finger at ({x:.0},{y:.0}) would be off the screen ({w:.0}x{h:.0} points): a smaller radius or another center");
        }
    }
    anyhow::ensure!(simhid_up(inst), "{}: its touch input (host/indigohid) does not answer (is the device still starting?)", inst.name);
    let mut hd = hid_for(inst, sp);
    let n = (ms.max(50) / 16).clamp(4, 200);
    // the fingers rest a moment before they lift, so the gesture ends without a fling
    hd.touch2_path(ms.max(50) as f64, n, |t| {
        let ((x1, y1), (x2, y2)) = fingers(r1 + (r2 - r1) * t, a0 + (a1 - a0) * t);
        let (p, q) = (sp.norm(x1, y1), sp.norm(x2, y2));
        (p.0, p.1, q.0, q.1)
    });
    let mut did = format!("pinched {what}at ({cx:.0},{cy:.0}) from radius {r1:.0} to {r2:.0}");
    if rotate_deg != 0.0 {
        did += &format!(", turned {rotate_deg:.0} degrees");
    }
    Ok(outcome(inst, did, before, after))
}

fn tv_arrow(direction: &str) -> Result<u32> {
    Ok(match direction {
        "down" => 0x51,
        "up" => 0x52,
        "right" => 0x4f,
        "left" => 0x50,
        o => bail!("direction {o:?}: up, down, left or right"),
    })
}

pub fn swipe_dir(inst: &Instance, direction: &str, after: After) -> Result<Outcome> {
    if inst.platform == "xros" {
        // a flick moves the content with the finger: swipe up shows what is below
        let d = match direction {
            "up" => "down",
            "down" => "up",
            "left" => "right",
            "right" => "left",
            "home" => {
                let before = last(inst);
                Hid::new(&inst.sock).press_for("home", 100);
                return Ok(outcome(inst, "pressed the Digital Crown (Vision Pro: Home View)".into(), before, after));
            }
            o => bail!("direction {o:?} on a Vision Pro: up down left right home"),
        };
        return xr_scroll(inst, d, 0.8, after);
    }
    if inst.platform == "tvos" {
        // a swipe on the Siri Remote's touch surface moves the focus one step that way (content follows the focus)
        let before = last(inst);
        let k = match direction {
            "home" => {
                Hid::new(&inst.sock).press_for("tv", 100);
                return Ok(outcome(inst, "pressed the TV button (Apple TV: home)".into(), before, after));
            }
            "back" => {
                Hid::new(&inst.sock).press_for("menu", 100);
                return Ok(outcome(inst, "pressed back (menu) on the remote".into(), before, after));
            }
            // a swipe on the remote moves the focus the way the finger goes
            d => tv_arrow(d).map_err(|_| anyhow!("direction {d:?} on an Apple TV: up down left right home back"))?,
        };
        Hid::new(&inst.sock).key_tap(k, 40); // remote keys: no touch space
        return Ok(outcome(inst, format!("moved the focus with a remote swipe {direction}"), before, after));
    }
    let s = front_space(inst).size;
    let (cx, cy) = (s.0 / 2.0, s.1 / 2.0);
    let (from, to) = match direction {
        "up" => ((cx, s.1 * 0.75), (cx, s.1 * 0.25)),
        "down" => ((cx, s.1 * 0.25), (cx, s.1 * 0.75)),
        "left" => ((s.0 * 0.85, cy), (s.0 * 0.15, cy)),
        "right" => ((s.0 * 0.15, cy), (s.0 * 0.85, cy)),
        // system gestures from the edges
        "home" => ((cx, s.1 - 2.0), (cx, s.1 * 0.55)),
        "notifications" => ((s.0 * 0.25, 2.0), (s.0 * 0.25, s.1 * 0.6)),
        "controlcenter" => ((s.0 * 0.9, 2.0), (s.0 * 0.9, s.1 * 0.6)),
        "back" => ((2.0, cy), (s.0 * 0.7, cy)),
        o => bail!("direction {o:?}: up down left right, or home notifications controlcenter back"),
    };
    swipe(inst, from, to, 250, after)
}

/// Brings an element into view: scrolls its scroll view in the app (elements the app has loaded but are off
/// screen), else scrolls `direction` step by step until it shows or the content stops moving.
pub fn scroll_to(inst: &Instance, target: &str, direction: &str, max_steps: u32, after: After) -> Result<Outcome> {
    let before = last(inst);
    let t = parse_target(target);
    for step in 0..=max_steps {
        let snap = snapshot(inst, SnapOpts::default())?;
        if let Some(e) = find_all_q(&snap, &t, 2).into_iter().find(|e| !e.offscreen && !e.covered) {
            // a scroll can stop with the element at the very top or bottom, under a navigation bar or a bottom bar
            // that its frame does not show as covering it: a tap there hit the bar (Settings' General at y 114:
            // the list scrolled to the top instead, ~1 in 3). Brought to the middle first (a vertical scroll only).
            let sp = snap.space_of(e);
            let (cx, cy) = e.center(sp.size);
            let (lo, hi) = (0.15 * sp.size.1, 0.85 * sp.size.1);
            if (direction == "up" || direction == "down") && (cy < lo || cy > hi) && e.frame[3] < 0.5 * sp.size.1 {
                let to = sp.size.1 / 2.0;
                let x = cx.clamp(0.06 * sp.size.0, 0.94 * sp.size.0);
                let (a, b) = if cy < lo { (lo, (lo + to - cy).min(hi)) } else { (hi, (hi - (cy - to)).max(lo)) };
                drag(inst, sp, (x, a), (x, b), 400, 250);
                settle(inst, Duration::from_millis(250), Duration::from_millis(2500));
                let s2 = snapshot(inst, SnapOpts::default())?;
                if let Some(e2) = find_all_q(&s2, &t, 2).into_iter().find(|e| !e.offscreen && !e.covered) {
                    return Ok(outcome(inst, format!("{} is on screen after {step} scroll(s)", e2.brief()), before, after));
                }
            }
            return Ok(outcome(inst, format!("{} is on screen after {step} scroll(s)", e.brief()), before, after));
        }
        let all = snapshot(inst, SnapOpts { all: true, ..Default::default() })?;
        if let Some(e) = find_all_q(&all, &t, 2).into_iter().find(|e| e.offscreen && !e.web) {
            if scroll_into_view(inst, e).is_ok() {
                let s2 = snapshot(inst, SnapOpts::default())?;
                let found = find_all_q(&s2, &t, 2);
                if found.iter().any(|e| !e.offscreen) {
                    return Ok(outcome(inst, format!("{} scrolled into view", found[0].brief()), before, after));
                }
            }
        }
        if step == max_steps {
            break;
        }
        let seq = frame_seq(inst);
        scroll(inst, direction, 0.8, None, After::None)?;
        settle(inst, Duration::from_millis(250), Duration::from_millis(2500));
        if frame_seq(inst) == seq {
            bail!("{target:?} not found: the content stopped scrolling {direction}");
        }
    }
    bail!("{target:?} not found after {max_steps} scrolls {direction}")
}

/// Some(why) when the device is not running at all (no launchd_sim, no boot script): with the end of its boot
/// output when a boot was tried, so a boot that died is told at once instead of as "no app answers" after a timeout
pub fn device_off(inst: &Instance) -> Option<String> {
    let st = crate::instance::Monitor::default().poll(std::slice::from_ref(inst)).into_iter().next()?;
    if st.phase != crate::instance::Phase::Off {
        return None;
    }
    let tail = |p: &Path| -> Vec<String> { std::fs::read_to_string(p).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("==")).map(String::from).collect() };
    // only what reads as a failure: a device that was stopped ends its output with ordinary boot lines
    let bad = |l: &String| {
        let l = l.to_ascii_lowercase();
        ["error", "timed out", "failed", "abort", "fatal", "no such file", "not found"].iter().any(|w| l.contains(w))
    };
    let mut lines: Vec<String> = tail(&st.state_dir.join("lsim.out")).into_iter().chain(tail(&crate::instance::boot_log(inst))).filter(bad).collect();
    let n = lines.len();
    let last = lines.split_off(n.saturating_sub(3)).join(" | ");
    Some(if last.is_empty() { format!("{}{OFF_MARK}", inst.name) } else { format!("{}{OFF_MARK}; its last boot said: {last} (boot log {})", inst.name, crate::instance::boot_log(inst).display()) })
}

/// What `device_off`'s answer says: an error from a snapshot that holds it is final (the device will not answer)
pub const OFF_MARK: &str = " is off (start it: sim_start)";

/// An error from a snapshot / action that says the device is off: waiting on it is pointless
pub fn is_off_error(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(OFF_MARK)
}

/// Waits until a target is on screen (or, `gone`, no longer is), matched as tap matches it (exact, prefix, substring).
/// Wakes on new frames, not on a timer.
pub fn wait_for(inst: &Instance, target: &str, gone: bool, timeout: Duration) -> Result<Outcome> {
    let t0 = Instant::now();
    let t = parse_target(target);
    let mut ring = Ring::new(&screen_ring(inst));
    // text no element says: also looked for in the pixels (OCR, once per new frame)
    let ocr = crate::ocr::worth_a_look(inst, &t);
    let mut gone_q: Option<u8> = None;
    loop {
        let seq = ring.seq();
        let mut snap = snapshot(inst, SnapOpts::default());
        if ocr && matches!(&snap, Ok(s) if find_all_q(s, &t, 2).into_iter().all(|e| e.offscreen || e.covered)) {
            snap = snapshot(inst, SnapOpts { ocr: true, ..Default::default() });
        }
        if let Ok(snap) = &snap {
            // tap's rules: exact, then prefix, then a part of the label (or value), best first. gone: what the target
            // matched when the wait began, no looser (a node "Coin" taken while a score label "Coin 1" stays: the
            // substring match must not keep the wait going)
            if gone && gone_q.is_none() {
                gone_q = Some((0..=4u8).find(|q| find_all_q(snap, &t, *q).into_iter().any(|e| !e.offscreen && !e.covered)).unwrap_or(u8::MAX));
            }
            let hit = find_all_q(snap, &t, gone_q.unwrap_or(u8::MAX)).into_iter().find(|e| !e.offscreen && !e.covered).cloned();
            if hit.is_some() != gone {
                let ms = t0.elapsed().as_millis();
                let did = match hit {
                    Some(e) => format!("{target:?} appeared after {ms} ms: {}", e.line(snap.screen)),
                    None => format!("{target:?} gone after {ms} ms"),
                };
                return Ok(Outcome { did, screen: Some(snap.clone()), ..Default::default() });
            }
        }
        // a device that is off (never booted, or its boot died) answers nothing for the whole timeout: say so now
        if let Err(e) = &snap {
            if is_off_error(e) {
                bail!("waiting for {target:?}: {e:#}");
            }
        }
        let left = timeout.saturating_sub(t0.elapsed());
        if left.is_zero() {
            let st = snap.map(|s| s.text()).unwrap_or_else(|e| format!("{e:#}"));
            bail!("timed out after {:.1} s waiting for {target:?}{}\n{st}", timeout.as_secs_f64(), if gone { " to go" } else { "" });
        }
        // the next frame (or a second: a change in a process that draws nothing new is rare but possible)
        ring.wait(seq, left.min(Duration::from_secs(1)));
        crate::cancel::sleep(Duration::from_millis(60).min(left))?;
    }
}

/// A hardware button (home lock side volup voldown siri action ...), held `ms`
pub fn press(inst: &Instance, button: &str, ms: u64, after: After) -> Result<Outcome> {
    let before = last(inst);
    Hid::new(&inst.sock).press_for(button, ms);
    Ok(outcome(inst, format!("pressed {button}"), before, after))
}

/// Opens a URL as `simctl openurl` (host/openurl's queue file in the device)
pub fn open_url(inst: &Instance, url: &str, after: After) -> Result<Outcome> {
    let before = last(inst);
    crate::openurl::enqueue(&inst.dir.join("data"), url)?;
    if after != After::None {
        // web pages open in Safari; other schemes in whichever app claims them (the front changes, or not at all)
        let l = url.to_lowercase();
        // (no Safari on an Apple TV or a watch: there a web link opens what claims it, if anything)
        if (l.starts_with("http:") || l.starts_with("https:")) && !matches!(inst.platform.as_str(), "tvos" | "watchos") {
            wait_front_is(inst, "com.apple.mobilesafari", Duration::from_secs(20));
        } else {
            wait_front_change(inst, before.as_ref().map(|b| b.front.clone()).unwrap_or_default(), Duration::from_secs(5));
        }
    }
    Ok(outcome(inst, format!("opened {url}"), before, after))
}

pub fn launch(inst: &Instance, bundle: &str, args: &[String], after: After) -> Result<Outcome> {
    launch_env(inst, bundle, args, &[], after)
}

/// `launch` with environment variables for the app (KEY, VALUE)
pub fn launch_env(inst: &Instance, bundle: &str, args: &[String], env: &[(String, String)], after: After) -> Result<Outcome> {
    let before = last(inst);
    // a launch that started nothing, or an app that died at once, is an error with why (appstate.rs)
    let a = crate::appstate::launch_checked(inst, bundle, args, env)?;
    if after != After::None {
        wait_front_is(inst, bundle, Duration::from_secs(20));
    }
    Ok(outcome(inst, format!("launched {a}"), before, after))
}

pub fn terminate(inst: &Instance, bundle: &str, after: After) -> Result<Outcome> {
    let before = last(inst);
    let a = crate::apps::terminate(inst, bundle)?;
    Ok(outcome(inst, format!("terminated {bundle}: {a}"), before, after))
}

// ---------------------------------------------------------------------------------------------------------------------
// Screenshots

/// The newest frame upright as PNG, scaled down by `div` (the device's scale gives a picture in points: the same
/// coordinates as the snapshot's)
pub fn screenshot(inst: &Instance, div: u32) -> Result<(Vec<u8>, u32, u32)> {
    // upright as the front app's interface stands (its points are the snapshot's), on the panel in use
    let (rgb, ow, oh, _) = upright_frame(inst, front_space(inst).rot, div)?;
    Ok((png_rgb(&rgb, ow, oh)?, ow as u32, oh as u32))
}

/// RGB pixels as a PNG
pub(crate) fn png_rgb(rgb: &[u8], w: usize, h: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w as u32, h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(rgb)?;
    Ok(out)
}

/// The newest frame as RGB, upright for an interface turned `rot` (a Space's), scaled down by `div`: (pixels, width,
/// height, the frame's sequence number)
pub fn upright_frame(inst: &Instance, rot: u32, div: u32) -> Result<(Vec<u8>, usize, usize, u64)> {
    let mut ring = Ring::new(&screen_ring(inst));
    let f = ring.latest().ok_or_else(|| anyhow!("{}: no frame (is the device running?)", inst.name))?;
    let rot = (panel(inst).0.map(|p| p.1).unwrap_or(0) + rot) % 360;
    let div = div.max(1) as usize;
    let (w, h, s) = (f.w as usize, f.h as usize, f.stride as usize);
    anyhow::ensure!(w > 0 && h > 0 && s >= w.saturating_mul(4), "{}: malformed frame geometry ({w}x{h} stride {s})", inst.name);
    let min_bytes = h.checked_mul(s).ok_or_else(|| anyhow!("{}: frame size overflow", inst.name))?;
    anyhow::ensure!(f.bgra.len() >= min_bytes, "{}: truncated frame buffer ({} < {min_bytes})", inst.name, f.bgra.len());
    let (sw, sh) = (w / div, h / div);
    anyhow::ensure!(sw > 0 && sh > 0, "{}: divisor {div} exceeds frame dimensions ({w}x{h})", inst.name);
    // box filter
    let mut small = vec![0u8; sw * sh * 3];
    for y in 0..sh {
        for x in 0..sw {
            let mut acc = [0u32; 3];
            for yy in 0..div {
                let row = (y * div + yy) * s;
                for xx in 0..div {
                    let o = row + (x * div + xx) * 4;
                    acc[0] += f.bgra[o + 2] as u32;
                    acc[1] += f.bgra[o + 1] as u32;
                    acc[2] += f.bgra[o] as u32;
                }
            }
            let n = (div * div) as u32;
            let o = (y * sw + x) * 3;
            small[o] = (acc[0] / n) as u8;
            small[o + 1] = (acc[1] / n) as u8;
            small[o + 2] = (acc[2] / n) as u8;
        }
    }
    // turn upright
    let (ow, oh) = if rot % 180 == 90 { (sh, sw) } else { (sw, sh) };
    let mut rgb = Vec::with_capacity(ow * oh * 3);
    for yo in 0..oh {
        for xo in 0..ow {
            let (x, y) = match rot % 360 {
                270 => (yo, sh - 1 - xo),
                90 => (sw - 1 - yo, xo),
                180 => (sw - 1 - xo, sh - 1 - yo),
                _ => (xo, yo),
            };
            let o = (y * sw + x) * 3;
            rgb.extend_from_slice(&small[o..o + 3]);
        }
    }
    Ok((rgb, ow, oh, f.seq))
}

pub fn base64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

// ---------------------------------------------------------------------------------------------------------------------
// Keyboard: Apple Simulator's I/O > Keyboard menu

/// The hardware keyboard's connection, as host/indigohid remembers it (<data>/hwkeyboard; connected unless disconnected)
pub fn hw_keyboard_connected(inst: &Instance) -> bool {
    Hid::new(&inst.sock).hw_keyboard_connected()
}

/// host/indigohid answers on the phone's input socket (the phone is up)
fn simhid_up(inst: &Instance) -> bool {
    let p = std::fs::canonicalize(&inst.sock).unwrap_or_else(|_| inst.sock.clone());
    std::os::unix::net::UnixStream::connect(p).is_ok()
}

/// The software keyboard's return key, when the keyboard is up: its label is the field's return key type (return,
/// Go, Search, Send, Done, Next, Join, ...), and it is the right-most key of the bottom row
pub fn software_return_key(s: &Snapshot) -> Option<&El> {
    if !software_keyboard_up(s) {
        return None;
    }
    const NAMES: &[&str] = &["return", "go", "search", "send", "done", "next", "join", "route", "continue", "emergency call", "enter"];
    s.elements.iter().filter(|e| e.role == "key" && !e.offscreen).find(|e| e.label.as_deref().is_some_and(|l| NAMES.contains(&l.to_lowercase().as_str())))
}

/// The software keyboard is on screen: its keys are in the snapshot (role "key", UIKit's keyboard-key trait)
pub fn software_keyboard_up(s: &Snapshot) -> bool {
    s.elements.iter().filter(|e| e.role == "key" && !e.offscreen).count() >= 10
}

/// `keyboard software on|off|toggle` / `keyboard hardware connect|disconnect|toggle` / `keyboard status`, as Apple's
/// Toggle Software Keyboard (Cmd-K) and Connect Hardware Keyboard (Shift-Cmd-K)
pub fn keyboard(inst: &Instance, what: &str, how: &str, after: After) -> Result<Outcome> {
    let before = last(inst);
    let hw = hw_keyboard_connected(inst);
    let did = match (what, how) {
        ("status", _) | ("", _) => {
            let up = snapshot(inst, SnapOpts::default()).map(|s| software_keyboard_up(&s)).unwrap_or(false);
            format!("hardware keyboard {}; software keyboard {}", if hw { "connected" } else { "disconnected" }, if up { "shown" } else { "hidden" })
        }
        ("hardware" | "hw", "connect" | "on" | "disconnect" | "off" | "toggle") => {
            let on = match how {
                "connect" | "on" => true,
                "disconnect" | "off" => false,
                _ => !hw,
            };
            if simhid_up(inst) {
                Hid::new(&inst.sock).hw_keyboard(on);
                std::thread::sleep(Duration::from_millis(300));
            } else {
                // simhid applies it at the next boot
                std::fs::write(inst.sock.with_file_name("hwkeyboard"), if on { "connected\n" } else { "disconnected\n" })?;
            }
            format!("hardware keyboard {}", if on { "connected" } else { "disconnected" })
        }
        ("software" | "sw", _) if matches!(inst.platform.as_str(), "tvos" | "watchos") => {
            // Apple's Toggle Software Keyboard is an iPhone / iPad (and Vision Pro) thing
            bail!(
                "no software keyboard to toggle on {}: {}",
                if inst.platform == "tvos" { "an Apple TV" } else { "an Apple Watch" },
                if inst.platform == "tvos" {
                    "tvOS shows its own full-screen keyboard when a text field is selected (type writes into it; tap its keys or Done by moving the focus)"
                } else {
                    "a text field opens watchOS's input sheet (keyboard, Scribble, dictation); type writes into the field directly, keys with type keys=true"
                }
            )
        }
        ("software" | "sw", "on" | "off" | "toggle" | "show" | "hide") => {
            anyhow::ensure!(simhid_up(inst), "{} is not running", inst.name);
            let want = match how {
                "on" | "show" => Some(true),
                "off" | "hide" => Some(false),
                _ => None,
            };
            let up = || snapshot(inst, SnapOpts::default()).map(|s| software_keyboard_up(&s)).unwrap_or(false);
            if want.is_some_and(|w| w == up()) {
                format!("software keyboard already {}", if want == Some(true) { "shown" } else { "hidden" })
            } else {
                Hid::new(&inst.sock).soft_keyboard_toggle();
                std::thread::sleep(Duration::from_millis(600));
                let now = up();
                let mut d = format!("toggled the software keyboard: {}", if now { "shown" } else { "hidden" });
                if want.is_some_and(|w| w != now) {
                    d += if want == Some(true) {
                        " (it shows while a text field is focused: tap one first)"
                    } else {
                        " (still up: with the hardware keyboard disconnected it stays up while a field is focused)"
                    };
                }
                d
            }
        }
        _ => bail!("keyboard software on|off|toggle | hardware connect|disconnect|toggle | status"),
    };
    Ok(outcome(inst, did, before, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_completeness_is_private() {
        let scene = Snapshot { foreground_incomplete: true, ..Default::default() };
        assert!(serde_json::to_value(scene).unwrap().get("foreground_incomplete").is_none());
    }

    #[test]
    fn truncated_or_malformed_editor_rows_cannot_establish_ownership() {
        for row in [json!({}), json!({"role":"textfield","oid":"x","frame":[0,0,1,1]}),
                    json!({"oid":"x","focused":true,"frame":[0,0,1,1]}),
                    json!({"oid":"","role":"textfield","focused":true,"frame":[0,0,1,1]})] {
            assert!(!valid_receiver_elements(&json!([row])));
        }
    }


    fn el(r: &str, pid: u32, oid: &str, role: &str, label: &str, y: f64) -> El {
        El { r: r.into(), pid, oid: oid.into(), role: role.into(), label: Some(label.into()), app: "a".into(), layer: "app".into(), frame: [0.0, y, 100.0, 40.0], enabled: true, ..Default::default() }
    }

    #[test]
    fn signature_follows_the_screen_not_the_clock() {
        let mut clock = el("e9", 9, "9", "text", "9:41", 5.0);
        clock.layer = "status".into();
        let base = Snapshot { elements: vec![el("e1", 1, "1", "button", "Go", 100.0), clock.clone()], ..Default::default() };
        let sig = base.signature();
        assert_eq!(sig.len(), 16);
        // the clock changes: same signature
        let mut other = base.clone();
        other.elements[1].label = Some("9:42".into());
        assert_eq!(other.signature(), sig);
        // a sub-point jitter: same signature
        let mut jitter = base.clone();
        jitter.elements[0].frame[1] = 100.2;
        assert_eq!(jitter.signature(), sig);
        // a label change: new signature
        let mut changed = base.clone();
        changed.elements[0].label = Some("Stop".into());
        assert_ne!(changed.signature(), sig);
        // finish() fills both fields and the JSON carries them
        let mut s = base;
        s.finish();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["schema"], 1);
        assert_eq!(v["rev"], sig);
    }

    #[test]
    fn compact_hoists_shared_fields() {
        let mut clock = el("e9", 9, "9", "text", "9:41", 5.0);
        clock.app = "b".into();
        let one = Snapshot { elements: vec![el("e1", 1, "1", "button", "Go", 100.0), el("e2", 1, "2", "text", "Hi", 150.0)], ..Default::default() };
        let v = one.compact().unwrap();
        assert_eq!((v["compact"].clone(), v["app"].clone(), v["pid"].clone()), (json!(true), json!("a"), json!(1)));
        let e = &v["elements"][0];
        assert!(e.get("app").is_none() && e.get("pid").is_none() && e.get("oid").is_none() && e.get("layer").is_none());
        assert_eq!(v["layer"], "app");
        assert_eq!(e["label"], "Go");
        assert_eq!(v["elements"][1]["frame"], json!([0, 150, 100, 40]));
        // two apps: the more common one goes to the top, the other stays on its element
        let two = Snapshot { elements: vec![el("e1", 1, "1", "button", "Go", 100.0), el("e2", 1, "2", "text", "Hi", 150.0), clock], ..Default::default() };
        let v = two.compact().unwrap();
        assert_eq!(v["app"], "a");
        assert!(v["elements"][0].get("app").is_none());
        assert_eq!(v["elements"][2]["app"], "b");
        // a status bar element keeps its layer; the app's take the top-level one
        let mut st = two.clone();
        st.elements[2].layer = "status".into();
        let v = st.compact().unwrap();
        assert_eq!((v["layer"].clone(), v["elements"][2]["layer"].clone()), (json!("app"), json!("status")));
        assert!(v["elements"][0].get("layer").is_none());
    }

    #[test]
    fn unity_captions_once() {
        // what a stripped Unity build gave: each control and the Text inside it
        let u = |role: &str, label: &str, value: Option<&str>, frame: [f64; 4], id: u32| El {
            key: Some(format!("unity:{id}")),
            value: value.map(str::to_string),
            frame,
            ..el("", 7, &id.to_string(), role, label, 0.0)
        };
        let mut els = vec![
            u("text", "Unity on x86Sim", None, [100.0, 180.0, 200.0, 40.0], 1),
            u("button", "Play", None, [140.0, 317.0, 120.0, 40.0], 2),
            u("text", "Play", None, [150.0, 322.0, 100.0, 30.0], 3),
            u("textfield", "Your name", None, [100.0, 437.0, 200.0, 40.0], 4),
            u("text", "Your name", None, [105.0, 442.0, 190.0, 30.0], 5),
            u("text", "Score: 0", None, [140.0, 537.0, 120.0, 40.0], 6),
            // the same words elsewhere on the screen stay (a heading "Play" above the button)
            u("text", "Play", None, [140.0, 250.0, 120.0, 40.0], 8),
        ];
        // a UIKit label with a button's caption inside it is not the engine's
        let mut uikit = el("", 7, "99", "text", "Play", 0.0);
        uikit.frame = [150.0, 322.0, 100.0, 30.0];
        els.push(uikit);
        drop_engine_captions(&mut els);
        let got: Vec<(&str, &str)> = els.iter().map(|e| (e.role.as_str(), e.label.as_deref().unwrap_or(""))).collect();
        assert_eq!(got, [("text", "Unity on x86Sim"), ("button", "Play"), ("textfield", "Your name"), ("text", "Score: 0"), ("text", "Play"), ("text", "Play")]);
    }

    #[test]
    fn role_targets_and_controls_first() {
        // a stray text "Siri" in a higher layer and the Siri icon on the home screen
        let mut text = el("e1", 1, "1", "text", "Siri", 100.0);
        text.layer = "system".into();
        let mut icon = el("e2", 2, "2", "icon", "Siri", 300.0);
        icon.layer = "home".into();
        let button = el("e3", 3, "3", "button", "Siri & Search", 400.0);
        let snap = Snapshot { elements: vec![text, icon, button], ..Default::default() };
        assert_eq!(find(&snap, "Siri").unwrap().r, "e2");
        assert_eq!(find(&snap, "icon:Siri").unwrap().r, "e2");
        assert_eq!(find(&snap, "icon:\"Siri\"").unwrap().r, "e2");
        assert_eq!(find(&snap, "text:Siri").unwrap().r, "e1");
        assert_eq!(find(&snap, "button:Siri").unwrap().r, "e3");
        assert_eq!(find(&snap, "control:siri").unwrap().r, "e2");
        assert!(find(&snap, "switch:Siri").is_err());
        // a weak match on a control does not beat an exact text: "Siri" is not "Siri & Search" when only those two
        let snap2 = Snapshot { elements: vec![snap.elements[0].clone(), snap.elements[2].clone()], ..Default::default() };
        assert_eq!(find(&snap2, "Siri").unwrap().r, "e1");
        // an unknown word before a colon is text ("Note: hello"), and id: stays an identifier
        assert!(matches!(parse_target("Note: hello"), Target::Text(_)));
        assert!(matches!(parse_target("id:x"), Target::Id(_)));
        assert!(matches!(parse_target("Icon:Siri"), Target::Role(r, t) if r == "icon" && t == "Siri"));
    }

    #[test]
    fn any_normalization_matches() {
        // a file name as the Files app labels it (decomposed) found by what was typed (composed), and the other way round
        let snap = |label: &str| Snapshot { elements: vec![el("e1", 1, "1", "cell", label, 100.0)], ..Default::default() };
        let nfd = "Cafe\u{301} Mu\u{308}ller.txt";
        let nfc = "Caf\u{e9} M\u{fc}ller.txt";
        assert_eq!(find_all_q(&snap(nfd), &parse_target(nfc), 0).len(), 1);
        assert_eq!(find_all_q(&snap(nfc), &parse_target(nfd), 0).len(), 1);
        assert_eq!(find_all_q(&snap(nfd), &parse_target("caf\u{e9}"), 2).len(), 1);
        // non-Latin: Hangul syllables come decomposed into jamo; Japanese voiced kana
        assert_eq!(find_all_q(&snap("\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}"), &parse_target("\u{d55c}\u{ae00}"), 0).len(), 1);
        assert_eq!(find_all_q(&snap("\u{30ab}\u{3099}\u{30a4}\u{30c9}"), &parse_target("\u{30ac}\u{30a4}\u{30c9}"), 0).len(), 1);
        // accents still matter: "Cafe" is not "Caf\u{e9}" exactly
        assert!(find_all_q(&snap(nfd), &parse_target("Cafe M\u{fc}ller.txt"), 0).is_empty());
    }

    #[test]
    fn numbers_match_exactly() {
        assert!(holds_at("score: 10", "score: 10", true));
        assert!(!holds_at("score: 10", "score: 1", true));
        assert!(!holds_at("item 12", "item 2", false));
        assert!(!holds_at("level 21", "1", false));
        assert!(holds_at("12 apples, 1 pear", "1 pear", false));
        assert!(holds_at("taps: 1 so far", "taps: 1", true));
        assert!(holds_at("settings", "set", true));
        // wait_for "Taps: 1" while the counter (read by OCR) still says 0, or already 10: no match
        let ocr = |label: &str| El { ocr: true, ..el("e1", 1, "ocr:x", "text", label, 100.0) };
        let snap = |label: &str| Snapshot { elements: vec![ocr(label)], ..Default::default() };
        let t = parse_target("Taps: 1");
        assert!(find_all(&snap("Taps: 0"), &t).is_empty());
        assert!(find_all(&snap("Taps: 10"), &t).is_empty());
        assert_eq!(find_all(&snap("Tsps: 1"), &t).len(), 1);
        assert_eq!(find_all(&snap("Taps: 1"), &t).len(), 1);
    }

    #[test]
    fn refs_stay_with_their_element() {
        let prev = vec![el("e1", 1, "10", "button", "General", 100.0), el("e2", 1, "20", "button", "Privacy", 150.0)];
        // the same objects, one relabelled cell (a different element now), a recreated element with the same label
        let mut cur = vec![el("", 1, "10", "button", "General", 90.0), el("", 1, "30", "button", "Privacy", 140.0), el("", 1, "40", "text", "New", 10.0)];
        let mut next = 3;
        assign_refs(&mut cur, &prev, &mut next);
        assert_eq!(cur[0].r, "e1");
        assert_eq!(cur[1].r, "e2");
        assert_eq!(cur[2].r, "e3");
        assert_eq!(next, 4);
        // a reused object with other content gets a new ref
        let mut cur = vec![el("", 1, "10", "button", "Sounds", 100.0)];
        assign_refs(&mut cur, &prev, &mut next);
        assert_eq!(cur[0].r, "e4");
    }

    #[test]
    fn targets() {
        assert!(matches!(parse_target("@e3"), Target::Ref(r) if r == "e3"));
        assert!(matches!(parse_target("e12"), Target::Ref(r) if r == "e12"));
        assert!(matches!(parse_target("id:com.x"), Target::Id(i) if i == "com.x"));
        assert!(matches!(parse_target("201 320"), Target::Point(x, y) if x == 201.0 && y == 320.0));
        assert!(matches!(parse_target("201,320"), Target::Point(..)));
        assert!(matches!(parse_target("General"), Target::Text(_)));
        assert!(matches!(parse_target("e mail"), Target::Text(_)));
        let snap = Snapshot {
            screen: (400.0, 800.0),
            elements: vec![
                El { layer: "app".into(), ..el("e1", 1, "1", "text", "General settings", 10.0) },
                El { layer: "app".into(), ..el("e2", 1, "2", "button", "General", 50.0) },
                El { layer: "system".into(), ..el("e3", 2, "3", "button", "Allow", 300.0) },
                El { layer: "app".into(), ..el("e4", 1, "4", "button", "Allow", 300.0) },
            ],
            ..Default::default()
        };
        assert_eq!(find(&snap, "general").unwrap().r, "e2");
        assert_eq!(find(&snap, "Allow").unwrap().r, "e3");
        assert_eq!(find(&snap, "@e4").unwrap().r, "e4");
        let nb = Snapshot { elements: vec![El { layer: "app".into(), ..el("e5", 1, "5", "button", "Apple\u{a0}TV Languages", 10.0) }], ..Default::default() };
        assert_eq!(find(&nb, "apple tv languages").unwrap().r, "e5");
        assert!(find(&snap, "nothing").is_err());
    }

    fn keyed(r: &str, oid: &str, role: &str, label: &str, key: &str, y: f64, web: bool) -> El {
        El { key: Some(key.into()), web, ..el(r, 1, oid, role, label, y) }
    }

    #[test]
    fn repeated_web_text_keeps_refs_by_dom_identity() {
        // Hacker News: every row has "by" and "|"; scrolling moves rows up, a new row comes in at the bottom
        let prev = vec![
            keyed("e1", "w#dom:a.1", "text", "by", "dom:a.1", 100.0, true),
            keyed("e2", "w#dom:a.2", "text", "|", "dom:a.2", 100.0, true),
            keyed("e3", "w#dom:a.3", "text", "by", "dom:a.3", 200.0, true),
            keyed("e4", "w#dom:a.4", "text", "|", "dom:a.4", 200.0, true),
        ];
        // scrolled by 100: row 1 is gone, row 2 moved to where row 1 was, row 3 (new) where row 2 was
        let mut cur = vec![
            keyed("", "w#dom:a.3", "text", "by", "dom:a.3", 0.0, true),
            keyed("", "w#dom:a.4", "text", "|", "dom:a.4", 0.0, true),
            keyed("", "w#dom:a.5", "text", "by", "dom:a.5", 100.0, true),
            keyed("", "w#dom:a.6", "text", "|", "dom:a.6", 100.0, true),
        ];
        let mut next = 5;
        assign_refs(&mut cur, &prev, &mut next);
        let r: Vec<&str> = cur.iter().map(|e| e.r.as_str()).collect();
        // the old position-based fallback gave the new row e1 / e2 (same label at the same place)
        assert_eq!(r, ["e3", "e4", "e5", "e6"]);
        // a DOM node keeps its ref when its text changes (a counter, a field's value)
        let mut cur2 = vec![keyed("", "w#dom:a.3", "text", "by someone", "dom:a.3", 0.0, true)];
        assign_refs(&mut cur2, &cur, &mut next);
        assert_eq!(cur2[0].r, "e3");
        // a node the page re-created with a label found once on both sides still finds its ref
        let prev = vec![keyed("e9", "w#dom:a.9", "link", "More", "dom:a.9", 700.0, true)];
        let mut cur3 = vec![keyed("", "w#dom:b.1", "link", "More", "dom:b.1", 690.0, true)];
        assign_refs(&mut cur3, &prev, &mut next);
        assert_eq!(cur3[0].r, "e9");
    }

    #[test]
    fn recycled_cells_keep_refs_by_index_path() {
        // two rows with a "Details" button each; after a scroll the cells (objects) are recycled: the object that showed
        // row 3 now shows row 5, and row 4's button sits in the object row 3 had
        let prev = vec![keyed("e1", "c1", "button", "Details", "t:0.3/button0", 100.0, false), keyed("e2", "c2", "button", "Details", "t:0.4/button0", 150.0, false)];
        let mut cur = vec![keyed("", "c1", "button", "Details", "t:0.4/button0", 100.0, false), keyed("", "c2", "button", "Details", "t:0.5/button0", 150.0, false)];
        let mut next = 3;
        assign_refs(&mut cur, &prev, &mut next);
        assert_eq!(cur[0].r, "e2", "row 4 keeps its ref in another cell object");
        assert_eq!(cur[1].r, "e3", "row 5 is new, even in the object (and at the place) row 4 had");
        // rows shifted by an insertion: the index path now shows another row (other label): not the same element
        let prev = vec![keyed("e7", "c1", "text", "Alice", "t:0.0/text0", 0.0, false), keyed("e8", "c2", "text", "Bob", "t:0.1/text0", 40.0, false)];
        let mut cur =
            vec![keyed("", "c3", "text", "Zed", "t:0.0/text0", 0.0, false), keyed("", "c1", "text", "Alice", "t:0.1/text0", 40.0, false), keyed("", "c2", "text", "Bob", "t:0.2/text0", 80.0, false)];
        let mut next = 9;
        assign_refs(&mut cur, &prev, &mut next);
        let r: Vec<&str> = cur.iter().map(|e| e.r.as_str()).collect();
        assert_eq!(r, ["e9", "e7", "e8"]);
    }

    #[test]
    fn spaces_turn_with_the_interface() {
        assert_eq!(interface_rot(1), 0);
        assert_eq!(interface_rot(3), 90, "simhid's landscapeLeft: Safari's interface is UIKit's landscape left");
        assert_eq!(interface_rot(4), 270);
        assert_eq!(interface_rot(2), 180);
        let portrait = Space { size: (402.0, 874.0), rot: 0 };
        let land = portrait.turned(90);
        assert_eq!(land.size, (874.0, 402.0));
        assert_eq!(land.turned(270).size, (874.0, 402.0), "the other landscape");
        assert_eq!(land.turned(0), portrait);
        // a portrait-only app on a phone held landscape: its points are portrait ones and go to the panel as they are
        let mut h = hid_for_test(portrait);
        assert_eq!(h.main_rot, 0);
        let (x, y) = portrait.norm(100.5, 437.0);
        assert!((x - 0.25).abs() < 1e-3 && (y - 0.5).abs() < 1e-3);
        // Safari turned with the phone (landscape left): the top left of its picture is the panel's top right
        h = hid_for_test(land);
        assert_eq!(h.main_rot, 90);
        assert_eq!(hid::unrotate(0.0, 0.0, h.main_rot), (1.0, 0.0));
        // an element of a window turned another way than the front app (SpringBoard's) is in its own space
        let snap = Snapshot { screen: (874.0, 402.0), rot: 90, ..Default::default() };
        let e = El { rot: 0, ..Default::default() };
        assert_eq!(snap.space_of(&e).size, (402.0, 874.0));
    }

    #[test]
    fn geometry_from_the_fixed_space() {
        assert_eq!(fixed_rot((1.0, 0.0)), 0);
        assert_eq!(fixed_rot((0.0, 1.0)), 90);
        assert_eq!(fixed_rot((-1.0, 0.0)), 180);
        assert_eq!(fixed_rot((0.0, -1.0)), 270);
        // iPhone Duo unfolded: simfb's display 3, a 2007x2853 framebuffer mounted at 270
        let g = Geometry { display: Some("x86Sim-display-3".into()), native: 270, fb: (669.0, 951.0) };
        // SpringBoard there: a wide upright space, fixed = the same (no turn): Hid adds the mount turn
        let w = json!({"display": "x86Sim-display-3", "screen": [951, 669], "fixed": [1, 0], "fixed_size": [951, 669]});
        assert_eq!(g.space(&w), Some(Space { size: (951.0, 669.0), rot: 0 }));
        // a fixed space in the framebuffer's orientation: the turn to it already includes the mount
        let w = json!({"display": "x86Sim-display-3", "screen": [951, 669], "fixed": [0, -1], "fixed_size": [669, 951]});
        assert_eq!(g.space(&w).map(|s| s.rot), Some(0));
        // a window on the folded-away outer screen is not on screen
        let w = json!({"display": "x86Sim-main-display", "screen": [466, 678], "fixed": [1, 0], "fixed_size": [466, 678]});
        assert_eq!(g.space(&w), None);
        // an older reader: the interface orientation
        let one = Geometry { display: None, native: 0, fb: (402.0, 874.0) };
        assert_eq!(one.space(&json!({"screen": [874, 402], "orient": 3})).map(|s| s.rot), Some(90));
    }

    fn hid_for_test(sp: Space) -> Hid {
        let mut h = Hid::new(Path::new("/nonexistent"));
        h.main_rot = sp.rot % 360;
        h
    }

    #[test]
    fn ipad_windows() {
        // iPadOS windowed apps: Safari's window in front of Settings'; SpringBoard's chrome is the window layer
        let sb = |r: &str, id: &str| El { app: SPRINGBOARD.into(), window: "SBMainSwitcherWindow".into(), layer: "system".into(), id: Some(id.into()), ..el(r, 9, r, "element", "", 0.0) };
        let mut snap = Snapshot {
            screen: (820.0, 1180.0),
            elements: vec![
                sb("e1", "card:com.apple.Preferences:sceneID:x"),
                sb("e2", "window-controls:com.apple.mobilesafari"),
                El { app: "com.apple.Preferences".into(), frame: [17.0, 560.0, 358.0, 40.0], ..el("e3", 1, "3", "button", "General", 0.0) },
                El { app: "com.apple.Preferences".into(), frame: [250.0, 600.0, 100.0, 40.0], ..el("e4", 1, "4", "button", "Hidden", 0.0) },
            ],
            ..Default::default()
        };
        let z = windows_z(&mut snap);
        assert_eq!(z["com.apple.mobilesafari"], 10_000);
        assert_eq!(z["com.apple.Preferences"], 0);
        assert!(snap.elements[..2].iter().all(|e| e.layer == "window") && !snap.overlay);
        let rects = HashMap::from([("com.apple.mobilesafari".to_string(), [222.0, 50.0, 375.0, 965.0]), ("com.apple.Preferences".to_string(), [0.0, 290.0, 375.0, 486.0])]);
        cover(&mut snap.elements, &rects, &z);
        assert_eq!(snap.elements[2].frame, [17.0, 560.0, 205.0, 40.0]);
        assert!(!snap.elements[2].covered && snap.elements[3].covered);
    }

    #[test]
    fn b64() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"hi!"), "aGkh");
        assert_eq!(base64(b"h"), "aA==");
    }

    #[test]
    fn keys() {
        assert_eq!(key_named("return"), Some(0x28));
        assert_eq!(key_named("0x2a"), Some(0x2a));
    }

    #[test]
    fn type_returns_are_key_presses() {
        use TypeStep::*;
        assert_eq!(type_steps("hello", false, false), vec![Text { text: "hello", clear: false }]);
        assert_eq!(type_steps("hello", true, true), vec![Text { text: "hello", clear: true }, Return]);
        assert_eq!(type_steps("a\nb\n", false, false), vec![Text { text: "a", clear: false }, Return, Text { text: "b", clear: false }, Return]);
        assert_eq!(type_steps("\nx", true, false), vec![Text { text: "", clear: true }, Return, Text { text: "x", clear: false }]);
        assert_eq!(type_steps("", false, true), vec![Return]);
        assert_eq!(type_steps("", false, false), vec![Text { text: "", clear: false }]);
        assert_eq!(type_steps("a\n\nb", false, false), vec![Text { text: "a", clear: false }, Return, Return, Text { text: "b", clear: false }]);
    }

    #[test]
    fn unresponsive_fg_classification_preserves_fail_closed_security() {
        let empty_sus = HashSet::new();
        let sus_99 = HashSet::from([99u32]);
        let empty_live = HashMap::new();
        let live = HashMap::from([(100u32, 'S'), (101u32, 'Z'), (102u32, 'T'), (103u32, 'R')]);

        // SpringBoard suspended always wins.
        assert_eq!(classify_unresponsive_fg(99, "com.example.app", true, &sus_99, &empty_live), UnresponsiveFg::Suspended);
        // Empty kernel process table must fail closed.
        assert_eq!(classify_unresponsive_fg(99, "com.example.app", true, &empty_sus, &empty_live), UnresponsiveFg::LiveIncomplete);
        // Dead / zombie guest PID is ignored and eligible for stale-socket unlink only on connect refusal.
        assert_eq!(classify_unresponsive_fg(99, "com.example.app", true, &empty_sus, &live), UnresponsiveFg::Dead { unlink: true });
        assert_eq!(classify_unresponsive_fg(99, "com.example.app", false, &empty_sus, &live), UnresponsiveFg::Dead { unlink: false });
        assert_eq!(classify_unresponsive_fg(101, "com.example.app", true, &empty_sus, &live), UnresponsiveFg::Dead { unlink: true });
        // Stopped wallpaper poster is excluded; stopped non-wallpaper app fails closed.
        assert_eq!(classify_unresponsive_fg(102, "com.apple.MercuryPoster", true, &empty_sus, &live), UnresponsiveFg::Suspended);
        assert_eq!(classify_unresponsive_fg(102, "com.example.app", true, &empty_sus, &live), UnresponsiveFg::LiveIncomplete);
        // Live sleeping/running PIDs fail closed regardless of bundle.
        assert_eq!(classify_unresponsive_fg(100, "com.apple.MercuryPoster", true, &empty_sus, &live), UnresponsiveFg::LiveIncomplete);
        assert_eq!(classify_unresponsive_fg(103, "com.example.app", true, &empty_sus, &live), UnresponsiveFg::LiveIncomplete);
    }

    #[test]
    fn dead_fg_marker_is_ignored_and_unlinked_while_live_stays_fail_closed() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("x86sim-ax-dead-fg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            id: "fixture-deadfg".into(),
            dir: dir.clone(),
            name: "test".into(),
            model: String::new(),
            model_id: String::new(),
            runtime_dir: String::new(),
            runtime_root: dir.clone(),
            runtime_present: true,
            unavailable: None,
            ios: String::new(),
            platform: "ios".into(),
            build: String::new(),
            screen: (390, 844),
            scale: 3.0,
            corner: 0.0,
            ring: dir.join("simfb.ring"),
            inner: None,
            sock: dir.join("simhid.sock"),
            state_dir: dir.clone(),
            prefix: dir.clone(),
            log_dir: dir.clone(),
            is_default: false,
            udid: "fixture-deadfg".into(),
            created: 0,
        };

        let live_sock = dir.join("x86sim-ax-fixture-deadfg-100.sock");
        let live_fg = dir.join("x86sim-ax-fixture-deadfg-100.fg");
        std::fs::write(&live_fg, "com.example.live\n").unwrap();
        let listener = UnixListener::bind(&live_sock).unwrap();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                let reply = json!({
                    "pid": 100,
                    "bundle": "com.example.live",
                    "state": "active",
                    "partial": false,
                    "screen": [390.0, 844.0, 3.0],
                    "windows": [{"class": "UIWindow", "frame": [0.0, 0.0, 390.0, 844.0]}],
                    "elements": [{"oid": "0x1", "role": "textfield", "focused": true, "enabled": true, "frame": [10.0, 20.0, 200.0, 40.0]}]
                });
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });

        let dead_sock = dir.join("x86sim-ax-fixture-deadfg-99.sock");
        let dead_fg = dir.join("x86sim-ax-fixture-deadfg-99.fg");
        let stale = UnixListener::bind(&dead_sock).unwrap();
        drop(stale); // leaves dead socket file returning ECONNREFUSED
        std::fs::write(&dead_fg, "com.example.dead\n").unwrap();

        // 1. Live PID in kernel table -> fails closed, preserves files.
        let s_live = snapshot_once_with_guest_states(&inst, SnapOpts { no_ocr: true, ..Default::default() }, Some(HashMap::from([(99, 'S'), (100, 'S')]))).unwrap();
        assert!(s_live.foreground_incomplete);
        assert_eq!(s_live.incomplete_reason.as_deref(), Some("fg_timeout"));
        assert!(dead_fg.exists() && dead_sock.exists());

        // 2. Stopped wallpaper poster -> excluded cleanly.
        std::fs::write(&dead_fg, "com.apple.MercuryPoster\n").unwrap();
        let s_poster = snapshot_once_with_guest_states(&inst, SnapOpts { no_ocr: true, ..Default::default() }, Some(HashMap::from([(99, 'T'), (100, 'S')]))).unwrap();
        assert!(!s_poster.foreground_incomplete);
        assert!(dead_fg.exists());

        // 3. Dead PID absent from kernel table -> ignored and stale .sock/.fg unlinked.
        std::fs::write(&dead_fg, "com.example.dead\n").unwrap();
        let s_dead = snapshot_once_with_guest_states(&inst, SnapOpts { no_ocr: true, ..Default::default() }, Some(HashMap::from([(100, 'S')]))).unwrap();
        assert!(!s_dead.foreground_incomplete);
        assert!(!dead_fg.exists() && !dead_sock.exists());

        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_slow_foreground_app_recovers_after_timeout() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        assert!(guest_timeout_secs(Duration::from_millis(80)) < 0.08);
        assert!(guest_timeout_secs(Duration::from_millis(400)) < 0.4);
        assert!(guest_timeout_secs(Duration::from_secs(6)) < 6.0);

        let dir = std::env::temp_dir().join(format!("x86sim-ax-slow-fg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            id: "fixture-slowfg".into(),
            dir: dir.clone(),
            name: "test".into(),
            model: String::new(),
            model_id: String::new(),
            runtime_dir: String::new(),
            runtime_root: dir.clone(),
            runtime_present: true,
            unavailable: None,
            ios: String::new(),
            platform: "ios".into(),
            build: String::new(),
            screen: (390, 844),
            scale: 3.0,
            corner: 0.0,
            ring: dir.join("simfb.ring"),
            inner: None,
            sock: dir.join("simhid.sock"),
            state_dir: dir.clone(),
            prefix: dir.clone(),
            log_dir: dir.clone(),
            is_default: false,
            udid: "fixture-slowfg".into(),
            created: 0,
        };

        let sb_sock = dir.join("x86sim-ax-fixture-slowfg-100.sock");
        let sb_fg = dir.join("x86sim-ax-fixture-slowfg-100.fg");
        std::fs::write(&sb_fg, "com.apple.springboard\n").unwrap();
        let sb_listener = UnixListener::bind(&sb_sock).unwrap();
        let sb_server = std::thread::spawn(move || {
            for stream in sb_listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                let reply = json!({
                    "pid": 100,
                    "bundle": "com.apple.springboard",
                    "state": "active",
                    "partial": false,
                    "locked": false,
                    "suspended": [],
                    "screen": [390.0, 844.0, 3.0],
                    "windows": [{"class": "UIWindow", "frame": [0.0, 0.0, 390.0, 844.0], "screen": [390.0, 844.0, 3.0]}],
                    "elements": []
                });
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });

        let slow_sock = dir.join("x86sim-ax-fixture-slowfg-200.sock");
        let slow_fg = dir.join("x86sim-ax-fixture-slowfg-200.fg");
        std::fs::write(&slow_fg, "com.example.slow\n").unwrap();
        let listener = UnixListener::bind(&slow_sock).unwrap();
        let (first_done_tx, first_done_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            for (idx, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                if idx == 0 {
                    // Exceeds snapshot #1 timeout (350 ms) to simulate slow cold launch.
                    std::thread::sleep(Duration::from_millis(450));
                    let _ = first_done_tx.send(());
                    continue;
                }
                // Exceeds old 80 ms stuck timeout, well below 350 ms snapshot #2 timeout.
                std::thread::sleep(Duration::from_millis(160));
                let reply = json!({
                    "pid": 200,
                    "bundle": "com.example.slow",
                    "state": "active",
                    "partial": false,
                    "screen": [390.0, 844.0, 3.0],
                    "windows": [{"class": "UIWindow", "frame": [0.0, 0.0, 390.0, 844.0], "screen": [390.0, 844.0, 3.0]}],
                    "elements": [{"oid": "0x2", "role": "button", "label": "Ready", "focused": false, "enabled": true, "frame": [10.0, 20.0, 120.0, 40.0]}]
                });
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });

        let opts = SnapOpts { no_ocr: true, timeout_ms: 350, ..Default::default() };
        let states = HashMap::from([(100, 'S'), (200, 'S')]);
        let s1 = snapshot_once_with_guest_states(&inst, opts, Some(states.clone())).unwrap();
        assert!(s1.foreground_incomplete);
        assert_eq!(s1.incomplete_reason.as_deref(), Some("fg_timeout"));
        first_done_rx.recv().unwrap();

        // Snapshot #2 must NOT be trapped at 80 ms; the 160 ms healthy reply must succeed.
        let s2 = snapshot_once_with_guest_states(&inst, opts, Some(states)).unwrap();
        assert!(!s2.foreground_incomplete, "unexpected incomplete_reason={:?}", s2.incomplete_reason);
        assert!(s2.front.contains(&"com.example.slow".to_string()));
        assert_eq!(s2.elements.len(), 1);

        let _ = sb_server.join();
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inputui_never_wins_front_over_active_app() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("x86sim-ax-inputui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            id: "fixture-inputui".into(),
            dir: dir.clone(),
            name: "test".into(),
            model: String::new(),
            model_id: String::new(),
            runtime_dir: String::new(),
            runtime_root: dir.clone(),
            runtime_present: true,
            unavailable: None,
            ios: String::new(),
            platform: "ios".into(),
            build: String::new(),
            screen: (390, 844),
            scale: 3.0,
            corner: 0.0,
            ring: dir.join("ring"),
            inner: None,
            sock: dir.join("simhid.sock"),
            state_dir: dir.clone(),
            prefix: dir.clone(),
            log_dir: dir.clone(),
            is_default: false,
            udid: "fixture-inputui".into(),
            created: 0,
        };

        let kb_sock = dir.join("x86sim-ax-fixture-inputui-150.sock");
        std::fs::write(dir.join("x86sim-ax-fixture-inputui-150.fg"), "com.apple.InputUI\n").unwrap();
        let kb_listener = UnixListener::bind(&kb_sock).unwrap();
        let kb_server = std::thread::spawn(move || {
            let mut stream = kb_listener.incoming().next().unwrap().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            // InputUI replies immediately (faster than the Compose/UIKit app).
            let reply = json!({
                "pid": 150,
                "bundle": "com.apple.InputUI",
                "state": "active",
                "partial": false,
                "screen": [390.0, 844.0, 3.0],
                "windows": [{"class": "UIWindow", "frame": [0.0, 540.0, 390.0, 304.0], "screen": [390.0, 844.0, 3.0]}],
                "elements": [{"oid": "0x10", "role": "key", "label": "a", "focused": false, "enabled": true, "frame": [10.0, 620.0, 32.0, 42.0]}]
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
        });

        let app_sock = dir.join("x86sim-ax-fixture-inputui-250.sock");
        std::fs::write(dir.join("x86sim-ax-fixture-inputui-250.fg"), "com.example.app\n").unwrap();
        let app_listener = UnixListener::bind(&app_sock).unwrap();
        let app_server = std::thread::spawn(move || {
            let mut stream = app_listener.incoming().next().unwrap().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            std::thread::sleep(Duration::from_millis(60));
            let reply = json!({
                "pid": 250,
                "bundle": "com.example.app",
                "state": "active",
                "partial": false,
                "screen": [390.0, 844.0, 3.0],
                "windows": [{"class": "UIWindow", "frame": [0.0, 0.0, 390.0, 844.0], "screen": [390.0, 844.0, 3.0]}],
                "elements": [{"oid": "0x20", "role": "textfield", "label": "Password", "focused": true, "enabled": true, "frame": [20.0, 200.0, 350.0, 48.0]}]
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
        });

        let opts = SnapOpts { no_ocr: true, timeout_ms: 1000, ..Default::default() };
        let states = HashMap::from([(150, 'S'), (250, 'S')]);
        let snap = snapshot_once_with_guest_states(&inst, opts, Some(states)).unwrap();
        assert_eq!(snap.front, vec!["com.example.app".to_string()]);
        assert!(!snap.overlay);
        assert!(snap.elements.iter().any(|e| e.app == "com.apple.InputUI" && e.role == "key"));
        assert!(snap.elements.iter().any(|e| e.app == "com.example.app" && e.role == "textfield"));

        let _ = kb_server.join();
        let _ = app_server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_view_service_classifier_matches_pickers_only() {
        assert!(is_remote_service("com.apple.ContactsUI.ContactsViewService"));
        assert!(is_remote_service("com.apple.mobileslideshow.photospicker"));
        assert!(is_remote_service("com.apple.Photos.PhotosPicker"));
        assert!(is_remote_service("com.apple.PhotosUI.PhotosPickerService"));
        assert!(is_remote_service("com.apple.DocumentManager.Service"));
        assert!(is_remote_service("com.apple.FileProviderUI.Service"));
        assert!(is_remote_service("com.apple.CloudDocs.MobileDocumentsFileProvider"));
        assert!(is_remote_service("com.apple.Sharing.ShareSheet"));
        assert!(is_remote_service("com.apple.SomePickerViewService"));
        assert!(!is_remote_service("com.example.app"));
        assert!(!is_remote_service("com.ioslinux.nativecmpkit.sample"));
        assert!(!is_remote_service("com.apple.mobilesafari"));
        assert!(!is_remote_service("com.apple.Preferences"));
    }

    #[test]
    fn remote_view_service_never_wins_front_over_active_app() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("x86sim-ax-remote-svc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            id: "fixture-remote-svc".into(),
            dir: dir.clone(),
            name: "test".into(),
            model: String::new(),
            model_id: String::new(),
            runtime_dir: String::new(),
            runtime_root: dir.clone(),
            runtime_present: true,
            unavailable: None,
            ios: String::new(),
            platform: "ios".into(),
            build: String::new(),
            screen: (402, 874),
            scale: 2.0,
            corner: 0.0,
            ring: dir.join("ring"),
            inner: None,
            sock: dir.join("simhid.sock"),
            state_dir: dir.clone(),
            prefix: dir.clone(),
            log_dir: dir.clone(),
            is_default: false,
            udid: "fixture-remote-svc".into(),
            created: 0,
        };

        let svc_sock = dir.join("x86sim-ax-fixture-remote-svc-150.sock");
        std::fs::write(
            dir.join("x86sim-ax-fixture-remote-svc-150.fg"),
            "com.apple.ContactsUI.ContactsViewService\n",
        )
        .unwrap();
        let svc_listener = UnixListener::bind(&svc_sock).unwrap();
        let svc_server = std::thread::spawn(move || {
            let mut stream = svc_listener.incoming().next().unwrap().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            // Remote view service replies immediately as active (e.g. lingering after dismissal).
            let reply = json!({
                "pid": 150,
                "bundle": "com.apple.ContactsUI.ContactsViewService",
                "state": "active",
                "partial": false,
                "screen": [402.0, 800.0, 2.0],
                "windows": [{"class": "_UIHostedWindow", "frame": [0.0, 0.0, 402.0, 800.0], "screen": [402.0, 800.0, 2.0]}],
                "elements": [{"oid": "0x10", "role": "button", "label": "Cancel", "focused": false, "enabled": true, "frame": [320.0, 20.0, 70.0, 36.0]}]
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
        });

        let app_sock = dir.join("x86sim-ax-fixture-remote-svc-250.sock");
        std::fs::write(
            dir.join("x86sim-ax-fixture-remote-svc-250.fg"),
            "com.ioslinux.nativecmpkit.sample\n",
        )
        .unwrap();
        let app_listener = UnixListener::bind(&app_sock).unwrap();
        let app_server = std::thread::spawn(move || {
            let mut stream = app_listener.incoming().next().unwrap().unwrap();
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            std::thread::sleep(Duration::from_millis(60));
            let reply = json!({
                "pid": 250,
                "bundle": "com.ioslinux.nativecmpkit.sample",
                "state": "active",
                "partial": false,
                "screen": [402.0, 874.0, 2.0],
                "windows": [{"class": "UIWindow", "frame": [0.0, 0.0, 402.0, 874.0], "screen": [402.0, 874.0, 2.0]}],
                "elements": [{"oid": "0x20", "role": "button", "label": "Pick contact", "focused": false, "enabled": true, "frame": [20.0, 200.0, 360.0, 48.0]}]
            });
            let _ = stream.write_all(format!("{reply}\n").as_bytes());
        });

        let opts = SnapOpts { no_ocr: true, timeout_ms: 1000, ..Default::default() };
        let states = HashMap::from([(150, 'S'), (250, 'S')]);
        let snap = snapshot_once_with_guest_states(&inst, opts, Some(states)).unwrap();
        assert_eq!(
            snap.front,
            vec![
                "com.ioslinux.nativecmpkit.sample".to_string(),
                "com.apple.ContactsUI.ContactsViewService".to_string(),
            ]
        );
        assert_eq!(snap.screen, (402.0, 874.0));
        assert!(snap.elements.iter().any(|e| e.app == "com.ioslinux.nativecmpkit.sample" && e.label.as_deref() == Some("Pick contact")));
        assert!(snap.elements.iter().any(|e| e.app == "com.apple.ContactsUI.ContactsViewService" && e.label.as_deref() == Some("Cancel")));

        let _ = svc_server.join();
        let _ = app_server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assign_refs_scales_linearly_and_parse_target_rejects_non_finite() {
        // Verify non-finite point coordinates fall back to Target::Text instead of producing NaN/inf Target::Point.
        assert!(matches!(parse_target("NaN,0"), Target::Text(_)));
        assert!(matches!(parse_target("inf 10"), Target::Text(_)));
        assert!(matches!(parse_target("10,20"), Target::Point(x, y) if x == 10.0 && y == 20.0));
        assert!(role_is("textview", "field"));
        assert!(role_is("textbox", "field"));
        assert!(role_is("searchbox", "field"));

        // Verify indexed assign_refs preserves refs across large trees quickly and never trades duplicate keyed labels.
        let mk = |i: usize, r: &str, oid: &str, key: &str, lbl: &str| El {
            r: r.into(),
            role: "button".into(),
            label: Some(lbl.into()),
            oid: oid.into(),
            key: Some(key.into()),
            pid: 42,
            app: "com.example.big".into(),
            frame: [0.0, (i as f64) * 20.0, 100.0, 18.0],
            ..Default::default()
        };
        let prev: Vec<El> = (0..600).map(|i| mk(i, &format!("e{}", i + 1), &format!("0x{i:x}"), &format!("k:{i}"), if i == 0 { "Unique" } else { "Row" })).collect();
        let mut cur: Vec<El> = (0..600).map(|i| mk(i, "", &format!("0x{:x}", i + 10_000), &format!("k:{}", i + 1000), if i == 0 { "Unique" } else { "Row" })).collect();
        let mut next = 601;
        assign_refs(&mut cur, &prev, &mut next);
        // Unique keyed label keeps its old ref even when key shifted; repeated keyed labels get fresh refs.
        assert_eq!(cur[0].r, "e1");
        assert_eq!(cur[1].r, "e601");
    }
}
