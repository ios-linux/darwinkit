//! x86sim mcp: the agent tools' actions of round 2 (x86sim_core::axact): fill, drag, set_value, expect; wait_for with expect's conditions;
//! batch (steps of the other tools, run through mcp.rs's dispatch). Kept apart from mcp.rs's own tools so
//! the two merge easily; mcp.rs adds `tools()` to its list and asks `call()` first.
use serde_json::{json, Value};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use x86sim_core::{ax, axact, instance, net, ring::Ring, simctl};

/// wait_for's conditions (the tool itself is mcp.rs's): added to its schema, including compound
/// `any_of` conditions, `network_idle_ms`, `no_crash`, and optional `app` bundle id.
pub fn extend_wait_for(t: &mut Value) {
    if t["name"] == "wait_for" {
        for (k, ty) in [
            ("value", "string"),
            ("label", "string"),
            ("contains", "string"),
            ("enabled", "boolean"),
            ("selected", "boolean"),
            ("focused", "boolean"),
            ("count", "integer"),
            ("network_idle_ms", "integer"),
            ("no_crash", "boolean"),
            ("app", "string"),
        ] {
            t["inputSchema"]["properties"][k] = json!({"type": ty});
        }
        t["inputSchema"]["properties"]["any_of"] = json!({
            "type": "array",
            "description": "succeed as soon as ANY condition object matches ({target, gone, value, label, contains, enabled, selected, focused, count})",
            "items": {
                "type": "object",
                "properties": {
                    "target": {"type": "string"},
                    "gone": {"type": "boolean"},
                    "value": {"type": "string"},
                    "label": {"type": "string"},
                    "contains": {"type": "string"},
                    "enabled": {"type": "boolean"},
                    "selected": {"type": "boolean"},
                    "focused": {"type": "boolean"},
                    "count": {"type": "integer"}
                }
            }
        });
        if let Some(d) = t["description"].as_str() {
            t["description"] = json!(format!(
                "{d} Supports compound conditions: any_of (array of condition objects, returns first match), network_idle_ms (wait until zero in-flight/recent requests for N ms), no_crash (fail fast if app exits), and expect conditions (value, label, contains, enabled, selected, focused, count)."
            ));
        }
    }
}

/// Validates and clamps `wait_for` timeout strictly to `0.1..=600.0` seconds (rejecting NaN/Inf).
pub fn bounded_wait_timeout(raw: Option<f64>) -> anyhow::Result<Duration> {
    let secs = raw.unwrap_or(20.0);
    anyhow::ensure!(
        secs.is_finite() && secs > 0.0,
        "wait_for timeout must be a finite positive number (got {secs})"
    );
    Ok(Duration::from_secs_f64(secs.clamp(0.1, 600.0)))
}

/// Evaluates `any_of` condition branches against a snapshot; returns the first matching `(index, reason)`.
pub fn eval_any_of(snap: &ax::Snapshot, branches: &[Value]) -> Option<(usize, String)> {
    for (idx, cond) in branches.iter().enumerate() {
        let target = cond["target"].as_str().unwrap_or("");
        if target.is_empty() {
            continue;
        }
        let mut x = axact::Expect::of(cond);
        if cond["gone"].as_bool().unwrap_or(false) {
            x.exists = Some(false);
        }
        let (ok, detail) = axact::expect_once(snap, target, &x);
        if ok {
            return Some((idx, detail));
        }
    }
    None
}

/// Returns true when no monitored network requests are in-flight and the newest finished request
/// ended at least `idle_ms` milliseconds before `now_unix_s`.
pub fn is_network_idle(entries: &[net::Entry], app: Option<&str>, now_unix_s: f64, idle_ms: u64) -> bool {
    let idle_s = (idle_ms as f64) / 1000.0;
    let mut latest_end: Option<f64> = None;
    for e in entries {
        if let Some(filter_app) = app.filter(|s| !s.is_empty()) {
            if e.app != filter_app {
                continue;
            }
        }
        if e.pending {
            return false;
        }
        let end = e.end_ts();
        if latest_end.is_none_or(|cur| end > cur) {
            latest_end = Some(end);
        }
    }
    match latest_end {
        None => true,
        Some(t) => now_unix_s - t >= idle_s,
    }
}

/// Validates `network_idle_ms` strictly (rejecting negative numbers, floats, strings, booleans).
pub fn parse_network_idle_ms(v: &Value) -> anyhow::Result<Option<u64>> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_u64() {
            Some(ms) => Ok(Some(ms)),
            None => anyhow::bail!("wait_for network_idle_ms must be a non-negative integer (got {v})"),
        },
        other => anyhow::bail!("wait_for network_idle_ms must be a non-negative integer (got {other})"),
    }
}

fn unix_now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn run_compound_wait(inst: &instance::Instance, a: &Value) -> anyhow::Result<String> {
    let timeout = bounded_wait_timeout(a["timeout"].as_f64())?;
    let any_of = a["any_of"].as_array().cloned().unwrap_or_default();
    let target = a["target"].as_str().unwrap_or("");
    let net_idle_ms = parse_network_idle_ms(&a["network_idle_ms"])?;
    let no_crash = a["no_crash"].as_bool().unwrap_or(false);
    anyhow::ensure!(
        !target.is_empty() || !any_of.is_empty() || net_idle_ms.is_some(),
        "wait_for requires target, non-empty any_of, or network_idle_ms"
    );

    let mut single_expect = axact::Expect::of(a);
    if a["gone"].as_bool().unwrap_or(false) {
        single_expect.exists = Some(false);
    }

    let dev = simctl::Dev::of(inst);
    let explicit_app = a["app"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from);
    let mut monitored_app = explicit_app.clone();
    if no_crash && monitored_app.is_none() {
        monitored_app = ax::last(inst)
            .and_then(|s| s.front.into_iter().find(|b| b != "com.apple.springboard"));
    }
    let started_alive = if no_crash {
        monitored_app
            .as_deref()
            .and_then(|b| simctl::pidof(&dev, b, 0.5).ok().flatten())
            .is_some()
    } else {
        false
    };
    if no_crash && !started_alive {
        if let Some(bid) = explicit_app.as_deref() {
            anyhow::bail!("wait_for aborted (no_crash): app {bid} is not running");
        }
    }

    let t0 = Instant::now();
    let mut ring = Ring::new(&ax::screen_ring(inst));
    let mut idle_since: Option<Instant> = None;
    let mut last_why = String::new();

    loop {
        if x86sim_core::cancel::requested() {
            anyhow::bail!("wait_for cancelled");
        }
        if no_crash {
            if let Some(bid) = monitored_app.as_deref() {
                if started_alive && simctl::pidof(&dev, bid, 0.5).ok().flatten().is_none() {
                    anyhow::bail!("wait_for aborted (no_crash): app {bid} exited/crashed during wait");
                }
            }
        }

        let seq = ring.seq();
        let snap = ax::snapshot(inst, ax::SnapOpts::default())?;

        // Check UI target or any_of branch condition
        let mut ui_matched: Option<String> = None;
        if !any_of.is_empty() {
            if let Some((idx, reason)) = eval_any_of(&snap, &any_of) {
                ui_matched = Some(format!("any_of[{idx}] matched: {reason}"));
            } else {
                last_why = format!("none of {} any_of condition(s) matched", any_of.len());
            }
        } else if !target.is_empty() {
            let (ok, why) = axact::expect_once(&snap, target, &single_expect);
            if ok {
                ui_matched = Some(why);
            } else {
                last_why = why;
            }
        } else {
            ui_matched = Some("network idle condition".into());
        }

        // Check optional network_idle_ms quiet window
        let net_ok = if let Some(ms) = net_idle_ms {
            let entries = net::entries(inst);
            if is_network_idle(&entries, monitored_app.as_deref(), unix_now_s(), ms) {
                let since = *idle_since.get_or_insert_with(Instant::now);
                since.elapsed() >= Duration::from_millis(ms)
            } else {
                idle_since = None;
                last_why = format!("network still active (waiting for {ms} ms idle)");
                false
            }
        } else {
            true
        };

        if let (Some(matched), true) = (ui_matched, net_ok) {
            return Ok(format!(
                "PASS ({:.2} s): {matched}\n{}",
                t0.elapsed().as_secs_f64(),
                snap.text()
            ));
        }

        let left = timeout.saturating_sub(t0.elapsed());
        if left.is_zero() {
            anyhow::bail!(
                "wait_for timed out after {:.1} s: {last_why}\n{}",
                timeout.as_secs_f64(),
                snap.text()
            );
        }
        ring.wait(seq, left.min(Duration::from_millis(200)));
    }
}

pub fn tools(phone: &Value) -> Vec<Value> {
    let after = json!({"type": "string", "enum": ["full", "diff", "none"], "description": "what to answer with after the action settled: the whole screen (default), only what changed, or nothing"});
    vec![
        json!({"name": "fill", "description": "Fill a form in one call: for each field in order, scroll it into view, tap it, wait until it has the focus, type its text (the field is emptied first unless clear=false; secure fields work). A field's target is a ref, id:..., or text: the field's label or placeholder, or a label written beside it (left of it on the same row, or just above it). submit: true presses Return after the last field, a target (e.g. \"Sign Up\") taps it. Answers each field's result (the value it holds now) and the screen after; stops at the first field that fails.",
               "inputSchema": {"type": "object", "properties": {"phone": phone,
                   "fields": {"type": "array", "items": {"type": "object", "properties": {"target": {"type": "string"}, "text": {"type": "string"}, "clear": {"type": "boolean"}}, "required": ["target", "text"]}},
                   "submit": {"description": "true: press Return after the last field; a target (text, @ref, id:...): tap it", "type": ["boolean", "string"]},
                   "after": after}, "required": ["fields"]}}),
        json!({"name": "drag", "description": "Drag from one place to another and drop: press, hold still hold_ms (default 600: long enough to lift a list row for reordering, a drag-and-drop item, a home screen icon), move over ms (default 600), rest, lift. from / to: a target (@ref, id:..., label text: its centre) or \"x,y\" in points. Answers the screen after. (For a precise scroll use scroll; for a slider set_value.)",
               "inputSchema": {"type": "object", "properties": {"phone": phone, "from": {"type": "string"}, "to": {"type": "string"}, "hold_ms": {"type": "integer"}, "ms": {"type": "integer"}, "after": after}, "required": ["from", "to"]}}),
        json!({"name": "set_value", "description": "Set a control to a value, whatever control it is, the way the app hears a touch (its value-changed actions, a picker's delegate): slider (a number in its range or \"50%\"), switch (on / off, true / false), stepper (a number; stepped one step at a time), segmented control (a segment's title), wheel picker (a row's title; several wheels: a list or \"10, 30\", \"\" keeps a wheel), date picker (2026-05-01, 2026-05-01T14:30, or a time 14:30), anything else adjustable (incremented / decremented until its value reads so). An error says what the control is and which values it takes. target: @ref, id:..., label text. info=true only describes the control (range, segments, rows).",
               "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "value": {"type": ["string", "number", "boolean", "array"]}, "info": {"type": "boolean"}, "after": after}, "required": ["target"]}}),
        json!({"name": "batch", "description": "Run several tools in one call, in order, without the screen in between: steps=[{\"tool\": \"tap\", \"target\": \"Log In\"}, {\"tool\": \"wait_for\", \"target\": \"Welcome\"}, ...]. Any tool but batch: actions (tap, type, fill, set_value, drag, swipe, scroll, key, press, open_url, app_launch, ...), wait_for, expect, snapshot (its text is kept), screenshot (its image is kept). Each step gets this call's phone unless it names one; actions answer nothing in between (after=none unless the step says otherwise). stop_on_error (default true): stop at the first step that fails (expect's FAIL too), and the batch fails, listing what ran. Answers one line per step and the screen after the last (after: full / diff / none).",
               "inputSchema": {"type": "object", "properties": {"phone": phone, "steps": {"type": "array", "items": {"type": "object", "properties": {"tool": {"type": "string"}}, "required": ["tool"]}},
                   "stop_on_error": {"type": "boolean"}, "after": after}, "required": ["steps"]}}),
        json!({"name": "expect", "description": "Check the screen: an element matching target (@ref, id:..., label text as tap matches it: exact, prefix, then a part of the label or value) is there (exists, default true; false: none is) and meets every condition given: label (equals), value (equals), contains (in label or value), enabled, selected, focused, count (exactly that many match). A condition about a field (value, focused) also finds the field beside a matching label. Answers PASS with the element; FAIL (an error) with what was found instead: the matching elements and which condition each misses, or the elements nearest by text. timeout (seconds, default 0) waits on new frames for it to become true.",
               "inputSchema": {"type": "object", "properties": {"phone": phone, "target": {"type": "string"}, "exists": {"type": "boolean"}, "label": {"type": "string"}, "value": {"type": "string"}, "contains": {"type": "string"},
                   "enabled": {"type": "boolean"}, "selected": {"type": "boolean"}, "focused": {"type": "boolean"}, "count": {"type": "integer"}, "timeout": {"type": "number"}}, "required": ["target"]}}),
    ]
}

fn is_ours(name: &str, a: &Value) -> bool {
    matches!(name, "fill" | "drag" | "set_value" | "expect")
        // wait_for with compound options (any_of / network_idle_ms / no_crash) or expect conditions
        || (name == "wait_for"
            && (axact::Expect::of(a).conditions()
                || a["any_of"].is_array()
                || !a["network_idle_ms"].is_null()
                || a["no_crash"].as_bool() == Some(true)))
}

/// Some(text) for the tools of this module, None for others.
pub fn call(name: &str, a: &Value, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> Option<anyhow::Result<String>> {
    if !is_ours(name, a) {
        return None;
    }
    let inst = match phone() {
        Ok(i) => i,
        Err(e) => return Some(Err(e)),
    };
    let after = ax::After::parse(a["after"].as_str());
    Some((|| -> anyhow::Result<String> {
        match name {
            "fill" => {
                let fields: Vec<axact::FillField> = serde_json::from_value(a["fields"].clone()).map_err(|e| anyhow::anyhow!("fields: [{{target, text, clear?}}, ...]: {e}"))?;
                Ok(axact::fill(&inst, &fields, &axact::Submit::of(&a["submit"]), after)?.text())
            }
            "drag" => {
                let (from, to) = (a["from"].as_str().unwrap_or(""), a["to"].as_str().unwrap_or(""));
                anyhow::ensure!(!from.is_empty() && !to.is_empty(), "from and to required (a target or \"x,y\")");
                let o = axact::drag(&inst, from, to, a["hold_ms"].as_u64().unwrap_or(600).min(10_000), a["ms"].as_u64().unwrap_or(600).clamp(50, 10_000), after)?;
                Ok(o.text())
            }
            "set_value" => {
                let t = a["target"].as_str().unwrap_or("");
                if a["info"].as_bool().unwrap_or(false) || a["value"].is_null() {
                    let (e, _) = ax::resolve(&inst, t)?;
                    return Ok(format!("{}\n{}", e.line((0.0, 0.0)), serde_json::to_string_pretty(&axact::control_info(&inst, &e)?)?));
                }
                Ok(axact::set_value(&inst, t, &a["value"], after)?.text())
            }
            "expect" => {
                let t = std::time::Duration::from_secs_f64(a["timeout"].as_f64().unwrap_or(0.0).clamp(0.0, 600.0));
                Ok(axact::expect(&inst, a["target"].as_str().unwrap_or(""), &axact::Expect::of(a), t)?.text())
            }
            "wait_for" => {
                if a["any_of"].is_array() || !a["network_idle_ms"].is_null() || a["no_crash"].as_bool() == Some(true) {
                    return run_compound_wait(&inst, a);
                }
                let mut x = axact::Expect::of(a);
                if a["gone"].as_bool().unwrap_or(false) {
                    x.exists = Some(false);
                }
                let t = bounded_wait_timeout(a["timeout"].as_f64())?;
                Ok(axact::expect(&inst, a["target"].as_str().unwrap_or(""), &x, t)?.text())
            }
            _ => unreachable!(),
        }
    })())
}

/// `batch`: each step through `run` (mcp.rs's dispatch: the step's tool and arguments; answers MCP content parts),
/// one line per step, then the screen once. Some(parts) answers it, Err a failed step under stop_on_error.
pub fn batch(a: &Value, run: &dyn Fn(&str, &Value) -> anyhow::Result<Vec<Value>>, phone: &dyn Fn() -> anyhow::Result<instance::Instance>) -> anyhow::Result<Vec<Value>> {
    let steps = a["steps"].as_array().ok_or_else(|| anyhow::anyhow!("steps: [{{\"tool\": ..., args...}}, ...]"))?;
    anyhow::ensure!(!steps.is_empty() && steps.len() <= 100, "steps: 1 to 100 of them");
    let stop = a["stop_on_error"].as_bool().unwrap_or(true);
    let after = ax::After::parse(a["after"].as_str());
    let inst = phone()?;
    let before = ax::last(&inst);
    let t0 = std::time::Instant::now();
    let mut lines: Vec<String> = vec![];
    let mut images: Vec<Value> = vec![];
    let mut failed = 0;
    let mut stopped = false;
    for (i, st) in steps.iter().enumerate() {
        let tool = st["tool"].as_str().unwrap_or("");
        let mut args = st.clone();
        if let Some(o) = args.as_object_mut() {
            o.remove("tool");
            if !o.contains_key("phone") && !o.contains_key("device") {
                if let Some(p) = a.get("phone").or(a.get("device")) {
                    o.insert("phone".into(), p.clone());
                }
            }
            o.entry("after").or_insert(json!("none"));
        }
        let t = std::time::Instant::now();
        let r = if tool.is_empty() || tool == "batch" { Err(anyhow::anyhow!("step {}: a tool other than batch", i + 1)) } else { run(tool, &args) };
        let ms = t.elapsed().as_millis();
        match r {
            Ok(parts) => {
                let text: Vec<&str> = parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect();
                let text = text.join("\n");
                // a snapshot asked for in the middle is kept whole; other steps by their first line
                let shown = if tool == "snapshot" { text.trim_end().to_string() } else { text.lines().next().unwrap_or("ok").to_string() };
                lines.push(format!("{}. {tool} ({ms} ms): {shown}", i + 1));
                images.extend(parts.into_iter().filter(|p| p["type"] == "image"));
            }
            Err(e) => {
                failed += 1;
                lines.push(format!("{}. {tool} ({ms} ms): ERROR {}", i + 1, format!("{e:#}").lines().next().unwrap_or("")));
                if stop {
                    stopped = i + 1 < steps.len();
                    break;
                }
            }
        }
    }
    let head = format!(
        "batch: {} of {} step(s) ran, {failed} failed{} ({:.1} s)",
        lines.len(),
        steps.len(),
        if stopped { ", stopped at the failure" } else { "" },
        t0.elapsed().as_secs_f64()
    );
    let o = ax::outcome(&inst, format!("{head}\n{}", lines.join("\n")), before, if failed > 0 && stop { ax::After::Diff } else { after });
    if failed > 0 && stop {
        anyhow::bail!("{}", o.text());
    }
    let mut out = vec![json!({"type": "text", "text": o.text()})];
    out.extend(images);
    Ok(out)
}
