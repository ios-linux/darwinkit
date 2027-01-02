//! x86sim ctl simtouch VERB ARGS: touches, keys, buttons and text through host/indigohid's socket (core hid.rs), in
//! device pixels, plus openurl / app (host/openurl's queue), memwarn and dismiss (permission prompts). The socket:
//! $SIMHID_SOCKET, else the configured device's; the screen size: the frame ring's, else $SIMULATOR_MAINSCREEN_*.
use anyhow::{Context, Result};
use std::path::Path;
use std::time::Duration;
use x86sim_core::{devlife, features, hid::Hid, openurl, prompts, ring};

const USAGE: &str = include_str!("simtouch-usage.txt");

fn device_size() -> (f64, f64) {
    let env = |k: &str| std::env::var(k).ok()?.trim().parse::<u32>().ok();
    let (w, h) = ring::Ring::new(&ring::default_path()).size().filter(|(w, h)| *w > 0 && *h > 0).or(env("SIMULATOR_MAINSCREEN_WIDTH").zip(env("SIMULATOR_MAINSCREEN_HEIGHT"))).unwrap_or((1206, 2622));
    (w as f64, h as f64)
}

pub fn main(a: Vec<String>) -> Result<i32> {
    run(&a).map_err(|e| anyhow::anyhow!("simtouch: {e:#}"))
}

fn run(a: &[String]) -> Result<i32> {
    let verb = a.first().map_or("help", String::as_str);
    let num = |i: usize| -> Result<f64> {
        let s = a.get(i).with_context(|| format!("{verb}: missing argument {i}"))?;
        s.trim().parse().with_context(|| format!("{verb}: {s:?} is not a number"))
    };
    let opt = |i: usize, default: f64| if a.len() > i { num(i) } else { Ok(default) };
    let sock = std::env::var_os("SIMHID_SOCKET").filter(|s| !s.is_empty()).map_or_else(|| devlife::configured_device().join("data/simhid.sock"), Into::into);
    let data = sock.parent().unwrap_or(Path::new(".")).to_path_buf();
    let (w, h) = device_size();
    // a device-pixel coordinate normalized, rounded to the 5 decimals simhid's line carries
    let n = |v: f64, size: f64| ((v / size) * 1e5).round() as f32 / 1e5;
    let hid = || -> Result<Hid> {
        let mut hd = Hid::new(&sock);
        hd.connect().with_context(|| format!("cannot connect to {} (is the device running?)", sock.display()))?;
        Ok(hd)
    };
    match verb {
        "dismiss" => {
            let dump = data.join("framebuffer.bgra");
            for _ in 0..(if a.len() > 1 { num(1)? as i64 } else { 3 }) {
                let Some(b) = prompts::find_allow_button(&ring::default_path(), &dump, &x86sim_core::aot::scratch()) else { break };
                println!("simtouch: prompt: tapping {:?} at {},{}", b.text, b.x as i64, b.y as i64);
                hid()?.tap(n(b.x, w), n(b.y, h));
                std::thread::sleep(Duration::from_secs(2));
            }
            return Ok(0);
        }
        "openurl" | "app" => {
            let rest = a[1..].join(" ");
            openurl::enqueue(&data, &if verb == "app" { format!("app {rest}") } else { rest }).with_context(|| verb.to_string())?;
            return Ok(0);
        }
        "memwarn" => {
            // as Apple's SimDevice simulateMemoryWarning: the simulator's libdispatch watches this file's attributes
            let f = data.join("var/run/memory_warning_simulation");
            let now = std::time::SystemTime::now();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&f)
                .and_then(|fh| fh.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now)))
                .with_context(|| format!("memwarn: {}", f.display()))?;
            return Ok(0);
        }
        "text" => {
            if let Some(c) = a[1..].join(" ").chars().find(|c| *c != '\u{8}' && x86sim_core::keymap::us_stroke(*c).is_none()) {
                anyhow::bail!("unsupported character {c:?} (U+{:04X}): HID text only supports US ASCII", c as u32);
            }
        }
        "tap" | "swipe" | "edgeswipe" | "pinch" | "pan2" | "home" | "lock" | "button" | "orientation" | "crown" | "key" | "raw" => {}
        "shake" | "rotate" | "biometric" | "gamepad" | "pointer" | "gesture" | "appswitcher" | "standby" | "trackpad" => {}
        _ => {
            eprintln!("{USAGE}");
            return Ok(1);
        }
    }
    let mut hd = hid()?;
    match verb {
        "tap" => hd.tap(n(num(1)?, w), n(num(2)?, h)),
        "swipe" | "edgeswipe" => {
            // edgeswipe names its edge ("none" too); a swipe starts on the edge Apple's Simulator marks
            let (edge, o) = if verb == "edgeswipe" { (a.get(1).cloned(), 1) } else { (None, 0) };
            let (x1, y1, x2, y2) = (num(o + 1)?, num(o + 2)?, num(o + 3)?, num(o + 4)?);
            let edge = edge.or_else(|| x86sim_core::hid::edge_at(n(x1, w), n(y1, h), w as u32, h as u32).map(String::from));
            hd.swipe_path(opt(o + 5, 300.0)?, opt(o + 6, 0.0)?, edge.as_deref(), |f| (n(x1 + (x2 - x1) * f, w), n(y1 + (y2 - y1) * f, h)));
        }
        "pinch" | "pan2" => {
            let ms = opt(5, 500.0)?;
            let v = [num(1)?, num(2)?, num(3)?, num(4)?];
            let pinch = verb == "pinch";
            hd.touch2_path(ms, ((ms / 16.0) as u64).max(2), |t| {
                let (x1, y1, x2, y2) = if pinch {
                    let r = v[2] + (v[3] - v[2]) * t;
                    (v[0] - r, v[1], v[0] + r, v[1])
                } else {
                    let (x, y) = (v[0] + (v[2] - v[0]) * t, v[1] + (v[3] - v[1]) * t);
                    (x - 100.0, y, x + 100.0, y)
                };
                (n(x1, w), n(y1, h), n(x2, w), n(y2, h))
            });
        }
        "home" | "lock" => hd.press_for(verb, 100),
        "button" => {
            let name = a.get(1).context("button: which one")?;
            let ms = opt(2, 100.0)?;
            anyhow::ensure!(ms.is_finite() && ms >= 0.0, "button duration must be finite and non-negative");
            hd.button(name, true);
            std::thread::sleep(x86sim_core::safe_duration_secs(ms / 1000.0, 0.1, 60.0));
            hd.button(name, false);
        }
        "orientation" => {
            // simhid writes the orientation it ends up in
            let f = data.join("orientation");
            let stamp = || std::fs::metadata(&f).and_then(|m| m.modified()).ok();
            let before = stamp();
            hd.send(&a.join(" "));
            for _ in 0..135 {
                std::thread::sleep(Duration::from_millis(15));
                if stamp().is_some_and(|s| Some(s) != before) {
                    break;
                }
            }
            let o = std::fs::read_to_string(&f).context("no orientation reported (this device has none, or an older simhid)")?;
            println!("{}", o.trim());
        }
        "crown" => hd.crown_steps(num(1)?, if a.len() > 2 { num(2)? as u32 } else { 8 }),
        "key" => {
            // a usage (page 7: 0x28 = return) or a name
            let k = a.get(1).context("key: which one")?;
            let u = x86sim_core::ax::key_named(k).with_context(|| format!("key: {k:?} is no key name or usage"))?;
            hd.key(true, u);
            hd.key(false, u);
        }
        "text" => {
            let _ = hd.type_keys(&a[1..].join(" "));
        }
        "raw" => a[1..].iter().for_each(|l| hd.send(l)),
        _ => {
            hd.send(&a.join(" "));
            // StandBy's blurred widgets come from PosterBoard, which only the "wallpaper" feature runs
            if verb == "standby" && a.get(1).is_some_and(|x| x == "show") && !features::load(data.parent().unwrap_or(Path::new("."))).enabled("wallpaper") {
                eprintln!("simtouch: StandBy shows on a black backdrop: turn on the \"wallpaper\" feature (PosterBoard) and restart for the blurred widgets of Apple's simulator");
            }
        }
    }
    Ok(0)
}
