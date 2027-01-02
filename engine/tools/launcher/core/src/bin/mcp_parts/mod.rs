//! x86sim mcp: a small MCP server (JSON-RPC 2.0 over stdio, one message per line) for the x86Sim arm64 simulator:
//! feature toggles (list / get / set / preset), sim control (status / start / stop / restart to apply) and the AOT
//! image status. Uses x86sim-core like the CLI and the GUI.
//!
//! Register it with an MCP client, e.g. `claude mcp add x86sim -- /path/to/x86sim mcp`.
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use x86sim_core::{aot, apps, ax, features, instance, sim};
// ---- simctl parity: runtime_delete, sim_ui, sim_status_bar, ... ----
#[path = "simctl.rs"]
mod mcp_simctl;
// ---- XCTest: xctest_run ----
#[path = "xctest.rs"]
mod mcp_xctest;
// ---- Accessibility Inspector: ax_inspect, ax_audit, ax_action ----
#[path = "axinspect.rs"]
mod mcp_axinspect;
// ---- Web Inspector: web_targets, web_eval, web_console, web_dom, web_network ----
#[path = "web.rs"]
mod mcp_web;
// ---- LLDB: debug_start, debug_command, debug_stop ----
#[path = "debug.rs"]
mod mcp_debug;
// ---- CPU profiler: profile_start, profile_stop ----
#[path = "profile.rs"]
mod mcp_profile;
// ---- device services (simctl location / privacy / push / addmedia): sim_location, sim_privacy, sim_push, sim_addmedia ----
#[path = "services.rs"]
mod mcp_services;
// ---- network capture of native apps: net_capture, net_log, net_request, net_mock ----
#[path = "net.rs"]
mod mcp_net;
// ---- agent actions, round 2: fill, ... ----
#[path = "actions.rs"]
mod mcp_actions;
// ---- devices and apps, round 2: sim_delete, ... ----
#[path = "devices.rs"]
mod mcp_devices;
// ---- the GPU a device renders on: sim_gpu ----
#[path = "gpu.rs"]
mod mcp_gpu;
#[path = "documents.rs"]
mod mcp_documents;
#[path = "hostcheck.rs"]
mod mcp_hostcheck;
// ---- test setup: sim_env, screen_compare ----
#[path = "testkit.rs"]
mod mcp_testkit;
// ---- a device's translator settings: sim_translator ----
#[path = "translator.rs"]
mod mcp_translator;
#[path = "targets.rs"]
mod mcp_targets;
// ---- capture bundles and the frame keeper: sim_capture ----
#[path = "capture.rs"]
mod mcp_capture;
#[path = "hold.rs"]
mod mcp_hold;
#[path = "profiles.rs"]
mod mcp_profiles;
#[path = "resources.rs"]
mod mcp_resources;

/// Decodes a PNG buffer into RGB pixels and encodes a JPEG at `quality` (`1..=100`) using the
/// workspace's existing `png` and `jpeg-encoder` crates.
pub(crate) fn encode_png_to_jpeg(png_bytes: &[u8], quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut dec = decoder
        .read_info()
        .map_err(|e| anyhow::anyhow!("decoding PNG for JPEG conversion: {e}"))?;
    let buf_size = dec
        .output_buffer_size()
        .ok_or_else(|| anyhow::anyhow!("PNG output buffer size overflow"))?;
    let mut buf = vec![0u8; buf_size];
    let info = dec
        .next_frame(&mut buf)
        .map_err(|e| anyhow::anyhow!("reading PNG frame: {e}"))?;
    let (w, h) = (info.width as usize, info.height as usize);
    anyhow::ensure!(w > 0 && h > 0 && w <= u16::MAX as usize && h <= u16::MAX as usize, "invalid image dimensions {w}x{h}");
    let raw = &buf[..info.buffer_size()];
    let rgb: std::borrow::Cow<'_, [u8]> = match info.color_type {
        png::ColorType::Rgb => std::borrow::Cow::Borrowed(raw),
        png::ColorType::Rgba => {
            let mut out = Vec::with_capacity(w * h * 3);
            for px in raw.chunks_exact(4) {
                out.extend_from_slice(&px[..3]);
            }
            std::borrow::Cow::Owned(out)
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w * h * 3);
            for &g in raw {
                out.extend_from_slice(&[g, g, g]);
            }
            std::borrow::Cow::Owned(out)
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w * h * 3);
            for px in raw.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0]]);
            }
            std::borrow::Cow::Owned(out)
        }
        other => anyhow::bail!("unsupported PNG color type {other:?} for JPEG conversion"),
    };
    let mut jpeg = Vec::with_capacity((w * h / 4).max(1024));
    let enc = jpeg_encoder::Encoder::new(&mut jpeg, quality.clamp(1, 100));
    enc.encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| anyhow::anyhow!("encoding JPEG: {e}"))?;
    Ok(jpeg)
}

fn tools() -> Value {
    let phone = json!({"type": "string", "description": "the device: its name (as in the hub, e.g. \"QA\"), folder (device-a64-qa) or path. Default: the only running device, else the configured one"});
    let priority = json!({"type": "string", "enum": x86sim_core::queue::PRIORITIES, "description": "your place among those you work with (the same X86SIM_GROUP; default: this session alone) while you wait: background (nice to have: takes free room only, nothing is stopped for it), normal (default), high. It never moves you ahead of another group"});
    let after = json!({"type": "string", "enum": ["full", "diff", "none"], "description": "what to answer with after the action settled: the whole screen (default), only what changed, or nothing"});
    let mut t = json!([
        {"name": "phones_list", "description": "Every device, as the hub shows it: name, model, iOS version and whether it is installed, state (off / starting / running / stopping, or unresponsive: its processes run but SpringBoard has not answered for 10 s or more, restart it with sim_restart), home screen reached, memory (MB), CPU %, processes, uptime; the GPU helper's memory and the GPU it renders on (gpu_name, gpu_id; sim_gpu); responsive (SpringBoard answers; null while not known) and hung (running, but SpringBoard has not answered for 10 s or more: restart the device).",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "sim_status", "description": "Same as phones_list (kept for older clients).",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "features_list", "description": "List a device's optional features: id, title, on/off, default, measured memory cost (MB) and whether it is paid every boot or only when used. Changes apply at the next boot.",
         "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        {"name": "feature_get", "description": "Whether one feature is on.",
         "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}, "phone": phone}, "required": ["id"]}},
        {"name": "feature_set", "description": "Turn a feature on or off (wallpaper, spotlight, keyboard, siri, maps, photos, files, wallet, health, widgets, xctest). Applies at the next boot: call sim_restart.",
         "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}, "enabled": {"type": "boolean"}, "phone": phone}, "required": ["id", "enabled"]}},
        {"name": "features_preset", "description": "Apply a preset: full (the default set), lean, minimal. Applies at the next boot.",
         "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "enum": ["full", "lean", "minimal"]}, "phone": phone}, "required": ["name"]}},
        {"name": "sim_devices", "description": "Devices (folder, label with device model, iOS), the device models a new device can be and the installed iOS versions.",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "sim_add_device", "description": "Make a new device of a model (see sim_devices models), optional name and version (ios, e.g. \"27.2\": iOS for an iPhone or iPad, tvOS for an Apple TV, watchOS for an Apple Watch, or a build such as \"24B91016s\"; see sim_devices runtimes; a model with a runtime of its own, the iPhone Duo's 24B91016s, gets that one). Start it with sim_start phone=<name>. Its first start can take a few minutes.",
         "inputSchema": {"type": "object", "properties": {"model": {"type": "string"}, "name": {"type": "string"}, "ios": {"type": "string"}}, "required": ["model"]}},
        {"name": "sim_start", "description": "Start a device (its own container, so other devices keep running). Returns at once; poll phones_list for state running. The host limits (sim_limits: devices running at once, free memory, load) apply: at a limit it fails with the reason, or with wait_s waits in the queue for up to that long (room goes to the waiting in order: the group holding the fewest devices first, then by priority within a group, then by arrival; a parked device or a pool's free one is stopped for the next in line). A device this session starts is its own (as one it took from the pool): its use renews its lease, phone_park it when you will not need it for a while, sim_stop it when done.", "inputSchema": {"type": "object", "properties": {"phone": phone, "wait_s": {"type": "integer", "description": "at a host limit, wait in the queue for up to this long (default 0: fail at once)"}, "priority": priority}}},
        {"name": "sim_limits", "description": "Resource limits. Host-wide (read only here; the user sets them: x86sim limits set, the web hub's Settings): devices running at once (max_devices; watches counted or not), free memory and load a boot needs, all devices' memory together; with their use now, whether a boot would start now and why not, who holds which device (held: holder, group, priority, state held / parked / kept) and who waits for room, in the order they get it (waiting). Per device (phone): its caps, mem_max (MemoryMax, e.g. 6G), cpu_quota (CPUQuota, e.g. 400% = four cores), cpu_weight, io_max (disk bytes/s, e.g. 40M), io_iops; empty = the host-wide default. Pass any of them to change it (applies at the device's next start: sim_restart); \"\" resets it to the default.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "mem_max": {"type": "string"}, "cpu_quota": {"type": "string"}, "cpu_weight": {"type": "string"}, "io_max": {"type": "string"}, "io_iops": {"type": "string"}}}},
        {"name": "sim_fold", "description": "Fold or unfold a two-screen device (iPhone Duo): open=true opens it flat (the large inner screen takes over), open=false closes it (the outer screen); or angle in degrees (0 closed .. 180 flat; SpringBoard swaps screens at 85); or pose, a preset as in Xcode's DeviceHub: closed, half-portrait (90 degrees, portrait), half-landscape (90 degrees, landscape), open. The hinge moves over ms (default 600) as a hand would.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "open": {"type": "boolean"}, "angle": {"type": "number"}, "pose": {"type": "string", "enum": ["closed", "half-portrait", "half-landscape", "open"]}, "ms": {"type": "integer"}}}},
        {"name": "sim_button", "description": "Press a hardware button as Apple's simulator does (DeviceHub's Home, Lock, Side Button, Volume, Siri, Action Button, Apple Pay; an Apple TV's Siri Remote: select, menu (back), tv, playpause, siri). Per platform: on a watch home is the Digital Crown's press and side its side button. ms: how long it is held (default 100; e.g. 2500 on lock = Siri on an iPhone).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "name": {"type": "string", "enum": ["home", "lock", "side", "volup", "voldown", "siri", "action", "wallet", "playpause", "tv", "select", "menu", "back", "mute"]}, "ms": {"type": "integer"}}, "required": ["name"]}},
        {"name": "sim_crown", "description": "Turn the Digital Crown (Apple Watch, Vision Pro): delta per step (positive = down / towards the bottom; ~120 scrolls a watch list one row), steps (default 8, 30 ms apart).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "delta": {"type": "number"}, "steps": {"type": "integer"}}, "required": ["delta"]}},
        {"name": "sim_shake", "description": "Device > Shake: the app in front gets a shake motion event (e.g. Undo Typing).", "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        {"name": "sim_orientation", "description": "The device orientation (iPhone, iPad), as Rotate Left / Right or devicectl device orientation: set one (portrait, portraitUpsideDown, landscapeLeft, landscapeRight, faceUp, faceDown) or rotate left / right; with neither, just reports it. The screen image stays in the panel's own orientation (as Apple's framebuffer): landscape content is drawn sideways.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "set": {"type": "string", "enum": ["portrait", "portraitUpsideDown", "landscapeLeft", "landscapeRight", "faceUp", "faceDown"]}, "rotate": {"type": "string", "enum": ["left", "right"]}}}},
        {"name": "sim_biometric", "description": "Face ID / Touch ID / Optic ID as Apple's simulator: enroll or unenroll (Features > Face ID > Enrolled), then match / nomatch to answer an authentication the app asked for (LAContext.evaluatePolicy). kind: face, touch or optic (default: the device's).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "action": {"type": "string", "enum": ["enroll", "unenroll", "match", "nomatch"]}, "kind": {"type": "string", "enum": ["face", "touch", "optic"]}}, "required": ["action"]}},
        {"name": "sim_gamepad", "description": "The simulated game controller (\"Gamepad\", an extended gamepad; iPhone, iPad, Apple TV, Vision Pro; GCController.controllers() lists it): press a button (or hold it down / let it up), or set a thumbstick (stick left|right, x, y in -1..1, y up).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "button": {"type": "string", "enum": ["up", "down", "left", "right", "a", "b", "x", "y", "l1", "r1", "l2", "r2"]}, "action": {"type": "string", "enum": ["press", "down", "up"]}, "stick": {"type": "string", "enum": ["left", "right"]}, "x": {"type": "number"}, "y": {"type": "number"}}}},
        {"name": "sim_pointer", "description": "An iPad's mouse, as Apple's simulator's pointer capture (the iPad gets a mouse at the first call and draws its pointer; remove takes it away), or a Vision Pro's pointer: move by dx, dy points (the iPad speeds large moves up), at: put it at x, y (0..1 of the screen as shown, exact), click, button down / up, scroll by dx, dy (positive dy: down the page).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "action": {"type": "string", "enum": ["move", "at", "click", "down", "up", "scroll", "remove"]}, "dx": {"type": "number"}, "dy": {"type": "number"}, "x": {"type": "number"}, "y": {"type": "number"}}, "required": ["action"]}},
        {"name": "sim_system", "description": "Apple simulator controls without a button of their own: app_switcher (iPhone / iPad: the home button pressed twice), standby_show / standby_hide (iPhone StandBy; SpringBoard shows it when the device is locked and in landscape: sim_orientation, sim_button lock then home), double_tap / wrist_flick (Apple Watch hand gestures: the Smart Stack opens / closes on the watch face), trackpad_on / trackpad_off (an iPad's trackpad device, as Apple's Simulate Trackpad; its gestures are not simulated).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "action": {"type": "string", "enum": ["app_switcher", "standby_show", "standby_hide", "double_tap", "wrist_flick", "trackpad_on", "trackpad_off"]}}, "required": ["action"]}},
        {"name": "sim_memory_warning", "description": "Simulate Memory Warning: every process gets the memory-pressure event (apps: didReceiveMemoryWarning).", "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        {"name": "sim_stop", "description": "Stop a device (only that device).", "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        {"name": "sim_restart", "description": "Restart a device (stop, then start with its current features and the pre-translated code). Returns at once; poll phones_list.",
         "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        {"name": "app_install", "description": "Install an iOS Simulator app (.app bundle built for arm64 iphonesimulator) on a running device, as simctl install: installd installs it and the home screen shows its icon. Returns the bundle id.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "path": {"type": "string", "description": "the .app directory on this machine"}}, "required": ["path"]}},
        {"name": "app_uninstall", "description": "Uninstall an app from a running device (simctl uninstall).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "bundle_id": {"type": "string"}}, "required": ["bundle_id"]}},
        {"name": "app_launch", "description": "Open an app on a running device by bundle id (simctl launch); args are passed to the app, env sets environment variables in its process (simctl's SIMCTL_CHILD_NAME, x86sim launch --env). Returns the pid; an error when no process started or it died within 3 s, with how it ended (exit code, signal).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "bundle_id": {"type": "string"}, "args": {"type": "array", "items": {"type": "string"}}, "env": {"type": "object", "additionalProperties": {"type": "string"}, "description": "environment variables for the app, e.g. {\"API_URL\": \"http://localhost:8080\"}"}, "after": after}, "required": ["bundle_id"]}},
        {"name": "app_list", "description": "Installed apps on a running device (simctl listapps).", "inputSchema": {"type": "object", "properties": {"phone": phone}}},
        // agents: the screen as text and actions on its elements (x86sim_core::ax, host/simax)
        {"name": "snapshot", "description": "The device's screen as text: the accessibility elements of the app(s) in front, SpringBoard (alerts, home screen icons, status bar, Control Center) and web pages (DOM: links, buttons, fields, headings, text). One line per element: @ref role \"label\" value= id= [states] (center x,y in points). Refs stay the same for the same element across snapshots, so act on them (tap ref=@e3). diff=true: only what changed since the last snapshot. all=true: also elements scrolled out of view. json=true: full records (frames, app, layer, window); compact=true: the same, smaller (the most common app / pid / window / layer once at the top, kept only on elements with another one; no oid / key / more; frames in whole points). Text drawn as pixels (Metal / OpenGL / SpriteKit / SceneKit views, games, a web page's canvas) is read by OCR when such a view covers a quarter of the screen and has no elements: role text, tagged [ocr] (json: ocr: true); tap / wait_for find it by its text. ocr=true reads the whole screen and adds any text no element says (images with text, custom-drawn controls). no_ocr=true disables OCR completely for this snapshot.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "diff": {"type": "boolean"}, "all": {"type": "boolean"}, "json": {"type": "boolean"}, "compact": {"type": "boolean"}, "ocr": {"type": "boolean"}, "no_ocr": {"type": "boolean"}}}},
        {"name": "tap", "description": "Tap an element and answer with the screen after it settled. target: a ref from the snapshot (@e3), id:<accessibility identifier>, or label text (exact, then prefix, then substring; alerts over the app win); or x and y in points. An element scrolled out of view is scrolled in first. hold_ms >= 500 is a long press.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "x": {"type": "number"}, "y": {"type": "number"}, "hold_ms": {"type": "integer"}, "after": after}}},
        {"name": "long_press", "description": "Touch and hold an element (target as tap) or a point, ms (default 800): context menus, icon editing.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "x": {"type": "number"}, "y": {"type": "number"}, "ms": {"type": "integer"}, "after": after}}},
        {"name": "type", "description": "Type text into the focused field (or pass target: it is tapped, then the text waits up to 2 s for that field to have the focus; it is an error when the focus is elsewhere), as the software keyboard does: any characters. The answer names the field that got the text and its value now. clear: empty the field first; submit: press the Return key after. A newline in text is a Return key press too (it submits a single-line field or web form, and is a new line in a multi-line text view). keys=true: hardware key presses instead (US layout; for games / key handlers).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "text": {"type": "string"}, "target": {"type": "string"}, "clear": {"type": "boolean"}, "submit": {"type": "boolean"}, "keys": {"type": "boolean"}, "after": after}, "required": ["text"]}},
        {"name": "key", "description": "Press a key on the hardware keyboard: return, tab, escape, delete, space, up, down, left, right, home, end, pageup, pagedown, a character, or a combination such as cmd+a, shift+tab.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "key": {"type": "string"}, "after": after}, "required": ["key"]}},
        {"name": "scroll", "description": "Scroll content precisely (no fling): direction is where you want to see more (down = content below comes up), amount in screens (default 0.5), optionally inside an element (target).",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "direction": {"type": "string", "enum": ["up", "down", "left", "right"]}, "amount": {"type": "number"}, "target": {"type": "string"}, "after": after}, "required": ["direction"]}},
        {"name": "scroll_to", "description": "Scroll until an element (target as tap) is on screen: an element the app already has is scrolled into view directly, else the content is scrolled in direction (default down) until it shows or stops moving.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "direction": {"type": "string", "enum": ["up", "down", "left", "right"]}, "max_steps": {"type": "integer"}, "after": after}, "required": ["target"]}},
        {"name": "swipe", "description": "A quick swipe (with momentum): direction up/down/left/right from the middle of the screen, or a system gesture: home (up from the bottom edge), notifications, controlcenter, back (from the left edge); or from x1,y1 to x2,y2 in points over ms.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "direction": {"type": "string", "enum": ["up", "down", "left", "right", "home", "notifications", "controlcenter", "back"]}, "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"}, "ms": {"type": "integer"}, "after": after}}},
        {"name": "pinch", "description": "A two-finger pinch (zoom a map, photo or web page): fingers on a line through the center (target as tap, or x and y in points; default the screen's middle), half their distance going from radius (default 60) to to_radius (larger zooms in, smaller zooms out; default radius*2.5) over ms (default 500). rotate: degrees the fingers turn (clockwise; a two-finger rotation, e.g. a map's heading; with to_radius = radius it only turns). iPhone and iPad.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "x": {"type": "number"}, "y": {"type": "number"}, "radius": {"type": "number"}, "to_radius": {"type": "number"}, "rotate": {"type": "number"}, "ms": {"type": "integer"}, "after": after}}},
        {"name": "wait_for", "description": "Wait until an element (target as tap: text matched exactly, then by prefix, then as a part of the label; @ref, id:...) is on screen, or with gone=true until it is not; timeout seconds (default 20). Wakes on every new frame (no fixed polling). Answers with the screen.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "gone": {"type": "boolean"}, "timeout": {"type": "number"}}}},
        {"name": "press", "description": "Press a hardware button (home, lock, side, volup, voldown, siri, action, ...; as sim_button) and answer with the screen after it.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "button": {"type": "string"}, "ms": {"type": "integer"}, "after": after}, "required": ["button"]}},
        {"name": "sim_keyboard", "description": "Apple Simulator's I/O > Keyboard. software: on / off / toggle the on-screen keyboard while a hardware keyboard is connected (Toggle Software Keyboard, Cmd-K; it shows while a text field is focused). hardware: connect / disconnect / toggle the simulated hardware keyboard (Connect Hardware Keyboard, Shift-Cmd-K; disconnected, the software keyboard shows on every focus as on a device; kept across boots, also for a device that is off). status: both states. Typing (type, key) works either way; snapshot lists the keyboard's keys (role key) while it is up. Answers with the screen.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "keyboard": {"type": "string", "enum": ["software", "hardware", "status"]}, "action": {"type": "string", "enum": ["on", "off", "toggle", "connect", "disconnect"]}, "after": after}, "required": ["keyboard"]}},
        {"name": "screenshot", "description": "The screen as an image (PNG or JPEG), upright. Default scale: one pixel per point, so positions match the snapshot's coordinates; scale=1 for full device pixels, 2 for half, etc. (a divisor). format: \"png\" (default) or \"jpeg\" (smaller token payload); quality: JPEG quality 1..=100 (default 75). marks=true: every element of a fresh snapshot outlined with its @ref beside it (marks=actionable: only controls, links, fields, icons and [ocr] text), the snapshot's text alongside, for working from the image; ocr=true marks the whole screen's text read from pixels too. target=@e3 (or id:..., or text): only that element, cropped with a margin. path: also write the image to a file.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "scale": {"type": "integer"}, "format": {"type": "string", "enum": ["png", "jpeg"]}, "quality": {"type": "integer", "minimum": 1, "maximum": 100}, "marks": {"type": ["boolean", "string"], "description": "true | actionable"}, "target": {"type": "string"}, "ocr": {"type": "boolean"}, "path": {"type": "string", "description": "also save the image to this file on this machine (the answer names it)"}}}},
        {"name": "open_url", "description": "Open a URL (web page in Safari, deep link, prefs:/settings link) as simctl openurl, and answer with the screen.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "url": {"type": "string"}, "after": after}, "required": ["url"]}},
        {"name": "app_terminate", "description": "Stop a running app by bundle id (simctl terminate) and answer with the screen.",
         "inputSchema": {"type": "object", "properties": {"phone": phone, "bundle_id": {"type": "string"}, "after": after}, "required": ["bundle_id"]}},
        {"name": "aot_status", "description": "Pre-translated code of a device's iOS version: parts up to date / stale (with reasons) / missing, the translator's codegen version, and the image's size with the room it leaves each process for its own code (room_low: under 256 MB).",
         "inputSchema": {"type": "object", "properties": {"phone": phone}}}
    ]);
    if let Value::Array(v) = &mut t {
        v.extend(x86sim_core::share::mcp_tools());
        v.extend(mcp_simctl::tools(&phone));
        v.extend(mcp_xctest::tools(&phone));
        v.extend(mcp_axinspect::tools(&phone));
        v.extend(mcp_web::tools(&phone));
        v.extend(mcp_debug::tools(&phone));
        v.extend(mcp_profile::tools(&phone));
        v.extend(mcp_services::tools(&phone));
        v.extend(mcp_net::tools(&phone));
        v.extend(mcp_testkit::tools(&phone));
        v.iter_mut().for_each(mcp_actions::extend_wait_for);
        v.extend(mcp_actions::tools(&phone));
        v.iter_mut().for_each(mcp_devices::extend_terminate);
        v.extend(mcp_devices::tools(&phone));
        v.extend(mcp_gpu::tools(&phone));
        v.extend(mcp_translator::tools(&phone));
        v.extend(mcp_capture::tools(&phone));
        v.extend(mcp_documents::tools(&phone));
        v.extend(mcp_hostcheck::tools());
        v.iter_mut().for_each(mcp_targets::extend_role);
    }
    t
}

/// Every tool as tools/list gives it (made once)
fn all_tools() -> &'static Value {
    static T: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = tools();
        if let Value::Array(v) = &mut t {
            v.extend(x86sim_core::dev::mcp_tools());
        }
        pool_mcp::extend(t)
    })
}

/// An argument the tool does not have is an error naming the ones it has: ignored, a misspelt or guessed argument
/// ("path" on screenshot, "timeout_s" on wait_for) made a call that looked done but did something else. `phone` and
/// its alias `device` are taken by every tool (a client may send them to all). A batch's steps are checked too.
fn unknown_args(name: &str, args: &Value) -> Option<String> {
    let tools = all_tools();
    let check = |name: &str, args: &Value, at: &str| -> Option<String> {
        let t = tools.as_array()?.iter().find(|t| t["name"] == name)?;
        let props = t["inputSchema"]["properties"].as_object()?;
        let bad: Vec<&String> = args.as_object()?.keys().filter(|k| !props.contains_key(*k) && !matches!(k.as_str(), "phone" | "device") && !(!at.is_empty() && k.as_str() == "tool")).collect();
        if bad.is_empty() {
            // a required argument left out (or null) is an error before the tool runs: without it the tool would act
            // on an empty default. An empty string is a value ("type text='' submit=true" presses Return only).
            let missing: Vec<&str> = t["inputSchema"]["required"].as_array().into_iter().flatten().filter_map(|r| r.as_str())
                .filter(|r| args[*r].is_null() && !(*r == "phone" && !args["device"].is_null())).collect();
            return (!missing.is_empty()).then(|| format!("{name}{at}: {} required", missing.iter().map(|k| format!("{k:?}")).collect::<Vec<_>>().join(", ")));
        }
        let mut have: Vec<&String> = props.keys().collect();
        have.sort();
        Some(format!("{name}{at}: no argument {} ({name} takes: {})", bad.iter().map(|k| format!("{k:?}")).collect::<Vec<_>>().join(", "), have.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")))
    };
    if let Some(e) = check(name, args, "") {
        return Some(e);
    }
    if name == "batch" {
        for (i, st) in args["steps"].as_array().into_iter().flatten().enumerate() {
            if let Some(e) = st["tool"].as_str().and_then(|tn| check(tn, st, &format!(" (batch step {})", i + 1))) {
                return Some(e);
            }
        }
    }
    None
}

/// The phone a call is about: phone / device argument, else the only running phone, else the configured one.
fn phone_of(a: &Value, cfg: &aot::Config) -> anyhow::Result<instance::Instance> {
    let key = a["phone"].as_str().or(a["device"].as_str());
    if let Some(k) = key {
        return instance::find(k).ok_or_else(|| {
            let names = instance::list().iter().map(|i| i.name.clone()).collect::<Vec<_>>().join(", ");
            if names.is_empty() {
                // a copy of x86sim mcp outside the checkout (a worktree's build) finds no var/ of devices
                anyhow::anyhow!("no device {k:?}: no devices at all under {} (set X86SIM_ROOT to the x86Sim checkout)", aot::repo_root().join("var").display())
            } else {
                anyhow::anyhow!("no device {k:?} (devices: {names})")
            }
        });
    }
    let running: Vec<_> = instance::summaries_unprobed(0).into_iter().filter(|s| s.state != "off").collect();
    if running.len() == 1 {
        return instance::find(&running[0].id).ok_or_else(|| anyhow::anyhow!("device vanished"));
    }
    let d = cfg.device.clone().ok_or_else(|| anyhow::anyhow!("say which device (phone: name)"))?;
    Ok(instance::load(&d))
}

/// What a tool answers: JSON (shown as text too), text for an agent to read (with optional structured content), or an
/// image (`(base64, caption, mime_type)`)
enum Answer {
    Json(Value),
    Text(String, Option<Value>),
    Image(String, String, &'static str),
    /// MCP content parts as they are (batch)
    Parts(Vec<Value>),
}

/// An answer as MCP content parts (batch's steps)
fn parts_of(a: Answer, compact: bool) -> Vec<Value> {
    match a {
        Answer::Json(v) => vec![json!({"type": "text", "text": mcp_profiles::format_json(&v, compact)})],
        Answer::Text(t, _) => vec![json!({"type": "text", "text": t})],
        Answer::Image(b64, caption, mime) => vec![json!({"type": "image", "data": b64, "mimeType": mime}), json!({"type": "text", "text": caption})],
        Answer::Parts(p) => p,
    }
}

fn ax_answer(o: ax::Outcome) -> Answer {
    Answer::Text(o.text(), None)
}

/// app_launch's env: an object of strings (a number or bool is taken as its text)
fn launch_env(v: &Value) -> anyhow::Result<Vec<(String, String)>> {
    let Some(m) = v.as_object() else {
        anyhow::ensure!(v.is_null(), "env: an object of NAME: value strings");
        return Ok(vec![]);
    };
    m.iter()
        .map(|(k, x)| {
            anyhow::ensure!(!k.is_empty() && !k.contains('='), "env name {k:?}: not empty, no '='");
            let val = match x {
                Value::String(s) => s.clone(),
                Value::Number(_) | Value::Bool(_) => x.to_string(),
                _ => anyhow::bail!("env {k}: a string value"),
            };
            Ok((k.clone(), val))
        })
        .collect()
}

fn call(name: &str, a: &Value, compact: bool) -> anyhow::Result<Answer> {
    // tests/mcp/panic.sh: a tool that panics, to prove the server survives one (only with this variable set)
    if name == "__test_panic" && std::env::var_os("X86SIM_MCP_TEST_PANIC").is_some() {
        panic!("test panic");
    }
    // Windows host path proxy (C:\..., \\?\..., \\wsl$\...) preserving SEC-9 traversal/ADS/SMB checks
    let mut proxied = a.clone();
    x86sim_core::mcp_path::proxy_tool_args(name, &mut proxied)?;
    // role=icon target=Siri: the target icon:Siri
    let folded = mcp_targets::apply_role(&proxied)?;
    let a = folded.as_ref().unwrap_or(&proxied);
    // a device this session holds: its use renews the lease and takes it back when parked (mcp_hold)
    if mcp_hold::holds_any() && !matches!(name, "phone_take" | "phone_release" | "phone_park" | "sim_start" | "sim_stop" | "sim_delete") && has_phone(name) {
        let cfg = aot::Paths::new(&aot::Paths::default_jc()).load_config();
        if let Ok(i) = phone_of(a, &cfg) {
            mcp_hold::used(&i.dir, &i.name)?;
        }
    }
    // tools that need the device running: on one that is off they waited for simctl / launchd answers (app_launch
    // 2 min, app_list and app_state 70 s each) before failing; say it is off at once instead
    if NEEDS_RUNNING.contains(&name) {
        let cfg = aot::Paths::new(&aot::Paths::default_jc()).load_config();
        if let Some(off) = phone_of(a, &cfg).ok().and_then(|i| ax::device_off(&i)) {
            anyhow::bail!("{name}: {off}");
        }
    }
    let r = call_json(name, a, compact);
    note_use(name, a);
    r
}

/// The tool takes a device
fn has_phone(name: &str) -> bool {
    all_tools().as_array().into_iter().flatten().any(|t| t["name"] == name && t["inputSchema"]["properties"].get("phone").is_some())
}

/// Issue #60: jetsam (x86sim ctl jetsam) spares the app that was in front when the device was last used: host/indigohid marks
/// it (<device>/data/tmp/x86sim-input's mtime) for touches, keys and buttons. These tools drive the app in front
/// without simhid (in-app accessibility actions, simctl launches / URLs, page scripts, LLDB), so they mark it too.
fn note_use(name: &str, a: &Value) {
    if !matches!(name, "set_value" | "ax_action" | "open_url" | "app_launch" | "web_eval" | "debug_start" | "debug_command") {
        return;
    }
    let cfg = aot::Paths::new(&aot::Paths::default_jc()).load_config();
    if let Ok(inst) = phone_of(a, &cfg) {
        let tmp = inst.dir.join("data/tmp");
        if tmp.is_dir() {
            let _ = std::fs::write(tmp.join("x86sim-input"), "1\n");
        }
    }
}

const NEEDS_RUNNING: &[&str] = &["app_launch", "app_list", "app_state", "app_terminate", "app_install", "app_uninstall", "open_url"];

fn call_json(name: &str, a: &Value, compact: bool) -> anyhow::Result<Answer> {
    if name.starts_with("dev_") {
        return x86sim_core::dev::mcp_call(name, a).map(Answer::Json);
    }
    if let Some(r) = pool_mcp::call(name, a).or_else(|| x86sim_core::share::mcp_call(name, a)) {
        return r.map(Answer::Json);
    }
    let after = ax::After::parse(a["after"].as_str());
    let cfg = aot::Paths::new(&aot::Paths::default_jc()).load_config();
    let phone = || phone_of(a, &cfg);
    // ---- simctl parity ----
    if let Some(r) = mcp_simctl::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_xctest::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_axinspect::call(name, a, &phone) {
        return r.map(|(t, v)| Answer::Text(t, v));
    }
    if let Some(r) = mcp_web::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_debug::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_profile::call(name, a, &phone) {
        return r.map(|(t, v)| Answer::Text(t, v));
    }
    if let Some(r) = mcp_services::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_net::call(name, a, &phone) {
        return r.map(|(t, v)| Answer::Text(t, v));
    }
    if let Some(r) = mcp_testkit::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_devices::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_gpu::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_capture::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_translator::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_documents::call(name, a, &phone) {
        return r.map(Answer::Json);
    }
    if let Some(r) = mcp_hostcheck::call(name, a) {
        return r.map(Answer::Json);
    }
    if name == "batch" {
        return mcp_actions::batch(a, &|n, args| call(n, args, compact).map(|ans| parts_of(ans, compact)), &phone).map(Answer::Parts);
    }
    if let Some(r) = mcp_actions::call(name, a, &phone) {
        return r.map(|t| Answer::Text(t, None));
    }
    if matches!(name, "phones_list" | "sim_status") {
        return Ok(Answer::Json(x86sim_core::json::value(&instance::Phones::now())?));
    }
    if name == "sim_devices" {
        return Ok(Answer::Json(json!({"devices": instance::list().into_iter().map(|i| json!({"name": i.name, "id": i.id, "label": format!("{} · {}", i.model, i.name), "path": i.dir, "os": i.ios, "installed": i.runtime_present, "unavailable": i.unavailable})).collect::<Vec<_>>(),
                         "models": sim::models().into_iter().map(|m| m.0).collect::<Vec<_>>(),
                         "runtimes": sim::runtimes().into_iter().map(|r| r.0).collect::<Vec<_>>()})));
    }
    if name == "sim_add_device" {
        let want = a["ios"].as_str().unwrap_or("27.2");
        // Models 2: a runtime limited to some models (iOS 27.2 24B91016s: iPhone Duo only) is taken for those models
        // first and never for others
        let model = a["model"].as_str().unwrap_or("");
        let model_id = sim::models().into_iter().find(|m| m.0 == model || m.1 == model).map(|m| m.1).unwrap_or_default();
        // Platforms 1: only runtimes of the model's platform (an Apple TV takes tvOS, an Apple Watch watchOS)
        let pname = sim::platform_name(sim::model_platform(&model_id));
        let cands: Vec<_> = sim::runtimes()
            .into_iter()
            .filter(|r| r.0.starts_with(&format!("{pname} ")))
            .filter(|r| r.0.starts_with(&format!("{pname} {want} ")) || r.0.contains(want))
            .filter(|r| sim::runtime_allows(&r.1, &model_id))
            .collect();
        let rt = cands
            .iter()
            .find(|r| !sim::runtime_restricted_to(&r.1).is_empty())
            .or(cands.first())
            .map(|r| r.1.clone())
            .ok_or_else(|| {
                // the build that takes it (issue #64: the iPhone Duo's own, beside 24B8117), from Apple's cached list
                let fetch = x86sim_core::host::build_for_model(sim::model_platform(&model_id), &model_id, &x86sim_core::host::runtimes(), &x86sim_core::host::catalogue(false))
                    .map(|(v, b)| format!("; download {pname} {v} ({b}) for it: x86sim runtime fetch {b}"))
                    .unwrap_or_default();
                match sim::runtimes().into_iter().find(|r| r.0.contains(want) && sim::runtime_unsupported(&r.1).contains(&model_id)) {
                    Some(r) if fetch.is_empty() => anyhow::anyhow!("{} does not support {model} (Apple's simulator refuses it too); leave out ios for the build that does", r.0),
                    Some(r) => anyhow::anyhow!("{} does not support {model} (Apple's simulator refuses it too){fetch}", r.0),
                    None => anyhow::anyhow!("no {pname} {want} installed for {model} (see sim_devices runtimes){fetch}"),
                }
            })?;
        return Ok(Answer::Json(json!({"device": sim::create_device(a["model"].as_str().unwrap_or(""), a["name"].as_str().unwrap_or(""), &rt)?})));
    }
    let inst = phone_of(a, &cfg)?;
    let device = inst.dir.clone();
    Ok(Answer::Json(match name {
        "features_list" => x86sim_core::json::value(&features::Features::of(&inst))?,
        "feature_get" => {
            let id = a["id"].as_str().unwrap_or("");
            json!({"id": id, "enabled": features::load(&device).enabled(id)})
        }
        "feature_set" => {
            let id = a["id"].as_str().unwrap_or("");
            let on = a["enabled"].as_bool().ok_or_else(|| anyhow::anyhow!("enabled: boolean required"))?;
            features::set(&device, id, on)?;
            json!({"phone": inst.name, "id": id, "enabled": on, "note": "applies at the next boot (sim_restart)"})
        }
        "features_preset" => {
            let n = a["name"].as_str().unwrap_or("");
            features::apply_preset(&device, n)?;
            json!({"phone": inst.name, "preset": n, "features": features::list(&device), "note": "applies at the next boot (sim_restart)"})
        }
        "app_install" => json!({"phone": inst.name, "installed": apps::install(&inst, &x86sim_core::devapp::fetch(a["path"].as_str().unwrap_or(""))?)?}),
        "app_uninstall" => json!({"phone": inst.name, "answer": apps::uninstall(&inst, a["bundle_id"].as_str().unwrap_or(""))?}),
        "app_launch" => {
            let args: Vec<String> = a["args"].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let env = launch_env(&a["env"])?;
            return Ok(ax_answer(ax::launch_env(&inst, a["bundle_id"].as_str().unwrap_or(""), &args, &env, after)?));
        }
        "app_list" => json!({"phone": inst.name, "answer": apps::list(&inst)?}),
        "sim_restart" => json!({"phone": inst.name, "restarting": true, "pid": sim::restart(&device)?}),
        "sim_start" => {
            let who = mcp_hold::who(a)?;
            let off = ax::device_off(&inst).is_some();
            let pid = sim::start_as(&device, a["wait_s"].as_u64().unwrap_or(0).min(3600), &who)?;
            if off {
                mcp_hold::started(&device, who)?;
            }
            json!({"phone": inst.name, "starting": true, "pid": pid})
        }
        "phone_park" => {
            let on = a["park"].as_bool().unwrap_or(true);
            let h = mcp_hold::park(&device, on)?;
            json!({"phone": inst.name, "state": h.state(x86sim_core::limits::now()), "waiting": x86sim_core::queue::waiting_for_room(std::process::id() as i64)})
        }
        "sim_limits" => {
            let mut s = instance::load_settings(&device);
            let mut changed = vec![];
            for (k, f) in [("mem_max", &mut s.mem_max), ("cpu_quota", &mut s.cpu_quota), ("cpu_weight", &mut s.cpu_weight), ("io_max", &mut s.io_max), ("io_iops", &mut s.io_iops)] {
                if let Some(v) = a[k].as_str() {
                    let v = v.trim();
                    anyhow::ensure!(x86sim_core::limits::valid_value(v), "{k}: {v:?} is not a size, number or percentage");
                    *f = v.to_string();
                    changed.push(k);
                }
            }
            if !changed.is_empty() {
                instance::save_settings(&device, &s)?;
            }
            json!({"phone": inst.name,
                   "device": {"mem_max": s.mem_max, "cpu_quota": s.cpu_quota, "cpu_weight": s.cpu_weight, "io_max": s.io_max, "io_iops": s.io_iops},
                   "changed": changed, "note": if changed.is_empty() { "" } else { "applies at the next start (sim_restart)" },
                   "host": x86sim_core::limits::status()?})
        }
        "sim_fold" => {
            anyhow::ensure!(inst.inner.is_some(), "{} has one screen", inst.name);
            let pose = match a["pose"].as_str() {
                Some(k) => Some(x86sim_core::hid::HINGE_POSES.iter().find(|p| p.key == k).ok_or_else(|| anyhow::anyhow!("unknown pose {k}: closed, half-portrait, half-landscape, open"))?),
                None => None,
            };
            let deg = pose.map(|p| p.angle).or(a["angle"].as_f64()).unwrap_or(if a["open"].as_bool().unwrap_or(true) { 180.0 } else { 0.0 }).clamp(0.0, 180.0);
            let ms = a["ms"].as_u64().unwrap_or(600) as u32;
            let mut hid = x86sim_core::hid::Hid::new(&inst.sock);
            if let Some(o) = pose.and_then(|p| p.orientation) {
                hid.orientation(o);
            }
            hid.hinge(deg, ms);
            std::thread::sleep(std::time::Duration::from_millis(ms as u64 + 300));
            json!({"phone": inst.name, "hinge": inst.hinge(), "state": inst.hinge().map(x86sim_core::hid::hinge_state), "orientation": inst.orientation(), "screen": if inst.inner_active() { "inner" } else { "outer" }})
        }
        // Inputs 2: the inputs Apple's simulator offers besides touches and keys (host/indigohid)
        "sim_button" => {
            let n = a["name"].as_str().unwrap_or("");
            anyhow::ensure!(!n.is_empty(), "name required");
            x86sim_core::hid::Hid::new(&inst.sock).press_for(n, a["ms"].as_u64().unwrap_or(100));
            json!({"phone": inst.name, "pressed": n})
        }
        "sim_crown" => {
            let d = a["delta"].as_f64().unwrap_or(0.0) as f32;
            let mut h = x86sim_core::hid::Hid::new(&inst.sock);
            for _ in 0..a["steps"].as_u64().unwrap_or(8) {
                h.crown(d);
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            json!({"phone": inst.name, "crown": d})
        }
        "sim_shake" => {
            x86sim_core::hid::Hid::new(&inst.sock).shake();
            json!({"phone": inst.name, "shaken": true})
        }
        "sim_orientation" => {
            let before = std::fs::metadata(inst.dir.join("data/orientation")).and_then(|m| m.modified()).ok();
            let mut h = x86sim_core::hid::Hid::new(&inst.sock);
            match (a["set"].as_str(), a["rotate"].as_str()) {
                (Some(o), _) => h.orientation(o),
                (None, Some(r)) => h.rotate(r == "left"),
                _ => h.orientation(""),
            }
            // simhid writes the orientation it ends up in
            for _ in 0..40 {
                std::thread::sleep(std::time::Duration::from_millis(50));
                if std::fs::metadata(inst.dir.join("data/orientation")).and_then(|m| m.modified()).ok() != before {
                    break;
                }
            }
            json!({"phone": inst.name, "orientation": inst.orientation()})
        }
        "sim_biometric" => {
            let act = a["action"].as_str().unwrap_or("");
            anyhow::ensure!(matches!(act, "enroll" | "unenroll" | "match" | "nomatch"), "action: enroll, unenroll, match or nomatch");
            x86sim_core::hid::Hid::new(&inst.sock).biometric(act, a["kind"].as_str().unwrap_or(""));
            json!({"phone": inst.name, "biometric": act})
        }
        "sim_gamepad" => {
            let mut h = x86sim_core::hid::Hid::new(&inst.sock);
            if let Some(st) = a["stick"].as_str() {
                h.gamepad_stick(st == "right", a["x"].as_f64().unwrap_or(0.0) as f32, a["y"].as_f64().unwrap_or(0.0) as f32);
            } else {
                let b = a["button"].as_str().ok_or_else(|| anyhow::anyhow!("button or stick required"))?;
                h.gamepad(b, a["action"].as_str().unwrap_or("press"));
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            json!({"phone": inst.name, "gamepad": a})
        }
        "sim_pointer" => {
            let (dx, dy) = (a["dx"].as_f64().unwrap_or(0.0), a["dy"].as_f64().unwrap_or(0.0));
            let line = match a["action"].as_str().unwrap_or("") {
                "move" => format!("pointer move {dx:.2} {dy:.2}"),
                "at" => format!("pointer at {:.5} {:.5}", a["x"].as_f64().unwrap_or(0.5), a["y"].as_f64().unwrap_or(0.5)),
                "scroll" => format!("pointer scroll {dx:.2} {dy:.2}"),
                "click" => "pointer click".into(),
                "down" => "pointer button down".into(),
                "up" => "pointer button up".into(),
                "remove" => "pointer remove".into(),
                o => anyhow::bail!("action {o:?}: move, at, click, down, up, scroll or remove"),
            };
            x86sim_core::hid::Hid::new(&inst.sock).send(&line);
            std::thread::sleep(std::time::Duration::from_millis(100));
            json!({"phone": inst.name, "pointer": line})
        }
        "sim_system" => {
            let line = match a["action"].as_str().unwrap_or("") {
                "app_switcher" => "appswitcher",
                "standby_show" => "standby show",
                "standby_hide" => "standby hide",
                "double_tap" => "gesture doubletap",
                "wrist_flick" => "gesture wristflick",
                "trackpad_on" => "trackpad on",
                "trackpad_off" => "trackpad off",
                o => anyhow::bail!("action {o:?}: app_switcher, standby_show, standby_hide, double_tap, wrist_flick, trackpad_on or trackpad_off"),
            };
            x86sim_core::hid::Hid::new(&inst.sock).send(line);
            std::thread::sleep(std::time::Duration::from_millis(300));
            // StandBy's backdrop comes from PosterBoard, which runs only with the "wallpaper" feature
            if line == "standby show" && !features::load(&device).enabled("wallpaper") {
                json!({"phone": inst.name, "done": line, "note": "the backdrop stays black: turn on feature wallpaper (PosterBoard) and sim_restart for the blurred widgets"})
            } else {
                json!({"phone": inst.name, "done": line})
            }
        }
        "sim_memory_warning" => {
            inst.memory_warning()?;
            json!({"phone": inst.name, "memory_warning": true})
        }
        "sim_stop" => {
            sim::stop(&device)?;
            mcp_hold::gave(&device);
            json!({"phone": inst.name, "stopped": true})
        }
        "snapshot" => {
            let diff = a["diff"].as_bool().unwrap_or(false);
            let prev = diff.then(|| ax::last(&inst)).flatten();
            let snap = ax::snapshot(
                &inst,
                ax::SnapOpts {
                    all: a["all"].as_bool().unwrap_or(false),
                    ocr: a["ocr"].as_bool().unwrap_or(false),
                    no_ocr: a["no_ocr"].as_bool().unwrap_or(false),
                    ..Default::default()
                },
            )?;
            let text = match (diff, prev) {
                (true, Some(p)) => snap.diff(&p),
                _ => snap.text(),
            };
            if a["compact"].as_bool().unwrap_or(false) {
                return Ok(Answer::Text(text, Some(snap.compact()?)));
            }
            if a["json"].as_bool().unwrap_or(false) {
                return Ok(Answer::Text(text, Some(serde_json::to_value(&snap)?)));
            }
            return Ok(Answer::Text(text, None));
        }
        "tap" | "long_press" => {
            let hold = if name == "long_press" { a["ms"].as_u64().unwrap_or(800) } else { a["hold_ms"].as_u64().unwrap_or(80) };
            let target = match (a["target"].as_str(), a["x"].as_f64(), a["y"].as_f64()) {
                (Some(t), _, _) => t.to_string(),
                (None, Some(x), Some(y)) => format!("{x} {y}"),
                _ => anyhow::bail!("target (a ref, id:..., or text) or x and y required"),
            };
            return Ok(ax_answer(ax::tap(&inst, &target, hold, after)?));
        }
        "type" => {
            // a target is tapped, then the text waits for it to have the focus (x86sim_core::axact)
            let o = x86sim_core::axact::type_into(&inst, a["target"].as_str(), a["text"].as_str().unwrap_or(""), a["clear"].as_bool().unwrap_or(false), a["submit"].as_bool().unwrap_or(false), a["keys"].as_bool().unwrap_or(false), after)?;
            return Ok(ax_answer(o));
        }
        "key" => return Ok(ax_answer(ax::key(&inst, a["key"].as_str().unwrap_or(""), after)?)),
        "scroll" => {
            let o = ax::scroll(&inst, a["direction"].as_str().unwrap_or("down"), a["amount"].as_f64().unwrap_or(0.5), a["target"].as_str(), after)?;
            return Ok(ax_answer(o));
        }
        "scroll_to" => {
            let o = ax::scroll_to(&inst, a["target"].as_str().unwrap_or(""), a["direction"].as_str().unwrap_or("down"), a["max_steps"].as_u64().unwrap_or(10) as u32, after)?;
            return Ok(ax_answer(o));
        }
        "swipe" => {
            let o = match (a["x1"].as_f64(), a["y1"].as_f64(), a["x2"].as_f64(), a["y2"].as_f64()) {
                (Some(x1), Some(y1), Some(x2), Some(y2)) => ax::swipe(&inst, (x1, y1), (x2, y2), a["ms"].as_u64().unwrap_or(250), after)?,
                _ => ax::swipe_dir(&inst, a["direction"].as_str().unwrap_or("up"), after)?,
            };
            return Ok(ax_answer(o));
        }
        "pinch" => {
            let r1 = a["radius"].as_f64().unwrap_or(60.0);
            let r2 = a["to_radius"].as_f64().unwrap_or(r1 * 2.5);
            let at = a["x"].as_f64().zip(a["y"].as_f64());
            let o = ax::pinch(&inst, a["target"].as_str(), at, (r1, r2), a["rotate"].as_f64().unwrap_or(0.0), a["ms"].as_u64().unwrap_or(500).min(10_000), after)?;
            return Ok(ax_answer(o));
        }
        "wait_for" => {
            let t = mcp_actions::bounded_wait_timeout(a["timeout"].as_f64())?;
            let target = a["target"].as_str().unwrap_or("");
            anyhow::ensure!(!target.is_empty(), "wait_for requires target, any_of, or network_idle_ms");
            return Ok(ax_answer(ax::wait_for(&inst, target, a["gone"].as_bool().unwrap_or(false), t)?));
        }
        "sim_keyboard" => return Ok(ax_answer(ax::keyboard(&inst, a["keyboard"].as_str().unwrap_or("status"), a["action"].as_str().unwrap_or("toggle"), after)?)),
        "press" => return Ok(ax_answer(ax::press(&inst, a["button"].as_str().unwrap_or("home"), a["ms"].as_u64().unwrap_or(100), after)?)),
        "open_url" => return Ok(ax_answer(ax::open_url(&inst, a["url"].as_str().unwrap_or(""), after)?)),
        "app_terminate" => return Ok(ax_answer(ax::terminate(&inst, a["bundle_id"].as_str().unwrap_or(""), after)?)),
        "screenshot" => {
            let div = a["scale"].as_u64().map(|s| s as u32).unwrap_or(inst.scale.round().max(1.0) as u32);
            let fmt = a["format"].as_str().unwrap_or("png");
            anyhow::ensure!(matches!(fmt, "png" | "jpeg"), "screenshot format must be \"png\" or \"jpeg\" (got {fmt:?})");
            let quality = a["quality"].as_u64().unwrap_or(75).clamp(1, 100) as u8;
            // a stable frame: what an action or setting just changed, not the frame before it
            ax::settle(&inst, std::time::Duration::from_millis(150), std::time::Duration::from_millis(1500));
            let marks = match &a["marks"] {
                Value::Bool(true) => Some(x86sim_core::marks::Marks::All),
                Value::String(s) => x86sim_core::marks::Marks::parse(s),
                _ => None,
            };
            // path: the image also goes to a file (a test driver keeps it without decoding the answer)
            let save = |png: &[u8], caption: String| -> anyhow::Result<Answer> {
                let (encoded, mime) = if fmt == "jpeg" {
                    (encode_png_to_jpeg(png, quality)?, "image/jpeg")
                } else {
                    (png.to_vec(), "image/png")
                };
                let Some(p) = a["path"].as_str().filter(|p| !p.is_empty()) else {
                    return Ok(Answer::Image(ax::base64(&encoded), caption, mime));
                };
                let p = std::path::absolute(p)?;
                if let Some(d) = p.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&p, &encoded).map_err(|e| anyhow::anyhow!("screenshot: writing {}: {e}", p.display()))?;
                Ok(Answer::Image(ax::base64(&encoded), format!("{caption}\nsaved to {}", p.display()), mime))
            };
            if let Some(t) = a["target"].as_str().filter(|t| !t.is_empty()) {
                let (png, w, h, e) = x86sim_core::marks::element_shot(&inst, t, div)?;
                return save(&png, format!("{} @{} {} {}, {w}x{h} px", inst.name, e.r, e.role, e.label.as_deref().unwrap_or("")));
            }
            if let Some(m) = marks {
                let (png, w, h, n, snap) = x86sim_core::marks::marked(&inst, m, div, a["ocr"].as_bool().unwrap_or(false))?;
                return save(&png, format!("{} screen, {w}x{h} px, {n} marks\n{}", inst.name, snap.text()));
            }
            let (png, w, h) = ax::screenshot(&inst, div)?;
            return save(&png, format!("{} screen, {w}x{h} px", inst.name));
        }
        "aot_status" => {
            // the phone's iOS version decides the image and its cache dir
            let rt = sim::device_runtime(&device);
            let p = aot::Paths::new(&sim::jc_for(&rt));
            let mut cfg = p.load_config();
            cfg.runtime_root = rt;
            cfg.device = Some(device.clone());
            let st = aot::plan(&p, &cfg)?.status(&p);
            let attention: Vec<_> = st.chunks.iter().filter(|c| c.state != "up-to-date").take(50).collect();
            json!({"phone": inst.name, "os": inst.ios, "image": st.image, "image_current": st.image_current, "total": st.total, "up_to_date": st.up_to_date,
                   "stale": st.stale, "missing": st.missing, "failed": st.failed, "codegen": format!("{:#x}", st.codegen), "codegen_source": st.codegen_source,
                   "image_mb": st.image_mb, "process_room_mb": st.process_room_mb, "room_low": st.room_low, "need_rebuild": attention})
        }
        _ => anyhow::bail!("unknown tool {name}"),
    }))
}

/// What every MCP client gets in initialize: how to use these tools well (shown to the model by most clients)
const INSTRUCTIONS: &str = "x86Sim runs iPhone, iPad, Apple TV, Apple Watch and Vision Pro simulators on Linux. Each tool that acts on a device takes `phone` (its name; default: the only running device). Start with phones_list. To get a device of your own when several agents share this machine, phone_take one from the pool (it is reset and given back when you phone_release it or your session ends) and pass its name as `phone`; a device you sim_start is yours the same way. The machine runs only so many devices at once: take one when you need it, not at the start of a task; when none is free, wait_s waits in a fair queue (sim_limits shows who holds and who waits) instead of failing; and when you will not need yours for a while (a build, a long read, waiting on another agent), phone_park it: it stays yours and as it is unless someone waits for room, and your next call takes it back. Read the screen with snapshot (every element with a ref: tap / type / scroll by ref, cheaper than screenshots); use screenshot to see pixels. batch runs a known flow in one call; wait_for / expect wait for a state instead of sleeping. app_install takes a simulator or device build (also an http(s) URL); app_logs gives the crash report and log of an app. Long calls report progress and can be cancelled. Tools marked read-only change nothing.";

/// MCP tool annotations: which tools only read, which destroy something, which ask the same twice to the same end
fn annotate(tools: &mut Value) {
    const READ_ONLY: &[&str] = &[
        "phones_list", "sim_status", "features_list", "feature_get", "sim_devices", "aot_status", "snapshot", "screenshot", "wait_for", "expect",
        "app_list", "app_state", "app_logs", "ax_inspect", "ax_audit", "sim_processes", "pool_status", "net_log", "net_request", "web_targets",
        "web_console", "web_dom", "web_network", "share_status", "sim_appinfo", "sim_getenv", "sim_pairs", "host_check", "dev_status", "dev_projects",
        "sim_screenshot", "sim_diagnose",
    ];
    const DESTRUCTIVE: &[&str] = &[
        "sim_delete", "sim_erase", "runtime_delete", "app_uninstall", "sim_keychain_reset", "sim_stop", "sim_restart", "app_terminate", "sim_unpair",
        "share_stop", "phone_release", "sim_upgrade", "net_mock", "debug_stop", "dev_setup_cancel", "sim_saved",
    ];
    const IDEMPOTENT: &[&str] = &[
        "feature_set", "features_preset", "sim_location", "sim_privacy", "sim_ui", "sim_status_bar", "sim_locale", "sim_timezone", "sim_orientation",
        "sim_gpu", "sim_translator", "set_value", "sim_fidelity", "sim_logverbose", "sim_limits", "sim_pair_set", "sim_stop", "app_terminate", "phone_park",
        "sim_delete", "sim_erase", "app_uninstall", "sim_env",
    ];
    const OPEN_WORLD: &[&str] = &["open_url", "app_install", "web_eval", "share_start", "share_link", "dev_setup", "sim_push"];
    for t in tools.as_array_mut().into_iter().flatten() {
        let n = t["name"].as_str().unwrap_or("").to_string();
        let ro = READ_ONLY.contains(&n.as_str());
        let mut a = json!({"readOnlyHint": ro});
        if !ro {
            a["destructiveHint"] = json!(DESTRUCTIVE.contains(&n.as_str()));
            a["idempotentHint"] = json!(IDEMPOTENT.contains(&n.as_str()));
        }
        a["openWorldHint"] = json!(OPEN_WORLD.contains(&n.as_str()));
        t["annotations"] = a;
    }
}

/// One tools/call's result (an error is a result with isError, as MCP wants)
fn call_result(name: &str, args: &Value, compact: bool) -> Value {
    if let Some(e) = unknown_args(name, args) {
        return json!({"content": [{"type": "text", "text": e}], "isError": true});
    }
    // a panic in a tool (a bug, a malformed input that slipped through) is that call's error: the server goes on, with
    // the pool leases its process holds
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(name, args, compact))).unwrap_or_else(|p| {
        let m = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
        tracing::error!("{name}: panic: {m}");
        Err(anyhow::anyhow!("{name}: internal error (panic: {m})"))
    });
    // a tool whose result is not one of docs/JSON.md's types answers fields its description names, at schema 1
    let versioned = |mut v: Value| {
        if let Some(o) = v.as_object_mut() {
            o.entry("schema").or_insert(json!(1));
        }
        v
    };
    let mut out = match r {
        Ok(Answer::Json(v)) => {
            let v = versioned(v);
            json!({"content": [{"type": "text", "text": mcp_profiles::format_json(&v, compact)}], "structuredContent": v})
        }
        Ok(Answer::Text(t, None)) => json!({"content": [{"type": "text", "text": t}]}),
        Ok(Answer::Text(t, Some(v))) => json!({"content": [{"type": "text", "text": t}], "structuredContent": versioned(v)}),
        Ok(Answer::Image(b64, caption, mime)) => json!({"content": [{"type": "image", "data": b64, "mimeType": mime}, {"type": "text", "text": caption}]}),
        Ok(Answer::Parts(p)) => json!({"content": p}),
        Err(e) => {
            // an error on a phone whose SpringBoard is stuck: say so, and how to restart it
            let mut t = format!("{e:#}");
            if let Some(h) = x86sim_core::liveness::unresponsive_hint(args["phone"].as_str().or(args["device"].as_str()), &t) {
                t = format!("{t}\n{h}");
            }
            json!({"content": [{"type": "text", "text": t}], "isError": true})
        }
    };
    // others wait for a device and this session holds some: say so (mcp_hold)
    if let (Some(h), Some(c)) = (mcp_hold::hint(), out["content"].as_array_mut()) {
        c.push(json!({"type": "text", "text": h}));
    }
    out
}

type Out = std::sync::Arc<std::sync::Mutex<std::io::Stdout>>;
type InflightMap = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>>>;

fn write_msg(out: &Out, v: &Value) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

/// Ensures every MCP tool call tears down its progress ticker, removes itself from `inflight`,
/// and clears thread-local cancellation state even if the tool panics or unwinds.
struct InflightGuard {
    inflight: InflightMap,
    id_key: String,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id_key);
        x86sim_core::cancel::set(None);
    }
}

fn panic_payload_msg(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn run_tool_guarded<F>(
    name: &str,
    flag: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    f: F,
) -> Value
where
    F: FnOnce() -> Value,
{
    let r = if flag.load(std::sync::atomic::Ordering::Acquire) {
        json!({"content": [{"type": "text", "text": "cancelled"}], "isError": true})
    } else {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(v) => v,
            Err(payload) => {
                let msg = panic_payload_msg(&*payload);
                tracing::error!(tool = name, panic = %msg, "mcp tool panicked");
                json!({
                    "content": [{"type": "text", "text": format!("internal error: tool '{name}' panicked: {msg}")}],
                    "isError": true
                })
            }
        }
    };
    done.store(true, std::sync::atomic::Ordering::Release);
    r
}

/// Calls run at once, each on its own thread; calls on the same device take turns (in the order they came), so an
/// agent's parallel snapshot and tap on two devices don't wait for each other while two taps on one device never
/// interleave. notifications/cancelled ends a call's waits and the commands it runs, and its answer is not sent.
/// A call with a progressToken gets notifications/progress every 5 s while it runs.
pub fn main() -> std::process::ExitCode {
    x86sim_core::log::init("mcp");
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let cli_opts = mcp_profiles::parse_cli_opts(std::env::args().skip(2));
    let compact = cli_opts.compact;
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let inflight: InflightMap = Default::default();
    let turns: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>> = Default::default();
    let mut full_tools = all_tools().clone();
    annotate(&mut full_tools);
    let with_phone: std::collections::HashSet<String> =
        full_tools.as_array().into_iter().flatten().filter(|t| t["inputSchema"]["properties"].get("phone").is_some()).filter_map(|t| t["name"].as_str().map(String::from)).collect();
    let listed_tools = Arc::new(mcp_profiles::filter_tools(&full_tools, &cli_opts.tools_spec));
    let with_phone = Arc::new(with_phone);
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let id = req.get("id").cloned();
        let method = req["method"].as_str().unwrap_or("");
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}, "resources": {"subscribe": false, "listChanged": false}},
                "serverInfo": {"name": "x86sim", "version": x86sim_core::setup::version()},
                "instructions": INSTRUCTIONS
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": *listed_tools})),
            "resources/list" => Ok(json!({"resources": mcp_resources::list_resources()})),
            "resources/templates/list" => Ok(json!({"resourceTemplates": mcp_resources::resource_templates()})),
            "resources/read" => {
                let uri = req["params"]["uri"].as_str().unwrap_or("");
                mcp_resources::read_resource(uri, compact)
            }
            "notifications/cancelled" => {
                if let Some(f) = inflight.lock().unwrap_or_else(|e| e.into_inner()).get(&req["params"]["requestId"].to_string()) {
                    f.store(true, Ordering::Release);
                }
                continue;
            }
            "tools/call" => {
                let Some(id) = id else { continue };
                let name = req["params"]["name"].as_str().unwrap_or("").to_string();
                let args = req["params"].get("arguments").cloned().unwrap_or(json!({}));
                let flag = Arc::new(AtomicBool::new(false));
                let id_key = id.to_string();
                inflight.lock().unwrap_or_else(|e| e.into_inner()).insert(id_key.clone(), flag.clone());
                let token = req["params"]["_meta"]["progressToken"].clone();
                let (out, inflight, turns, with_phone) = (out.clone(), inflight.clone(), turns.clone(), with_phone.clone());
                std::thread::spawn(move || {
                    x86sim_core::cancel::set(Some(flag.clone()));
                    let done = Arc::new(AtomicBool::new(false));
                    let _inflight_guard = InflightGuard { inflight, id_key, done: done.clone() };
                    if !token.is_null() {
                        let (out, done, token) = (out.clone(), done.clone(), token.clone());
                        std::thread::spawn(move || {
                            let t0 = std::time::Instant::now();
                            loop {
                                for _ in 0..50 {
                                    if done.load(Ordering::Acquire) {
                                        return;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                }
                                let s = t0.elapsed().as_secs();
                                write_msg(&out, &json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progressToken": token, "progress": s, "message": format!("running for {s} s")}}));
                            }
                        });
                    }
                    let t0 = std::time::Instant::now();
                    let r = run_tool_guarded(&name, &flag, &done, || {
                        // the device's turn (tools without a device go at once)
                        let turn = with_phone.contains(&name).then(|| {
                            let key = args["phone"].as_str().or(args["device"].as_str()).unwrap_or("").to_string();
                            turns.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_default().clone()
                        });
                        let _guard = turn.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
                        if flag.load(Ordering::Acquire) {
                            json!({"content": [{"type": "text", "text": "cancelled"}], "isError": true})
                        } else {
                            call_result(&name, &args, compact)
                        }
                    });
                    let phone = args["phone"].as_str().or(args["device"].as_str()).unwrap_or("");
                    tracing::debug!(device = phone, ms = t0.elapsed().as_millis() as u64, error = r["isError"].as_bool().unwrap_or(false), "{name}");
                    // a cancelled call answers nothing (the client stopped waiting)
                    if !flag.load(Ordering::Acquire) {
                        write_msg(&out, &json!({"jsonrpc": "2.0", "id": id, "result": r}));
                    }
                });
                continue;
            }
            m if m.starts_with("notifications/") => continue,
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        let Some(id) = id else { continue };
        let resp = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((c, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": c, "message": m}}),
        };
        write_msg(&out, &resp);
    }
    // stdin closed: the calls under way still answer (a client that sent its last request and closed), then we end
    while !inflight.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::process::ExitCode::SUCCESS
}

// ==== Phone pool + device builds: pool_status / phone_take / phone_release, app_install of an .ipa (x86sim_core::pool,
// x86sim_core::devapp)
mod pool_mcp {
    use serde_json::{json, Value};
    use x86sim_core::pool;

    /// The pool tools added to the list; app_install's description names the device builds it now takes
    pub fn extend(mut tools: Value) -> Value {
        if let Some(arr) = tools.as_array_mut() {
            for t in arr.iter_mut() {
                if t["name"] == "app_install" {
                    t["description"] = json!("Install an app on a running device, as simctl install: installd installs it and the home screen shows its icon. Takes a simulator .app, or a device build: an .ipa, an .xcarchive or a device .app, also inside a .zip / .tar.gz / .tgz / .tar (a CI or cloud build's simulator artifact), or an http(s) URL of any of these (downloaded into ~/.cache/x86sim/downloads; asked again, kept unless it changed). Device builds are converted for the simulator first: every Mach-O retagged to the simulator platform, Info.plist platform keys, ad-hoc re-signed keeping entitlements; arm64 only; FairPlay-encrypted App Store downloads are refused). Returns the bundle id and, for a device build, what was converted.");
                    t["inputSchema"]["properties"]["path"]["description"] = json!("the .app directory, .ipa, .xcarchive, or .zip / .tar.gz / .tgz / .tar holding one, on this machine; or an http(s) URL of one");
                }
            }
            let pool = json!({"type": "string", "description": "the pool (default \"pool\"; x86sim pool up N --pool NAME makes one)"});
            let priority = json!({"type": "string", "enum": x86sim_core::queue::PRIORITIES, "description": "your place among those you work with (the same X86SIM_GROUP; default: this session alone) while you wait: background (nice to have: takes free room only, nothing is stopped for it), normal (default), high. It never moves you ahead of another group"});
            let reset = json!({"type": "string", "enum": pool::RESETS, "description": "what happens when it is given back: none, apps (default: uninstall the apps installed during the lease, with their data, then Home), restart (fresh boot), erase (re-cloned from the pool's template, then booted)"});
            arr.push(json!({"name": "pool_status", "description": "The device pool (devices kept booted for agents; made with `x86sim pool up N`): each device's state (free / leased / resetting), whether it is at its home screen, its paired watch (watch: name, ready, phase), who holds it and for how long, whether its holder parked it (parked: the next take that waits gets it), memory per device, free pairs, how many more fit in memory and under the host limits (room_for; limits: the host limits and their use, as sim_limits), KSM sharing and reflink cloning.",
                "inputSchema": {"type": "object", "properties": {"pool": pool}}}));
            arr.push(json!({"name": "phone_take", "description": "Take a booted device from the pool (atomic: no other caller gets it). Returns its name: pass it as `phone` to the other tools. It is yours until you phone_release it or this MCP session ends (the server's process is the holder); then it is reset and free again. Every call on it renews its lease (ttl_s, default 1800); when you will not need it for a while, phone_park it. A lease that runs out parks it too: nothing is lost unless someone waits for a device. With wait_s you wait in the pool's queue (the order: the group holding the fewest devices first, then by priority within a group, then by arrival): the next in line gets the first free device, or a parked one (reset first), or has one that is off booted for it.",
                "inputSchema": {"type": "object", "properties": {"pool": pool, "ttl_s": {"type": "integer"}, "reset": reset, "wait_s": {"type": "integer", "description": "wait in the queue for up to this long for a device (default 0: only one that is free now, or parked)"}, "priority": priority, "renew": {"type": "string", "description": "extend the lease of this device you hold instead of taking another (a call on the device does it too)"}, "paired_watch": {"type": "boolean", "description": "an iPhone with its paired Apple Watch, both booted (answers watch: its name; released and reset with the phone). A pool phone without a watch gets one made (the phone's watchOS version) and both are booted: the first time takes minutes"}}}}));
            arr.push(json!({"name": "phone_park", "description": "Say that you will not need a device you hold (taken from the pool, or started by this session) for a while: it stays yours, running and as it is, and your next call on it takes it back. Only if someone waits for room in the meantime does it go to them (a pool device is reset and handed over; another is stopped), and your next call on it says so: take one again then. Park before a build, a long read, a wait on another agent; do not park in the middle of something you cannot cheaply get back to (a signed-in flow, a long setup). Costs nothing while nobody waits.",
                "inputSchema": {"type": "object", "properties": {"phone": {"type": "string"}, "park": {"type": "boolean", "description": "false: take it back now (any other call on the device does that too)"}}, "required": ["phone"]}}));
            arr.push(json!({"name": "phone_release", "description": "Give a pool device back for good (its paired watch, if taken with paired_watch, goes with it; naming the watch gives back both). It is reset in the background (reset, default: the mode given at phone_take; the watch too) and free again when done. To keep it but let a waiter have it meanwhile, phone_park instead. A device this session started itself (not a pool's) is parked for good: it stays up until its room is needed (sim_stop stops it now).",
                "inputSchema": {"type": "object", "properties": {"pool": pool, "phone": {"type": "string"}, "reset": reset}, "required": ["phone"]}}));
        }
        tools
    }

    pub fn call(name: &str, a: &Value) -> Option<anyhow::Result<Value>> {
        let p = a["pool"].as_str().filter(|s| !s.is_empty()).map(String::from).or_else(|| std::env::var("X86SIM_POOL").ok()).unwrap_or_else(|| "pool".into());
        Some(match name {
            "pool_status" => pool::status(&p).and_then(|s| Ok(serde_json::to_value(s)?)),
            "phone_take" => {
                if let Some(ph) = a["renew"].as_str() {
                    return Some(pool::renew(&p, ph, a["ttl_s"].as_u64().unwrap_or(0)).map(|e| json!({"phone": ph, "expires": e})));
                }
                let o = pool::TakeOpts {
                    holder: format!("mcp:{}", std::process::id()),
                    holder_pid: Some(std::process::id()),
                    ttl_s: a["ttl_s"].as_u64().unwrap_or(0),
                    reset: a["reset"].as_str().unwrap_or("").into(),
                    wait_s: a["wait_s"].as_u64().unwrap_or(0),
                    paired_watch: a["paired_watch"].as_bool().unwrap_or(false),
                    priority: a["priority"].as_str().unwrap_or("").into(),
                    parks: true,
                    ..Default::default()
                };
                pool::take(&p, &o).and_then(|t| {
                    super::mcp_hold::took(&t.path);
                    Ok(serde_json::to_value(t)?)
                })
            }
            "phone_release" => match a["phone"].as_str() {
                Some(ph) => {
                    let dir = x86sim_core::instance::find(ph).map(|i| i.dir);
                    // a device this session started itself: parked for good
                    if let Some(d) = dir.as_ref().filter(|d| x86sim_core::queue::get(d).is_some_and(|h| h.pool.is_empty() && h.who.pid == Some(std::process::id() as i64))) {
                        return Some(x86sim_core::queue::park(d, None, true).map(|_| json!({"phone": ph, "released": true, "parked": true})));
                    }
                    let r = pool::release(&p, ph, a["reset"].as_str()).map(|m| json!({"phone": ph, "released": true, "reset": m}));
                    if let (Ok(_), Some(d)) = (&r, &dir) {
                        super::mcp_hold::gave(d);
                    }
                    r
                }
                None => Err(anyhow::anyhow!("device required")),
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn mcp_panic_guard_cleans_up_inflight_and_progress_flag() {
        let inflight: InflightMap = Default::default();
        let flag = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        inflight.lock().unwrap().insert("req-1".into(), flag.clone());

        let result = {
            let _guard = InflightGuard {
                inflight: inflight.clone(),
                id_key: "req-1".into(),
                done: done.clone(),
            };
            run_tool_guarded("fake_tool", &flag, &done, || -> Value {
                panic!("simulated tool panic");
            })
        };

        assert_eq!(result["isError"].as_bool(), Some(true));
        let text = result["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("fake_tool") && text.contains("simulated tool panic"));
        assert!(done.load(Ordering::Acquire), "progress ticker flag must be set after panic");
        assert!(inflight.lock().unwrap().is_empty(), "inflight entry must be removed so shutdown never deadlocks");

        // Also verify InflightGuard::drop cleans up on an uncaught unwind outside run_tool_guarded.
        let done2 = Arc::new(AtomicBool::new(false));
        inflight.lock().unwrap().insert("req-2".into(), flag.clone());
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = InflightGuard {
                inflight: inflight.clone(),
                id_key: "req-2".into(),
                done: done2.clone(),
            };
            panic!("outer unwind");
        }));
        assert!(unwind.is_err());
        assert!(done2.load(Ordering::Acquire));
        assert!(inflight.lock().unwrap().is_empty());
    }

    #[test]
    fn tools_list_core_profile_is_under_16kb_and_composable() {
        let mut full = all_tools().clone();
        annotate(&mut full);
        let full_json = serde_json::to_string(&json!({"tools": full})).unwrap();
        let core = mcp_profiles::filter_tools(&full, "core");
        let tools_list_core_json = serde_json::to_string(&json!({"tools": core})).unwrap();
        assert!(
            tools_list_core_json.len() <= mcp_profiles::CORE_TOOLS_LIST_MAX_BYTES,
            "core tools/list JSON ({} bytes) exceeded 16 KB gate (16384 bytes)",
            tools_list_core_json.len()
        );
        assert!(
            tools_list_core_json.len() * 5 < full_json.len(),
            "expected >= 80% token reduction: core={}B vs full={}B",
            tools_list_core_json.len(),
            full_json.len()
        );
        let core_names: Vec<&str> = core
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for required in ["phones_list", "snapshot", "screenshot", "tap", "wait_for", "ax_audit", "xctest_run"] {
            assert!(core_names.contains(&required), "core profile missing {required}");
        }

        // Comma-separated groups compose cleanly
        let combo = mcp_profiles::filter_tools(&full, "core,net,debug");
        let combo_names: Vec<&str> = combo
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(combo_names.contains(&"net_log"));
        assert!(combo_names.contains(&"debug_start"));

        // CLI option parser
        let parsed = mcp_profiles::parse_cli_opts(["--tools", "core,net", "--compact"]);
        assert_eq!(parsed.tools_spec, "core,net");
        assert!(parsed.compact);

        // Compact JSON output mode is valid and strictly smaller than pretty JSON
        let sample = json!({"phone": "QA", "running": true, "items": [1, 2, 3]});
        let compact_s = mcp_profiles::format_json(&sample, true);
        let pretty_s = mcp_profiles::format_json(&sample, false);
        assert!(compact_s.len() < pretty_s.len());
        assert_eq!(serde_json::from_str::<Value>(&compact_s).unwrap(), sample);
    }

    #[test]
    fn screenshot_jpeg_encoding_and_unknown_args_validation() {
        // Synthesize a 16x16 RGB PNG in memory and transcode to JPEG quality 75
        let mut png_buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_buf, 16, 16);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let pixels = vec![0x64u8; 16 * 16 * 3];
            w.write_image_data(&pixels).unwrap();
        }
        let jpg = encode_png_to_jpeg(&png_buf, 75).unwrap();
        assert!(jpg.len() >= 4 && jpg[0] == 0xff && jpg[1] == 0xd8, "valid JPEG SOI header expected");
        assert_eq!(&jpg[jpg.len() - 2..], &[0xff, 0xd9], "valid JPEG EOI trailer expected");

        // Indexed palette PNG also expands cleanly via Transformations::EXPAND | STRIP_16
        let mut pal_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut pal_png, 8, 8);
            enc.set_color(png::ColorType::Indexed);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_palette(vec![255, 0, 0, 0, 255, 0]);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&vec![0u8; 8 * 8]).unwrap();
        }
        let pal_jpg = encode_png_to_jpeg(&pal_png, 75).unwrap();
        assert!(pal_jpg.len() >= 4 && pal_jpg[0] == 0xff && pal_jpg[1] == 0xd8);

        // Schema validation accepts new format/quality, compound wait_for, and ax_audit matrix flags
        assert!(unknown_args("screenshot", &json!({"format": "jpeg", "quality": 75})).is_none());
        assert!(unknown_args(
            "wait_for",
            &json!({"any_of": [{"target": "Done"}, {"target": "Error"}], "network_idle_ms": 500, "no_crash": true, "timeout": 10.0})
        )
        .is_none());
        assert!(unknown_args(
            "ax_audit",
            &json!({"rtl": true, "dark_mode": true, "ui_diff": true, "dynamic_type": false})
        )
        .is_none());
    }

    #[test]
    fn mcp_resources_uri_parsing_templates_and_compound_wait_logic() {
        let templates = mcp_resources::resource_templates();
        let arr = templates.as_array().unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(
            mcp_resources::parse_resource_uri("darwinkit://device/iPhone%2016/ax").unwrap(),
            ("iPhone 16".into(), mcp_resources::ResourceKind::Ax)
        );
        assert_eq!(
            mcp_resources::parse_resource_uri("darwinkit://device/qa/logs").unwrap(),
            ("qa".into(), mcp_resources::ResourceKind::Logs)
        );
        assert_eq!(
            mcp_resources::parse_resource_uri("darwinkit://device/qa/screenshot").unwrap(),
            ("qa".into(), mcp_resources::ResourceKind::Screenshot { png: false })
        );
        assert_eq!(
            mcp_resources::parse_resource_uri("darwinkit://device/qa/screenshot?format=png").unwrap(),
            ("qa".into(), mcp_resources::ResourceKind::Screenshot { png: true })
        );
        assert_eq!(
            mcp_resources::parse_resource_uri("darwinkit://device/qa/metrics").unwrap(),
            ("qa".into(), mcp_resources::ResourceKind::Metrics)
        );
        for bad in [
            "file:///etc/passwd",
            "darwinkit://device/../etc/ax",
            "darwinkit://device/foo%2fbar/ax",
            "darwinkit://device/qa/unknown",
        ] {
            assert!(mcp_resources::parse_resource_uri(bad).is_err(), "expected error for {bad}");
        }

        // Compound wait_for evaluation (any_of, network_idle_ms strict validation, bounded timeout)
        assert!(mcp_actions::bounded_wait_timeout(Some(f64::NAN)).is_err());
        assert!(mcp_actions::bounded_wait_timeout(Some(-1.0)).is_err());
        assert_eq!(mcp_actions::bounded_wait_timeout(Some(9999.0)).unwrap().as_secs(), 600);
        assert_eq!(mcp_actions::parse_network_idle_ms(&Value::Null).unwrap(), None);
        assert_eq!(mcp_actions::parse_network_idle_ms(&json!(500)).unwrap(), Some(500));
        assert!(mcp_actions::parse_network_idle_ms(&json!(-5)).is_err());
        assert!(mcp_actions::parse_network_idle_ms(&json!(12.5)).is_err());
        assert!(mcp_actions::parse_network_idle_ms(&json!("500")).is_err());

        let snap = ax::Snapshot {
            screen: (390.0, 844.0),
            elements: vec![ax::El {
                r: "e1".into(),
                role: "button".into(),
                label: Some("Welcome Home".into()),
                frame: [10.0, 100.0, 120.0, 44.0],
                enabled: true,
                app: "com.example.App".into(),
                layer: "app".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let hit = mcp_actions::eval_any_of(
            &snap,
            &[json!({"target": "Login Failed"}), json!({"target": "Welcome Home"})],
        );
        assert_eq!(hit.map(|(i, _)| i), Some(1));

        let req_pending = x86sim_core::net::Entry {
            id: "1.1".into(),
            kind: "request",
            app: "com.example.App".into(),
            pid: 1,
            ts: 100.0,
            method: "GET".into(),
            url: "https://api.example.com".into(),
            status: None,
            duration_ms: None,
            size: None,
            error: None,
            mock: None,
            pending: true,
            raw: Value::Null,
        };
        assert!(!mcp_actions::is_network_idle(&[req_pending.clone()], Some("com.example.App"), 105.0, 500));
        let mut req_done = req_pending;
        req_done.pending = false;
        req_done.duration_ms = Some(200.0);
        assert!(!mcp_actions::is_network_idle(&[req_done.clone()], Some("com.example.App"), 100.3, 500));
        assert!(mcp_actions::is_network_idle(&[req_done], Some("com.example.App"), 101.0, 500));
    }
}
