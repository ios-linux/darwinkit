//! Input to a phone: host/indigohid's socket (<device>/data/simhid.sock), one text command per line (touch, touch2,
//! key, button, crown, usage, hinge; Inputs 2: shake, orientation, rotate, biometric, gamepad). Edge touches are marked
//! as Apple's Simulator does (the rule: within 4% of the width of an edge; top and bottom win in the corners), so the
//! home indicator and Control/Notification Center work.
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Hid {
    pub(crate) path: PathBuf,
    sock: Option<UnixStream>,
    /// Models 2: touches go to another display: (SFB display id, its native rotation); x, y given upright
    pub display: Option<(u32, u32)>,
    /// Inputs 2: the device orientation's turn of the main screen (0, 90 landscapeLeft, 180, 270 landscapeRight): the
    /// viewer shows it upright, as Apple's Simulator turns its window; x, y given upright
    pub main_rot: u32,
}

/// A preset of a two-screen phone's hinge, as Xcode's DeviceHub offers for one (CoreDevicePopDeviceKitExtension's pose
/// presets v68_Closed, v68_HalfOpen_Portrait, v68_HalfOpen_Landscape, v68_Open, beside its hinge slider)
pub struct HingePose {
    /// the name the CLI / MCP take
    pub key: &'static str,
    pub label: &'static str,
    pub angle: f64,
    /// the device orientation the pose sets (host/indigohid "orientation"): every pose is held a way up (DeviceHub's
    /// Closed and Open are portrait poses; keeping a landscape turn showed the outer screen's portrait-only home
    /// screen sideways)
    pub orientation: Option<&'static str>,
}

pub const HINGE_POSES: [HingePose; 4] = [
    HingePose { key: "closed", label: "Closed", angle: 0.0, orientation: Some("portrait") },
    HingePose { key: "half-portrait", label: "Half open", angle: 90.0, orientation: Some("portrait") },
    HingePose { key: "half-landscape", label: "Half open, landscape", angle: 90.0, orientation: Some("landscapeLeft") },
    HingePose { key: "open", label: "Open", angle: 180.0, orientation: Some("portrait") },
];

/// The hinge state CoreMotion names for an angle (host/indigohid's device state: closed at 5 degrees or less, flat from 170)
pub fn hinge_state(deg: f64) -> &'static str {
    if deg <= 5.0 {
        "Closed"
    } else if deg >= 170.0 {
        "Open flat"
    } else {
        "Partially open"
    }
}

/// Inputs 2: how far the panel's picture is turned to stand upright for a device orientation (host/indigohid's names;
/// landscapeLeft: the device's top points left, so its framebuffer is shown a quarter counterclockwise); None for
/// faceUp / faceDown / unknown (the window keeps its last turn, as Apple's Simulator does)
pub fn orientation_rot(o: &str) -> Option<u32> {
    match o {
        "portrait" => Some(0),
        "landscapeLeft" => Some(90),
        "portraitUpsideDown" => Some(180),
        "landscapeRight" => Some(270),
        _ => None,
    }
}

/// Upright normalized (x, y) on a panel mounted at `rot` degrees -> the panel's framebuffer coordinates
/// (270: the framebuffer is shown turned a quarter clockwise, so its x runs down the picture and y right to left)
pub fn unrotate(x: f32, y: f32, rot: u32) -> (f32, f32) {
    match rot % 360 {
        270 => (y, 1.0 - x),
        90 => (1.0 - y, x),
        180 => (1.0 - x, 1.0 - y),
        _ => (x, y),
    }
}

/// The unit of a wheel's scroll (`Hid::wheel`): a discrete wheel's notches, or smooth scroll in pixels of the screen's
/// picture as shown (its width, height in the same pixels)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WheelUnit {
    Notch,
    Px(f32, f32),
}

/// The browser view's wheel (share/web/app.js wheelOf: m 0 pixels, 1 a mouse wheel's notches, 2 pages) as `Hid::wheel`
/// takes it: a page is the picture's height (or width) in pixels
pub fn web_wheel(mode: u64, dx: f32, dy: f32, pw: f32, ph: f32) -> (WheelUnit, f32, f32) {
    match mode {
        1 => (WheelUnit::Notch, dx, dy),
        2 => (WheelUnit::Px(pw, ph), dx * pw, dy * ph),
        _ => (WheelUnit::Px(pw, ph), dx, dy),
    }
}

/// An upright vector on a panel mounted at `rot` degrees -> the panel's framebuffer directions (unrotate's turn)
pub fn unrotate_vec(dx: f32, dy: f32, rot: u32) -> (f32, f32) {
    match rot % 360 {
        270 => (dy, -dx),
        90 => (-dy, dx),
        180 => (-dx, -dy),
        _ => (dx, dy),
    }
}

fn unrotate_edge(e: &str, rot: u32) -> &str {
    const E: [&str; 4] = ["top", "right", "bottom", "left"];
    let Some(i) = E.iter().position(|n| *n == e) else { return e };
    // 270: upright top = panel left, upright right = panel top (the inverse of unrotate)
    E[(i + (rot % 360 / 90) as usize) % 4]
}

impl Hid {
    pub fn new(path: &Path) -> Hid {
        Hid { path: path.to_path_buf(), sock: None, display: None, main_rot: 0 }
    }

    pub fn send(&mut self, line: &str) {
        static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DEBUG.get_or_init(|| std::env::var_os("X86SIM_HID_DEBUG").is_some()) {
            eprintln!("hid {}: {line}", self.path.display());
        }
        for _ in 0..2 {
            if self.connect().is_err() {
                return;
            }
            if self.sock.as_mut().unwrap().write_all(format!("{line}\n").as_bytes()).is_ok() {
                return;
            }
            self.sock = None;
        }
    }

    /// Connects now (send connects on demand and drops a line it cannot deliver): for a caller that reports a phone
    /// whose input socket is missing (x86sim ctl simtouch)
    pub fn connect(&mut self) -> std::io::Result<()> {
        if self.sock.is_some() {
            return Ok(());
        }
        // a device path too long for sun_path is a symlink to a short socket (host/indigohid listen_socket)
        let path = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let s = UnixStream::connect(&path)?;
        let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
        // (Apple's keyboard service stays attached: no keep-alive for it, nothing to settle before the first key)
        self.sock = Some(s);
        Ok(())
    }

    /// A tap at normalized (x, y): down, 80 ms, up (Apple's Simulator's click)
    pub fn tap(&mut self, x: f32, y: f32) {
        self.touch("down", x, y, None);
        std::thread::sleep(Duration::from_millis(80));
        self.touch("up", x, y, None);
    }

    /// One finger from `a` to `b` (normalized) over `ms`, a move every ~16 ms, starting on `edge` (hid::edge_at's rule
    /// gives the one Apple's Simulator marks). `hold_ms`: still at `b` before it lifts, reported at a digitizer's
    /// ~60 Hz; with a hold the finger also slows into the stop (ease-out), as a hand does: UIKit's pan velocity only
    /// changes when the touch moves, so a constant-speed drag that stops dead keeps its full velocity and SpringBoard
    /// never sees the pause (pauseVelocityThresholdForAppSwitcher) that opens the app switcher.
    pub fn swipe(&mut self, a: (f32, f32), b: (f32, f32), ms: f64, hold_ms: f64, edge: Option<&str>) {
        self.swipe_path(ms, hold_ms, edge, |f| (a.0 + ((b.0 - a.0) as f64 * f) as f32, a.1 + ((b.1 - a.1) as f64 * f) as f32));
    }

    /// `swipe` along `at(f)` (f 0..1 the progress, the point normalized)
    pub fn swipe_path(&mut self, ms: f64, hold_ms: f64, edge: Option<&str>, at: impl Fn(f64) -> (f32, f32)) {
        let ms = if ms.is_finite() { ms.clamp(0.0, 60_000.0) } else { 300.0 };
        let hold_ms = if hold_ms.is_finite() { hold_ms.clamp(0.0, 60_000.0) } else { 0.0 };
        let n = ((ms / 16.0) as i64).max(2);
        let t0 = std::time::Instant::now();
        let step_s = (ms / 1000.0 / n as f64).max(0.0);
        let (x, y) = at(0.0);
        self.touch("down", x, y, edge);
        for i in 1..=n {
            let target = t0 + crate::safe_duration_secs(step_s * i as f64, 0.0, 60.0);
            if let Some(rem) = target.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(rem);
            }
            let f = i as f64 / n as f64;
            let (x, y) = at(if hold_ms > 0.0 { 1.0 - (1.0 - f).powi(3) } else { f });
            self.touch("move", x, y, None);
        }
        let (x, y) = at(1.0);
        let end = std::time::Instant::now() + crate::safe_duration_secs(hold_ms / 1000.0, 0.0, 60.0);
        while std::time::Instant::now() < end {
            let next = (std::time::Instant::now() + Duration::from_millis(16)).min(end);
            if let Some(rem) = next.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(rem);
            }
            self.touch("move", x, y, None);
        }
        self.touch("up", x, y, None);
    }

    /// Two fingers along a path over `ms` in `n` moves: `at(t)` (t 0..1) gives both fingers, normalized. They rest
    /// 50 ms at the end before lifting, so the gesture ends without a fling.
    pub fn touch2_path(&mut self, ms: f64, n: u64, at: impl Fn(f64) -> (f32, f32, f32, f32)) {
        let ms = if ms.is_finite() { ms.clamp(0.0, 60_000.0) } else { 500.0 };
        let n = n.max(1);
        let t0 = std::time::Instant::now();
        let step_s = (ms / 1000.0 / n as f64).max(0.0);
        let (x1, y1, x2, y2) = at(0.0);
        self.touch2("down", x1, y1, x2, y2);
        for i in 1..=n {
            let target = t0 + crate::safe_duration_secs(step_s * i as f64, 0.0, 60.0);
            if let Some(rem) = target.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(rem);
            }
            let (x1, y1, x2, y2) = at(i as f64 / n as f64);
            self.touch2("move", x1, y1, x2, y2);
        }
        std::thread::sleep(Duration::from_millis(50));
        let (x1, y1, x2, y2) = at(1.0);
        self.touch2("up", x1, y1, x2, y2);
    }

    /// Types US-ASCII text as hardware key presses (keymap::us_stroke, plus backspace for '\b'), Shift held for
    /// shifted characters. Err(c): a character no US key types (nothing is sent then).
    pub fn type_keys(&mut self, text: &str) -> Result<(), char> {
        let strokes: Vec<crate::keymap::Stroke> =
            text.chars().map(|c| if c == '\u{8}' { Some(crate::keymap::Stroke { usage: 0x2a, shift: false }) } else { crate::keymap::us_stroke(c) }.ok_or(c)).collect::<Result<_, _>>()?;
        let (hold, gap) = (Duration::from_millis(25), Duration::from_millis(40));
        for s in strokes {
            if s.shift {
                self.key(true, 225);
                std::thread::sleep(hold);
            }
            self.key(true, s.usage);
            std::thread::sleep(hold);
            self.key(false, s.usage);
            if s.shift {
                std::thread::sleep(hold);
                self.key(false, 225);
                std::thread::sleep(hold);
            }
            std::thread::sleep(gap);
        }
        Ok(())
    }

    /// The command prefix of the display touches go to ("@<id> " or none) and its turn
    fn target(&self) -> (String, u32) {
        match self.display {
            Some((id, rot)) => (format!("@{id} "), rot),
            None => (String::new(), self.main_rot),
        }
    }

    /// x, y normalized 0..1; screen (w, h) in device pixels for the edge rule
    pub fn touch(&mut self, phase: &str, x: f32, y: f32, edge: Option<&str>) {
        let (pre, rot) = self.target();
        let (x, y) = unrotate(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), rot);
        match edge.map(|e| unrotate_edge(e, rot)) {
            Some(e) => self.send(&format!("{pre}touch {phase} {x:.5} {y:.5} {e}")),
            None => self.send(&format!("{pre}touch {phase} {x:.5} {y:.5}")),
        }
    }

    pub fn touch2(&mut self, phase: &str, x1: f32, y1: f32, x2: f32, y2: f32) {
        let (pre, rot) = self.target();
        let c = |v: f32| v.clamp(0.0, 1.0);
        let ((x1, y1), (x2, y2)) = (unrotate(c(x1), c(y1), rot), unrotate(c(x2), c(y2), rot));
        self.send(&format!("{pre}touch2 {phase} {x1:.5} {y1:.5} {x2:.5} {y2:.5}"));
    }

    /// The mouse wheel / touchpad scroll over the screen, as the host gave it (host/indigohid "wheel": the gesture, a
    /// finger dragging the content, the crown, the TV's arrows or the pointer's scroll, is simhid's, the same for every
    /// viewer). `d`: the scroll, positive = the page scrolls down / right (content moves up / left), in `unit`;
    /// (x, y) the pointer, normalized and upright like a touch
    pub fn wheel(&mut self, unit: WheelUnit, dx: f32, dy: f32, x: f32, y: f32) {
        let (pre, rot) = self.target();
        let (x, y) = unrotate(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), rot);
        let (dx, dy) = unrotate_vec(dx, dy, rot);
        match unit {
            WheelUnit::Notch => self.send(&format!("{pre}wheel notch {dx:.3} {dy:.3} {x:.5} {y:.5}")),
            WheelUnit::Px(w, h) => {
                let (w, h) = if rot % 180 == 90 { (h, w) } else { (w, h) };
                self.send(&format!("{pre}wheel px {dx:.2} {dy:.2} {x:.5} {y:.5} {:.1} {:.1}", w.max(1.0), h.max(1.0)))
            }
        }
    }

    /// the touchpad's scroll ended (its fingers left it): a finger lifts once caught up, and flings as after a swipe
    pub fn wheel_end(&mut self) {
        self.send("wheel end");
    }

    /// Models 2: the hinge of a two-screen phone, degrees (0 folded .. 180 flat), moved over `ms`
    pub fn hinge(&mut self, deg: f64, ms: u32) {
        self.send(&format!("hinge {deg:.1} {ms}"));
    }

    /// The hinge poses of a two-screen phone (`HINGE_POSES`): the angle, and the orientation the pose holds it in, if any
    pub fn hinge_pose(&mut self, pose: &HingePose) {
        if let Some(o) = pose.orientation {
            self.orientation(o);
        }
        self.hinge(pose.angle, 600);
    }

    /// Platforms 1: turns an Apple Watch's Digital Crown by `delta` (positive: towards the bottom), host/indigohid "crown"
    pub fn crown(&mut self, delta: f32) {
        self.send(&format!("crown {delta:.2} y"));
    }

    /// The crown turned in `steps` steps of `delta` 30 ms apart (x86sim crown)
    pub fn crown_steps(&mut self, delta: f64, steps: u32) {
        for _ in 0..steps {
            self.send(&format!("crown {delta} y"));
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn key(&mut self, down: bool, usage: u32) {
        self.send(&format!("key {} {usage}", if down { "down" } else { "up" }));
    }

    /// Send the complete stroke once. A partial write has an unknown delivery outcome.
    pub(crate) fn checked_stroke(&mut self, usage: u32, shift: bool) -> std::io::Result<()> {
        self.connect()?;
        let mut lines = String::new();
        if shift { lines.push_str("key down 225\n"); }
        lines.push_str(&format!("key down {usage}\nkey up {usage}\n"));
        if shift { lines.push_str("key up 225\n"); }
        self.sock.as_mut().unwrap().write_all(lines.as_bytes())
    }

    /// A key pressed and let go after `ms`
    pub fn key_tap(&mut self, usage: u32, ms: u64) {
        self.key(true, usage);
        std::thread::sleep(Duration::from_millis(ms));
        self.key(false, usage);
    }

    /// Keyboard: Apple's Toggle Software Keyboard (Cmd-K): the on-screen keyboard key (Consumer 0x1ae) on the keyboard
    pub fn soft_keyboard_toggle(&mut self) {
        self.send("key down 0x1ae 0x0c");
        self.send("key up 0x1ae 0x0c");
    }

    /// Keyboard: Apple's Connect Hardware Keyboard (Shift-Cmd-K): host/indigohid's hwkb (GraphicsServices' attached state)
    pub fn hw_keyboard(&mut self, on: bool) {
        self.send(if on { "hwkb connect" } else { "hwkb disconnect" });
    }

    /// The hardware keyboard's connection as host/indigohid remembers it (<data>/hwkeyboard next to the socket)
    pub fn hw_keyboard_connected(&self) -> bool {
        let f = self.path.parent().map(|d| d.join("hwkeyboard")).unwrap_or_default();
        !std::fs::read_to_string(f).is_ok_and(|s| s.trim() == "disconnected")
    }

    /// Platforms 1: any page / usage on the buttons service (host/indigohid "usage"), for buttons simhid has no name for
    pub fn usage(&mut self, page: u32, usage: u32, down: bool) {
        self.send(&format!("usage {page:#x} {usage:#x} {}", if down { "down" } else { "up" }));
    }

    pub fn button(&mut self, name: &str, down: bool) {
        self.send(&format!("button {name} {}", if down { "down" } else { "up" }));
    }

    /// Inputs 2: a hardware button held `ms` (Apple's usages per platform: home lock side volup voldown siri action wallet
    /// playpause tv select menu back mute; host/indigohid button_usage)
    pub fn press_for(&mut self, name: &str, ms: u64) {
        self.button(name, true);
        std::thread::sleep(Duration::from_millis(ms));
        self.button(name, false);
    }

    /// Inputs 2: Device > Shake (UIKit's motion event)
    pub fn shake(&mut self) {
        self.send("shake");
    }

    /// Inputs 2: the device orientation (portrait portraitUpsideDown landscapeLeft landscapeRight faceUp faceDown), or ""
    /// to have simhid write the current one to <device>/data/orientation
    pub fn orientation(&mut self, name: &str) {
        let l = format!("orientation {name}");
        self.send(l.trim_end());
    }

    /// Inputs 2: Rotate Left (counterclockwise) / Right
    pub fn rotate(&mut self, left: bool) {
        self.send(if left { "rotate left" } else { "rotate right" });
    }

    /// Inputs 2: Face ID / Touch ID / Optic ID: enroll, unenroll, match, nomatch; kind face|touch|optic or "" (the device's)
    pub fn biometric(&mut self, action: &str, kind: &str) {
        let l = format!("biometric {action} {kind}");
        self.send(l.trim_end());
    }

    /// Inputs 2: the simulated game controller: press / down / up a button (up down left right a b x y l1 r1 l2 r2)
    pub fn gamepad(&mut self, button: &str, action: &str) {
        match action {
            "down" | "up" => self.send(&format!("gamepad {button} {action}")),
            _ => self.send(&format!("gamepad press {button}")),
        }
    }

    /// Inputs 2: a thumbstick (-1..1, y up)
    pub fn gamepad_stick(&mut self, right: bool, x: f32, y: f32) {
        self.send(&format!("gamepad stick {} {x:.3} {y:.3}", if right { "right" } else { "left" }));
    }

    pub fn press(&mut self, name: &str) {
        self.press_for(name, 80);
    }

    /// Holds a button for `ms` without blocking the caller: its own connection on a thread (the side button held
    /// 2.5 s is Siri, as tests/arm64/gate/gate.sh presses it).
    pub fn hold(&self, name: &str, ms: u64) {
        let (path, name) = (self.path.clone(), name.to_string());
        std::thread::spawn(move || Hid::new(&path).press_for(&name, ms));
    }
}

/// The edge a touch at normalized (x, y) begins on, for a screen of w x h device pixels.
pub fn edge_at(x: f32, y: f32, w: u32, h: u32) -> Option<&'static str> {
    let mx = 0.04;
    let my = 0.04 * w as f32 / h.max(1) as f32;
    if y >= 1.0 - my {
        Some("bottom")
    } else if y <= my {
        Some("top")
    } else if x <= mx {
        Some("left")
    } else if x >= 1.0 - mx {
        Some("right")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn return_writes_a_complete_hid_stroke_and_reports_transport_failure() {
        use std::io::Read;
        let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut hid = super::Hid::new(std::path::Path::new(""));
        hid.sock = Some(tx);
        hid.checked_stroke(0x28, false).unwrap();
        let mut bytes = [0; b"key down 40\nkey up 40\n".len()];
        rx.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"key down 40\nkey up 40\n");
        drop(rx);
        assert!(hid.checked_stroke(0x28, false).is_err());
    }

    use super::*;

    #[test]
    fn inner_screen_touch_mapping() {
        // iPhone Duo inner screen (nativeRotation 270): Settings drawn upright at (0.803, 0.291) was tapped with
        // "@3 touch ... 0.291 0.197" on the framebuffer (Models 2)
        let (x, y) = unrotate(0.803, 0.291, 270);
        assert!((x - 0.291).abs() < 1e-6 && (y - 0.197).abs() < 1e-3);
        assert_eq!(unrotate(0.3, 0.4, 0), (0.3, 0.4));
        // upright top / right / bottom / left of a 270 panel = its left / top / right / bottom
        assert_eq!(unrotate_edge("top", 270), "left");
        assert_eq!(unrotate_edge("right", 270), "top");
        assert_eq!(unrotate_edge("bottom", 270), "right");
        assert_eq!(unrotate_edge("left", 270), "bottom");
        assert_eq!(unrotate_edge("bottom", 0), "bottom");
    }

    #[test]
    fn orientation_turns() {
        // landscapeLeft: the framebuffer is shown a quarter counterclockwise (the viewer's 90): the upright picture's
        // top left is the framebuffer's top right, its top edge the framebuffer's right edge
        let r = orientation_rot("landscapeLeft").unwrap();
        assert_eq!(unrotate(0.0, 0.0, r), (1.0, 0.0));
        assert_eq!(unrotate_edge("top", r), "right");
        assert_eq!(unrotate_edge("bottom", r), "left");
        let r = orientation_rot("landscapeRight").unwrap();
        assert_eq!(unrotate(0.0, 0.0, r), (0.0, 1.0));
        assert_eq!(unrotate_edge("bottom", r), "right");
        assert_eq!(unrotate(0.25, 0.1, 180), (0.75, 0.9));
        assert_eq!(unrotate_edge("top", 180), "bottom");
        assert_eq!(orientation_rot("faceUp"), None);
    }

    #[test]
    fn long_socket_path_is_followed() {
        // simhid links a device path too long for sun_path to a short socket: connect through the link
        use std::io::BufRead;
        let t = std::env::temp_dir().join(format!("x86sim-hid-{}", std::process::id()));
        let dir = t.join("d".repeat(60)).join("e".repeat(60)).join("data");
        std::fs::create_dir_all(&dir).unwrap();
        let short = t.join("s.sock");
        let link = dir.join("simhid.sock");
        assert!(link.as_os_str().len() > 108);
        let l = std::os::unix::net::UnixListener::bind(&short).unwrap();
        std::os::unix::fs::symlink(&short, &link).unwrap();
        Hid::new(&link).send("touch down 0.5 0.5");
        let (c, _) = l.accept().unwrap();
        // the Hid is gone, so its socket is closed: these are all the lines it sent
        let lines: Vec<String> = std::io::BufReader::new(c).lines().map(|l| l.unwrap()).collect();
        assert_eq!(lines, ["touch down 0.5 0.5"]);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn wheel_lines() {
        // the browser's deltaMode: lines are notches, pixels stay, a page is the picture
        assert_eq!(web_wheel(1, 0.0, 3.0, 300.0, 600.0), (WheelUnit::Notch, 0.0, 3.0));
        assert_eq!(web_wheel(0, 2.0, -5.0, 300.0, 600.0), (WheelUnit::Px(300.0, 600.0), 2.0, -5.0));
        assert_eq!(web_wheel(2, 0.0, 1.0, 300.0, 600.0), (WheelUnit::Px(300.0, 600.0), 0.0, 600.0));
        // a turned picture: the scroll turns with the point (unrotate's turn), the picture's size swaps
        for rot in [0, 90, 180, 270] {
            let (a, b) = (unrotate(0.5, 0.5, rot), unrotate(0.6, 0.5, rot));
            let v = unrotate_vec(0.1, 0.0, rot);
            assert!((b.0 - a.0 - v.0).abs() < 1e-6 && (b.1 - a.1 - v.1).abs() < 1e-6, "rot {rot}");
        }
        use std::io::BufRead;
        let t = std::env::temp_dir().join(format!("x86sim-wheel-{}", std::process::id()));
        std::fs::create_dir_all(&t).unwrap();
        let sock = t.join("s.sock");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let mut h = Hid::new(&sock);
        h.main_rot = 270;
        h.wheel(WheelUnit::Px(400.0, 200.0), 0.0, 10.0, 0.25, 0.5);
        h.main_rot = 0;
        h.display = Some((2, 0));
        h.wheel(WheelUnit::Notch, 0.0, -1.0, 0.5, 0.5);
        h.wheel_end();
        let (c, _) = l.accept().unwrap();
        let lines: Vec<String> = std::io::BufReader::new(c).lines().take(3).map(|l| l.unwrap()).collect();
        assert_eq!(lines, ["wheel px 10.00 -0.00 0.50000 0.75000 200.0 400.0", "@2 wheel notch 0.000 -1.000 0.50000 0.50000", "wheel end"]);
        std::fs::remove_dir_all(&t).unwrap();
    }
}
