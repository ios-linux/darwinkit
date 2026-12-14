//! The device page's side panel: the overview, then folds that remember whether they are open. Server: share/device.rs
//! (detail, logs, features, GPU, simulate), axapi.rs, netapi.rs, inspect.rs, hub/mod.rs (Advanced, install, clone,
//! erase), server.rs (pairing, share links).
use super::{HoldButton, View};
use crate::api::{self, Phone};
use crate::fmt;
use crate::ui::*;
use crate::{go, hub};
use dioxus::html::geometry::PixelsVector2D;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn view() -> View {
    use_context::<View>()
}

fn detail_ctx() -> Signal<Value> {
    use_context::<Signal<Value>>()
}

/// A label over its control: `for_id` is the control's id (the label names it); a group (Seg) or a control with its own
/// aria-label needs none
#[component]
fn Field(#[props(into)] label: String, #[props(default, into)] tip: String, #[props(default, into)] for_id: String, children: Element) -> Element {
    rsx! {
        div { class: "flex flex-col gap-1.5",
            Tip { text: tip, class: "self-start text-xs font-medium muted",
                if for_id.is_empty() { span { "{label}" } } else { label { r#for: "{for_id}", "{label}" } }
            }
            {children}
        }
    }
}

#[component]
fn SwRow(#[props(into)] label: String, #[props(default, into)] tip: String, children: Element) -> Element {
    rsx! { div { class: "flex items-center gap-2", Tip { text: tip, class: "flex-1 text-sm", "{label}" } {children} } }
}

#[component]
fn RestartBanner() -> Element {
    let v = view();
    rsx! {
        div { class: "flex items-center gap-2 rounded-lg border border-amber-500/40 bg-amber-500/8 px-3 py-2 text-sm",
            span { class: "flex-1", "Restart to apply" }
            button { class: "btn outline xs", onclick: move |_| { let id = v.id.peek().clone(); spawn(async move { match api::post(&api::phone_path(&id, "restart"), json!({})).await { Ok(_) => toast("Restarting…"), Err(e) => toast_err(e) } hub().reload(); }); }, "Restart now" }
        }
    }
}

/// A run of folds under a small label (its h2; the folds' headings are h3 under it)
#[component]
fn Group(#[props(into)] title: String, children: Element) -> Element {
    use_context_provider(|| FoldLevel(3));
    rsx! {
        h2 { class: "px-4 pt-5 pb-1 text-xs font-medium muted", "{title}" }
        {children}
    }
}

#[component]
pub fn SidePanels() -> Element {
    let v = view();
    let phone = (v.facts)();
    let h = hub();
    let mut detail = use_context_provider(|| Signal::new(Value::Null));
    use_future(move || async move {
        loop {
            let id = v.id.peek().clone();
            let hidden = api::window().document().map(|d| d.hidden()).unwrap_or(false);
            if !hidden {
                if let Ok(d) = api::get_json(&api::phone_path(&id, "detail")).await {
                    detail.set(d);
                }
            }
            gloo_timers::future::TimeoutFuture::new(3000).await;
        }
    });
    let control = h.control();
    let hl = v.hello.read().clone();
    let platform = hl["platform"].as_str().map(String::from).or(phone.as_ref().map(|p| p.platform.clone())).unwrap_or_default();
    let two = hl["two_screens"] == true;
    let link_one = h.me.read().phone.is_some();
    let owner = h.owner();
    rsx! {
        Overview {}
        if control && platform == "tvos" { Fold { id: "remote", title: "Siri Remote", default_open: true, Remote {} } }
        if control && platform == "ios" && two { Fold { id: "hinge", title: "Hinge", default_open: true, HingePanel {} } }
        Group { title: "Inspect",
            if control { Logs {} }
            if control && platform == "ios" { Network {} }
            Fold { id: "ax", title: "Accessibility", AxPanel {} }
            if control && platform != "watchos" { Fold { id: "web", title: "Web Inspector", WebPanel {} } }
            Fold { id: "perf", title: "Performance", Perf {} }
        }
        if control {
            Group { title: "Device",
                if platform == "ios" { Features {} }
                Gpu {}
                Simulate {}
                crate::pages::limits::DeviceLimits {}
                if owner { Advanced { phone: phone.clone() } }
                if !link_one && phone.as_ref().is_some_and(|p| p.pairable) { PairFold { phone: phone.clone().unwrap_or_default() } }
            }
        }
        Group { title: "This browser",
            if owner { ShareFold {} }
            Fold { id: "av", title: "Sound and stream", SoundStream {} }
            if control { Fold { id: "keys", title: "Keyboard and mouse", Keys { platform: platform.clone() } } }
        }
    }
}

// ---- overview: memory, CPU, uptime; the GPU helper apart; screen and processes
#[component]
fn Overview() -> Element {
    let d = detail_ctx()();
    let on = !d.is_null() && d["phase"] != "Off";
    let g = if on && d["gpu"].is_object() { Some(d["gpu"].clone()) } else { None };
    let mem = if on && d["memory_mb"].as_f64().unwrap_or(0.0) > 0.0 { fmt::mem(d["memory_mb"].as_f64().unwrap_or(0.0)) } else { "–".into() };
    let cpu = if on { d["cpu_pct"].as_f64().map(|c| format!("{}%", c.round())).unwrap_or("–".into()) } else { "–".into() };
    let up = if on { fmt::up(d["uptime_ms"].as_f64().map(|ms| ms / 1000.0)) } else { "–".into() };
    let gline = g.as_ref().map(|g| format!("{}{}{}", fmt::mem(g["memory_mb"].as_f64().unwrap_or(0.0)), g["short"].as_str().map(|s| format!(" · {s}")).unwrap_or_default(), if g["users"].as_u64().unwrap_or(1) > 1 { format!(" · {} devices", g["users"]) } else { String::new() })).unwrap_or_default();
    let gtip = g.as_ref().map(|g| format!("{}mtlvk runs every Metal call on Vulkan. It is not in this device's memory.", g["name"].as_str().map(|n| format!("{n}{}\n", g["driver"].as_str().map(|d| format!(" · {d}")).unwrap_or_default())).unwrap_or_default())).unwrap_or_default();
    rsx! {
        div { class: "flex flex-col gap-2 border-b p-4",
            Facts {
                if on { KV { k: "Memory", v: mem, class: "tabular-nums" } }
                if on { KV { k: "CPU", v: cpu, class: "tabular-nums" } }
                if on { KV { k: "Up for", v: up } }
                if g.is_some() { KV { k: "GPU helper", v: gline, tip: gtip, class: "tabular-nums" } }
                if let Some(s) = d["screen"].as_array() { KV { k: "Screen", v: format!("{} × {} pixels", s.first().cloned().unwrap_or_default(), s.get(1).cloned().unwrap_or_default()) } }
                if on && d["processes"].is_number() { KV { k: "Processes", v: d["processes"].to_string() } }
                if let Some(b) = g.as_ref().map(|g| g["buffers"].clone()).filter(|b| b.is_object()) {
                    {
                        let copying = b["copying"] == true;
                        let (sh, ud) = (b["shared"].as_u64().unwrap_or(0), b["udmabuf"].as_u64().unwrap_or(0));
                        let word = if copying { if sh + ud > 0 { "Partly copied" } else { "Copied" } } else if ud > 0 { "Shared · udmabuf" } else { "Shared" };
                        let bc = if copying { "text-amber-700 dark:text-amber-400" } else { "" }.to_string();
                        rsx! { KV { k: "Buffers", v: word, class: bc, tip: format!("{} · shared {sh} · udmabuf {ud} · copied {}", b["summary"].as_str().unwrap_or(""), b["copied"]) } }
                    }
                }
            }
        }
    }
}

// ---- Siri Remote (tvOS): the clickpad's directions and its centre, held like keys
#[component]
fn Remote() -> Element {
    let v = view();
    let off = !v.running();
    let send = move |u: u32, d: bool| if let Some(en) = v.engine.peek().clone() { en.send(json!({"t": "key", "u": u, "d": d})) };
    let key = move |u: u32, icon: &'static str, l: &'static str| rsx! {
        HoldButton { icon, label: l, off, class: "btn outline size-10 px-0", down: move |_| send(u, true), up: move |_| send(u, false) }
    };
    rsx! {
        div { class: "grid w-fit grid-cols-3 gap-1.5", role: "group", "aria-label": "Clickpad",
            span {} {key(0x52, "chevron-up", "Up")} span {}
            {key(0x50, "chevron-left", "Left")} {key(0x28, "circle", "Select")} {key(0x4f, "chevron-right", "Right")}
            span {} {key(0x51, "chevron-down", "Down")} span {}
        }
    }
}

// ---- the hinge of a two-screen phone: a slider from folded to flat (85°: the inner screen takes over), the poses
#[component]
pub fn HingePanel() -> Element {
    let v = view();
    let start = v.state.peek()["hinge"].as_f64().or(v.hello.peek()["hinge"].as_f64()).unwrap_or(180.0);
    let mut cur = use_signal(|| start);
    let mut sent_at = use_signal(|| 0.0f64);
    // the device moved (a pose, MCP, the CLI): follow unless it was just moved here
    use_effect(move || {
        let s = v.state.read();
        if let Some(d) = s["hinge"].as_f64() {
            if js_sys::Date::now() - *sent_at.peek() > 1000.0 {
                cur.set(d);
            }
        }
    });
    let orient = v.state.read()["orientation"].as_str().or(v.hello.read()["orientation"].as_str()).map(String::from);
    let c = cur();
    let word = if c < 10.0 { "closed" } else if c < 85.0 { "half open" } else if c < 170.0 { "open" } else { "flat" };
    let poses = v.hello.read()["poses"].as_array().cloned().unwrap_or_default();
    rsx! {
        div { class: "flex flex-col gap-3",
            div { class: "flex items-center gap-3",
                Range { class: "flex-1", min: 0.0, max: 180.0, value: c, label: "Hinge angle", valuetext: format!("{}°, {word}", c.round()),
                    oninput: move |d: f64| { cur.set(d); let now = js_sys::Date::now(); if now - *sent_at.peek() >= 40.0 { sent_at.set(now); if let Some(e) = v.engine.peek().clone() { e.act1("hinge", d.into()) } } },
                    onchange: move |d: f64| { sent_at.set(js_sys::Date::now()); if let Some(e) = v.engine.peek().clone() { e.act1("hinge", d.into()) } } }
                Tip { text: "85°: the inner screen takes over above this, the outer one below", class: "w-28 text-xs muted tabular-nums", "{c.round()}° · {word}" }
            }
            div { class: "flex flex-wrap gap-1.5",
                for ps in poses {
                    {
                        let a = ps["angle"].as_f64().unwrap_or(0.0);
                        let po = ps["orientation"].as_str().map(String::from);
                        let on = (c - a).abs() < 1.0 && (po.is_none() || orient.is_none() || po == orient);
                        let p2 = ps.clone();
                        rsx! { button { key: "{ps[\"key\"]}", class: if on { "btn xs" } else { "btn outline xs" }, r#type: "button", "aria-pressed": "{on}",
                            onclick: move |_| { sent_at.set(js_sys::Date::now()); cur.set(a); if let (Some(e), Ok(o)) = (v.engine.peek().clone(), js_sys::JSON::parse(&p2.to_string())) { e.act1("pose", o) } },
                            "{ps[\"label\"].as_str().unwrap_or(\"\")}" } }
                    }
                }
                button { class: "btn ghost xs", onclick: move |_| if let Some(e) = v.engine.peek().clone() { e.act("resetView") }, "Reset the view" }
            }
        }
    }
}

// ---- Pair: the watch / iPhone pairing (core pairs.rs)
#[component]
fn PairFold(phone: Phone) -> Element {
    let h = hub();
    let is_watch = phone.platform == "watchos";
    // the devices it can pair with (their names, models, versions: not their live numbers)
    let free = use_memo(use_reactive!(|is_watch| {
        let phones = h.phones.read();
        let l: Vec<Phone> = if is_watch { phones.iter().filter(|x| x.platform == "ios" && x.pairable).cloned().collect() } else { phones.iter().filter(|x| x.platform == "watchos" && x.pairs.is_empty()).cloned().collect() };
        l.into_iter().map(super::still).collect::<Vec<_>>()
    }));
    let free = free();
    let mut sel = use_signal(|| if is_watch { free.first().map(|p| p.id.clone()).unwrap_or_default() } else { "new".to_string() });
    let id = phone.id.clone();
    let act = move |what: &'static str, body: Value| {
        let id = id.clone();
        spawn(async move {
            match api::post(&api::phone_path(&id, what), body).await {
                Ok(r) => toast(match r["restarting"].as_array().filter(|a| !a.is_empty()) { Some(a) => format!("Restarting {}…", a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")), None => match what { "pair" => "Paired".into(), "unpair" => "Unpaired".into(), _ => "Done".into() } }),
                Err(e) => toast_err(e),
            }
            hub().reload();
        });
    };
    let summary = match (&phone.pair, phone.pairs.len()) { (Some(p), _) => p.peer_name.clone(), (None, n) if n > 0 => "Inactive".into(), _ => String::new() };
    let mut items: Vec<PickItem> = vec![];
    if !is_watch { items.push(PickItem { value: "new".into(), label: "New watch".into(), title: "A watch made for this iPhone: its watchOS version, the newest model".into(), ..Default::default() }); };
    items.extend(free.iter().map(|x| PickItem { value: x.id.clone(), label: x.name.clone(), title: format!("{} · {}", x.model, x.os), ..Default::default() }));
    let a2 = act.clone();
    rsx! {
        Fold { id: "pair", title: "Pair", default_open: true, summary,
            for pr in phone.pairs.clone() {
                {
                    let (a, b, c) = (act.clone(), act.clone(), act.clone());
                    let (i1, i2, i3) = (pr.id.clone(), pr.id.clone(), pr.id.clone());
                    rsx! {
                        div { key: "{pr.id}", class: "flex flex-wrap items-center gap-2 text-sm",
                            if let Some(peer) = pr.peer.clone() { Tip { text: pr.id.clone(), class: "min-w-0 flex-1 truncate", a { href: "#/phone/{api::enc(&peer)}", class: "font-medium hover:underline", "{pr.peer_name}" } } } else { span { class: "flex-1 muted", "{pr.peer_name}" } }
                            Badge { tone: if pr.active { "success" } else { "secondary" }, tip: if pr.active { "The iPhone's active pair" } else { "Not the iPhone's active pair" }, if pr.active { "Active" } else { "Inactive" } }
                            if !pr.active { button { class: "btn outline xs", onclick: move |_| a("pair_activate", json!({"pair": i1})), "Make active" } }
                            Tip { text: "Start and stop both devices together", class: "flex items-center gap-1.5 text-xs",
                                span { "aria-hidden": "true", "Together" }
                                Switch { checked: pr.together, label: "Together with {pr.peer_name}", onchange: move |on: bool| b("pair_set", json!({"pair": i2, "together": on})) }
                            }
                            button { class: "btn danger-outline xs", onclick: move |_| c("unpair", json!({"pair": i3})), "Unpair" }
                        }
                    }
                }
            }
            if phone.pair_pending && phone.state == "running" {
                div { class: "flex items-center gap-2", Badge { tone: "warning", tip: "Pairing changed since this device started", "Restart pending" } button { class: "btn xs", onclick: move |_| act("pair_apply", json!({})), "Restart to apply" } }
            }
            if !(is_watch && !phone.pairs.is_empty()) {
                div { class: "flex items-center gap-2",
                    Pick { items, value: sel(), label: if is_watch { "iPhone" } else { "Watch" }, class: "min-w-0 flex-1", onchange: move |v| sel.set(v) }
                    Tip { text: if is_watch { "Pair with this iPhone" } else { "Pair a watch (New watch: one made for this iPhone)" },
                        button { class: "btn outline sm", r#type: "button", "aria-label": if is_watch { "Pair with the iPhone" } else { "Pair the watch" }, disabled: is_watch && free.is_empty(), onclick: move |_| a2("pair", if is_watch { json!({"phone": sel()}) } else { json!({"watch": sel()}) }), "Pair" }
                    }
                }
            }
        }
    }
}

// ---- Features (iPhone, iPad): the set, each switch, what it saves; restart to apply
#[component]
fn Features() -> Element {
    let v = view();
    let mut f = use_signal(|| Value::Null);
    use_future(move || async move { if let Ok(x) = api::get_json(&api::phone_path(&v.id.peek(), "features")).await { f.set(x) } });
    let set = move |b: Value| { spawn(async move { match api::post(&api::phone_path(&v.id.peek(), "features"), b).await { Ok(x) => f.set(x), Err(e) => toast_err(e) } }); };
    let fv = f();
    let list = fv["features"].as_array().cloned().unwrap_or_default();
    let off: Vec<String> = list.iter().filter(|x| x["enabled"] != true).filter_map(|x| x["title"].as_str().map(String::from)).collect();
    let name = match fv["preset"].as_str() { Some("full") => "Full set", Some("lean") => "Lean set", Some("minimal") => "Minimal set", _ => if off.is_empty() { "Everything on" } else { "Custom" } };
    let summary = if fv.is_null() { String::new() } else if off.is_empty() { name.to_string() } else { format!("{name} · {} off", off.len()) };
    let saving: f64 = list.iter().filter(|x| x["enabled"] != true && x["default"] == true).filter_map(|x| x["cost_mb"].as_f64()).sum();
    rsx! {
        Fold { id: "features", title: "Features", summary, summary_tip: if off.is_empty() { String::new() } else { format!("Off: {}", off.join(", ")) },
            if fv.is_null() { Busy { text: "Reading…" } } else {
                Seg { items: seg_items(&[("full", "Full"), ("lean", "Lean"), ("minimal", "Minimal")]), value: fv["preset"].as_str().unwrap_or("").to_string(), label: "Feature set", onchange: move |p: String| set(json!({"preset": p})) }
                div { class: "flex flex-col gap-1",
                    for x in list {
                        {
                            let desc = x["desc"].as_str().unwrap_or("");
                            let (what, lose) = match desc.find("Off:") { Some(i) => (desc[..i].trim().to_string(), desc[i + 4..].trim().to_string()), None => (desc.to_string(), String::new()) };
                            let tech = x["tech"].as_str().unwrap_or("");
                            let tip = [what, if lose.is_empty() { String::new() } else { format!("Off: {lose}") }, if tech.is_empty() { String::new() } else { format!("\n{tech}") }].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
                            let fid = x["id"].as_str().unwrap_or("").to_string();
                            let cost = x["cost_mb"].as_f64().unwrap_or(0.0);
                            rsx! {
                                div { key: "{fid}", class: "flex items-center gap-2 py-0.5",
                                    Tip { text: tip, class: "flex-1 truncate text-sm", "{x[\"title\"].as_str().unwrap_or(\"\")}" }
                                    if cost > 0.0 { span { class: "text-xs muted tabular-nums", "{cost} MB" } }
                                    Switch { checked: x["enabled"] == true, label: x["title"].as_str().unwrap_or("").to_string(), onchange: move |on: bool| set(json!({"id": fid.clone(), "on": on})) }
                                }
                            }
                        }
                    }
                }
                if saving > 0.0 { span { class: "text-xs muted", "Saving {saving} MB" } }
                if fv["needs_restart"] == true && fv["running"] == true { RestartBanner {} }
            }
        }
    }
}

// ---- GPU: the GPU this device renders on; applies at the next start
#[component]
fn Gpu() -> Element {
    let v = view();
    let mut g = use_signal(|| Value::Null);
    use_future(move || async move { if let Ok(x) = api::get_json(&api::phone_path(&v.id.peek(), "gpu")).await { g.set(x) } });
    let set = move |gpu: String| { spawn(async move { match api::post(&api::phone_path(&v.id.peek(), "gpu"), json!({"gpu": gpu})).await { Ok(x) => { toast(format!("GPU: {}", x["label"].as_str().unwrap_or(""))); g.set(x) } Err(e) => toast_err(e) } }); };
    let gv = g();
    let cur = gv["gpu"].as_str().unwrap_or("").to_string();
    let mut items: Vec<PickItem> = gv["choices"].as_array().cloned().unwrap_or_default().iter().map(|c| PickItem::new(c["value"].as_str().unwrap_or(""), c["label"].as_str().unwrap_or(""))).collect();
    if !items.iter().any(|i| i.value == cur) { items.insert(0, PickItem::new(cur.clone(), gv["label"].as_str().unwrap_or(""))); }
    rsx! {
        Fold { id: "gpu", title: "GPU", summary: gv["label"].as_str().unwrap_or("").to_string(),
            if gv.is_null() { Busy { text: "Reading…" } } else {
                Field { label: "GPU", tip: "MTLVK_DEVICE_ID: the GPU Metal runs on; devices on the same GPU share one helper · Applies at next start",
                    Tip { text: "Auto: a discrete GPU first · CPU: no GPU, slow", class: "block", Pick { items, value: cur.clone(), disabled: gv["metal"] != true, label: "GPU", class: "w-full", onchange: set } }
                }
                if let Some(r) = gv["renders_on"].as_str() { KV { k: "Now", v: r.to_string() } }
                if gv["needs_restart"] == true && gv["running"] == true { RestartBanner {} }
            }
        }
    }
}

// ---- Logs: a live tail, filtered by text or process and by group
const GROUPS: [&str; 5] = ["System", "Translator", "Boot", "Graphics", "Memory"];

#[component]
fn Logs() -> Element {
    let mut open = use_signal(|| false);
    let count = use_signal(|| 0usize);
    let sum = if open() && count() > 0 { format!("{} lines", count()) } else { String::new() };
    rsx! { Fold { id: "logs", title: "Logs", summary: sum, always: true, onopen: move |o| open.set(o), if open() { LogsBody { count } } } }
}

/// A log line as copied or saved: its process, then the line
fn log_text(l: &Value) -> String {
    format!("{}: {}", l["source"].as_str().unwrap_or(""), l["text"].as_str().unwrap_or(""))
}

/// The text the user selected with the mouse, if any
fn selected_text() -> String {
    api::window().get_selection().ok().flatten().and_then(|s| s.to_string().as_string()).unwrap_or_default()
}

#[component]
fn LogsBody(count: Signal<usize>) -> Element {
    let v = view();
    let mut lines = use_signal(Vec::<Value>::new);
    let mut group = use_signal(String::new);
    let mut q = use_signal(String::new);
    let mut qq = use_signal(String::new);
    let mut paused = use_signal(|| false);
    let mut groups = use_signal(Vec::<String>::new);
    let mut msg = use_signal(|| "Reading…".to_string());
    let mut gen = use_signal(|| 0u64);
    // picked lines (by number): a click picks one, Shift+click a range from the first picked
    let mut picked = use_signal(|| None::<(u64, u64)>);
    // the line the context menu is for
    let mut menu_for = use_signal(|| None::<u64>);
    // the box of lines (where it is scrolled: follow the end only while it shows)
    let mut logbox = use_signal(|| None::<std::rc::Rc<MountedData>>);
    let mut count = count;
    use_effect(move || count.set(lines.read().len()));
    // the filter applies a moment after typing stops
    use_effect(move || {
        let t = q();
        spawn(async move { gloo_timers::future::TimeoutFuture::new(250).await; if *q.peek() == t { qq.set(t.trim().to_string()) } });
    });
    use_effect(move || {
        let (_g, _q) = (group(), qq());
        *gen.write() += 1;
        lines.set(vec![]);
        picked.set(None);
        msg.set("Reading…".into());
    });
    use_future(move || async move {
        let mut last = 0u64;
        let mut my_gen = 0u64;
        loop {
            if *gen.peek() != my_gen { my_gen = *gen.peek(); last = 0; }
            let hidden = api::window().document().map(|d| d.hidden()).unwrap_or(false);
            if !*paused.peek() && !hidden {
                let url = format!("{}?after={last}&group={}&q={}", api::phone_path(&v.id.peek(), "logs"), api::enc(&group.peek()), api::enc(&qq.peek()));
                match api::get_json(&url).await {
                    Ok(r) if *gen.peek() == my_gen => {
                        let n = r["last"].as_u64().unwrap_or(0);
                        // a restart numbers its lines from 1 again
                        if n < last { last = 0; lines.set(vec![]); continue; }
                        last = n;
                        groups.set(r["groups"].as_array().cloned().unwrap_or_default().iter().filter_map(|g| g.as_str().map(String::from)).collect());
                        let new = r["lines"].as_array().cloned().unwrap_or_default();
                        if !new.is_empty() {
                            // follow the end only while it shows (scrolled up: stay there)
                            let b = logbox.peek().clone();
                            let stick = match &b {
                                Some(m) => match (m.get_scroll_offset().await, m.get_scroll_size().await, m.get_client_rect().await) {
                                    (Ok(o), Ok(z), Ok(r)) => z.height - o.y - r.size.height < 40.0,
                                    _ => true,
                                },
                                None => true,
                            };
                            let mut l = lines.write();
                            l.extend(new);
                            let k = l.len().saturating_sub(2000);
                            l.drain(..k);
                            drop(l);
                            if let (true, Some(m)) = (stick, b) { spawn(async move { gloo_timers::future::TimeoutFuture::new(0).await; let _ = m.scroll(PixelsVector2D::new(0.0, 1e9), ScrollBehavior::Instant).await; }); };
                        } else if lines.peek().is_empty() {
                            msg.set(if qq.peek().is_empty() && group.peek().is_empty() { "Nothing yet".into() } else { "Nothing matches".into() });
                        }
                    }
                    Err(e) => msg.set(e.message),
                    _ => {}
                }
            }
            gloo_timers::future::TimeoutFuture::new(1000).await;
        }
    });
    let shown = move || lines.read().iter().map(log_text).collect::<Vec<_>>().join("\n");
    let picked_text = move || {
        let Some((a, b)) = picked() else { return String::new() };
        let (a, b) = (a.min(b), a.max(b));
        lines.read().iter().filter(|l| l["n"].as_u64().is_some_and(|n| n >= a && n <= b)).map(log_text).collect::<Vec<_>>().join("\n")
    };
    let (s1, s2) = (shown, shown);
    let mut items = vec![PickItem::new("", "All logs")];
    items.extend(GROUPS.iter().map(|g| PickItem { value: g.to_string(), label: g.to_string(), disabled: !groups.read().iter().any(|x| x == g) && group() != *g, ..Default::default() }));
    let n_shown = lines.read().len();
    // the time column only when a line shown has a time (most services' lines carry none)
    let timed = lines.read().iter().any(|l| l["time"].as_str().is_some_and(|t| !t.is_empty()));
    let cols = if timed { "grid-cols-[58px_96px_minmax(0,1fr)] max-[760px]:grid-cols-[72px_minmax(0,1fr)]" } else { "grid-cols-[96px_minmax(0,1fr)]" };
    let sel = picked().map(|(a, b)| (a.min(b), a.max(b)));
    let menu_line = menu_for().and_then(|n| lines.read().iter().find(|l| l["n"].as_u64() == Some(n)).cloned());
    rsx! {
        div { class: "flex flex-wrap items-center gap-1.5",
            Tip { text: "Show only lines with this text, or from this process", class: "min-w-0 flex-1", input { class: "input sm", r#type: "search", placeholder: "Filter text or process", "aria-label": "Filter logs", value: "{q}", oninput: move |e| q.set(e.value()) } }
            Tip { text: "Which logs · System: each system service and app · Translator: the ARM translator, per process · Boot: starting the device · Graphics: the GPU helper · Memory: memory clean-up",
                Pick { items, value: group(), label: "Which logs", class: "min-w-28", onchange: move |g| group.set(g) }
            }
        }
        div { class: "flex flex-wrap gap-1.5",
            Tip { text: if paused() { "Follow new lines again" } else { "Stop following new lines" }, button { class: if paused() { "btn xs" } else { "btn outline xs" }, onclick: move |_| paused.set(!paused()), if paused() { "Follow" } else { "Pause" } } }
            Tip { text: "Copy the lines shown · picked lines: right-click", button { class: "btn outline xs", r#type: "button", "aria-label": "Copy log lines", onclick: move |_| copy(s1()), "Copy" } }
            Tip { text: "Save the lines shown as a text file", button { class: "btn outline xs", r#type: "button", "aria-label": "Save log lines", onclick: move |_| { let name = v.hello.peek()["name"].as_str().unwrap_or("device").to_string(); api::save_text(&format!("x86Sim logs {name} {}.txt", fmt::stamp()), &(s2() + "\n")); }, "Save" } }
            Tip { text: "Clear the lines shown here (the log files stay)", button { class: "btn outline xs", r#type: "button", "aria-label": "Clear log lines", onclick: move |_| { lines.set(vec![]); picked.set(None); msg.set("Nothing new yet".into()); }, "Clear" } }
        }
        // a log, but not read out line by line (hundreds a minute would drown everything else); it scrolls by keys too
        div { id: "dv-logbox", role: "log", "aria-label": "Log lines", "aria-live": "off", tabindex: "0",
            onmounted: move |e| logbox.set(Some(e.data())),
            class: "h-80 overflow-auto overscroll-contain rounded-lg border bg-zinc-50 py-1 font-mono text-[11px] leading-[18px] select-text dark:bg-zinc-900/60",
            if lines.read().is_empty() { div { class: "px-2.5 py-1 muted", "{msg}" } }
            for l in lines.read().iter() {
                {
                    let t = l["text"].as_str().unwrap_or("").to_string();
                    let low = t.to_lowercase();
                    let c = if ["error", "fail", "crash"].iter().any(|w| low.contains(w)) { "text-red-700 dark:text-red-400" } else if low.contains("warn") { "text-amber-700 dark:text-amber-400" } else { "" };
                    let n = l["n"].as_u64().unwrap_or(0);
                    let on = sel.is_some_and(|(a, b)| n >= a && n <= b);
                    let bg = if on { "bg-blue-100 dark:bg-blue-950" } else { "hover:bg-zinc-200/60 dark:hover:bg-zinc-800" };
                    rsx! {
                        div { key: "{n}", class: "ll grid {cols} gap-x-2 px-2.5 whitespace-nowrap {bg}",
                            "data-n": "{n}", "data-picked": "{on}",
                            // Shift+click picks a range of lines rather than stretching a text selection
                            onmousedown: move |e: MouseEvent| if e.modifiers().shift() { e.prevent_default(); },
                            onclick: move |e: MouseEvent| {
                                let shift = e.modifiers().shift();
                                // a drag that selected text picks nothing
                                if !shift && !selected_text().is_empty() { return; }
                                picked.set(match picked() {
                                    Some((a, _)) if shift => Some((a, n)),
                                    Some((a, b)) if a == n && b == n => None,
                                    _ => Some((n, n)),
                                });
                            },
                            oncontextmenu: move |e: MouseEvent| {
                                e.prevent_default();
                                menu_for.set(Some(n));
                                let p = e.client_coordinates();
                                spawn(async move { gloo_timers::future::TimeoutFuture::new(0).await; show_menu_at("dv-logmenu", p.x, p.y); });
                            },
                            if timed { span { class: "lt overflow-hidden muted max-[760px]:hidden", "{l[\"time\"].as_str().unwrap_or(\"\")}" } }
                            span { class: "ls overflow-hidden text-ellipsis text-cyan-700 dark:text-cyan-400", "{l[\"source\"].as_str().unwrap_or(\"\")}" }
                            span { class: "lm min-w-0 overflow-hidden text-ellipsis [overflow-wrap:anywhere] {c}", "{t}" }
                        }
                    }
                }
            }
        }
        div { id: "dv-logmenu", class: "menu", popover: "auto",
            if let Some(l) = menu_line.clone() {
                button { r#type: "button", onclick: move |_| { copy(log_text(&l)); hide_menu("dv-logmenu"); }, "Copy this line" }
            }
            if sel.is_some() {
                button { r#type: "button", onclick: move |_| { copy(picked_text()); hide_menu("dv-logmenu"); }, "Copy the picked lines" }
            }
            if !selected_text().is_empty() {
                button { r#type: "button", onclick: move |_| { copy(selected_text()); hide_menu("dv-logmenu"); }, "Copy the selected text" }
            }
            button { r#type: "button", onclick: move |_| { copy(shown()); hide_menu("dv-logmenu"); }, "Copy all {n_shown} lines shown" }
        }
    }
}

// ---- Network: an app's requests (host/simnet), capture on / off, details, mocks
#[component]
fn Network() -> Element {
    let mut open = use_signal(|| false);
    rsx! { Fold { id: "network", title: "Network", onopen: move |o| open.set(o), if open() { NetBody {} } } }
}

#[component]
fn NetBody() -> Element {
    let v = view();
    let base = move || api::phone_path(&v.id.peek(), "net/");
    let mut apps = use_signal(Vec::<Value>::new);
    let mut cap = use_signal(String::new);
    let mut filter = use_signal(String::new);
    let mut ff = use_signal(String::new);
    let mut app = use_signal(String::new);
    let mut entries = use_signal(Vec::<Value>::new);
    let mut meta = use_signal(|| Value::Null);
    let mut sel = use_signal(|| None::<String>);
    let mut detail = use_signal(|| Value::Null);
    let mut gen = use_signal(|| 0u64);
    let load_apps = move || { spawn(async move { if let Ok(r) = api::get_json(&format!("{}apps", base())).await { apps.set(r["apps"].as_array().cloned().unwrap_or_default()) } }); };
    use_hook(move || { load_apps(); });
    use_effect(move || { let t = filter(); spawn(async move { gloo_timers::future::TimeoutFuture::new(250).await; if *filter.peek() == t { ff.set(t.trim().to_string()) } }); });
    use_effect(move || { let (_a, _b) = (ff(), app()); *gen.write() += 1; entries.set(vec![]); });
    use_future(move || async move {
        let mut last = 0f64;
        let mut my = 0u64;
        loop {
            if *gen.peek() != my { my = *gen.peek(); last = 0.0; }
            let url = format!("{}log?after={last}&filter={}&app={}", base(), api::enc(&ff.peek()), api::enc(&app.peek()));
            if let Ok(r) = api::get_json(&url).await {
                if *gen.peek() == my {
                    let mut cur = entries.peek().clone();
                    for e in r["entries"].as_array().cloned().unwrap_or_default() {
                        match cur.iter_mut().find(|x| x["id"] == e["id"]) { Some(x) => *x = e, None => cur.push(e) }
                    }
                    cur.sort_by(|a, b| a["ts"].as_f64().unwrap_or(0.0).total_cmp(&b["ts"].as_f64().unwrap_or(0.0)));
                    let k = cur.len().saturating_sub(500);
                    cur.drain(..k);
                    let pend: Vec<f64> = cur.iter().filter(|e| e["pending"] == true).filter_map(|e| e["ts"].as_f64()).collect();
                    let ends: Vec<f64> = cur.iter().filter(|e| e["pending"] != true).filter_map(|e| e["end_ts"].as_f64().or(e["ts"].as_f64())).collect();
                    last = if !pend.is_empty() { pend.iter().cloned().fold(f64::MAX, f64::min) - 1e-3 } else if !ends.is_empty() { ends.iter().cloned().fold(last, f64::max) } else { last };
                    if *entries.peek() != cur { entries.set(cur); }
                    meta.set(r);
                }
            }
            gloo_timers::future::TimeoutFuture::new(1500).await;
        }
    });
    let name_of = move |b: &str| apps.read().iter().find(|a| a["bundle_id"] == b).and_then(|a| a["name"].as_str().map(String::from)).unwrap_or(b.to_string());
    let capture = move |bundle: String, on: bool, relaunch: bool| { spawn(async move {
        if bundle.is_empty() { return toast("Choose an app"); }
        match api::post(&format!("{}capture", base()), json!({"app": bundle, "on": on, "relaunch": relaunch})).await {
            Ok(r) => toast(if on { if r["hooked"] == false { "Capture on · Hook not started".to_string() } else { format!("Capturing {}", name_of(&bundle)) } } else { format!("Capture off for {}", name_of(&bundle)) }),
            Err(e) => toast_err(e),
        }
    }); };
    let show = move |id: String| { sel.set(Some(id.clone())); spawn(async move { match api::get_json(&format!("{}request?id={}", base(), api::enc(&id))).await { Ok(r) => detail.set(r), Err(e) => toast_err(e) } }); };
    let lines = move || entries.read().iter().map(|e| e["line"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>().join("\n");
    let l2 = lines;
    let mine: Vec<Value> = apps.read().iter().filter(|a| a["user"] == true).cloned().collect();
    let m = meta();
    let r = detail();
    let q = |t: &str| format!("'{}'", t.replace('\'', "'\\''"));
    let curl = if r.is_object() { let mut parts = vec![format!("curl -X {}", r["method"].as_str().unwrap_or("GET")), q(r["url"].as_str().unwrap_or(""))]; for (k, val) in r["req_headers"].as_object().cloned().unwrap_or_default() { parts.push(format!("-H {}", q(&format!("{k}: {}", val.as_str().unwrap_or(""))))); } if let (Some(b), false) = (r["req_body"].as_str(), r["req_body_b64"] == true) { parts.push(format!("--data-raw {}", q(b))); } parts.join(" ") } else { String::new() };
    let kv = |o: &Value| o.as_object().map(|o| o.iter().map(|(k, v)| format!("{k}: {}", v.as_str().map(String::from).unwrap_or(v.to_string()))).collect::<Vec<_>>().join("\n")).filter(|s| !s.is_empty()).unwrap_or("–".into());
    let body_of = |b: &Value, b64: bool, size: &Value, trunc: bool| match b.as_str() { None => if size.as_u64().unwrap_or(0) > 0 { format!("{size} bytes (not kept)") } else { "–".into() }, Some(s) if b64 => format!("({size} bytes, base64{})\n{}", if trunc { ", cut" } else { "" }, &s[..s.len().min(4000)]), Some(s) => format!("{s}{}", if trunc { "\n… (cut)" } else { "" }) };
    let timing = ["dns", "connect", "tls", "send", "wait", "receive", "first_byte", "total"].iter().filter_map(|k| r["timing"][k].as_f64().map(|v| format!("{k} {v}"))).collect::<Vec<_>>().join("  ");
    let pre = "max-h-40 overflow-auto rounded bg-zinc-100 dark:bg-zinc-800 p-2 text-[11px] whitespace-pre-wrap";
    let mut app_items = vec![PickItem::new("", "All apps")];
    app_items.extend(m["apps"].as_array().cloned().unwrap_or_default().iter().filter_map(|a| a.as_str()).map(|a| PickItem { value: a.into(), label: name_of(a), title: a.into(), ..Default::default() }));
    let rhead = format!("{} {}", r["method"].as_str().or(r["proto"].as_str()).unwrap_or(""), r["url"].as_str().map(String::from).unwrap_or_else(|| format!("{}:{}", r["host"].as_str().unwrap_or(""), r["port"])));
    let rmeta = [r["status"].as_u64().map(|s| format!("status {s}")), r["error"].as_object().map(|e| format!("{} {}: {}", e.get("domain").and_then(|x| x.as_str()).unwrap_or(""), e.get("code").map(|x| x.to_string()).unwrap_or_default(), e.get("text").and_then(|x| x.as_str()).unwrap_or(""))), r["protocol"].as_str().map(String::from), r["remote"].as_str().map(String::from), r["mock"].as_str().map(|m| format!("mock {m}")), r["redirect_to"].as_str().map(|t| format!("→ {t}"))].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let dur_line = r["duration_ms"].as_f64().map(|d| format!("duration {d}")).unwrap_or("–".into());
    let mocks_line = m["mocks"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" · ");
    let (u1, c1) = (r["url"].as_str().unwrap_or("").to_string(), curl.clone());
    rsx! {
        for c in m["captures"].as_array().cloned().unwrap_or_default() {
            { let a = c["app"].as_str().unwrap_or("").to_string(); let a2 = a.clone(); rsx! {
                div { key: "{a}", class: "flex items-center gap-2 text-sm", Tip { text: a.clone(), class: "flex-1 truncate", "{name_of(&a)}" }
                    Tip { text: "Capture off for this app", button { class: "btn outline xs", onclick: move |_| capture(a2.clone(), false, false), "Stop" } } }
            } }
        }
        div { class: "flex items-center gap-1.5", onpointerdown: move |_| { load_apps(); },
            Pick { items: mine.iter().map(|a| PickItem { value: a["bundle_id"].as_str().unwrap_or("").into(), label: a["name"].as_str().unwrap_or("").into(), title: a["bundle_id"].as_str().unwrap_or("").into(), ..Default::default() }).collect(), value: cap(), label: "App to capture", class: "min-w-0 flex-1", placeholder: if mine.is_empty() { "No installed apps" } else { "Choose an app" }, onchange: move |v| cap.set(v) }
            Tip { text: "Its requests from a fresh launch, HTTPS in the clear (URLSession; other stacks as connections)", button { class: "btn outline sm", onclick: move |_| capture(cap(), true, true), "Capture + relaunch" } }
        }
        div { class: "flex flex-wrap items-center gap-1.5",
            Tip { text: "Words, status:4xx, method:POST, error", class: "min-w-0 flex-1", input { class: "input sm", placeholder: "Filter", "aria-label": "Filter requests", value: "{filter}", oninput: move |e| filter.set(e.value()) } }
            Pick { items: app_items, value: app(), label: "Which app", class: "min-w-28", onchange: move |a| app.set(a) }
        }
        div { class: "flex flex-wrap gap-1.5",
            Tip { text: "Copy the requests shown", button { class: "btn outline xs", r#type: "button", "aria-label": "Copy requests", onclick: move |_| copy(lines()), "Copy" } }
            Tip { text: "Save the requests shown as a text file", button { class: "btn outline xs", r#type: "button", "aria-label": "Save requests", onclick: move |_| { let name = v.hello.peek()["name"].as_str().unwrap_or("device").to_string(); api::save_text(&format!("x86Sim requests {name} {}.txt", fmt::stamp()), &(l2() + "\n")); }, "Save" } }
            Tip { text: "Empty the recorded requests", button { class: "btn outline xs", r#type: "button", "aria-label": "Clear requests", onclick: move |_| { spawn(async move { match api::post(&format!("{}clear", base()), if app.peek().is_empty() { json!({}) } else { json!({"app": app.peek().clone()}) }).await { Ok(_) => { *gen.write() += 1; entries.set(vec![]); } Err(e) => toast_err(e) } }); }, "Clear" } }
        }
        ul { "aria-label": "Requests", class: "max-h-72 overflow-auto rounded-lg border font-mono text-[11px]",
            if entries.read().is_empty() { li { class: "p-2 muted", if filter().is_empty() && app().is_empty() { "No requests yet" } else { "Nothing matches" } } }
            for e in entries.read().iter().cloned() {
                {
                    let id = e["id"].as_str().map(String::from).unwrap_or(e["id"].to_string());
                    let pending = e["pending"] == true;
                    let status = e["status"].as_u64();
                    let st = if pending { "…".to_string() } else if let Some(s) = status { s.to_string() } else if e["kind"] == "conn" { "conn".into() } else { "ERR".into() };
                    let bad = !pending && (status.unwrap_or(0) >= 400 || (status.is_none() && e["kind"] != "conn"));
                    let sc = if bad { "text-red-700 dark:text-red-400" } else if status.unwrap_or(0) >= 300 { "text-amber-700 dark:text-amber-400" } else { "" };
                    let on = sel() == Some(id.clone());
                    let mock = e["mock"].as_str().map(|m| format!("[{m}] ")).unwrap_or_default();
                    let dur = e["duration_ms"].as_f64().map(|d| format!("{} ms", d.round())).unwrap_or_default();
                    let i2 = id.clone();
                    let mut sh = show;
                    rsx! {
                        li { key: "{id}",
                            button { r#type: "button", "aria-pressed": "{on}", "aria-controls": "net-detail",
                                class: if on { "grid w-full cursor-pointer grid-cols-[2.5rem_3rem_1fr_3.5rem] gap-2 bg-zinc-100 px-2 py-1 text-left focus-visible:outline-offset-[-2px] dark:bg-zinc-800" } else { "grid w-full cursor-pointer grid-cols-[2.5rem_3rem_1fr_3.5rem] gap-2 px-2 py-1 text-left hover:bg-zinc-100 focus-visible:outline-offset-[-2px] dark:hover:bg-zinc-800" },
                                onclick: move |_| sh(i2.clone()),
                                span { class: sc, "{st}" }
                                span { "{e[\"method\"].as_str().unwrap_or(\"\")}" }
                                Tip { text: e["line"].as_str().unwrap_or("").to_string(), class: "truncate", "{mock}{e[\"url\"].as_str().unwrap_or(\"\")}" }
                                span { class: "text-right muted", "{dur}" }
                            }
                        }
                    }
                }
            }
        }
        // the request picked: said when it loads
        span { class: "sr-only", role: "status", if r.is_object() { "{rhead}" } }
        if r.is_object() {
            div { id: "net-detail", class: "flex flex-col gap-1.5 text-xs",
                h4 { class: "font-medium break-all", "{rhead}" }
                if r["kind"] != "conn" { div { class: "flex gap-1.5", button { class: "btn outline xs", r#type: "button", onclick: move |_| copy(u1.clone()), "Copy URL" } button { class: "btn outline xs", r#type: "button", onclick: move |_| copy(c1.clone()), "Copy as curl" } } }
                div { class: "muted", "{rmeta}" }
                h4 { class: "font-medium", "Timing (ms)" }
                pre { class: pre, if timing.is_empty() { "{dur_line}" } else { "{timing}" } }
                if r["kind"] == "conn" {
                    h4 { class: "font-medium", "Bytes" }
                    pre { class: pre, "out {r[\"bytes_out\"]}  in {r[\"bytes_in\"]}" }
                } else {
                    h4 { class: "font-medium", "Request headers" } pre { class: pre, "{kv(&r[\"req_headers\"])}" }
                    h4 { class: "font-medium", "Request body" } pre { class: pre, "{body_of(&r[\"req_body\"], r[\"req_body_b64\"] == true, &r[\"req_body_size\"], r[\"req_body_truncated\"] == true)}" }
                    h4 { class: "font-medium", "Response headers" } pre { class: pre, "{kv(&r[\"resp_headers\"])}" }
                    h4 { class: "font-medium", "Response body" } pre { class: pre, "{body_of(&r[\"resp_body\"], r[\"resp_body_b64\"] == true, &r[\"resp_body_size\"], r[\"resp_body_truncated\"] == true)}" }
                }
            }
        }
        if m["mocks"].as_array().is_some_and(|a| !a.is_empty()) { span { class: "text-xs muted", "Mocks: {mocks_line}" } }
    }
}

// ---- Share: this device's links and the tunnels that make them reach other machines
#[component]
fn ShareFold() -> Element {
    let v = view();
    let mut info = use_signal(|| None::<(Vec<String>, usize)>);
    let load = move || { spawn(async move {
        if let (Ok(u), Ok(l)) = (api::get_json("/api/urls").await, api::get_json("/api/links").await) {
            let up = u["tunnels"].as_array().cloned().unwrap_or_default().iter().filter(|t| t["state"] == "up").map(|t| match t["kind"].as_str().unwrap_or("") { "tailscale" => "Tailscale", "funnel" => "Funnel", "cloudflared" => "Cloudflare", o => o }.to_string()).collect();
            let id = v.id.peek().clone();
            let mine = l.as_array().cloned().unwrap_or_default().iter().filter(|x| x["phone"].is_null() || x["phone"] == id.as_str()).count();
            info.set(Some((up, mine)));
        }
    }); };
    rsx! {
        Fold { id: "share", title: "Share", label: "Share this device", summary: info().map(|i| i.0.join(", ")).unwrap_or_default(), onopen: move |o| if o { load(); },
            match info() {
                Some((up, mine)) => rsx! { Facts { KV { k: "Reachable", v: if up.is_empty() { "This machine only".to_string() } else { up.join(", ") } } KV { k: "Links", v: if mine > 0 { format!("{mine} for this device") } else { "None yet".into() } } } },
                None => rsx! { Busy {} },
            }
            button { class: "btn outline sm self-start", r#type: "button", "aria-haspopup": "dialog", onclick: move |_| { let mut s = hub().share; s.set(Some(Some(v.id.peek().clone()))); }, "Make a link…" }
        }
    }
}

// ---- the Accessibility Inspector: point at an element on the screen (its frame and properties), its actions, the audit

#[derive(Clone, PartialEq, Default)]
pub struct AxBox {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub cls: String,
    pub label: String,
}

/// What the inspector draws over the screen (PhoneView renders it)
#[derive(Clone, PartialEq, Default)]
pub struct AxLayer {
    pub live: bool,
    pub boxes: Vec<AxBox>,
}

#[component]
fn AxPanel() -> Element {
    let v = view();
    let control = hub().control();
    let base = move || api::phone_path(&v.id.peek(), "ax/");
    let mut on = use_signal(|| false);
    let mut all = use_signal(|| false);
    let mut dyn_type = use_signal(|| false);
    let mut tree = use_signal(|| Value::Null);
    let mut sel = use_signal(|| None::<Value>);
    let mut hover = use_signal(|| None::<Value>);
    let mut status = use_signal(String::new);
    let mut audit = use_signal(|| Value::Null);
    let mut auditing = use_signal(|| false);
    let mut mark = use_signal(|| None::<Value>);
    let refresh = move || { spawn(async move {
        match api::get_json(&format!("{}tree", base())).await {
            Ok(t) => {
                let els = t["elements"].as_array().cloned().unwrap_or_default();
                let cur_sel = sel.peek().clone();
                if let Some(s) = cur_sel { sel.set(els.iter().find(|e| e["ref"] == s["ref"]).cloned()); }
                let front = t["front"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ");
                status.set(format!("{} elements · {} · {} ms{}", els.len(), front, t["ms"], match t["hidden"].as_array().map(|h| h.len()).unwrap_or(0) { 0 => String::new(), n => format!(" · {n} hidden from VoiceOver") }));
                let mut f = v.front;
                if *f.peek() != front { f.set(front); }
                tree.set(t);
            }
            Err(e) => status.set(e.message),
        }
    }); };
    use_future(move || async move {
        loop {
            if on() { refresh(); }
            gloo_timers::future::TimeoutFuture::new(2500).await;
        }
    });
    use_effect(move || { if !on() { sel.set(None); hover.set(None); status.set(String::new()); } else { refresh(); } });
    // pointing: the element under the pointer (the system's layers first, then the smallest)
    use_effect(move || {
        let Some((x, y, click)) = (v.ax_pick)() else { hover.set(None); return };
        let t = tree.peek();
        let (sw, sh) = (t["screen"][0].as_f64().unwrap_or(1.0), t["screen"][1].as_f64().unwrap_or(1.0));
        let (px, py) = (x * sw, y * sh);
        let rank = |l: &str| match l { "system" => 0, "status" => 1, "window" => 2, "app" => 3, _ => 4 };
        let best = t["elements"].as_array().cloned().unwrap_or_default().into_iter().filter(|e| {
            let f = &e["frame"];
            let (fx, fy, fw, fh) = (f[0].as_f64().unwrap_or(0.0), f[1].as_f64().unwrap_or(0.0), f[2].as_f64().unwrap_or(0.0), f[3].as_f64().unwrap_or(0.0));
            e["offscreen"] != true && e["covered"] != true && px >= fx && py >= fy && px <= fx + fw && py <= fy + fh
        }).min_by(|a, b| {
            let k = |e: &Value| (rank(e["layer"].as_str().unwrap_or("")), if e["role"] == "webview" { 1 } else { 0 }, (e["frame"][2].as_f64().unwrap_or(0.0) * e["frame"][3].as_f64().unwrap_or(0.0)) as u64);
            k(a).cmp(&k(b))
        });
        drop(t);
        if click { sel.set(best); mark.set(None); } else if *hover.peek() != best { hover.set(best); }
    });
    // what to draw over the screen
    use_effect(move || {
        let t = tree.read();
        let (sw, sh) = (t["screen"][0].as_f64().unwrap_or(1.0), t["screen"][1].as_f64().unwrap_or(1.0));
        let bx = |f: &Value, cls: &str, label: String| AxBox { x: f[0].as_f64().unwrap_or(0.0) / sw * 100.0, y: f[1].as_f64().unwrap_or(0.0) / sh * 100.0, w: f[2].as_f64().unwrap_or(0.0) / sw * 100.0, h: f[3].as_f64().unwrap_or(0.0) / sh * 100.0, cls: cls.into(), label };
        let mut boxes = vec![];
        if !t.is_null() && t["platform"] != "xros" {
            if all() { for e in t["elements"].as_array().cloned().unwrap_or_default() { if e["offscreen"] != true && e["role"] != "webview" { boxes.push(bx(&e["frame"], "all", String::new())); } } }
            if let Some(m) = mark() { boxes.push(bx(&m["frame"], &format!("mark {}", m["severity"].as_str().unwrap_or("")), m["rule"].as_str().unwrap_or("").into())); }
            if let Some(h) = hover().filter(|h| Some(h) != sel().as_ref()) { boxes.push(bx(&h["frame"], "hover", format!("{}{}", h["role"].as_str().unwrap_or(""), h["label"].as_str().filter(|l| !l.is_empty()).map(|l| format!(" · {}", l.chars().take(40).collect::<String>())).unwrap_or_default()))); }
            if let Some(s) = sel() { boxes.push(bx(&s["frame"], "sel", format!("@{}", s["ref"].as_str().unwrap_or("")))); }
        }
        let mut ax = v.ax;
        ax.set(AxLayer { live: on(), boxes });
    });
    use_drop(move || { let mut ax = v.ax; ax.set(AxLayer::default()); });
    let act = move |action: String, arg: Option<String>| { spawn(async move {
        let target = sel.peek().as_ref().map(|s| format!("@{}", s["ref"].as_str().unwrap_or(""))).unwrap_or_default();
        status.set(format!("{action}…"));
        match api::post(&format!("{}action", base()), json!({"target": target, "action": action, "arg": arg})).await {
            Ok(r) => { status.set(r["did"].as_str().unwrap_or("").to_string()); gloo_timers::future::TimeoutFuture::new(300).await; refresh(); }
            Err(e) => status.set(e.message),
        }
    }); };
    let run_audit = move |_| { spawn(async move {
        auditing.set(true);
        match api::get_json(&format!("{}audit{}", base(), if dyn_type() { "?dynamic_type=1" } else { "" })).await {
            Ok(a) => { audit.set(a); if tree.peek().is_null() { refresh(); } }
            Err(e) => toast_err(e),
        }
        auditing.set(false);
    }); };
    let a = audit();
    rsx! {
        div { class: "flex flex-wrap items-center gap-2",
            Tip { text: "Point at an element, or pick it from the list; touches pause meanwhile", button { class: "btn outline sm", r#type: "button", "aria-pressed": "{on()}", onclick: move |_| on.set(!on()), "Inspect" } }
            Tip { text: "Accessibility audit of the app in front", button { class: "btn outline sm", r#type: "button", disabled: auditing(), onclick: run_audit, if auditing() { if dyn_type() { "Auditing · about 10 s…" } else { "Auditing…" } } else { "Run audit" } } }
            Tip { text: "Draw every element's frame", label { class: "flex items-center gap-1.5 text-xs", input { class: "check", r#type: "checkbox", checked: all(), onchange: move |e| { all.set(e.checked()); if e.checked() && !on() { on.set(true) } } } "All frames" } }
            if control { Tip { text: "The audit also checks the largest text size; the device's changes for a few seconds", class: "flex items-center gap-1.5 text-xs",
                span { "aria-hidden": "true", "Dynamic Type" }
                Switch { checked: dyn_type(), label: "Dynamic Type", onchange: move |b: bool| dyn_type.set(b) }
            } }
        }
        // what the inspector says: its element count, an action's result, the audit's (announced)
        span { class: "text-xs muted", role: "status",
            "{status}"
            if a.is_object() { span { class: "sr-only", " · audit: {a[\"errors\"]} errors, {a[\"warnings\"]} warnings" } }
        }
        if on() && sel().is_none() { Tip { text: "Point at one on the screen, or pick one from the list", class: "self-start text-xs muted", "Nothing selected" } }
        if let Some(s) = sel() {
            div { class: "flex flex-col gap-2",
                h4 { class: "flex items-center gap-2 text-sm", b { class: "truncate", if s["label"].as_str().is_some_and(|l| !l.is_empty()) { "{s[\"label\"].as_str().unwrap_or(\"\")}" } else { "(no label)" } } Badge { tone: "outline", "{s[\"role\"].as_str().unwrap_or(\"\")}" } }
                table { class: "text-xs", tbody {
                    for p in s["properties"].as_array().cloned().unwrap_or_default() {
                        tr { th { scope: "row", class: "pe-3 text-left align-top font-normal whitespace-nowrap muted", "{p[0].as_str().unwrap_or(\"\")}" } td { class: "break-all", "{p[1].as_str().unwrap_or(\"\")}" } }
                    }
                } }
                if control {
                    div { class: "flex flex-wrap gap-1.5", role: "group", "aria-label": "Actions",
                        for x in s["actions"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str().map(String::from)) {
                            if let Some(c) = x.strip_prefix("custom:").map(String::from) {
                                Tip { key: "{x}", text: "Custom action", button { class: "btn outline xs", onclick: move |_| act("custom".into(), Some(c.clone())), "{c}" } }
                            } else if x == "scroll" {
                                for (d, t) in [("up", "↑"), ("down", "↓"), ("left", "←"), ("right", "→")] {
                                    Tip { key: "{d}", text: format!("VoiceOver three-finger swipe {d}"), button { class: "btn outline xs", r#type: "button", "aria-label": "Scroll {d}", onclick: move |_| act("scroll".into(), Some(d.into())), "Scroll {t}" } }
                                }
                            } else if !x.contains(' ') {
                                button { key: "{x}", class: "btn outline xs", onclick: { let x = x.clone(); move |_| act(x.clone(), None) }, "{x.replace('_', \" \")}" }
                            }
                        }
                    }
                }
            }
        }
        // the screen's elements as a list (every platform): pick one by keyboard, a screen reader or an agent, then its actions
        if on() && !tree.read().is_null() {
            ul { class: "max-h-56 overflow-auto rounded border text-xs", "aria-label": "Screen elements",
                for e in tree.read()["elements"].as_array().cloned().unwrap_or_default().into_iter().filter(|e| e["role"] != "webview" && e["offscreen"] != true).take(300) {
                    {
                        let e2 = e.clone();
                        let on_ = sel().as_ref().is_some_and(|s| s["ref"] == e["ref"]);
                        rsx! {
                            li { key: "{e[\"ref\"]}",
                                button { r#type: "button", "aria-pressed": "{on_}",
                                    class: if on_ { "block w-full cursor-pointer truncate bg-zinc-100 px-2 py-1 text-left focus-visible:outline-offset-[-2px] dark:bg-zinc-800" } else { "block w-full cursor-pointer truncate px-2 py-1 text-left hover:bg-zinc-100 focus-visible:outline-offset-[-2px] dark:hover:bg-zinc-800" },
                                    onclick: move |_| { sel.set(Some(e2.clone())); mark.set(None); },
                                    code { "@{e[\"ref\"].as_str().unwrap_or(\"\")}" } " {e[\"role\"].as_str().unwrap_or(\"\")} {e[\"label\"].as_str().unwrap_or(\"\")}"
                                }
                            }
                        }
                    }
                }
            }
        }
        if a.is_object() {
            div { class: "flex flex-col gap-2",
                div { class: "flex flex-wrap items-center gap-2 text-xs",
                    b { "{a[\"errors\"]} errors · {a[\"warnings\"]} warnings · {a[\"infos\"]} info" }
                    span { class: "muted", "({a[\"checked\"]} elements of {a[\"apps\"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(\", \")})" }
                    button { class: "btn outline xs", r#type: "button", "aria-label": "Copy the audit as JSON", onclick: move |_| copy(serde_json::to_string_pretty(&audit.peek().clone()).unwrap_or_default()), "Copy JSON" }
                    button { class: "btn ghost xs", r#type: "button", "aria-label": "Close the audit", onclick: move |_| { audit.set(Value::Null); mark.set(None); }, "Close" }
                }
                if a["findings"].as_array().is_none_or(|f| f.is_empty()) { span { class: "text-xs muted", "No issues" } }
                for f in a["findings"].as_array().cloned().unwrap_or_default() {
                    {
                        let f2 = f.clone();
                        let sev = f["severity"].as_str().unwrap_or("").to_string();
                        let tone = match sev.as_str() { "error" => "error", "warning" => "warning", _ => "info" };
                        let word = match sev.as_str() { "error" => "Error", "warning" => "Warning", "info" => "Info", o => o }.to_string();
                        let marked = mark().as_ref().is_some_and(|m| *m == f);
                        rsx! {
                            button { r#type: "button", "aria-pressed": "{marked}", class: "block w-full cursor-pointer rounded border p-2 text-left text-xs hover:bg-zinc-100 dark:hover:bg-zinc-800",
                                onclick: move |_| { mark.set(Some(f2.clone())); if let Some(r) = f2["ref"].as_str() { if let Some(e) = tree.peek()["elements"].as_array().and_then(|els| els.iter().find(|e| e["ref"] == r).cloned()) { sel.set(Some(e)); } } },
                                span { class: "flex items-center gap-1.5", Badge { tone, "{word}" } code { "{f[\"rule\"].as_str().unwrap_or(\"\")}" } if let Some(r) = f["ref"].as_str() { code { "@{r}" } } }
                                span { class: "mt-1 block", "{f[\"message\"].as_str().unwrap_or(\"\")}" }
                                span { class: "mt-0.5 block muted", "Fix: {f[\"fix\"].as_str().unwrap_or(\"\")}" }
                            }
                        }
                    }
                }
                for n in a["notes"].as_array().cloned().unwrap_or_default() { span { class: "text-xs muted", "{n.as_str().unwrap_or(\"\")}" } }
            }
        }
    }
}

// ---- Web Inspector: the device's inspectable pages, each with an Inspect link (share/inspect.rs)
#[component]
fn WebPanel() -> Element {
    let v = view();
    let mut pages = use_signal(|| None::<Vec<Value>>);
    let mut err = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let find = move |_| { spawn(async move {
        busy.set(true);
        err.set(String::new());
        match api::get_json(&format!("/api/web/{}", api::enc(&v.id.peek()))).await {
            Ok(j) => {
                if let Some(e) = j["ui_error"].as_str() { err.set(e.to_string()); }
                pages.set(Some(j["apps"].as_array().cloned().unwrap_or_default().iter().flat_map(|a| { let name = a["name"].as_str().or(a["bundle"].as_str()).unwrap_or("").to_string(); a["pages"].as_array().cloned().unwrap_or_default().into_iter().map(move |mut p| { p["app"] = json!(name.clone()); p }) }).collect()));
            }
            Err(e) => err.set(format!("Web Inspector: {}", e.message)),
        }
        busy.set(false);
    }); };
    rsx! {
        Tip { text: "Safari pages and inspectable web views, in Web Inspector", class: "self-start", button { class: "btn outline sm", disabled: busy(), onclick: find, if busy() { "Looking…" } else { "Find web pages" } } }
        if !err().is_empty() { ErrorLine { text: err() } }
        if pages().is_some_and(|p| p.is_empty()) { Tip { text: "Open one in Safari, or an app whose WKWebView sets isInspectable", class: "self-start text-xs muted", "No inspectable pages" } }
        for p in pages().unwrap_or_default() {
            div { key: "{p[\"href\"]}", class: "flex items-center gap-2 text-xs",
                a { class: "btn outline xs", href: "{p[\"href\"].as_str().unwrap_or(\"\")}", target: "_blank", rel: "noopener", "aria-label": "Inspect {p[\"title\"].as_str().filter(|t| !t.is_empty()).unwrap_or(\"(untitled)\")}", "Inspect" }
                Tip { text: p["url"].as_str().unwrap_or("").to_string(), class: "truncate", "{p[\"title\"].as_str().filter(|t| !t.is_empty()).unwrap_or(\"(untitled)\")} · {p[\"app\"].as_str().unwrap_or(\"\")}" }
            }
        }
    }
}

// ---- Performance: the screen's rate, who uses what; a 5 s CPU profile
#[component]
fn Perf() -> Element {
    let v = view();
    let d = detail_ctx()();
    let control = hub().control();
    if d.is_null() || d["phase"] == "Off" {
        return rsx! { span { class: "text-sm muted", "Off" } };
    }
    let fps = v.engine.read().as_ref().map(|e| e.num("curFps")).unwrap_or(0.0);
    let procs = d["procs"].as_array().cloned().unwrap_or_default();
    let max = procs.iter().filter_map(|p| p["memory_mb"].as_f64()).fold(1.0, f64::max);
    let n = d["processes"].as_u64().unwrap_or(0) as usize;
    let profile = api::with_token(&format!("{}?secs=5", api::phone_path(&v.id.read(), "profile.json")));
    let row = "grid grid-cols-[1fr_4rem_4rem_2.5rem] items-center gap-2 py-0.5";
    let gpu_line = format!("GPU helper (mtlvk){}", if d["gpu"]["users"].as_u64().unwrap_or(1) > 1 { format!(" · shared by {}", d["gpu"]["users"]) } else { String::new() });
    rsx! {
        if control { Tip { text: "5 s CPU profile of the app in front (speedscope JSON)", class: "self-start", a { class: "btn outline sm", href: "{profile}", download: "", "Profile 5 s" } } }
        Facts { KV { k: "Screen updates", v: if fps > 0.0 { format!("{fps} fps") } else { "Idle".into() } } }
        table { class: "flex flex-col text-xs",
            caption { class: "sr-only", "Processes" }
            thead { class: "contents", tr { class: "grid grid-cols-[1fr_4rem_4rem_2.5rem] gap-2 pb-1 muted", th { scope: "col", class: "text-left font-normal", "process" } td { "aria-hidden": "true" } th { scope: "col", class: "text-right font-normal", "memory" } th { scope: "col", class: "text-right font-normal", "cpu" } } }
            tbody { class: "contents",
            for p in procs.iter().cloned() {
                {
                    let m = p["memory_mb"].as_f64().unwrap_or(0.0);
                    let c = p["cpu_pct"].as_f64().unwrap_or(0.0);
                    let w = format!("{:.1}%", (m / max * 100.0).max(3.0));
                    rsx! {
                        tr { key: "{p[\"pid\"]}", class: row,
                            th { scope: "row", class: "min-w-0 text-left font-normal", Tip { text: format!("{} · pid {}", p["name"].as_str().unwrap_or(""), p["pid"]), class: "block truncate", "{p[\"name\"].as_str().unwrap_or(\"\")}" } }
                            td { class: "h-1 rounded bg-zinc-100 dark:bg-zinc-800", "aria-hidden": "true", span { class: "block h-1 rounded bg-zinc-900/70 dark:bg-zinc-50/70", width: "{w}" } }
                            td { class: "text-right tabular-nums", "{m.round()} MB" }
                            td { class: if c > 50.0 { "text-right tabular-nums text-amber-700 dark:text-amber-400" } else { "text-right tabular-nums" }, "{c.round()}%" }
                        }
                    }
                }
            }
            if d["gpu"].is_object() {
                tr { class: "{row} border-t pt-1",
                    th { scope: "row", class: "min-w-0 text-left font-normal", Tip { text: format!("Metal on Vulkan, outside this device's memory · pid {}", d["gpu"]["pid"]), class: "block truncate", "{gpu_line}" } }
                    td { "aria-hidden": "true" }
                    td { class: "text-right tabular-nums", "{d[\"gpu\"][\"memory_mb\"].as_f64().unwrap_or(0.0).round()} MB" }
                    td { class: "text-right tabular-nums", "{d[\"gpu\"][\"cpu_pct\"].as_f64().unwrap_or(0.0).round()}%" }
                }
            }
            }
        }
        if n > procs.len() { span { class: "text-xs muted", "and {n - procs.len()} smaller ones" } }
    }
}

// ---- Simulate: appearance, text size, contrast, fidelity, the keyboard
const SIZES: [(&str, &str); 7] = [("extra-small", "XS"), ("small", "S"), ("medium", "M"), ("large", "L"), ("extra-large", "XL"), ("extra-extra-large", "XXL"), ("extra-extra-extra-large", "XXXL")];

#[component]
fn Simulate() -> Element {
    let v = view();
    let mut open = use_signal(|| false);
    let mut s = use_signal(|| Value::Null);
    let mut busy = use_signal(|| false);
    use_effect(move || { if open() { spawn(async move { match api::get_json(&api::phone_path(&v.id.peek(), "simulate")).await { Ok(x) => s.set(x), Err(e) => toast_err(e) } }); } });
    let set = move |b: Value, said: String| { spawn(async move {
        busy.set(true);
        match api::post(&api::phone_path(&v.id.peek(), "simulate"), b).await { Ok(x) => { s.set(x); toast(said) } Err(e) => toast_err(format!("Couldn't do it: {e}")) }
        busy.set(false);
    }); };
    let sv = s();
    let phase = sv["phase"].as_str().unwrap_or("").to_string();
    let (running, off) = (phase == "Running", phase == "Off");
    let idle = !busy() && (running || off);
    let size = sv["content_size"].as_str().unwrap_or("").to_string();
    rsx! {
        Fold { id: "simulate", title: "Simulate", onopen: move |o| open.set(o),
            if sv.is_null() { Busy { text: "Reading…" } } else {
                if !running || busy() { Tip { text: if off { "The device is off: these settings take effect when it starts" } else { "" }, class: "self-start text-xs muted", if busy() { "Working…" } else if off { "Applies at next start" } else { "Starting or stopping" } } }
                Field { label: "Appearance", tip: "Features › Toggle Appearance",
                    Seg { items: seg_items(&[("light", "Light"), ("dark", "Dark")]), value: sv["appearance"].as_str().unwrap_or("").to_string(), disabled: !idle, label: "Appearance", onchange: move |a: String| set(json!({"appearance": a}), format!("{} appearance", if a == "dark" { "Dark" } else { "Light" })) }
                }
                Field { label: "Text size", tip: "Dynamic Type",
                    div { class: "overflow-x-auto", Seg { items: seg_items(&SIZES), value: size.clone(), disabled: !idle, label: "Text size", onchange: move |c: String| { let l = SIZES.iter().find(|x| x.0 == c).map(|x| x.1).unwrap_or(""); set(json!({"content_size": c}), format!("Text size {l}")) } } }
                    if !SIZES.iter().any(|x| x.0 == size) && size.starts_with("accessibility") { span { class: "text-xs muted", "Now {size}" } }
                }
                SwRow { label: "Increase Contrast", tip: "Settings › Accessibility › Display & Text Size", Switch { checked: sv["increase_contrast"] == true, disabled: !idle, label: "Increase Contrast", onchange: move |on: bool| set(json!({"increase_contrast": on}), format!("Increase Contrast {}", if on { "on" } else { "off" })) } }
                Field { label: "Fidelity", tip: "Fast: 2x scale, Reduce Transparency and Motion on. High: the model's own scale and every effect. Scale changes at next start",
                    Seg { items: seg_items(&[("fast", "Fast"), ("high", "High")]), value: sv["fidelity"].as_str().unwrap_or("").to_string(), disabled: !idle, label: "Fidelity", onchange: move |f: String| set(json!({"fidelity": f}), format!("Fidelity {f} (the scale at the next start)")) }
                }
                SwRow { label: "Connect Hardware Keyboard", tip: "Off: the on-screen keyboard shows on every text field", Switch { checked: sv["hw_keyboard"] == true, disabled: !idle, label: "Connect Hardware Keyboard", onchange: move |on: bool| set(json!({"hw_keyboard": on}), format!("Hardware keyboard {}", if on { "connected" } else { "disconnected" })) } }
                div { class: "flex flex-wrap gap-1.5",
                    Tip { text: "Needs a focused text field", button { class: "btn outline xs", r#type: "button", disabled: !running, onclick: move |_| if let Some(e) = v.engine.peek().clone() { e.send(json!({"t": "sys", "a": "soft_keyboard"})) }, "Toggle Software Keyboard" } }
                }
            }
        }
    }
}

// ---- Advanced (owner): the boot settings, the device's paths and ids, install an app
#[component]
fn Advanced(phone: Option<Phone>) -> Element {
    let v = view();
    let mut open = use_signal(|| false);
    let mut d = use_signal(|| Value::Null);
    let mut mem = use_signal(|| None::<String>);
    let mut env = use_signal(|| None::<String>);
    let mut path = use_signal(String::new);
    let mut up = use_signal(|| None::<f64>);
    // a new file input after each pick (the same file can be picked again)
    let mut file_n = use_signal(|| 0u32);
    let (mem_id, env_id, path_id) = (use_id("adv-mem"), use_id("adv-env"), use_id("adv-path"));
    use_effect(move || { if open() { spawn(async move { match api::get_json(&api::phone_path(&v.id.peek(), "settings")).await { Ok(x) => d.set(x), Err(e) => toast_err(e) } }); } });
    let save = move |b: Value| { spawn(async move {
        match api::post(&api::phone_path(&v.id.peek(), "settings"), b).await { Ok(x) => { d.write()["settings"] = x["settings"].clone(); toast("Saved · applies at next start") } Err(e) => toast_err(e) }
    }); };
    let running = phone.as_ref().is_some_and(|p| p.state == "running");
    let pname = phone.as_ref().map(|p| p.name.clone()).unwrap_or_default();
    let install_path = move |p: String| { spawn(async move {
        match api::post(&api::phone_path(&v.id.peek(), "install"), json!({"path": p})).await { Ok(r) => toast_kind(r["message"].as_str().unwrap_or("Installed").to_string(), "success"), Err(e) => toast_err(e) }
    }); };
    let n2 = pname.clone();
    let install_file = move |f: web_sys::File| {
        if !running { return toast_kind(format!("Start {n2} first"), "warning"); }
        spawn(async move {
            up.set(Some(0.0));
            match api::upload(&api::phone_path(&v.id.peek(), "install"), f, move |x| { let mut u = up; u.set(Some(x)) }).await { Ok(r) => toast_kind(r["message"].as_str().unwrap_or("Installed").to_string(), "success"), Err(e) => toast_err(e) }
            up.set(None);
        });
    };
    let dv = d();
    let s = dv["settings"].clone();
    let facts = dv["facts"].as_object().cloned().unwrap_or_default();
    let (root, dir) = (dv["runtime_root"].clone(), dv["dir"].clone());
    let n3 = pname.clone();
    rsx! {
        Fold { id: "adv", title: "Advanced", onopen: move |o| open.set(o),
            if dv.is_null() { Busy { text: "Reading…" } } else {
                Field { label: "Graphics", tip: "X86SIM_METAL · Applies at next start", Seg { items: seg_items(&[("all", "GPU"), ("backboardd", "System only"), ("0", "Software")]), value: s["metal"].as_str().unwrap_or("").to_string(), label: "Graphics", onchange: move |m: String| save(json!({"metal": m})) } }
                Field { label: "Background services", tip: "A64_JOBS · Full adds widgets; Slim and Minimal are for tests · Applies at next start", Seg { items: seg_items(&[("std", "Standard"), ("full", "Full"), ("slim", "Slim"), ("min", "Minimal")]), value: s["jobs"].as_str().unwrap_or("").to_string(), label: "Background services", onchange: move |j: String| save(json!({"jobs": j})) } }
                Field { label: "Memory cap", for_id: mem_id.clone(), tip: "X86SIM_MEM_MAX (systemd MemoryMax), e.g. 6G · Applies at next start",
                    input { id: "{mem_id}", class: "input sm w-32", placeholder: "No cap", value: "{mem().unwrap_or(s[\"mem_max\"].as_str().unwrap_or(\"\").to_string())}", oninput: move |e| mem.set(Some(e.value())),
                        onblur: move |_| { if let Some(m) = mem() { if m != s["mem_max"].as_str().unwrap_or("") { save(json!({"mem_max": m.trim()})); } } mem.set(None); },
                        onkeydown: move |e| if e.key() == Key::Enter { if let Some(m) = mem() { save(json!({"mem_max": m.trim()})); mem.set(None); } } }
                }
                SwRow { label: "Share the GPU helper", tip: "A64_MTLVK_SOCKET: one mtlvk for all running devices · Applies at next start", Switch { checked: dv["settings"]["share_mtlvk"] == true, label: "Share the GPU helper", onchange: move |b: bool| save(json!({"share_mtlvk": b})) } }
                Field { label: "Extra environment", for_id: env_id.clone(), tip: "A64_ENV for launchd_sim · Applies at next start",
                    input { id: "{env_id}", class: "input sm font-mono", placeholder: "KEY=value …", value: "{env().unwrap_or(dv[\"settings\"][\"extra_env\"].as_str().unwrap_or(\"\").to_string())}", oninput: move |e| env.set(Some(e.value())),
                        onblur: move |_| { if let Some(x) = env() { save(json!({"extra_env": x})); } env.set(None); },
                        onkeydown: move |e| if e.key() == Key::Enter { if let Some(x) = env() { save(json!({"extra_env": x})); env.set(None); } } }
                }
                Field { label: "Install an app", for_id: path_id.clone(), tip: ".app, .ipa or .xcarchive · drop one on the device's card, pick a file, or give a path on this machine",
                    div { class: "flex flex-wrap items-center gap-1.5",
                        // the input itself takes the focus (sr-only, not hidden); its label is the button people see
                        label { class: "btn outline xs focus-within:outline-2 focus-within:outline-offset-2 focus-within:outline-zinc-950 dark:focus-within:outline-zinc-50", Icon { name: "upload" } "File…"
                            input { key: "{file_n}", r#type: "file", accept: ".ipa,.zip", class: "sr-only",
                                onchange: move |e| {
                                    use dioxus::web::WebFileExt;
                                    if let Some(f) = e.files().first().and_then(|f| f.get_web_file()) { install_file(f); }
                                    *file_n.write() += 1;
                                }
                            }
                        }
                        input { id: "{path_id}", class: "input sm min-w-0 flex-1 font-mono", placeholder: "/path/to/App.app", value: "{path}", oninput: move |e| path.set(e.value()),
                            onkeydown: move |e| if e.key() == Key::Enter && !path().trim().is_empty() { if !running { toast_kind(format!("Start {n3} first"), "warning") } else { install_path(path().trim().to_string()) } } }
                    }
                    if let Some(x) = up() { Bar { value: Some(x), label: "Installing" } }
                }
                Facts { class: "gap-1", for (k, val) in facts { KV { key: "{k}", k: k.clone(), v: val.as_str().map(String::from).unwrap_or(val.to_string()), tip: val.as_str().map(String::from).unwrap_or(val.to_string()), mono: true } } }
                div { class: "flex flex-wrap gap-1.5",
                    Tip { text: "Open Pre-translate for this device's version and apps",
                        button { class: "btn outline xs", r#type: "button", onclick: move |_| { let (r, d) = (root.clone(), dir.clone()); spawn(async move { match api::post("/api/hub/aot/select", json!({"root": r, "device": d})).await { Ok(_) => go(crate::Route::Pretranslate {}), Err(e) => toast_err(e) } }); }, Icon { name: "zap" } "Pre-translate this version" }
                    }
                }
            }
        }
    }
}

// ---- Sound and stream: volume and the microphone (this browser), the picture's quality, codec and rate
#[component]
fn SoundStream() -> Element {
    let v = view();
    let control = hub().control();
    let Some(e) = v.engine.read().clone() else { return rsx! {} };
    let mut tick = use_signal(|| 0u32);
    let _ = tick();
    let (e1, e2, e3, e4, e5, e6) = (e.clone(), e.clone(), e.clone(), e.clone(), e.clone(), e.clone());
    let can_mic = e.flag("canMic");
    let can_h264 = e.flag("canH264");
    rsx! {
        Field { label: "Volume", tip: "This browser only",
            div { class: "flex items-center gap-3",
                Range { class: "flex-1", min: 0.0, max: 1.0, step: 0.05, value: e.num("volume"), label: "Volume", valuetext: format!("{}%", (e.num("volume") * 100.0).round()), oninput: move |x: f64| e1.act1("setVolume", x.into()), onchange: move |x: f64| e2.act1("setVolume", x.into()) }
                if control { Tip { text: if can_mic { "Your microphone into the device" } else { "Needs HTTPS or localhost" }, button { class: "btn outline xs", r#type: "button", "aria-pressed": "{(v.mic)()}", disabled: !can_mic, onclick: move |_| if (v.mic)() { e3.act("micStop") } else { e3.act("micStart") }, Icon { name: "mic" } "Mic" } } }
            }
        }
        Field { label: "Picture",
            div { class: "flex flex-wrap gap-1.5",
                Seg { items: seg_items(&[("0", "Low"), ("1", "Medium"), ("2", "High")]), value: e.num("quality").to_string(), label: "Quality", onchange: move |q: String| { e4.act1("setQuality", q.parse::<f64>().unwrap_or(1.0).into()); *tick.write() += 1; } }
                Seg { items: vec![("h264".into(), "H.264".into(), if can_h264 { String::new() } else { "Needs HTTPS or localhost".into() }), ("jpeg".into(), "JPEG".into(), String::new())], value: e.text("codec"), label: "Codec", onchange: move |c: String| { e5.act1("setCodec", c.into()); *tick.write() += 1; } }
                Seg { items: seg_items(&[("15", "15 fps"), ("30", "30 fps"), ("60", "60 fps"), ("120", "120 fps")]), value: e.num("fps").to_string(), label: "Frame rate", onchange: move |f: String| { e6.act1("setFps", f.parse::<f64>().unwrap_or(60.0).into()); *tick.write() += 1; } }
            }
            pre { class: "text-[11px] whitespace-pre-wrap muted", "{v.stats}" }
        }
    }
}

#[component]
fn Keys(platform: String) -> Element {
    let mut l: Vec<(&str, &str, &str)> = if platform == "xros" {
        vec![("Mouse", "the system pointer: hover, click, drag", ""), ("Wheel", "scroll where it points", ""), ("Keys", "the keyboard", "Click the screen first"), ("Tab", "leaves the screen", "Send Tab (a tool beside the screen): Tab to the device until the screen loses the focus; F6 leaves it"), ("Ctrl+V", "paste", "")]
    } else {
        vec![("Click / drag", "touch", ""), ("Alt + drag", "pinch / rotate", ""), ("Shift + drag", "two-finger pan", ""), ("Wheel", if platform == "watchos" { "Digital Crown" } else if platform == "tvos" { "swipe the remote" } else { "scroll" }, ""), ("Keys", "the device's keyboard", "Click the screen first; in the app window (x86sim open) every key goes to the device"), ("Tab", "leaves the screen", "Send Tab (a tool beside the screen): Tab to the device until the screen loses the focus; F6 leaves it"), ("Ctrl+V", "paste", ""), ("F1 / F2 / F3 / F4", if platform == "tvos" { "TV / play / vol" } else { "home / lock / vol" }, "")]
    };
    if platform == "tvos" {
        l.splice(0..3, [("Arrows, Enter, Esc", "remote: move, select, back", ""), ("Click", "select", "")]);
    }
    rsx! {
        dl { class: "grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs",
            for (a, b, tip) in l { dt { key: "{a}", class: "font-medium", "{a}" } dd { Tip { text: tip, class: "muted", "{b}" } } }
        }
    }
}
