//! Agent actions, round 2 (docs/protocols/SIMAX.md `focus`): `type` into the field that was tapped. Kept apart from
//! ax.rs (snapshot, tap, type_text, ...), whose pieces it builds on.
//!
//! A tap moves the focus a moment after the touch (UIKit's first responder change, WebKit's focus in its content
//! process): text typed right away went into the field focused before, or a web field dropped it. `type_into` taps
//! the target, then waits on frames (up to 2 s) until simax says that element, or a text field inside it, is the first
//! responder, types, and checks the text landed there. `fill` does that for several fields; field targets also match
//! a placeholder and the label beside a field. `drag` presses, holds to lift, moves and drops; `set_value` sets a
//! control (slider, switch, stepper, segmented control, picker wheels, date picker, anything adjustable) in the app.
//! `expect` checks the screen (an element there or not, its label / value / states, how many), waiting on frames.
use crate::ax::{self, After, El, Outcome, SnapOpts, Snapshot, Target};
use crate::instance::Instance;
use crate::ring::Ring;
use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// How long `type` waits for the tapped field to take the focus
pub const FOCUS_WAIT: Duration = Duration::from_secs(2);
/// ... and, while nothing has the focus yet, for a first one: the keyboard's first appearance in a process (its
/// input system loading under the translator) can take several seconds before the field becomes first responder
pub const FIRST_FOCUS_WAIT: Duration = Duration::from_secs(8);

/// The first responder of one process (simax `focus`), when it has one
pub fn focus_of(inst: &Instance, pid: u32) -> Option<Value> {
    let v = ax::ask_pid(inst, pid, &json!({"op": "focus"}), Duration::from_millis(1500)).ok()?;
    (v["focused"].as_bool() == Some(true)).then(|| with_pid(v, pid))
}

fn resolve_audio_pid(inst: &Instance, bundle: Option<&str>) -> Result<u32> {
    if let Some(b) = bundle {
        let states = crate::appstate::app_state(inst, Some(b))?;
        let pid = states.into_iter().flat_map(|s| s.processes).map(|p| p.pid).find(|&p| p > 0);
        return pid.ok_or_else(|| anyhow::anyhow!("app {b} is not running"));
    }
    if let Some(snap) = ax::last(inst) {
        if let Some(front_bundle) = snap.front.iter().find(|b| {
            let s = b.as_str();
            s != "com.apple.springboard" && s != "com.apple.InputUI" && !s.to_ascii_lowercase().contains("wallpaper") && !s.to_ascii_lowercase().contains("poster")
        }) {
            if let Some(pid) = snap.elements.iter().find(|e| e.app == *front_bundle && e.pid > 0).map(|e| e.pid) {
                return Ok(pid);
            }
        }
    }
    let sb = ax::last(inst).and_then(|s| s.elements.iter().find(|e| e.app == "com.apple.springboard").map(|e| e.pid));
    let mut pids: Vec<(u8, u32)> = ax::endpoints(inst)
        .into_iter()
        .filter(|e| e.fg)
        .filter_map(|e| {
            let pid = ax::pid_of_sock(&e.sock);
            if pid == 0 {
                return None;
            }
            let b = ax::fg_bundle(&e.sock);
            let bl = b.to_ascii_lowercase();
            let rank = if Some(pid) == sb || b == "com.apple.springboard" {
                2
            } else if b == "com.apple.InputUI" || bl.contains("wallpaper") || bl.contains("poster") {
                3
            } else {
                0
            };
            Some((rank, pid))
        })
        .collect();
    pids.sort_by_key(|&(rank, pid)| (rank, pid));
    pids.into_iter().map(|(_, p)| p).next().ok_or_else(|| anyhow::anyhow!("no foreground app endpoint available (pass --bundle)"))
}

/// Inspect a running app's public AVAudioSession and MPNowPlayingInfoCenter state through libsimax.
pub fn audio_state_pid(inst: &Instance, pid: u32) -> Result<Value> {
    let v = ax::ask_pid(inst, pid, &json!({"op": "audio_state"}), Duration::from_secs(3))?;
    if v["ok"].as_bool() != Some(true) {
        bail!("{}", v["error"].as_str().unwrap_or("audio_state failed"));
    }
    Ok(with_pid(v, pid))
}

pub fn audio_state(inst: &Instance, bundle: Option<&str>) -> Result<Value> {
    let pid = resolve_audio_pid(inst, bundle)?;
    audio_state_pid(inst, pid)
}

/// Deliver Apple's public AVAudioSessionInterruptionNotification ("began" | "ended") into one running app.
pub fn audio_interrupt_pid(inst: &Instance, pid: u32, phase: &str, should_resume: bool) -> Result<Value> {
    if !matches!(phase, "began" | "ended") {
        bail!("audio-interrupt phase must be 'began' or 'ended', not {phase:?}");
    }
    let req = json!({"op": "audio_interrupt", "phase": phase, "should_resume": phase == "ended" && should_resume});
    let v = ax::ask_pid(inst, pid, &req, Duration::from_secs(3))?;
    if v["ok"].as_bool() != Some(true) {
        bail!("{}", v["error"].as_str().unwrap_or("audio_interrupt failed"));
    }
    Ok(with_pid(v, pid))
}

pub fn audio_interrupt(inst: &Instance, phase: &str, should_resume: bool, bundle: Option<&str>) -> Result<Value> {
    if !matches!(phase, "began" | "ended") {
        bail!("audio-interrupt phase must be 'began' or 'ended', not {phase:?}");
    }
    let pid = resolve_audio_pid(inst, bundle)?;
    audio_interrupt_pid(inst, pid, phase, should_resume)
}

fn normalize_remote_command(cmd: &str) -> Result<&'static str> {
    match cmd {
        "play" => Ok("play"),
        "pause" => Ok("pause"),
        "toggle-play-pause" | "toggle_play_pause" => Ok("toggle_play_pause"),
        "next" => Ok("next"),
        "previous" | "prev" => Ok("previous"),
        _ => bail!("remote-command must be play|pause|toggle-play-pause|next|previous, not {cmd:?}"),
    }
}

/// Deliver a MediaRemote command ("play" | "pause" | "toggle_play_pause" | "next" | "previous") via libsimax.
pub fn remote_command_pid(inst: &Instance, pid: u32, command: &str) -> Result<Value> {
    let norm = normalize_remote_command(command)?;
    let req = json!({"op": "remote_command", "command": norm});
    let v = ax::ask_pid(inst, pid, &req, Duration::from_secs(3))?;
    if v["ok"].as_bool() != Some(true) {
        bail!("{}", v["error"].as_str().unwrap_or("remote_command failed"));
    }
    Ok(with_pid(v, pid))
}

pub fn remote_command(inst: &Instance, command: &str, bundle: Option<&str>) -> Result<Value> {
    let norm = normalize_remote_command(command)?;
    let pid = resolve_audio_pid(inst, bundle)?;
    remote_command_pid(inst, pid, norm)
}

fn focus_for(inst: &Instance, e: &El) -> Option<Value> {
    if engine_field(e) && e.focused && e.role == "textfield" {
        return Some(json!({"kind":"engine", "expected_oid":e.oid, "pid":e.pid}));
    }
    let sock = ax::foreground_socket(inst, e.pid)?;
    let req = json!({"op":"focus", "expected_oid":e.oid});
    let reply = ax::ask(&sock, &req, FIRST_FOCUS_WAIT).ok()??;
    (reply["focused"] == true && reply["pid"].as_u64() == Some(u64::from(e.pid))).then_some(reply)
}

fn with_pid(mut v: Value, pid: u32) -> Value {
    v["pid"] = json!(pid);
    v
}

/// The focused text input on screen: apps first, SpringBoard (Spotlight, alerts' fields) last
pub fn focus_any(inst: &Instance) -> Option<Value> {
    let mut found: Vec<Value> = vec![];
    for ep in ax::endpoints(inst).into_iter().filter(|e| e.fg) {
        let pid = ax::pid_of_sock(&ep.sock);
        if let Ok(Some(v)) = ax::ask(&ep.sock, &json!({"op": "focus"}), Duration::from_millis(1500)) {
            if v["focused"].as_bool() == Some(true) && v["text_input"].as_bool() == Some(true) {
                found.push(with_pid(v, pid));
            }
        }
    }
    let sb = ax::last(inst).and_then(|s| s.elements.iter().find(|e| e.app == "com.apple.springboard").map(|e| e.pid));
    found.sort_by_key(|v| v["pid"].as_u64().map(|p| p as u32) == sb);
    found.into_iter().next()
}

/// One line naming a focused field: `UITextField "Email" (now "a@b.c")`
pub fn describe_focus(f: &Value) -> String {
    let mut s = f["class"].as_str().unwrap_or("?").to_string();
    if let Some(l) = f["label"].as_str().or(f["placeholder"].as_str()).or(f["id"].as_str()) {
        s += &format!(" {}", ax::quote(l));
    }
    if let Some(v) = f["value"].as_str() {
        s += &format!(" (now {})", ax::quote(v));
    }
    s
}

fn frame_of(f: &Value) -> String {
    match f["frame"].as_array() {
        Some(r) if r.len() == 4 => {
            let [x, y, w, h] = ax::rect4(&f["frame"]);
            format!(" at ({x:.0},{y:.0} {w:.0}x{h:.0})")
        }
        _ => String::new(),
    }
}

/// Does `f` (simax `focus` of e's process) say e, or a text field inside it, has the focus?
fn holds_focus(e: &El, f: &Value) -> bool {
    if f["text_input"].as_bool() != Some(true) || (e.role == "securefield" && f["privacy"] == "plain") {
        return false;
    }
    if !e.web && f["expected_oid"].as_str() == Some(e.oid.as_str()) && f["input_binding"].is_string() {
        return true;
    }
    if e.web {
        return f["kind"] == "web" && e.focused;
    }
    let oid = f["oid"].as_str().unwrap_or("");
    if e.oid == oid || f["inside"].as_array().is_some_and(|a| a.iter().any(|x| x.as_str() == Some(&e.oid))) {
        return true;
    }
    // an accessibility element standing for the field (a SwiftUI node over its UITextField): the field's center in it
    if f["frame"].as_array().is_some_and(|r| r.len() == 4) {
        let [rx, ry, rw, rh] = ax::rect4(&f["frame"]);
        let (cx, cy) = (rx + rw / 2.0, ry + rh / 2.0);
        let [x, y, w, h] = e.frame;
        return f["kind"] != "web" && cx >= x - 2.0 && cx <= x + w + 2.0 && cy >= y - 2.0 && cy <= y + h + 2.0;
    }
    false
}

fn target_has_focus(e: &El, f: &Value) -> bool {
    f["pid"].as_u64() == Some(u64::from(e.pid)) && holds_focus(e, f)
}

/// A field an engine reader in simax made (Unity's uGUI: key "unity:<instance id>"): its focus is the engine's, with
/// no UIKit first responder; UIKit's and the web's fields keep the first-responder checks
fn engine_field(e: &El) -> bool {
    !e.web && e.key.as_deref().is_some_and(|k| k.starts_with("unity:") || k.starts_with("uitk:"))
}

/// Taps a target (ref, id:, text) and waits on frames until it has the focus. Answers the element and simax's
/// `focus`. A web field: WebKit's content view is the first responder, the DOM's activeElement is the field.
pub fn tap_focus(inst: &Instance, target: &str) -> Result<(El, Value)> {
    let original = field_el(inst, target)?;
    anyhow::ensure!(editor(&original), "target is not a focusable editor");
    let same_target = |x: &El| x.pid == original.pid && x.oid == original.oid && x.role == original.role && x.key == original.key;
    let e0 = original.clone();
    // already focused (a second `type` into the same field): no tap, which would move the caret
    if let Some(f) = focus_for(inst, &e0).filter(|f| !e0.web && input_mode(&e0, f).is_ok()) {
        return Ok((e0, f));
    }
    let e0 = clear_of_keyboard(inst, e0)?;
    anyhow::ensure!(same_target(&e0), "target changed");
    ax::tap(inst, &format!("@{}", e0.r), 80, After::None)?;
    // a field that was scrolled into view by the tap is somewhere else now
    let mut e = if e0.offscreen { ax::snapshot(inst, SnapOpts::default()).ok().and_then(|s| s.get(&e0.r).filter(|x| same_target(x)).cloned()).unwrap_or(e0) } else { e0 };
    let t0 = Instant::now();
    let mut ring = Ring::new(&ax::screen_ring(inst));
    let mut last: Option<Value> = None;
    let mut n = 0;
    loop {
        let seq = ring.seq();
        if let Some(f) = focus_for(inst, &e) {
            if e.web {
                if f["kind"] == "web" {
                    // the DOM's focus: the element (by its ref) is focused in a fresh snapshot
                    if let Ok(s) = ax::snapshot(inst, SnapOpts::default()) {
                        if let Some(x) = s.get(&e.r).filter(|x| same_target(x)) {
                            if target_has_focus(x, &f) && input_mode(x, &f).is_ok() {
                                return Ok((x.clone(), f));
                            }
                            e = x.clone();
                        }
                    }
                }
            } else if target_has_focus(&e, &f) && input_mode(&e, &f).is_ok() {
                return Ok((e, f));
            }
            last = Some(f);
        }
        n += 1;
        if n % 4 == 0 && !e.web {
            // it may have moved (a keyboard coming up scrolls a form)
            if let Some(x) = ax::snapshot(inst, SnapOpts::default()).ok().and_then(|s| s.get(&e.r).filter(|x| same_target(x)).cloned()) {
                // an engine's own field (Unity's uGUI InputField via simax's reader) says it is focused, with no
                // UIKit first responder behind it: that is the focus there is
                if x.focused && x.role == "textfield" && engine_field(&x) {
                    let f = json!({"pid": x.pid, "kind": "engine", "expected_oid": x.oid});
                    return Ok((x, f));
                }
                e = x;
            }
        }
        let limit = if last.as_ref().is_some_and(|f| f["text_input"].as_bool() == Some(true)) { FOCUS_WAIT } else { FIRST_FOCUS_WAIT };
        let left = limit.saturating_sub(t0.elapsed());
        if left.is_zero() {
            break;
        }
        ring.wait(seq, left.min(Duration::from_millis(250)));
    }
    // Refresh the ref first. A slow snapshot can span the first responder transition.
    let current = ax::snapshot(inst, SnapOpts::default()).ok().and_then(|s| s.get(&e.r).filter(|x| same_target(x)).cloned());
    let observed = focus_for(inst, &e).or_else(|| focus_any(inst));
    if let (Some(x), Some(f)) = (current, observed.as_ref()) {
        if x.pid == e.pid && target_has_focus(&x, f) && input_mode(&x, f).is_ok() {
            return Ok((x, f.clone()));
        }
    }
    let what = e.brief();
    let waited = t0.elapsed().as_secs_f64();
    match observed.or(last) {
        Some(f) if f["text_input"].as_bool() == Some(true) => {
            let miss = f["binding_miss"].as_str().map(|m| format!(" miss={m}")).unwrap_or_default();
            bail!("could not confirm focus on {what} after {waited:.1} s; observed {}{} in pid {}{miss}", f["class"].as_str().unwrap_or("?"), frame_of(&f), f["pid"])
        }
        _ => bail!("tapped {what}, but no text field took the focus within {waited:.1} s (is it a text field? disabled?)"),
    }
}

fn editor(e: &El) -> bool {
    matches!(e.role.as_str(), "securefield" | "textfield" | "textview" | "searchfield" | "textbox" | "searchbox")
}

fn input_mode(e: &El, f: &Value) -> Result<&'static str> {
    if engine_field(e) && e.focused && e.enabled && !e.oid.is_empty() && e.role == "textfield"
        && f["kind"] == "engine" && f["expected_oid"] == e.oid && f["pid"].as_u64() == Some(u64::from(e.pid)) {
        return Ok("unity");
    }
    if !editor(e) || e.oid.is_empty() || e.pid == 0 || f["pid"].as_u64() != Some(u64::from(e.pid))
        || f["focused"] != true || f["text_input"] != true || f["expected_oid"].as_str() != Some(e.oid.as_str())
        || !f["input_binding"].as_str().is_some_and(|s| !s.is_empty()) || !f["oid"].as_str().is_some_and(|s| !s.is_empty()) {
        bail!("receiver could not bind the focused input");
    }
    if e.web {
        if e.role != "securefield" && e.focused && f["kind"] == "web" && f["privacy"] == "unknown"
            && e.oid.split_once("#dom:").is_some_and(|(view, key)| !view.is_empty() && !key.is_empty()) {
            return Ok("web");
        }
    } else if f["kind"] != "web" {
        if f["privacy"] == "secure" && f["kind"] == "securefield" {
            return Ok("secure");
        }
        if e.role != "securefield" && f["kind"] != "securefield" && f["privacy"] == "plain" {
            return Ok("plain");
        }
    }
    bail!("cannot confirm input privacy");
}

fn guarded_insert(e: &El, f: &Value, text: &str, clear: bool, submit: bool, keys: bool,
                  send: impl FnOnce(&Value) -> Option<Value>) -> Result<bool> {
    let mode = input_mode(e, f)?;
    if submit || (mode == "secure" && (keys || text.contains(['\r', '\n']))) {
        bail!("requested key operation cannot be bound to this field");
    }
    let req = json!({"op":"insert_bound", "pid":e.pid, "oid":f["oid"], "expected_oid":e.oid,
                     "check":keys, "component":e.key, "mode":mode, "binding":f["input_binding"], "text":text, "clear":clear, "submit":submit});
    let reply = send(&req).ok_or_else(|| anyhow::anyhow!("input delivery outcome unknown"))?;
    if reply["inserted"] == false { bail!("input rejected"); }
    if mode == "unity" {
        anyhow::ensure!(reply["inserted"] == true && reply["expected_oid"] == req["expected_oid"], "engine delivery outcome unknown");
    } else if reply["inserted"] != true || reply["pid"] != req["pid"] || reply["oid"] != req["oid"]
        || reply["expected_oid"] != req["expected_oid"] {
        bail!("input delivery outcome unknown");
    }
    Ok(mode == "secure" || reply["protected"].as_bool() != Some(false))
}

fn route_untargeted<T>(snap: &Snapshot, focus: impl FnOnce(&El) -> Option<Value>,
                       write: impl FnOnce(&El, &Value) -> Result<T>) -> Result<T> {
    if snap.foreground_incomplete || snap.overlay || snap.locked {
        bail!("cannot establish foreground input ownership");
    }
    let front = snap.front.iter().find(|b| b.as_str() != "com.apple.InputUI");
    let mut editors = snap.elements.iter().filter(|e| e.focused && editor(e) && Some(&e.app) == front);
    let e = editors.next().ok_or_else(|| anyhow::anyhow!("no confirmed foreground editor"))?;
    if editors.next().is_some() || e.covered || e.offscreen || !e.enabled {
        bail!("cannot establish a unique foreground editor");
    }
    let f = focus(e).ok_or_else(|| anyhow::anyhow!("missing owner focus reply"))?;
    input_mode(e, &f)?;
    if snap.elements.iter().any(|x| x.focused && editor(x) && x.pid != e.pid) {
        bail!("another process also reports a focused editor");
    }
    write(e, &f)
}

pub fn type_into(inst: &Instance, target: Option<&str>, text: &str, clear: bool, submit: bool, keys: bool, after: After) -> Result<Outcome> {
    type_result(inst, target, text, clear, submit, keys, after).map(|(o, _)| o)
}

#[derive(Debug)]
struct ProtectedDeliveryError;

impl std::fmt::Display for ProtectedDeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("protected input delivery unconfirmed")
    }
}

impl std::error::Error for ProtectedDeliveryError {}

fn deliver_protected(e: &El, f: &Value, text: &str, clear: bool, submit: bool, keys: bool,
                     send: impl FnOnce(&Value) -> Option<Value>) -> Result<(Outcome, bool)> {
    guarded_insert(e, f, text, clear, submit, keys, send).map_err(|_| anyhow::Error::new(ProtectedDeliveryError))?;
    Ok((protected_reply(e, text), true))
}

fn protected_reply(e: &El, text: &str) -> Outcome {
    Outcome { did: format!("typed {} characters into @{}", text.chars().count(), e.r), ..Default::default() }
}

fn deliver_plain(mode: &str, text: &str, clear: bool, submit: bool, keys: bool,
                 mut step: impl FnMut(&str, bool) -> Result<bool>,
                 mut key: impl FnMut(Option<char>, bool) -> Result<()>) -> Result<bool> {
    let actions = ax::type_steps(text, clear, submit);
    let mut redact = keys;
    for (i, action) in actions.iter().enumerate() {
        match *action {
            ax::TypeStep::Text { text, clear } if keys => {
                if clear && step("", true)? {
                    if !text.is_empty() || i + 1 < actions.len() { return Err(ProtectedDeliveryError.into()); }
                }
                for c in text.chars() { key(Some(c), true)?; }
            }
            ax::TypeStep::Text { text, clear } => {
                if step(text, clear)? {
                    if i + 1 < actions.len() { return Err(ProtectedDeliveryError.into()); }
                    redact = true;
                }
            }
            ax::TypeStep::Return => {
                key(None, keys || mode == "web")?;
                redact = true;
            }
        }
    }
    Ok(redact)
}

/// Map a `tap_focus` error to a safe constant ASCII token (no element text, labels, values, or class names).
fn tap_focus_reason(err: &anyhow::Error) -> String {
    let msg = err.to_string();
    if let Some(rest) = msg.strip_prefix("incomplete foreground tree (") {
        let code = rest.trim_end_matches(')');
        if !code.is_empty() && code.len() <= 32 && code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
            return code.to_string();
        }
        return "incomplete_tree".into();
    }
    if msg.starts_with("incomplete foreground tree") {
        return "incomplete_tree".into();
    }
    if msg.starts_with("no element ") {
        return "ref_missing".into();
    }
    if msg == "target is not a focusable editor" {
        return "not_editor".into();
    }
    if msg == "target changed" {
        return "target_changed".into();
    }
    if msg.contains("no text field took the focus") {
        return "no_responder".into();
    }
    if let Some((_, tail)) = msg.rsplit_once(" miss=") {
        let code = tail.split_whitespace().next().unwrap_or("");
        if !code.is_empty() && code.len() <= 24 && code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
            return format!("miss_{code}");
        }
    }
    if msg.starts_with("could not confirm focus on ") {
        return "mismatch".into();
    }
    "other".into()
}

fn type_result(inst: &Instance, target: Option<&str>, text: &str, clear: bool, submit: bool, keys: bool, after: After) -> Result<(Outcome, bool)> {
    let write = |e: &El, f: &Value| {
        let sock = ax::foreground_socket(inst, e.pid).ok_or_else(|| anyhow::anyhow!("missing foreground endpoint"))?;
        let mode = input_mode(e, f)?;
        let send = |req: &Value| ax::ask(&sock, req, FOCUS_WAIT).ok().flatten();
        if mode == "secure" {
            return deliver_protected(e, f, text, clear, submit, keys, send);
        }
        // A leading Return consumes a fresh grant during its key check.
        let mut grant = (!text.starts_with('\n') || clear).then(|| f.clone());
        let step = |data: &str, clear: bool| -> Result<bool> {
            let fresh = grant.take().or_else(|| focus_for(inst, e)).ok_or_else(|| anyhow::anyhow!("focus changed"))?;
            anyhow::ensure!(input_mode(e, &fresh)? == mode && fresh["oid"] == f["oid"], "input changed");
            guarded_insert(e, &fresh, data, clear, false, false, send).map_err(|_| anyhow::Error::new(ProtectedDeliveryError))
        };
        let redact = deliver_plain(mode, text, clear, submit, keys, step, |c, hardware| {
            let chars = c.map(|c| c.to_string()).unwrap_or_default();
            anyhow::ensure!(crate::health::probe_socket(&inst.sock, Duration::from_millis(500)).ready(), "keyboard unavailable");
            ax::type_text_checked(inst, &chars, false, c.is_none(), hardware, After::None, || {
                let scene = ax::snapshot(inst, SnapOpts::default()).map_err(|_| anyhow::anyhow!("key ownership unknown"))?;
                let current = scene.get(&e.r).filter(|x| x.pid == e.pid && x.oid == e.oid && x.role == e.role && x.key == e.key && x.web == e.web)
                    .ok_or_else(|| anyhow::anyhow!("key destination changed"))?;
                anyhow::ensure!(!scene.foreground_incomplete && !scene.overlay && !scene.locked && current.enabled
                    && scene.front.iter().find(|b| b.as_str() != "com.apple.InputUI") == Some(&e.app)
                    && !current.covered && !current.offscreen && current.focused
                    && !scene.elements.iter().any(|x| x.focused && editor(x) && (x.pid != e.pid || x.oid != e.oid)),
                    "key ownership unknown");
                let fresh = focus_for(inst, current).ok_or_else(|| anyhow::anyhow!("key destination lost focus"))?;
                anyhow::ensure!(fresh["oid"] == f["oid"] && input_mode(e, &fresh)? == mode, "key destination changed");
                anyhow::ensure!(!guarded_insert(e, &fresh, "", false, false, true, send)?, "key destination protected");
                Ok(())
            })
                .map_err(|_| anyhow::anyhow!("key delivery failed"))?;
            if hardware && c.is_none() {
                // The OS dispatches the key asynchronously. Let its handler run before binding the next chunk.
                std::thread::sleep(Duration::from_millis(400));
            }
            Ok(())
        })?;
        if redact {
            let mut reply = protected_reply(e, text);
            if submit || text.contains('\n') { reply.did.push_str(", Return pressed"); }
            return Ok((reply, true));
        }
        let returns = text.matches('\n').count() + usize::from(submit);
        let suffix = match returns {
            0 => String::new(),
            1 => ", Return pressed".into(),
            n => format!(", Return pressed {n} times"),
        };
        let did = format!("typed {} into {}{}", ax::quote(text), e.brief().trim_end(), suffix);
        Ok((ax::outcome(inst, did, ax::last(inst), after), false))
    };
    if let Some(t) = target.filter(|t| !t.trim().is_empty()) {
        let (e, _) = tap_focus(inst, t).map_err(|err| anyhow::anyhow!("could not confirm focus on target reason={}", tap_focus_reason(&err)))?;
        let snap = ax::snapshot(inst, SnapOpts::default()).map_err(|_| anyhow::anyhow!("foreground snapshot unavailable"))?;
        let current = snap.get(&e.r).filter(|x| x.pid == e.pid && x.oid == e.oid && x.key == e.key && x.role == e.role && x.web == e.web
            && x.enabled && !x.covered && !x.offscreen).ok_or_else(|| anyhow::anyhow!("target changed"))?;
        if snap.foreground_incomplete || snap.overlay || snap.locked || snap.elements.iter().any(|x| (x.pid != e.pid || x.oid != e.oid) && x.focused && editor(x)) {
            bail!("cannot establish target ownership");
        }
        let f = focus_for(inst, current).ok_or_else(|| anyhow::anyhow!("missing target focus reply"))?;
        return write(current, &f);
    }
    let snap = ax::snapshot(inst, SnapOpts::default()).map_err(|_| anyhow::anyhow!("foreground snapshot unavailable"))?;
    route_untargeted(&snap, |e| focus_for(inst, e), write)
}

/// ", Return pressed..." of type_text's line
#[cfg(test)]
fn returns(did: &str) -> String {
    did.find(", Return pressed").map(|i| did[i..].to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------------------
// Fields by what is written next to them, and `fill`

fn is_field(e: &El) -> bool {
    editor(e)
}

/// How far a field is from a label beside it: to its right on the same row (closest first), else below it in the same
/// column (after every field on the row); None: not beside it
fn beside(l: &El, f: &El) -> Option<f64> {
    let [lx, ly, lw, lh] = l.frame;
    let [fx, fy, fw, fh] = f.frame;
    let (lc, fc) = (ly + lh / 2.0, fy + fh / 2.0);
    if fx >= lx + lw - 4.0 && (lc - fc).abs() < fh.max(lh) / 2.0 + 4.0 {
        return Some(fx - (lx + lw));
    }
    // above it: left-aligned with it and close (a title over a row that starts with its own label is not one)
    if fy >= ly + lh - 4.0 && fy - (ly + lh) < 30.0 && (fx - lx).abs() < 12.0 && fw > 0.0 {
        return Some(1000.0 + fy - (ly + lh));
    }
    None
}

/// The text field a target means: a ref / id: / point as everywhere; text: a field whose label, placeholder (simax
/// gives an unlabelled field its placeholder as label), identifier or value matches, else the field beside a label
/// that matches ("Email" written left of, or above, a field with nothing in it), else whatever matches
pub fn find_field(snap: &Snapshot, target: &str) -> Result<El> {
    let t = ax::parse_target(target);
    if !matches!(t, Target::Text(_)) {
        return ax::find(snap, target).cloned();
    }
    let usable = |e: &&El| !e.covered;
    // a field whose own text matches well (exact, id / value, prefix), then the field beside a label that does, then a
    // field whose text only contains it ("Name" in "Username" comes after the field next to "Name")
    if let Some(e) = ax::find_all_q(snap, &t, 2).into_iter().filter(usable).find(|e| is_field(e)) {
        return Ok(e.clone());
    }
    for l in ax::find_all_q(snap, &t, 2).into_iter().filter(usable).filter(|e| !is_field(e)) {
        let near =
            snap.elements.iter().filter(|f| is_field(f) && f.pid == l.pid && !f.covered && f.offscreen == l.offscreen).filter_map(|f| beside(l, f).map(|d| (d, f))).min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, f)) = near {
            return Ok(f.clone());
        }
    }
    if let Some(e) = ax::find_all_q(snap, &t, 3).into_iter().filter(usable).find(|e| is_field(e)) {
        return Ok(e.clone());
    }
    ax::find(snap, target).cloned()
}

/// The field for a target on screen now; one scrolled out of view (`snapshot all`) is scrolled into view first
pub fn field_el(inst: &Instance, target: &str) -> Result<El> {
    let snap = ax::snapshot(inst, SnapOpts::default())?;
    anyhow::ensure!(!snap.foreground_incomplete, "incomplete foreground tree ({})", snap.incomplete_reason.as_deref().unwrap_or("unknown"));
    let here = find_field(&snap, target);
    if here.as_ref().is_ok_and(is_field) || !matches!(ax::parse_target(target), Target::Text(_)) {
        return here;
    }
    // no field on screen matches: a field scrolled out of view does (also over a text on screen that only contains
    // the words, as a form's summary line does)
    let all = ax::snapshot(inst, SnapOpts { all: true, ..Default::default() })?;
    anyhow::ensure!(!all.foreground_incomplete, "incomplete foreground tree ({})", all.incomplete_reason.as_deref().unwrap_or("unknown"));
    let e = match find_field(&all, target) {
        Ok(e) if is_field(&e) => e,
        _ => return here,
    };
    if !e.offscreen {
        return Ok(e);
    }
    ax::bring_into_view(inst, &e)?;
    let now = ax::snapshot(inst, SnapOpts::default())?;
    anyhow::ensure!(!now.foreground_incomplete, "incomplete foreground tree ({})", now.incomplete_reason.as_deref().unwrap_or("unknown"));
    now.get(&e.r).filter(|x| x.pid == e.pid && x.oid == e.oid).cloned().ok_or_else(|| anyhow::anyhow!("{target:?} scrolled into view, then not found"))
}

fn is_control(e: &El) -> bool {
    !matches!(e.role.as_str(), "text" | "heading" | "image" | "element" | "webview")
}

/// A control a target means (a submit button): the best match on screen when it is one; else a control that matches
/// as well and is scrolled out of view (a form's button far down, below a title with the same words), scrolled in
pub fn control_el(inst: &Instance, target: &str) -> Result<El> {
    let snap = ax::snapshot(inst, SnapOpts::default())?;
    let here = ax::find(&snap, target).cloned();
    if here.as_ref().is_ok_and(is_control) || !matches!(ax::parse_target(target), Target::Text(_)) {
        return here;
    }
    let all = ax::snapshot(inst, SnapOpts { all: true, ..Default::default() })?;
    let Some(e) = ax::find_all_q(&all, &ax::parse_target(target), 2).into_iter().find(|e| is_control(e) && !e.covered).cloned() else { return here };
    if !e.offscreen {
        return Ok(e);
    }
    let t = ax::parse_target(target);
    // in view and away from the screen's edges (a touch in the bottom strip is the home indicator's)
    let inside = |s: &Snapshot, x: &El| {
        !x.offscreen && {
            let cy = x.frame[1] + x.frame[3] / 2.0;
            cy > 50.0 && cy < s.screen.1 - 50.0
        }
    };
    let found = |s: &Snapshot| s.get(&e.r).filter(|x| inside(s, x)).cloned().or_else(|| ax::find_all_q(s, &t, 2).into_iter().find(|x| is_control(x) && inside(s, x)).cloned());
    let _ = ax::scroll_into_view(inst, &e);
    let now = ax::snapshot(inst, SnapOpts::default())?;
    if let Some(x) = found(&now) {
        return Ok(x);
    }
    // the app said it scrolled and did not (a SwiftUI button's accessibilityScrollToVisible): scroll toward it
    let dir = if e.frame[1] > now.screen.1 / 2.0 { "down" } else { "up" };
    for i in 0..10 {
        ax::scroll(inst, dir, if i == 0 { 0.6 } else { 0.3 }, None, After::None)?;
        ax::settle(inst, Duration::from_millis(200), Duration::from_millis(1500));
        let now = ax::snapshot(inst, SnapOpts::default())?;
        if let Some(x) = found(&now) {
            return Ok(x);
        }
    }
    bail!("{target:?} is out of view and scrolling {dir} did not bring it in")
}

/// The top of the software keyboard on screen (its keys' and suggestion bar's), when it is up
fn keyboard_top(s: &Snapshot) -> Option<f64> {
    if !ax::software_keyboard_up(s) {
        return None;
    }
    let keys = s.elements.iter().filter(|e| e.role == "key").map(|e| e.frame[1]).fold(f64::MAX, f64::min);
    let win = s.elements.iter().filter(|e| e.window.contains("Keyboard")).map(|e| e.frame[1]).fold(f64::MAX, f64::min);
    // the suggestion bar above the keys is not always listed: count it in
    Some(win.min(keys - 50.0))
}

/// An element under the software keyboard (a button below a form, a field low on the page) is scrolled up clear of
/// it before a tap: a touch there would hit the keyboard (its suggestion bar typed a word into the field). Answers the
/// element where it is now.
pub fn clear_of_keyboard(inst: &Instance, e: El) -> Result<El> {
    for _ in 0..3 {
        let s = ax::snapshot(inst, SnapOpts::default())?;
        let cur = s.get(&e.r).cloned().unwrap_or_else(|| e.clone());
        let Some(top) = keyboard_top(&s) else { return Ok(cur) };
        if cur.window.contains("Keyboard") || cur.role == "key" {
            return Ok(cur);
        }
        let cy = cur.frame[1] + cur.frame[3] / 2.0;
        if cy < top - 8.0 {
            return Ok(cur);
        }
        // Drag strictly inside the visible corridor above the software keyboard ([0.15*H, min(top-20, 0.85*H)])
        // so the gesture never lands on keyboard keys or the suggestion bar.
        let h = s.screen.1.max(1.0);
        let y_min = (0.15 * h).min(top - 24.0).max(20.0);
        let y_start = (top - 20.0).min(0.85 * h).max(y_min);
        let want_delta = (cy - (top - 60.0)).clamp(h * 0.08, (y_start - y_min).max(16.0));
        let y_end = (y_start - want_delta).max(y_min);
        let x = s.screen.0 * 0.5;
        ax::drag(inst, s.space(), (x, y_start), (x, y_end), 320, 80);
        ax::settle(inst, Duration::from_millis(200), Duration::from_millis(1500));
    }
    let s = ax::snapshot(inst, SnapOpts::default())?;
    let cur = s.get(&e.r).cloned().unwrap_or(e);
    match keyboard_top(&s) {
        Some(top) if cur.frame[1] + cur.frame[3] / 2.0 >= top - 8.0 => {
            bail!("@{} {} is under the keyboard and the content does not scroll it up", cur.r, cur.label.as_deref().map(ax::quote).unwrap_or_default())
        }
        _ => Ok(cur),
    }
}

/// One field of `fill`
#[derive(Debug, Clone, Deserialize)]
pub struct FillField {
    pub target: String,
    pub text: String,
    /// empty it first (default: yes; false appends)
    #[serde(default)]
    pub clear: Option<bool>,
}

/// After the last field: nothing, the Return key, or a tap on a button
#[derive(Debug, Clone)]
pub enum Submit {
    None,
    Return,
    Tap(String),
}

impl Submit {
    /// MCP `submit`: true (Return), a target (a tap), false / absent
    pub fn of(v: &Value) -> Submit {
        match v {
            Value::Bool(true) => Submit::Return,
            Value::String(s) if s == "return" || s == "true" => Submit::Return,
            Value::String(s) if !s.is_empty() && s != "false" => Submit::Tap(s.clone()),
            _ => Submit::None,
        }
    }
}

/// Fills a form: per field, in order, tap it (scrolled into view first), wait for its focus, type (clearing it first
/// unless clear=false); then submit. Stops at the first field that fails, saying which ones were filled.
pub fn fill(inst: &Instance, fields: &[FillField], submit: &Submit, after: After) -> Result<Outcome> {
    anyhow::ensure!(!fields.is_empty(), "fill: fields required ([{{target, text}}, ...])");
    let before = ax::last(inst);
    let mut done: Vec<String> = vec![];
    let mut protected = false;
    for (i, fl) in fields.iter().enumerate() {
        let r = type_result(inst, Some(&fl.target), &fl.text, fl.clear.unwrap_or(true), false, false, After::None);
        match r {
            Ok((o, sensitive)) => {
                protected |= sensitive;
                if !protected { done.push(format!("{}. {}: {}", i + 1, fl.target, o.did)); }
            }
            Err(e) if protected || e.is::<ProtectedDeliveryError>() => bail!("fill interrupted at field {}", i + 1),
            Err(e) => {
                let so_far = if done.is_empty() { String::new() } else { format!("\nfilled before it:\n{}", done.join("\n")) };
                bail!("fill: field {} ({:?}): {e:#}{so_far}", i + 1, fl.target);
            }
        }
    }
    match submit {
        Submit::None => {}
        Submit::Return => {
            let (_, sensitive) = type_result(inst, None, "", false, true, false, After::None).map_err(|_| anyhow::anyhow!("fill Return failed"))?;
            protected |= sensitive;
            done.push("Return pressed".into());
        }
        Submit::Tap(t) => {
            let e = control_el(inst, t).map_err(|_| anyhow::anyhow!("fill submit target unavailable"))?;
            let e = clear_of_keyboard(inst, e).map_err(|_| anyhow::anyhow!("fill submit target obstructed"))?;
            let o = ax::tap(inst, &format!("@{}", e.r), 80, After::None).map_err(|_| anyhow::anyhow!("fill submit failed"))?;
            done.push(o.did);
        }
    }
    if protected {
        return Ok(Outcome { did: format!("filled {} fields", fields.len()), ..Default::default() });
    }
    Ok(ax::outcome(inst, format!("filled {} field(s):\n{}", fields.len(), done.join("\n")), before, after))
}

// ---------------------------------------------------------------------------------------------------------------------
// drag and set_value

/// A point a target stands for: "x,y" / "x y" in points, or an element's centre (scrolled into view first). Answers
/// the point, the touch space it is in and how to name it.
fn point_of(inst: &Instance, target: &str) -> Result<((f64, f64), ax::Space, String)> {
    if let Target::Point(x, y) = ax::parse_target(target) {
        return Ok(((x, y), ax::front_space(inst), format!("({x:.0},{y:.0})")));
    }
    let (mut e, mut snap) = ax::resolve(inst, target)?;
    if e.offscreen {
        ax::bring_into_view(inst, &e)?;
        snap = ax::snapshot(inst, SnapOpts::default())?;
        e = snap.get(&e.r).cloned().ok_or_else(|| anyhow::anyhow!("{target:?} scrolled into view, then not found"))?;
    }
    anyhow::ensure!(!e.covered, "@{} is under another app's window", e.r);
    let sp = snap.space_of(&e);
    let c = e.center(sp.size);
    Ok((c, sp, e.brief().trim_end().to_string()))
}

/// Drag from one place to another (an element or a point each): press, hold `hold_ms` still (600 by default: long
/// enough to lift a list row, a drag-and-drop item or a home screen icon), move there over `ms`, rest a moment
/// (so the target sees the item over it), lift.
pub fn drag(inst: &Instance, from: &str, to: &str, hold_ms: u64, ms: u64, after: After) -> Result<Outcome> {
    anyhow::ensure!(!matches!(inst.platform.as_str(), "tvos" | "xros"), "drag needs a touchscreen (an Apple TV and a Vision Pro have none)");
    let before = ax::last(inst);
    let (a, sp, wa) = point_of(inst, from)?;
    let (b, _, wb) = point_of(inst, to)?;
    let (na, nb) = (sp.norm(a.0, a.1), sp.norm(b.0, b.1));
    let mut h = ax::hid_for(inst, sp);
    let still = |h: &mut crate::hid::Hid, p: (f32, f32), d: u64| {
        // a still finger keeps reporting (a digitizer does at its scan rate)
        let end = Instant::now() + Duration::from_millis(d);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(30));
            h.touch("move", p.0, p.1, None);
        }
    };
    h.touch("down", na.0, na.1, None);
    still(&mut h, na, hold_ms);
    let n = (ms / 16).max(4);
    for i in 1..=n {
        std::thread::sleep(Duration::from_millis(ms / n));
        // ease in and out: a lifted item follows a finger that starts and stops gently
        let t = i as f32 / n as f32;
        let f = t * t * (3.0 - 2.0 * t);
        h.touch("move", na.0 + (nb.0 - na.0) * f, na.1 + (nb.1 - na.1) * f, None);
    }
    // rest over the target: a drop target sees the item hover (a drop session's proposal) before the lift
    still(&mut h, nb, 600);
    h.touch("up", nb.0, nb.1, None);
    Ok(ax::outcome(inst, format!("dragged {wa} to {wb} ({hold_ms} ms hold, {ms} ms move)"), before, after))
}

/// What a control is and the values it takes (simax `control`)
pub fn control_info(inst: &Instance, e: &El) -> Result<Value> {
    anyhow::ensure!(!e.web, "@{} is web content: tap it or type into it", e.r);
    let v = ax::ask_pid(inst, e.pid, &json!({"op": "control", "oid": e.oid}), Duration::from_secs(4))?;
    if let Some(err) = v["error"].as_str() {
        bail!("@{}: {err}", e.r);
    }
    Ok(v)
}

/// Sets a control to a value in the app (simax `setvalue`): a slider (a number in its range, or "50%"), a switch
/// (on / off), a stepper (a number: one step at a time), a segmented control (a segment's title), a wheel picker (a
/// row's title per wheel: "Apple" or ["10", "30"] / "10, 30"), a date picker (2026-05-01, 2026-05-01T14:30, 14:30), or
/// any adjustable element (increment / decrement until its value reads so). The app hears it as from a touch: the
/// control's value-changed actions, the picker delegate's didSelectRow.
pub fn set_value(inst: &Instance, target: &str, value: &Value, after: After) -> Result<Outcome> {
    let before = ax::last(inst);
    let (e, _) = ax::resolve(inst, target)?;
    anyhow::ensure!(!e.web, "@{} is web content: set_value works on the app's own controls (tap / type into web forms)", e.r);
    let v = match value {
        Value::String(_) | Value::Array(_) => value.clone(),
        Value::Bool(b) => json!(if *b { "on" } else { "off" }),
        Value::Number(n) => json!(n.to_string()),
        _ => bail!("value: a string, number, bool or a list (one per picker wheel)"),
    };
    let r = ax::ask_pid(inst, e.pid, &json!({"op": "setvalue", "oid": e.oid, "value": v}), Duration::from_secs(6))?;
    let what = e.brief();
    if r["kind"] == "picker" && r["titles"] == false && r["error"].is_string() {
        if let Some(want) = v.as_str() {
            return untitled_wheel(inst, &e, want, &r, before, after);
        }
    }
    if r["kind"] == "stepper" && r["swiftui"] == true && r["error"].is_string() {
        if let Some(want) = v.as_str().and_then(|x| x.trim().parse::<f64>().ok()) {
            return swiftui_stepper(inst, &e, want, before, after);
        }
    }
    if let Some(err) = r["error"].as_str() {
        bail!("set_value {}: {err}", what.trim_end());
    }
    let kind = r["kind"].as_str().unwrap_or("control");
    let shown = |x: &Value| match x {
        Value::String(s) => ax::quote(s),
        Value::Null => "?".into(),
        o => o.to_string(),
    };
    let mut did = match r["steps"].as_i64() {
        Some(n) => format!("stepped {} ({kind}) {n:+} time(s){}", what.trim_end(), r["value"].as_f64().map(|v| format!(", now {v}")).unwrap_or_default()),
        None => format!("set {} ({kind}) from {} to {}", what.trim_end(), shown(&r["was"]), shown(&r["value"])),
    };
    if let Some(n) = r["note"].as_str() {
        did += &format!(" ({n})");
    }
    Ok(ax::outcome(inst, did, before, after))
}

/// A wheel whose rows have no titles (SwiftUI's): each row selected quietly (the app's delegate not told) and read
/// back from the wheel's accessibility value until one reads `want`; then that row selected for real (the delegate
/// hears it, as at the end of a scroll). Starts after the current row and goes round.
fn untitled_wheel(inst: &Instance, e: &El, want: &str, info: &Value, before: Option<Snapshot>, after: After) -> Result<Outcome> {
    let n = info["rows"].as_u64().unwrap_or(0) as usize;
    let cur = info["row"].as_u64().unwrap_or(0) as usize;
    anyhow::ensure!(n > 0, "set_value @{}: the wheel has no rows", e.r);
    let w = ax::fold(want.trim());
    let read = || ax::snapshot(inst, SnapOpts::default()).ok().and_then(|s| s.get(&e.r).cloned()).and_then(|x| x.value.or(x.label)).unwrap_or_default();
    let was = read();
    let mut seen = vec![];
    let ask = |row: usize, quiet: bool| -> Result<Value> {
        let r = ax::ask_pid(inst, e.pid, &json!({"op": "setvalue", "oid": e.oid, "value": format!("#{row}"), "quiet": quiet}), Duration::from_secs(4))?;
        if let Some(err) = r["error"].as_str() {
            bail!("set_value @{}: {err}", e.r);
        }
        Ok(r)
    };
    for k in 0..n.min(400) {
        let row = (cur + k) % n;
        if k > 0 {
            ask(row, true)?;
            ax::settle(inst, Duration::from_millis(100), Duration::from_millis(800));
        }
        let v = if k == 0 { was.clone() } else { read() };
        let l = ax::fold(v.trim());
        if !l.is_empty() && (l == w || l.starts_with(&format!("{w},")) || ax::holds_at(&l, &w, true)) {
            ask(row, false)?;
            let did = format!("set @{} (picker wheel, row {row} of {n}) from {} to {}", e.r, ax::quote(&was), ax::quote(&v));
            return Ok(ax::outcome(inst, did, before, after));
        }
        seen.push(v);
    }
    // not there: back where it was, quietly
    let _ = ask(cur, true);
    bail!("set_value @{}: picker wheel: no row {want:?} (rows: {})", e.r, seen.iter().map(|x| ax::quote(x)).collect::<Vec<_>>().join(", "))
}

/// The count a SwiftUI stepper shows in its label ("Count: 4, Increment" -> 4): its first number
fn shown_number(e: &El) -> Option<f64> {
    let t = format!("{} {}", e.label.as_deref().unwrap_or(""), e.value.as_deref().unwrap_or(""));
    let mut num = String::new();
    for c in t.chars() {
        if c.is_ascii_digit() || (c == '.' && !num.is_empty()) || (c == '-' && num.is_empty()) {
            num.push(c);
        } else if !num.is_empty() && num != "-" {
            break;
        } else {
            num.clear();
        }
    }
    num.trim_end_matches('.').parse().ok()
}

/// A SwiftUI Stepper to an absolute count: its UIStepper only says + or -, the count lives in the app. Steps toward
/// the count its label shows (re-read after each round; the step size is learnt from the first round).
fn swiftui_stepper(inst: &Instance, e: &El, want: f64, before: Option<Snapshot>, after: After) -> Result<Outcome> {
    anyhow::ensure!(want.is_finite(), "set_value @{}: invalid stepper target {want}", e.r);
    let read = || ax::snapshot(inst, SnapOpts::default()).ok().and_then(|s| s.get(&e.r).cloned()).and_then(|x| shown_number(&x)).filter(|v| v.is_finite());
    let Some(start) = read().or_else(|| shown_number(e).filter(|v| v.is_finite())) else {
        bail!("set_value @{}: a SwiftUI stepper whose label shows no number: its count is the app's; step it with value \"+N\" / \"-N\"", e.r)
    };
    let mut cur = start;
    let mut step = 1.0;
    for _ in 0..6 {
        if (cur - want).abs() < step / 2.0 {
            let did = format!("set @{} (SwiftUI stepper) from {start} to {cur}", e.r);
            return Ok(ax::outcome(inst, did, before, after));
        }
        let raw_n = ((want - cur) / step).round();
        anyhow::ensure!(raw_n.is_finite(), "set_value @{}: stepper delta overflow", e.r);
        let n = (raw_n.clamp(-200.0, 200.0)) as i64;
        if n == 0 {
            break;
        }
        let r = ax::ask_pid(inst, e.pid, &json!({"op": "setvalue", "oid": e.oid, "value": format!("{n:+}")}), Duration::from_secs(10))?;
        if let Some(err) = r["error"].as_str() {
            bail!("set_value @{}: {err}", e.r);
        }
        ax::settle(inst, Duration::from_millis(150), Duration::from_millis(1500));
        let Some(now) = read() else { bail!("set_value @{}: its label lost its number after stepping", e.r) };
        if now == cur {
            bail!("set_value @{}: the stepper is at {now} and does not go further toward {want} (its range ends there?)", e.r);
        }
        step = ((now - cur) / n as f64).abs().max(f64::EPSILON);
        cur = now;
    }
    bail!("set_value @{}: reached {cur}, not {want}", e.r)
}

// ---------------------------------------------------------------------------------------------------------------------
// expect

/// What `expect` (and `wait_for` with conditions) checks of the elements a target matches
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Expect {
    /// false: no element matches (with other conditions: none matches them all)
    #[serde(default)]
    pub exists: Option<bool>,
    /// the label is this (case and space blind)
    #[serde(default)]
    pub label: Option<String>,
    /// the value is this
    #[serde(default)]
    pub value: Option<String>,
    /// the label or the value contains this
    #[serde(default)]
    pub contains: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub focused: Option<bool>,
    /// exactly this many elements match (and meet the other conditions)
    #[serde(default)]
    pub count: Option<usize>,
}

fn norm(s: &str) -> String {
    ax::fold(s).trim().to_string()
}

impl Expect {
    /// Read from a tool's arguments (strings "true" / "false" taken for booleans)
    pub fn of(a: &Value) -> Expect {
        let b = |k: &str| a[k].as_bool().or_else(|| a[k].as_str().and_then(|s| s.parse().ok()));
        let t = |k: &str| a[k].as_str().map(String::from).or_else(|| a[k].as_f64().map(|n| n.to_string()));
        Expect {
            exists: b("exists"),
            label: t("label"),
            value: t("value"),
            contains: t("contains"),
            enabled: b("enabled"),
            selected: b("selected"),
            focused: b("focused"),
            count: a["count"].as_u64().map(|n| n as usize),
        }
    }

    /// Any condition beyond "it is there"
    pub fn conditions(&self) -> bool {
        self.label.is_some() || self.value.is_some() || self.contains.is_some() || self.enabled.is_some() || self.selected.is_some() || self.focused.is_some() || self.count.is_some()
    }

    /// Why `e` does not meet the conditions (None: it does)
    fn miss(&self, e: &El) -> Option<String> {
        let l = e.label.as_deref().unwrap_or("");
        let v = e.value.as_deref().unwrap_or("");
        if let Some(x) = &self.label {
            if norm(l) != norm(x) {
                return Some(format!("label is {}, not {}", ax::quote(l), ax::quote(x)));
            }
        }
        if let Some(x) = &self.value {
            if norm(v) != norm(x) {
                return Some(format!("value is {}, not {}", ax::quote(v), ax::quote(x)));
            }
        }
        if let Some(x) = &self.contains {
            if !norm(l).contains(&norm(x)) && !norm(v).contains(&norm(x)) {
                return Some(format!("neither label {} nor value {} contains {}", ax::quote(l), ax::quote(v), ax::quote(x)));
            }
        }
        for (want, have, name) in [(self.enabled, e.enabled, "enabled"), (self.selected, e.selected, "selected"), (self.focused, e.focused, "focused")] {
            if let Some(w) = want {
                if w != have {
                    return Some(format!("{}{name}", if have { "" } else { "not " }));
                }
            }
        }
        None
    }

    fn describe(&self, target: &str) -> String {
        let mut v = vec![];
        if self.exists == Some(false) {
            v.push("gone".to_string());
        }
        if let Some(x) = &self.label {
            v.push(format!("label {}", ax::quote(x)));
        }
        if let Some(x) = &self.value {
            v.push(format!("value {}", ax::quote(x)));
        }
        if let Some(x) = &self.contains {
            v.push(format!("contains {}", ax::quote(x)));
        }
        for (w, n) in [(self.enabled, "enabled"), (self.selected, "selected"), (self.focused, "focused")] {
            if let Some(w) = w {
                v.push(format!("{}{n}", if w { "" } else { "not " }));
            }
        }
        if let Some(n) = self.count {
            v.push(format!("count {n}"));
        }
        format!("{target:?}{}", if v.is_empty() { String::new() } else { format!(" {}", v.join(", ")) })
    }
}

/// The elements on screen a target matches for `expect`: as `find` / tap (text: exact, id / value, prefix, then a part
/// of the label or value), plus, when the
/// conditions are about a field, the field beside a label that matches (`expect "Email" value=...`)
fn expect_matches(snap: &Snapshot, target: &str, x: &Expect) -> Vec<El> {
    let t = ax::parse_target(target);
    // as tap matches: exact, then prefix, then a part of the label (or value), best first
    let mut v: Vec<El> = ax::find_all(snap, &t).into_iter().filter(|e| !e.offscreen && !e.covered).cloned().collect();
    if (x.value.is_some() || x.focused.is_some()) && !v.iter().any(is_field) {
        if let Ok(f) = find_field(snap, target) {
            if is_field(&f) && !f.offscreen && !v.iter().any(|e| e.r == f.r) {
                v.insert(0, f);
            }
        }
    }
    v
}

/// Levenshtein distance over chars, for "nearest by text"
fn distance(a: &str, b: &str) -> usize {
    crate::ocr::levenshtein(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>())
}

/// The elements whose label reads most like `text` (a typo, other words around it)
fn nearest<'a>(snap: &'a Snapshot, text: &str, n: usize) -> Vec<&'a El> {
    let t = norm(text);
    let mut v: Vec<(f64, &El)> = snap
        .elements
        .iter()
        .filter(|e| !e.offscreen && e.layer != "status")
        .filter_map(|e| {
            let l = norm(e.label.as_deref().or(e.value.as_deref()).unwrap_or(""));
            if l.is_empty() {
                return None;
            }
            // the best part of the label of the target's length (a word in a sentence), or the whole
            let words: Vec<&str> = l.split(' ').collect();
            let k = t.split(' ').count().max(1);
            let t_chars = t.chars().count();
            let mut best = distance(&l, &t) as f64 / l.chars().count().max(t_chars).max(1) as f64;
            for w in words.windows(k.min(words.len())) {
                let p = w.join(" ");
                best = best.min(distance(&p, &t) as f64 / p.chars().count().max(t_chars).max(1) as f64);
            }
            (best < 0.6).then_some((best, e))
        })
        .collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v.into_iter().take(n).map(|x| x.1).collect()
}

/// Checks the screen once: pass, and one line saying what was seen
pub fn expect_once(snap: &Snapshot, target: &str, x: &Expect) -> (bool, String) {
    let m = expect_matches(snap, target, x);
    let meets: Vec<&El> = m.iter().filter(|e| x.miss(e).is_none()).collect();
    let line = |e: &El| e.line(snap.screen);
    if x.exists == Some(false) {
        let left: Vec<&El> = if x.conditions() { meets.clone() } else { m.iter().collect() };
        return (left.is_empty(), if left.is_empty() { "none on screen".into() } else { format!("still there: {}", left.iter().map(|e| line(e)).collect::<Vec<_>>().join("; ")) });
    }
    if let Some(n) = x.count {
        return (
            meets.len() == n,
            format!("{} match{}", meets.len(), if meets.is_empty() { String::new() } else { format!(": {}", meets.iter().take(8).map(|e| line(e)).collect::<Vec<_>>().join("; ")) }),
        );
    }
    if let Some(e) = meets.first() {
        return (true, line(e));
    }
    if !m.is_empty() {
        let why: Vec<String> = m.iter().take(5).map(|e| format!("{} ({})", line(e), x.miss(e).unwrap_or_default())).collect();
        return (false, format!("found, but: {}", why.join("; ")));
    }
    let near = match ax::parse_target(target) {
        Target::Text(t) => nearest(snap, &t, 3),
        Target::Role(r, t) => nearest(snap, &t, 8).into_iter().filter(|e| ax::role_is(&e.role, &r)).take(3).collect(),
        _ => vec![],
    };
    (false, if near.is_empty() { "nothing matches".into() } else { format!("nothing matches; nearest by text: {}", near.iter().map(|e| line(e)).collect::<Vec<_>>().join("; ")) })
}

/// `expect`: checks the screen; with a timeout, waits (on new frames) for it to become true. Ok: it passed (the answer
/// says what matched); Err: it failed, saying what was found instead (or the nearest by text).
pub fn expect(inst: &Instance, target: &str, x: &Expect, timeout: Duration) -> Result<Outcome> {
    anyhow::ensure!(!target.trim().is_empty(), "expect: target required");
    let t0 = Instant::now();
    let mut ring = Ring::new(&ax::screen_ring(inst));
    loop {
        let seq = ring.seq();
        let snap = ax::snapshot(inst, SnapOpts::default());
        if let Ok(s) = &snap {
            let (ok, what) = expect_once(s, target, x);
            if ok {
                let ms = t0.elapsed().as_millis();
                return Ok(Outcome { did: format!("PASS {} after {ms} ms: {what}", x.describe(target)), screen: Some(s.clone()), ..Default::default() });
            }
            let left = timeout.saturating_sub(t0.elapsed());
            if left.is_zero() {
                bail!("FAIL {}{}: {what}", x.describe(target), if timeout.is_zero() { String::new() } else { format!(" (waited {:.1} s)", timeout.as_secs_f64()) });
            }
        } else if timeout.saturating_sub(t0.elapsed()).is_zero() || snap.as_ref().err().is_some_and(ax::is_off_error) {
            bail!("FAIL {}: no snapshot: {:#}", x.describe(target), snap.err().map(|e| e.to_string()).unwrap_or_default());
        }
        let left = timeout.saturating_sub(t0.elapsed());
        ring.wait(seq, left.min(Duration::from_secs(1)));
        std::thread::sleep(Duration::from_millis(60).min(left));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(oid: &str, frame: [f64; 4]) -> El {
        El { r: "e1".into(), role: "textfield".into(), oid: oid.into(), frame, ..Default::default() }
    }

    #[test]
    fn focus_matches_the_element_or_a_field_inside_it() {
        let f = json!({"focused": true, "text_input": true, "oid": "a1", "inside": ["b2", "c3"], "frame": [10.0, 100.0, 200.0, 30.0], "kind": "textfield"});
        assert!(holds_focus(&el("a1", [0.0, 0.0, 1.0, 1.0]), &f));
        assert!(holds_focus(&el("c3", [0.0, 0.0, 1.0, 1.0]), &f));
        // a SwiftUI node over the field: same place
        assert!(holds_focus(&el("zz", [8.0, 98.0, 204.0, 34.0]), &f));
        // another field below
        assert!(!holds_focus(&el("zz", [8.0, 160.0, 204.0, 34.0]), &f));
        // a button is first responder: no text input
        let b = json!({"focused": true, "text_input": false, "oid": "a1"});
        assert!(!holds_focus(&el("a1", [0.0, 0.0, 1.0, 1.0]), &b));
    }

    #[test]
    fn final_focus_sample_requires_the_target_owner_and_input() {
        let mut field = el("proxy", [16.0, 119.5, 361.0, 34.0]);
        field.pid = 6145;
        field.role = "securefield".into();
        let mut f = json!({"pid": 6145, "oid": "editor", "text_input": true, "kind": "securefield",
                           "privacy": "secure", "frame": [16.0, 120.0, 361.0, 34.0]});
        assert!(target_has_focus(&field, &f));
        f["pid"] = json!(21);
        assert!(!target_has_focus(&field, &f));
        f["pid"] = json!(6145);
        f["kind"] = json!("textfield");
        f["privacy"] = json!("plain");
        assert!(!target_has_focus(&field, &f));
        for oid in ["editor", "wrapper"] {
            field.oid = oid.into();
            f["inside"] = json!(["wrapper"]);
            assert!(!holds_focus(&field, &f));
            assert!(!target_has_focus(&field, &f));
        }
        field.web = true;
        field.focused = true;
        assert!(!target_has_focus(&field, &f));
        f["kind"] = json!("web");
        assert!(!target_has_focus(&field, &f));
        f["privacy"] = json!("unknown");
        assert!(target_has_focus(&field, &f));
    }

    fn secure_scene() -> Snapshot {
        serde_json::from_str(include_str!("../tests/data/ios-27-2-secure-focus.json")).unwrap()
    }

    fn bound_secure(e: &El) -> Value {
        json!({"focused":true, "pid":e.pid, "text_input":true, "privacy":"secure", "kind":"securefield",
               "oid":"live-editor", "expected_oid":e.oid, "input_binding":"grant"})
    }

    #[test]
    fn incomplete_owners_block_a_bindable_editor_and_final_insert_privacy_controls_attachments() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("ax-write-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let inst = Instance {
            id: "fixture".into(), dir: dir.clone(), name: "fixture".into(), model: String::new(), model_id: String::new(),
            runtime_dir: String::new(), runtime_root: dir.clone(), runtime_present: true, unavailable: None,
            ios: String::new(), platform: "ios".into(), build: String::new(), screen: (100, 200), scale: 1.0, corner: 0.0,
            ring: dir.join("ring"), inner: None, sock: dir.join("hid"), state_dir: dir.clone(), prefix: dir.clone(),
            log_dir: dir.clone(), is_default: false, udid: "fixture".into(), created: 0,
        };
        let live = dir.join("x86sim-ax-fixture-42.sock");
        let missing = dir.join("x86sim-ax-fixture-43.sock");
        let listener = UnixListener::bind(&live).unwrap();
        for sock in [&live, &missing] { std::fs::write(sock.with_extension("fg"), b"app").unwrap(); }
        let secret = "private-input-marker";
        let receiver = std::thread::spawn(move || {
            // A missing, refused, legacy or malformed peer blocks typing before the focus request.
            for round in 0..=12 {
                let secure = matches!(round, 7 | 8);
                let ops: &[&str] = match round {
                    0..=5 => &["tree"],
                    12 => &["tree", "focus"], // unknown initial privacy
                    _ => &["tree", "focus", "insert_bound"],
                };
                for &op in ops {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(req["op"], op);
                    let role = if secure { "securefield" } else { "textfield" };
                    let reply = match op {
                        "tree" => json!({"bundle":"app","pid":42,"state":"active","partial":false,"screen":[100,200],"elements":[
                            {"oid":"x","role":role,"focused":true,"frame":[0,0,50,20]},
                            {"oid":"mirror","role":"text","focused":false,"label":secret,"frame":[0,60,50,20]}]}),
                        "focus" => json!({"kind":role,"privacy":if secure {"secure"} else if round == 12 {"unknown"} else {"plain"}, "pid":42,
                            "focused":true,"text_input":true,"expected_oid":"x","oid":"x","input_binding":"grant"}),
                        _ if round == 11 => json!({"inserted":true,"pid":42,"oid":"x","expected_oid":"x","value":secret}),
                        _ => json!({"inserted":true,"pid":42,"oid":"x","expected_oid":"x","protected":secure || round >= 9,"value":secret}),
                    };
                    writeln!(stream, "{reply}").unwrap();
                }
            }
        });
        for refused in [false, true] {
            if refused { drop(UnixListener::bind(&missing).unwrap()); }
            let error = type_into(&inst, None, secret, false, false, false, After::Full).unwrap_err();
            assert!(error.to_string().contains("foreground input ownership"));
            assert!(!error.to_string().contains(secret));
            assert!(missing.with_extension("fg").exists());
        }
        // The other active owner used to disappear when its empty tree carried no capability.
        std::fs::remove_file(&missing).unwrap();
        let old = UnixListener::bind(&missing).unwrap();
        let owner = std::thread::spawn(move || {
            for flags in [json!({}), json!({"partial":"false"}), json!({"partial":true}),
                          json!({"partial":false,"web_pending":"0"})] {
                let (mut stream, _) = old.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["op"], "tree");
                let mut answer = json!({"bundle":"old","pid":43,"state":"active","elements":[]});
                answer.as_object_mut().unwrap().extend(flags.as_object().unwrap().clone());
                writeln!(stream, "{answer}").unwrap();
            }
        });
        for _ in 0..4 {
            let error = type_into(&inst, None, secret, false, false, false, After::Full).unwrap_err();
            assert!(error.to_string().contains("foreground input ownership"));
        }
        owner.join().unwrap();
        std::fs::remove_file(missing.with_extension("fg")).unwrap();
        let plain = type_into(&inst, None, "ordinary", false, false, false, After::None).unwrap();
        assert!(plain.did.contains("ordinary"));
        // Initially secure, then initially plain with a protected final insert acknowledgment.
        for after in [After::Full, After::Diff, After::Full, After::Diff, After::Full] {
            let reply = ax::type_text(&inst, secret, false, false, false, after).unwrap();
            assert!(reply.screen.is_none() && reply.diff.is_none());
            assert!(!reply.text().contains(secret));
            assert!(!serde_json::to_string(&reply).unwrap().contains(secret));
        }
        let err = ax::type_text(&inst, secret, false, false, false, After::Diff).unwrap_err();
        assert!(err.to_string().contains("cannot confirm input privacy"));
        assert!(!err.to_string().contains(secret));
        receiver.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn protected_reply_omits_mirrored_values_and_secure_deltas() {
        let secret = "private-input-marker";
        let mut scene = secure_scene();
        let before = scene.clone();
        let e = scene.elements.iter_mut().find(|e| e.r == "e11").unwrap();
        e.label = Some(secret.into());
        e.value = Some(secret.into());
        let focus = bound_secure(e);
        let (reply, sensitive) = deliver_protected(e, &focus, secret, false, false, false, |req| {
            Some(json!({"inserted":true, "oid":req["oid"], "pid":e.pid, "expected_oid":e.oid,
                        "value":secret, "screen":secret, "diff":secret}))
        }).unwrap();
        assert!(sensitive);
        let error = deliver_protected(e, &focus, secret, false, false, false, |_| Some(json!({"error":secret}))).unwrap_err();
        assert!(!error.to_string().contains(secret));
        for (submit, keys) in [(true, false), (false, true)] {
            assert!(deliver_protected(e, &focus, secret, false, submit, keys, |_| panic!("unexpected secure key")).is_err());
        }
        assert!(reply.diff.is_none() && reply.screen.is_none());
        assert!(!reply.text().contains(secret));
        assert!(!serde_json::to_string(&reply).unwrap().contains(secret));
        assert!(!scene.diff(&before).contains(secret));
        assert!(!before.diff(&scene).contains(secret));
    }

    #[test]
    fn plain_transports_preserve_component_identity_return_and_hardware_keys() {
        let scene = secure_scene();
        let mut e = scene.get("e13").unwrap().clone();
        e.focused = true;
        e.key = Some("unity:123".into());
        let focus = json!({"kind":"engine","pid":e.pid,"expected_oid":e.oid});
        deliver_plain("unity", "Ada", true, false, false, |text, clear| {
            guarded_insert(&e, &focus, text, clear, false, false, |req| {
                assert_eq!(req["component"], "unity:123");
                assert_eq!(req["text"], "Ada");
                assert_eq!(req["clear"], true);
                Some(json!({"inserted":true,"expected_oid":e.oid}))
            })
        }, |_, _| panic!("unbound engine write")).unwrap();
        e.key = Some("uitk:17.0.1".into());
        let mut toolkit = scene.clone();
        toolkit.front = vec![e.app.clone()];
        toolkit.elements = vec![e.clone()];
        let mode = route_untargeted(&toolkit, |_| Some(focus.clone()), |row, grant| input_mode(row, grant)).unwrap();
        assert_eq!(mode, "unity");
        let protected = guarded_insert(&e, &focus, "", false, false, true, |req| {
            assert_eq!(req["component"], "uitk:17.0.1");
            assert_eq!(req["check"], true);
            Some(json!({"inserted":true,"expected_oid":e.oid,"protected":false}))
        }).unwrap();
        assert!(!protected);
        for (mode, hardware) in [("web", false), ("plain", false), ("unity", false), ("web", true), ("plain", true), ("unity", true)] {
            let mut steps = Vec::new();
            let mut keys = Vec::new();
            deliver_plain(mode, "a\n", false, true, hardware, |s, _| {
                steps.push(s.to_owned());
                Ok(false)
            }, |c, hid| { keys.push((c, hid)); Ok(()) }).unwrap();
            if hardware {
                assert_eq!(keys, vec![(Some('a'), true), (None, true), (None, true)]);
                assert!(steps.is_empty());
            } else {
                assert_eq!(steps, vec!["a"]);
                assert_eq!(keys, vec![(None, mode == "web"); 2]);
            }
        }
    }

    #[test]
    fn uncertain_final_privacy_redacts_and_stops_following_steps() {
        let scene = secure_scene();
        let e = scene.get("e13").unwrap();
        let f = json!({"pid":e.pid,"focused":true,"text_input":true,"oid":e.oid,
                       "expected_oid":e.oid,"kind":"textfield","privacy":"plain","input_binding":"grant"});
        for protected in [Value::Null, json!("false"), json!(true)] {
            let step = |s: &str, clear| guarded_insert(e, &f, s, clear, false, false, |_| {
                Some(json!({"inserted":true,"pid":e.pid,"oid":e.oid,"expected_oid":e.oid,"protected":protected}))
            });
            assert!(deliver_plain("plain", "x", false, false, false, step, |_, _| unreachable!()).unwrap());
            let err = deliver_plain("plain", "x", false, true, false, step, |_, _| unreachable!()).unwrap_err();
            assert!(err.is::<ProtectedDeliveryError>());
        }
    }

    fn add_competing_editor(s: &mut Snapshot) {
        let mut e = s.get("e13").unwrap().clone();
        e.r = "engine".into();
        e.focused = true;
        e.pid = 42;
        e.app = "other.app".into();
        e.key = Some("unity:10".into());
        s.elements.push(e);
    }

    #[test]
    fn secure_wrapper_routes_with_receiver_verified_identity() {
        let mut s = secure_scene();
        s.front.insert(0, "com.apple.InputUI".into());
        route_untargeted(&s, |e| Some(bound_secure(e)), |e, f| {
            assert_eq!((e.r.as_str(), e.pid, e.oid.as_str()), ("e11", 3869, "302b0cd00"));
            guarded_insert(e, f, "example", true, false, false, |req| {
                assert_eq!(req["mode"], "secure");
                assert_eq!(req["oid"], "live-editor");
                assert_eq!(req["expected_oid"], "302b0cd00");
                Some(json!({"inserted":true,"pid":3869,"oid":"live-editor","expected_oid":"302b0cd00"}))
            })
        }).unwrap();
    }

    #[test]
    fn competing_editor_rejects_even_a_matching_secure_reply() {
        let mut s = secure_scene();
        add_competing_editor(&mut s);
        let result = route_untargeted(&s, |e| Some(bound_secure(e)), |_, _| -> Result<()> { panic!("unexpected write") });
        assert_eq!(result.unwrap_err().to_string(), "another process also reports a focused editor");
    }

    #[test]
    fn missing_owner_tree_neither_writes_nor_echoes() {
        let mut s = secure_scene();
        add_competing_editor(&mut s);
        s.elements.retain(|e| e.pid == 42);
        s.front = vec!["other.app".into()];
        s.elements[0].key = None;
        let plain = |e: &El| {
            let mut f = bound_secure(e);
            f["kind"] = json!("textfield");
            f["privacy"] = json!("plain");
            Some(f)
        };
        assert!(route_untargeted(&s, plain, |_, _| Ok(())).is_ok());
        s.foreground_incomplete = true;
        let supplied = "private-input-marker";
        let mut writes = 0;
        let outcome = route_untargeted(&s, |_| panic!("unexpected focus query"), |_, _| {
            writes += 1;
            Ok(supplied.to_owned())
        });
        assert_eq!(writes, 0);
        assert!(!outcome.unwrap_err().to_string().contains(supplied));
    }

    #[test]
    fn bound_insert_requires_a_capability_and_complete_ack() {
        let s = secure_scene();
        let e = s.get("e11").unwrap();
        let mut f = bound_secure(e);
        for reply in [None, Some(json!({"inserted":false})),
                      Some(json!({"inserted":true,"pid":3869,"oid":"live-editor","expected_oid":"another"}))] {
            assert!(guarded_insert(e, &f, "example", false, false, false, |_| reply).is_err());
        }
        f["input_binding"] = Value::Null;
        assert!(guarded_insert(e, &f, "example", false, false, false, |_| panic!("unexpected write")).is_err());
    }

    #[test]
    fn arbitrary_container_never_authorizes_a_bound_editor() {
        let scene = secure_scene();
        let mut target = scene.get("e11").unwrap().clone();
        target.role = "cell".into();
        let focus = bound_secure(&target);
        assert!(guarded_insert(&target, &focus, "secret", false, false, false, |_| panic!("container write")).is_err());
    }

    #[test]
    fn web_requires_a_bound_nonsecure_dom_target() {
        let s = secure_scene();
        let mut e = s.get("e11").unwrap().clone();
        e.web = true;
        e.oid = "view#dom:doc.3".into();
        let mut f = bound_secure(&e);
        f["kind"] = json!("web");
        f["privacy"] = json!("unknown");
        assert!(input_mode(&e, &f).is_err());
        e.role = "textfield".into();
        assert_eq!(input_mode(&e, &f).unwrap(), "web");
        f["expected_oid"] = json!("view#dom:doc.4");
        assert!(input_mode(&e, &f).is_err());
    }

    fn lab(r: &str, role: &str, label: &str, frame: [f64; 4]) -> El {
        El { r: r.into(), role: role.into(), label: (!label.is_empty()).then(|| label.to_string()), frame, oid: r.into(), app: "a".into(), pid: 1, layer: "app".into(), ..Default::default() }
    }

    #[test]
    fn fields_by_placeholder_or_the_label_beside_them() {
        let s = Snapshot {
            screen: (400.0, 800.0),
            elements: vec![
                lab("e1", "text", "Name", [16.0, 100.0, 60.0, 20.0]),
                lab("e2", "textfield", "", [90.0, 95.0, 290.0, 34.0]),
                lab("e3", "textfield", "Email", [16.0, 140.0, 370.0, 34.0]),
                lab("e4", "text", "City", [16.0, 200.0, 60.0, 20.0]),
                lab("e5", "textfield", "", [90.0, 195.0, 290.0, 34.0]),
                lab("e6", "text", "Phone", [16.0, 250.0, 100.0, 20.0]),
                lab("e7", "textfield", "", [16.0, 276.0, 370.0, 34.0]),
                lab("e8", "text", "Sign up", [16.0, 60.0, 100.0, 30.0]),
            ],
            ..Default::default()
        };
        assert_eq!(find_field(&s, "Email").unwrap().r, "e3");
        assert_eq!(find_field(&s, "Name").unwrap().r, "e2");
        assert_eq!(find_field(&s, "city").unwrap().r, "e5");
        // a label above its field
        assert_eq!(find_field(&s, "Phone").unwrap().r, "e7");
        assert_eq!(find_field(&s, "@e5").unwrap().r, "e5");
        // a title above a row that has its own label is no field's label
        assert_eq!(find_field(&s, "Sign up").unwrap().r, "e8");
        assert!(matches!(Submit::of(&json!(true)), Submit::Return));
        assert!(matches!(Submit::of(&json!("Sign Up")), Submit::Tap(_)));
        assert!(matches!(Submit::of(&json!(false)), Submit::None));
    }

    #[test]
    fn numbers_in_stepper_labels() {
        let mut e = lab("e1", "button", "Count: 4, Increment", [0.0; 4]);
        assert_eq!(shown_number(&e), Some(4.0));
        e.label = Some("Temperature -3.5 degrees".into());
        assert_eq!(shown_number(&e), Some(-3.5));
        e.label = Some("Count, Decrement".into());
        assert_eq!(shown_number(&e), None);
    }

    #[test]
    fn expectations() {
        let mut f = lab("e2", "textfield", "", [90.0, 95.0, 290.0, 34.0]);
        f.value = Some("Ann".into());
        f.focused = true;
        let mut b = lab("e9", "button", "Sign Up", [16.0, 400.0, 100.0, 40.0]);
        b.enabled = false;
        let s = Snapshot {
            screen: (400.0, 800.0),
            elements: vec![lab("e1", "text", "Name", [16.0, 100.0, 60.0, 20.0]), f, b, lab("e3", "text", "Item", [0.0, 500.0, 50.0, 20.0]), lab("e4", "text", "Item", [0.0, 530.0, 50.0, 20.0])],
            ..Default::default()
        };
        let x = |v: Value| Expect::of(&v);
        assert!(expect_once(&s, "Name", &x(json!({"value": "ann"}))).0);
        assert!(expect_once(&s, "Name", &x(json!({"focused": true}))).0);
        assert!(!expect_once(&s, "Name", &x(json!({"value": "Bob"}))).0);
        assert!(expect_once(&s, "Sign Up", &x(json!({"enabled": false}))).0);
        let (ok, why) = expect_once(&s, "Sign Up", &x(json!({"enabled": "true"})));
        assert!(!ok && why.contains("not enabled"), "{why}");
        assert!(expect_once(&s, "Item", &x(json!({"count": 2}))).0);
        assert!(!expect_once(&s, "Item", &x(json!({"count": 3}))).0);
        assert!(expect_once(&s, "Nothing here", &x(json!({"exists": false}))).0);
        let (ok, why) = expect_once(&s, "Sign Upp", &x(json!({})));
        assert!(!ok && why.contains("nearest") && why.contains("Sign Up"), "{why}");
        assert!(expect_once(&s, "Sign", &x(json!({"contains": "up"}))).0);
        // a part of a label, as tap finds it
        assert!(expect_once(&s, "ign U", &x(json!({"enabled": false}))).0);
    }

    #[test]
    fn returns_are_kept() {
        assert_eq!(returns("typed \"x\" into UITextField, Return pressed"), ", Return pressed");
        assert_eq!(returns("typed \"x\" into UITextField"), "");
    }

    #[test]
    fn tap_focus_reason_keeps_constant_codes_and_redacts_text() {
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("incomplete foreground tree (fg_partial_elem_nil)")), "fg_partial_elem_nil");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("incomplete foreground tree (SECRET VALUE)")), "incomplete_tree");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("no element @e9 on screen now")), "ref_missing");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("target is not a focusable editor")), "not_editor");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("target changed")), "target_changed");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("tapped textfield \"SecretLabel\", but no text field took the focus within 8.0 s")), "no_responder");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("could not confirm focus on textfield \"SecretLabel\" after 2.0 s; observed CMPTextInputView in pid 99 miss=not_unique_common")), "miss_not_unique_common");
        assert_eq!(tap_focus_reason(&anyhow::anyhow!("could not confirm focus on textfield \"SecretLabel\" after 2.0 s; observed CMPTextInputView in pid 99")), "mismatch");
    }

    #[test]
    fn audio_state_and_interrupt_wire_protocol() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("x86sim-axact-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inst = Instance {
            id: "fixture-audio".into(),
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
            udid: "TEST-AUDIO-UDID".into(),
            created: 0,
        };

        let sock = dir.join("x86sim-ax-TEST-AUDIO-UDID-777.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..5 {
                let (mut s, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["op"].as_str().unwrap_or("") {
                    "audio_state" => json!({
                        "ok": true,
                        "pid": 777,
                        "audio_session": {"category": "AVAudioSessionCategoryPlayback", "sample_rate": 48000.0},
                        "now_playing": {"title": "Fixture Track", "playback_rate": 1.0},
                        "remote_commands": {"play": true, "pause": true, "toggle_play_pause": true}
                    }),
                    "audio_interrupt" => json!({
                        "ok": true,
                        "pid": 777,
                        "phase": req["phase"],
                        "should_resume": req["should_resume"]
                    }),
                    "remote_command" => json!({
                        "ok": true,
                        "pid": 777,
                        "command": req["command"],
                        "via": "MediaRemote"
                    }),
                    _ => json!({"ok": false, "error": "unknown_op"}),
                };
                writeln!(s, "{reply}").unwrap();
            }
        });

        let st = audio_state_pid(&inst, 777).unwrap();
        assert_eq!(st["pid"], 777);
        assert_eq!(st["audio_session"]["category"], "AVAudioSessionCategoryPlayback");
        assert_eq!(st["now_playing"]["title"], "Fixture Track");
        assert_eq!(st["remote_commands"]["play"], true);

        let b = audio_interrupt_pid(&inst, 777, "began", true).unwrap();
        assert_eq!(b["phase"], "began");
        assert_eq!(b["should_resume"], false);

        let e = audio_interrupt_pid(&inst, 777, "ended", true).unwrap();
        assert_eq!(e["phase"], "ended");
        assert_eq!(e["should_resume"], true);

        let rc1 = remote_command_pid(&inst, 777, "toggle-play-pause").unwrap();
        assert_eq!(rc1["command"], "toggle_play_pause");
        assert_eq!(rc1["via"], "MediaRemote");

        let rc2 = remote_command_pid(&inst, 777, "pause").unwrap();
        assert_eq!(rc2["command"], "pause");

        assert!(audio_interrupt_pid(&inst, 777, "bogus", false).is_err());
        assert!(remote_command_pid(&inst, 777, "bogus").is_err());

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
