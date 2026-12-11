//! One device: its screen (js/engine.js, constructed here with the elements this renders) with its tools beside it (a
//! toolbar: the device's hardware buttons and gestures, then this browser's tools), the paired device beside it
//! (js/pairview.js), the Accessibility Inspector's layer over the screen, and the side panel of folds (panels.rs).
//!
//! The screen is a named control for assistive technology and agents: role application while the device runs (keys go
//! to the device; Tab and Shift+Tab leave it unless Send Tab is on), an image otherwise, described by its state (Off,
//! Starting, Running and the app in front, Reconnecting, Link expired), which a status region also says when it changes.
//! Every hardware button works by pointer, by keyboard (Enter or Space held) and by an accessibility press (HoldButton).
mod panels;

use crate::api::{self, Phone};
use crate::hub;
use crate::ui::*;
use dioxus::html::input_data::MouseButton;
use dioxus::prelude::*;
use dioxus::web::WebEventExt;
use serde_json::{json, Value};
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};

/// The open screen's engine (engine.js), for the panels
#[derive(Clone)]
pub struct Engine(pub JsValue);

impl PartialEq for Engine {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}

impl Engine {
    fn get(&self, k: &str) -> JsValue {
        js_sys::Reflect::get(&self.0, &k.into()).unwrap_or(JsValue::UNDEFINED)
    }
    fn call(&self, m: &str, args: &[JsValue]) -> JsValue {
        js_call(&self.0, m, args)
    }
    pub fn send(&self, v: Value) {
        self.call("send", &[js(&v)]);
    }
    pub fn num(&self, k: &str) -> f64 {
        self.get(k).as_f64().unwrap_or(0.0)
    }
    pub fn flag(&self, k: &str) -> bool {
        self.get(k).is_truthy()
    }
    pub fn text(&self, k: &str) -> String {
        self.get(k).as_string().unwrap_or_default()
    }
    pub fn act(&self, m: &str) {
        self.call(m, &[]);
    }
    pub fn act1(&self, m: &str, a: JsValue) {
        self.call(m, &[a]);
    }
}

/// A script object of the page's (the pair's view), compared by identity
#[derive(Clone)]
pub struct Js(pub JsValue);

impl PartialEq for Js {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}

fn js_call(o: &JsValue, m: &str, args: &[JsValue]) -> JsValue {
    let f: Option<js_sys::Function> = js_sys::Reflect::get(o, &m.into()).ok().and_then(|f| f.dyn_into().ok());
    f.and_then(|f| f.apply(o, &args.iter().collect::<js_sys::Array>()).ok()).unwrap_or(JsValue::UNDEFINED)
}

fn js(v: &Value) -> JsValue {
    js_sys::JSON::parse(&v.to_string()).unwrap_or(JsValue::NULL)
}

fn json_of(v: &JsValue) -> Value {
    js_sys::JSON::stringify(v).ok().and_then(|s| s.as_string()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

/// What the device's page shares with its panels
#[derive(Clone, Copy)]
pub struct View {
    pub id: Signal<String>,
    /// the device as the device list has it, without its live numbers (use_facts)
    pub facts: Memo<Option<Phone>>,
    pub engine: Signal<Option<Engine>>,
    pub hello: Signal<Value>,
    pub state: Signal<Value>,
    pub stats: Signal<String>,
    pub sound: Signal<bool>,
    pub mic: Signal<bool>,
    pub rec: Signal<bool>,
    /// the screen as engine.js reports it: connecting | live | reconnecting | off | expired
    pub screen: Signal<String>,
    /// Tab goes to the device (until the screen loses the focus)
    pub send_tab: Signal<bool>,
    /// the app in front, once the Accessibility Inspector has read it
    pub front: Signal<String>,
    /// the Accessibility Inspector's layer over the screen (panels.rs AxPanel fills it)
    pub ax: Signal<panels::AxLayer>,
    pub ax_pick: Signal<Option<(f64, f64, bool)>>,
    canvas: Signal<Option<Rc<MountedData>>>,
    pointer: Signal<bool>,
    paste: Signal<bool>,
    pair_view: Signal<Option<Js>>,
}

impl View {
    /// The device runs (its socket says so): the screen takes keys, the hardware buttons work
    pub fn running(&self) -> bool {
        self.state.read()["running"] == true
    }
}

/// A device's facts from the device list without its live numbers (memory, CPU, uptime, GPU): what reads it renders
/// again when one of them changes, not on every poll of the list
pub fn use_facts(id: String) -> Memo<Option<Phone>> {
    let h = hub();
    use_memo(use_reactive!(|id| h.phone(&id).map(still)))
}

fn still(mut p: Phone) -> Phone {
    p.memory_mb = None;
    p.cpu_pct = None;
    p.uptime_ms = None;
    p.gpu = None;
    p
}

/// The callbacks a script holds of a component's: dropped with the component, after the script is closed
type Keep = Rc<RefCell<Vec<Box<dyn Any>>>>;

fn keep_fn(keep: &Keep, f: impl Fn(JsValue) + 'static) -> JsValue {
    let c = Closure::<dyn Fn(JsValue)>::new(f);
    let v = c.as_ref().clone();
    keep.borrow_mut().push(Box::new(c));
    v
}

/// Saves a URL's file (the screenshots)
fn download(url: &str) {
    let Some(doc) = api::window().document() else { return };
    if let Ok(a) = doc.create_element("a") {
        let a: web_sys::HtmlAnchorElement = a.unchecked_into();
        a.set_href(url);
        a.set_download("");
        let _ = doc.body().map(|b| b.append_child(&a));
        a.click();
        a.remove();
    }
}

/// The header's device part: back to all devices, the device's name (the page's h1), model and OS, state; Start
/// (or Get its version) / Restart / Stop, and the device's More menu
#[component]
pub fn PhoneHeader(id: String) -> Element {
    let h = hub();
    let facts = use_facts(id.clone());
    let p = facts();
    let name = p.as_ref().map(|p| p.name.clone()).unwrap_or(id.clone());
    let sub = p.as_ref().map(|p| format!("{} · {}", p.model, p.os)).unwrap_or_default();
    let st = p.as_ref().map(|p| p.state.clone()).unwrap_or_default();
    let needs = p.as_ref().is_some_and(|p| p.needs_restart);
    let pending = p.as_ref().is_some_and(|p| p.pair_pending) && h.me.read().phone.is_none();
    rsx! {
        div { class: "flex min-w-0 flex-1 items-center gap-2",
            Tip { text: "All devices", side: "bottom",
                a { href: "#/", "aria-label": "Devices", class: "flex items-center gap-0.5 text-sm muted hover:text-zinc-950 dark:hover:text-zinc-50",
                    Icon { name: "chevron-left", class: "size-4" }
                    span { class: "hidden sm:inline", "Devices" }
                }
            }
            span { class: "hidden muted sm:inline", "aria-hidden": "true", "/" }
            // one per device (a one-item keyed list): a move to another device focuses its name too
            for k in [id.clone()] { PageTitle { key: "{k}", title: name.clone(), class: "min-w-0 truncate text-sm font-semibold" } }
            span { class: "hidden truncate text-xs muted md:inline", "{sub}" }
            // below 640 px the screen says it (the name keeps the room)
            if !st.is_empty() { DeviceState { state: st.clone(), class: "shrink-0 max-sm:hidden" } }
            if needs { span { class: "hidden sm:inline-flex", Badge { tone: "warning", tip: "Feature or start settings changed since this device started", "Restart to apply" } } }
        }
        if h.control() {
            if let Some(p) = p { PowerButtons { p, pending } }
        }
    }
}

/// Start / Stop in one place (the focus stays on it while the state changes), Restart while it runs, Get its version
/// when that isn't on this computer; the owner's More menu
#[component]
fn PowerButtons(p: Phone, pending: bool) -> Element {
    let h = hub();
    let st = p.state.clone();
    let running = st == "running";
    let off = !(running || st == "starting" || st == "stopping");
    let fetching = p.fetch.as_ref().map(|f| match (f.phase.as_str(), f.pct) {
        ("downloading", Some(x)) => format!("Downloading · {}%", x.round()),
        ("decrypting", _) => "Decrypting…".into(),
        ("unpacking", _) => "Unpacking…".into(),
        _ => "Downloading…".into(),
    });
    // the one button that starts or stops it (or gets its version)
    let (label, icon, cls, tip): (String, &'static str, &'static str, &'static str) = if off && !p.installed {
        match &fetching {
            Some(f) => (f.clone(), "download", "btn outline sm max-sm:w-7 max-sm:px-0", "Its version is downloading"),
            None => (format!("Get {}", p.os), "download", "btn outline sm max-sm:w-7 max-sm:px-0", "Download its version to this computer"),
        }
    } else if off {
        ("Start".into(), "play", "btn sm max-sm:w-7 max-sm:px-0", "Start this device")
    } else if st == "stopping" {
        ("Stop".into(), "square", "btn outline sm max-sm:w-7 max-sm:px-0", "Stopping")
    } else {
        ("Stop".into(), "square", "btn outline sm max-sm:w-7 max-sm:px-0", "Shut this device down; its apps and data are kept")
    };
    let idle = (off && !p.installed && fetching.is_some()) || st == "stopping";
    let p1 = p.clone();
    let primary = move |_| {
        if idle {
            return;
        }
        let p = p1.clone();
        spawn(async move {
            if p.state != "off" && p.state != "failed" && !p.state.is_empty() {
                crate::pages::devices::power(p, "stop").await
            } else if !p.installed {
                crate::pages::versions::fetch_build(p.build.clone(), p.os.clone()).await;
                hub().reload();
            } else {
                crate::pages::devices::power(p, "start").await
            }
        });
    };
    let p2 = p.clone();
    let restart = move |_| {
        let p = p2.clone();
        spawn(async move {
            if pending {
                match api::post(&api::phone_path(&p.id, "pair_apply"), json!({})).await {
                    Ok(r) => toast(match r["restarting"].as_array().filter(|a| !a.is_empty()) { Some(a) => format!("Restarting {}…", a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")), None => "Done".into() }),
                    Err(e) => toast_err(e),
                }
                hub().reload();
            } else {
                crate::pages::devices::power(p, "restart").await
            }
        });
    };
    let apply = pending || p.needs_restart;
    rsx! {
        div { class: "flex shrink-0 items-center gap-2",
            if running {
                Tip { text: if pending { "Pairing changed since this device started" } else if apply { "Feature or start settings changed since this device started" } else { "Stop and start again" }, side: "bottom",
                    button { class: if apply { "btn sm max-sm:w-7 max-sm:px-0" } else { "btn outline sm max-sm:w-7 max-sm:px-0" }, r#type: "button", onclick: restart,
                        Icon { name: "refresh-cw" }
                        span { class: "max-sm:sr-only", if apply { "Restart to apply" } else { "Restart" } }
                    }
                }
            }
            Tip { text: tip, side: "bottom",
                button { class: "{cls}", r#type: "button", "aria-disabled": idle.then_some("true"), onclick: primary,
                    Icon { name: icon }
                    // below 640 px an icon (the screen has Start too)
                    span { class: "max-sm:sr-only", "{label}" }
                }
            }
            if h.owner() { DeviceMenu { p: p.clone() } }
        }
    }
}

/// The device's actions that the Devices row's More menu has too
#[component]
fn DeviceMenu(p: Phone) -> Element {
    let off = !p.live() && p.state != "stopping";
    let running = p.state == "running";
    let (p1, p2, p3, p4, p5) = (p.clone(), p.clone(), p.clone(), p.clone(), p.clone());
    let id = p.id.clone();
    let stop_first = if off { "" } else { "Stop it first" };
    rsx! {
        MenuButton { label: "More for {p.name}", class: "btn ghost icon-sm", tip: "More", side: "bottom",
            MenuItem { onclick: move |_| { let _ = api::window().open_with_url_and_target_and_features(&format!("#/phone/{}", api::enc(&id)), &format!("x86sim-{id}"), "popup,width=520,height=980"); }, "Open in own window" }
            if running { MenuItem { onclick: move |_| { spawn(crate::pages::devices::power(p1.clone(), "restart")); }, "Restart" } }
            MenuSep {}
            MenuItem { onclick: move |_| crate::pages::dialogs::open("rename", Some(p2.clone())), "Rename…" }
            MenuItem { disabled: !off, tip: stop_first, onclick: move |_| crate::pages::dialogs::open("clone", Some(p3.clone())), "Clone…" }
            MenuItem { disabled: !off, tip: stop_first, onclick: move |_| crate::pages::dialogs::open("erase", Some(p4.clone())), "Erase…" }
            MenuItem { danger: true, disabled: !off || p.default, tip: if p.default { "The main device stays" } else { stop_first }, onclick: move |_| crate::pages::dialogs::open("remove", Some(p5.clone())), "Remove…" }
        }
    }
}

/// The screen's state in words (for its description, its status and the overlay): from the screen's socket, and the
/// device list's state until the socket says (`running`: the socket says the device runs, no picture yet)
fn screen_word(screen: &str, state: &str, running: bool) -> &'static str {
    match screen {
        "expired" => "Link expired",
        "reconnecting" => "Reconnecting",
        "off" => "Off",
        "live" => "Running",
        _ if running => "Starting",
        _ => match state {
            "starting" => "Starting",
            "stopping" => "Stopping",
            "off" | "failed" => "Off",
            _ => "Connecting",
        },
    }
}

#[component]
pub fn PhoneView(id: String) -> Element {
    let h = hub();
    let control = h.control();
    let facts = use_facts(id.clone());
    let pid = facts.peek().as_ref().map(|p| p.id.clone()).unwrap_or(id.clone());
    let view = use_context_provider(|| View {
        id: Signal::new(pid.clone()),
        facts,
        engine: Signal::new(None),
        hello: Signal::new(Value::Null),
        state: Signal::new(Value::Null),
        stats: Signal::new(String::new()),
        sound: Signal::new(false),
        mic: Signal::new(false),
        rec: Signal::new(false),
        screen: Signal::new("connecting".into()),
        send_tab: Signal::new(false),
        front: Signal::new(String::new()),
        ax: Signal::new(panels::AxLayer::default()),
        ax_pick: Signal::new(None),
        canvas: Signal::new(None),
        pointer: Signal::new(false),
        paste: Signal::new(false),
        pair_view: Signal::new(None),
    });
    let View { mut engine, hello, state, stats, sound, mic, rec, screen, send_tab, pair_view, mut paste, .. } = view;
    // the elements engine.js draws in and sizes: canvas, wrap, dots, overlay, stage
    let mut els = use_signal(|| [const { None::<web_sys::HtmlElement> }; 5]);
    let mut put = move |i: usize, e: MountedEvent| {
        let el: web_sys::Element = e.as_web_event();
        if let Ok(x) = el.dyn_into::<web_sys::HtmlElement>() {
            els.write()[i] = Some(x);
        }
    };
    let keep: Keep = use_hook(|| Rc::new(RefCell::new(vec![])));
    let mut side = use_signal(|| None::<Rc<MountedData>>);
    let mut tools_w = use_signal(|| 0.0f64);
    // the engine, once the elements are there; closed with the page, its callbacks dropped after it
    let k2 = keep.clone();
    let id_for = pid.clone();
    use_effect(move || {
        let [Some(canvas), Some(wrap), Some(dots), Some(overlay), Some(stage)] = els.read().clone() else { return };
        if engine.peek().is_some() {
            return;
        }
        let o = js_sys::Object::new();
        let set = |k: &str, v: &JsValue| {
            let _ = js_sys::Reflect::set(&o, &k.into(), v);
        };
        set("id", &id_for.clone().into());
        set("control", &control.into());
        set("canvas", &canvas);
        set("wrap", &wrap);
        set("dots", &dots);
        set("overlay", &overlay);
        set("stage", &stage);
        let k = &k2;
        set("onHello", &keep_fn(k, move |v| { let mut x = hello; x.set(json_of(&v)) }));
        set("onState", &keep_fn(k, move |v| { let mut x = state; x.set(json_of(&v)) }));
        set("onStats", &keep_fn(k, move |v| { let mut x = stats; x.set(v.as_string().unwrap_or_default()) }));
        set("onRec", &keep_fn(k, move |v| { let mut x = rec; x.set(v.is_truthy()) }));
        set("onScreen", &keep_fn(k, move |v| { let s = v.as_string().unwrap_or_default(); if *screen.peek() != s { let mut x = screen; x.set(s) } }));
        set("onSendTab", &keep_fn(k, move |v| { let b = v.is_truthy(); if *send_tab.peek() != b { let mut x = send_tab; x.set(b) } }));
        set("toast", &keep_fn(k, move |v| toast(v.as_string().unwrap_or_default())));
        let audio = Closure::<dyn Fn(bool, bool)>::new(move |s, m| { let (mut a, mut b) = (sound, mic); a.set(s); b.set(m); });
        set("onAudio", audio.as_ref());
        k.borrow_mut().push(Box::new(audio));
        let Ok(ctor) = js_sys::Reflect::get(&api::window(), &"X86simEngine".into()).and_then(|c| c.dyn_into::<js_sys::Function>()) else { return toast_err("engine.js is missing") };
        match js_sys::Reflect::construct(&ctor, &js_sys::Array::of1(&o)) {
            Ok(e) => engine.set(Some(Engine(e))),
            Err(_) => toast_err("Couldn't start the screen"),
        }
    });
    use_drop(move || {
        if let Some(e) = engine.peek().clone() {
            e.act("close");
        }
        keep.borrow_mut().clear();
    });
    // the device list's facts for the engine's sizing (screen, corner, the pair's points); the tools' width; the pair
    use_effect(move || {
        if let (Some(e), Some(p)) = (engine(), facts()) {
            e.act1("setPhone", js(&serde_json::to_value(&p).unwrap_or_default()));
        }
    });
    use_effect(move || {
        if let Some(e) = engine() {
            e.act1("setToolsWidth", tools_w().into());
        }
    });
    use_effect(move || {
        if let Some(e) = engine() {
            e.act1("setPair", pair_view().map(|j| j.0).unwrap_or(JsValue::NULL));
        }
    });
    let p = facts();
    let name = p.as_ref().map(|p| p.name.clone()).unwrap_or(id.clone());
    let running = view.running();
    let word = screen_word(&screen(), p.as_ref().map(|p| p.state.as_str()).unwrap_or(""), running);
    let front = view.front.read().clone();
    let described = if word == "Running" && !front.is_empty() { format!("Running · {front} in front") } else { word.to_string() };
    // the screen as a control while it runs (it takes the keys), a picture otherwise
    let takes_keys = control && running;
    let role = if takes_keys { "application" } else { "img" };
    let tabindex = if takes_keys { "0" } else { "-1" };
    let sid = use_id("screen-state");
    let kid = use_id("screen-keys");
    let describedby = if takes_keys { format!("{sid} {kid}") } else { sid.clone() };
    let keys_line = if send_tab() { "Tab goes to the device. F6 leaves the screen." } else { "Keys go to the device. Tab leaves the screen." };
    let (n2, d2) = (name.clone(), describedby.clone());
    // the 3D Duo's canvas takes the same role, name, description and tab stop
    use_effect(use_reactive!(|role, tabindex, n2, d2| {
        if let Some(e) = engine() {
            e.act1("setA11y", js(&json!({"role": role, "aria-roledescription": "device screen", "aria-label": format!("{n2} screen"), "aria-describedby": d2, "tabindex": tabindex})));
        }
    }));
    let h2 = h;
    let peer = use_memo(move || facts().and_then(|p| p.pair).and_then(|pr| pr.peer).and_then(|id| h2.phone(&id)).map(still));
    let peer = peer();
    let ax = view.ax.read().clone();
    let mut pick = view.ax_pick;
    let ax_hidden = !ax.live && ax.boxes.is_empty();
    let screen_cls = if control { "screen" } else { "screen readonly" };
    // over an off screen: Start, or Get its version
    let start = p.clone().filter(|p| control && word == "Off" && p.state != "stopping");
    rsx! {
        div { class: "flex h-full flex-col",
        // the device's own header row: back to Devices, its name (the page's h1), state, power and More
        header { class: "flex h-12 shrink-0 items-center gap-2 border-b px-3 sm:px-4", PhoneHeader { id: id.clone() } }
        div { class: "flex min-h-0 flex-1 flex-col lg:flex-row",
            div { class: "relative flex h-[72dvh] min-h-0 min-w-0 shrink-0 items-center justify-center gap-3.5 bg-zinc-100 p-2 lg:h-auto lg:flex-1 dark:bg-zinc-900",
                onmounted: move |e| put(4, e),
                if let Some(pp) = peer.clone().filter(|p| p.platform == "watchos") { PairBox { key: "{pp.id}", partner: pp, control, first: true } }
                div { class: "screenwrap", onmounted: move |e| put(1, e),
                    canvas { class: screen_cls, tabindex, role, "aria-roledescription": "device screen", "aria-label": "{name} screen", "aria-describedby": "{describedby}",
                        width: "390", height: "844",
                        onmounted: move |e| { let mut c = view.canvas; c.set(Some(e.data())); put(0, e) },
                    }
                    div { class: "dots", onmounted: move |e| put(2, e) }
                    div { class: "overlay flex-col gap-3", hidden: word == "Running", onmounted: move |e| put(3, e),
                        span { "aria-hidden": "true", if word == "Link expired" { "This link has expired." } else if word == "Off" || word == "Running" { "{word}" } else { "{word}…" } }
                        if let Some(p) = start { ScreenStart { p } }
                    }
                    div { class: if ax.live { "axlayer live" } else { "axlayer" }, hidden: ax_hidden, "aria-hidden": "true",
                        onpointermove: move |e| { let (x, y) = layer_pt(&e); pick.set(Some((x, y, false))); },
                        onpointerleave: move |_| pick.set(None),
                        onpointerdown: move |e| { e.prevent_default(); e.stop_propagation(); let (x, y) = layer_pt(&e); pick.set(Some((x, y, true))); },
                        onwheel: move |e| e.stop_propagation(),
                        for (i, b) in ax.boxes.iter().cloned().enumerate() {
                            div { key: "{i}", class: "axbox {b.cls}", left: "{b.x}%", top: "{b.y}%", width: "{b.w}%", height: "{b.h}%",
                                if !b.label.is_empty() { span { "{b.label}" } }
                            }
                        }
                    }
                }
                span { id: "{sid}", class: "sr-only", "{described}" }
                if takes_keys { span { id: "{kid}", class: "sr-only", "{keys_line}" } }
                span { class: "sr-only", role: "status", "{name} screen: {word}" }
                if let Some(pp) = peer.clone().filter(|p| p.platform != "watchos") { PairBox { key: "{pp.id}", partner: pp, control, first: false } }
                div { class: "hidden self-center sm:block",
                    ToolColumn { vertical: true, onwidth: move |w: f64| if (*tools_w.peek() - w).abs() > 0.5 { tools_w.set(w) } }
                }
                Tip { text: "Panels", class: "absolute right-2 bottom-2 lg:hidden",
                    button { class: "btn outline icon-sm", r#type: "button", "aria-label": "Panels",
                        onclick: move |_| { if let Some(s) = side.peek().clone() { spawn(async move { let _ = s.scroll_to(ScrollBehavior::Smooth).await; let _ = s.set_focus(true).await; }); } },
                        Icon { name: "panel-right" }
                    }
                }
            }
            div { class: "shrink-0 border-b px-2 py-1 sm:hidden", ToolColumn { vertical: false } }
            aside { id: "dv-side", "aria-label": "Device panels", tabindex: "-1",
                class: "w-full shrink-0 overflow-y-auto border-l bg-white outline-none lg:w-88 dark:bg-zinc-950",
                onmounted: move |e| side.set(Some(e.data())),
                panels::SidePanels {}
            }
            if paste() {
                PasteDialog {
                    onclose: move |s: Option<String>| {
                        paste.set(false);
                        if let (Some(s), Some(e)) = (s, engine.peek().clone()) {
                            e.act1("typeText", s.into());
                            focus(view.canvas.peek().clone());
                        }
                    }
                }
            }
        }
        }
    }
}

/// Start (or Get its version) over an off screen
#[component]
fn ScreenStart(p: Phone) -> Element {
    let p1 = p.clone();
    let cls = "btn pointer-events-auto border-white bg-white text-zinc-950 hover:bg-zinc-200 focus-visible:outline-white dark:border-white dark:bg-white dark:text-zinc-950 dark:hover:bg-zinc-200";
    if p.installed {
        return rsx! {
            button { class: cls, r#type: "button", "aria-label": "Start {p.name}", onclick: move |_| { spawn(crate::pages::devices::power(p1.clone(), "start")); },
                Icon { name: "play" } "Start"
            }
        };
    }
    if let Some(f) = &p.fetch {
        let pct = f.pct.map(|x| format!(" · {}%", x.round())).unwrap_or_default();
        return rsx! { span { class: "text-sm", "Downloading {p.os}{pct}" } };
    }
    rsx! {
        button { class: cls, r#type: "button", "aria-label": "Get {p.os} for {p.name}",
            onclick: move |_| { let (b, l) = (p1.build.clone(), p1.os.clone()); spawn(async move { crate::pages::versions::fetch_build(b, l).await; hub().reload(); }); },
            Icon { name: "download" } "Get {p.os}"
        }
    }
}

/// The tools beside the screen (a column) or under it (a row that wraps, below 640 px): one toolbar, one Tab stop, the
/// arrow keys between its tools; the device's buttons and gestures, then this browser's tools, then the rare ones
#[component]
fn ToolColumn(vertical: bool, onwidth: Option<EventHandler<f64>>) -> Element {
    let v = use_context::<View>();
    let h = hub();
    let control = h.control();
    let p = (v.facts)();
    let hl = v.hello.read().clone();
    let platform = hl["platform"].as_str().map(String::from).or(p.as_ref().map(|p| p.platform.clone())).unwrap_or_default();
    let ipad = hl["ipad"] == true || p.as_ref().is_some_and(|p| p.ipad);
    let off = !v.running();
    let side: &'static str = if vertical { "right" } else { "bottom" };
    let engine = v.engine;
    let send = move |m: Value| {
        if let Some(e) = engine.peek().clone() {
            e.send(m)
        }
    };
    let press = move |n: &str| {
        send(json!({"t": "button", "n": n, "d": true}));
        send(json!({"t": "button", "n": n, "d": false}));
    };
    // the device's buttons: held (Some) or pressed once (None: the message)
    let hw: Vec<(&'static str, &'static str, &'static str, Option<Value>)> = if !control || platform.is_empty() {
        vec![]
    } else {
        match platform.as_str() {
            "tvos" => vec![("tv", "tv", "TV / home", None), ("volup", "volume-2", "Volume up", None), ("voldown", "volume-1", "Volume down", None), ("mute", "bell-off", "Mute", None), ("menu", "arrow-left", "Back (Esc)", None), ("playpause", "play", "Play / Pause", None)],
            "watchos" | "xros" => vec![
                ("home", "circle-dot", "Digital Crown: press", None),
                ("crown-up", "chevron-up", "Digital Crown: turn up", Some(json!({"t": "crown", "d": -120}))),
                ("crown-down", "chevron-down", "Digital Crown: turn down", Some(json!({"t": "crown", "d": 120}))),
                ("side", "lock", if platform == "xros" { "Top button" } else { "Side button" }, None),
            ],
            _ => vec![("home", "house", "Home", None), ("lock", "lock", "Lock: the side button", None), ("volup", "volume-2", "Volume up", None), ("voldown", "volume-1", "Volume down", None), ("app-switcher", "layers", "App Switcher", Some(json!({"t": "sys", "a": "app_switcher"})))],
        }
    };
    let gestures: Vec<(&'static str, &'static str, &'static str, Value)> = if !control {
        vec![]
    } else if platform == "ios" {
        vec![("rotate-left", "rotate-ccw", "Rotate left", json!({"t": "rotate", "dir": "left"})), ("rotate-right", "rotate-cw", "Rotate right", json!({"t": "rotate", "dir": "right"}))]
    } else if platform == "watchos" {
        vec![("double-tap", "hand", "Double tap (hand gesture)", json!({"t": "sys", "a": "double_tap"})), ("wrist-flick", "waves-horizontal", "Wrist flick (hand gesture)", json!({"t": "sys", "a": "wrist_flick"}))]
    } else {
        vec![]
    };
    // their places in the toolbar
    let mut n = 0usize;
    let mut next = || {
        n += 1;
        n
    };
    let hw: Vec<_> = hw.into_iter().map(|t| (next(), t)).collect();
    let gestures: Vec<_> = gestures.into_iter().map(|t| (next(), t)).collect();
    let pointer_i = (control && platform == "ios" && ipad).then(&mut next);
    let type_i = control.then(&mut next);
    let tab_i = control.then(&mut next);
    let (sound_i, rec_i, shot_i, more_i) = (next(), next(), next(), next());
    let device_group = !hw.is_empty() || type_i.is_some();
    let pill = if vertical { "flex flex-col items-center gap-0.5 rounded-xl border bg-white/80 p-1 backdrop-blur dark:bg-zinc-950/80" } else { "flex flex-wrap items-center justify-center gap-0.5" };
    let sep = if vertical { "my-1.5 h-px w-6 bg-zinc-200 dark:bg-zinc-800" } else { "mx-1 h-6 w-px bg-zinc-200 dark:bg-zinc-800" };
    let id = v.id.read().clone();
    let shot = api::with_token(&api::phone_path(&id, "screenshot.png"));
    let marks = api::with_token(&format!("{}?marks=all", api::phone_path(&id, "screenshot.png")));
    let (sound, rec, pointer, send_tab) = (v.sound, v.rec, v.pointer, v.send_tab);
    let snd_icon: &'static str = if sound() { "headphones" } else { "headphone-off" };
    let rec_icon: &'static str = if rec() { "square" } else { "video" };
    let has_siri = control && (platform == "ios" || platform == "tvos");
    let ios = control && platform == "ios";
    rsx! {
        Toolbar { label: "Device tools", vertical,
            class: if vertical { "flex flex-col items-center gap-2" } else { "flex flex-wrap items-center justify-center gap-1" },
            onresize: move |e: ResizeEvent| if let (Some(f), Ok(s)) = (onwidth, e.get_border_box_size()) { f.call(s.width) },
            if device_group {
                div { class: pill, role: "group", "aria-label": "Device buttons",
                    for (i, (k, icon, label, msg)) in hw {
                        if let Some(m) = msg {
                            Tool { key: "{k}", index: i, icon, label, side, off, onclick: move |_| send(m.clone()) }
                        } else {
                            HoldButton { key: "{k}", index: i, icon, label, side, off,
                                down: move |_| send(json!({"t": "button", "n": k, "d": true})),
                                up: move |_| send(json!({"t": "button", "n": k, "d": false})),
                            }
                        }
                    }
                    if !gestures.is_empty() || pointer_i.is_some() { div { class: sep, "aria-hidden": "true" } }
                    for (i, (k, icon, label, m)) in gestures {
                        Tool { key: "{k}", index: i, icon, label, side, off, onclick: move |_| send(m.clone()) }
                    }
                    if let Some(i) = pointer_i {
                        Tool { index: i, icon: "mouse-pointer-2", label: "Pointer capture", tip: "The mouse drives the iPad's pointer", side, off, pressed: Some(pointer()),
                            onclick: move |_| { let b = !pointer(); let mut pp = pointer; pp.set(b); if let Some(e) = engine.peek().clone() { e.act1("setPointer", b.into()) } } }
                    }
                    if let Some(i) = type_i {
                        Tool { index: i, icon: "keyboard", label: "Type text into the device", side, off, onclick: move |_| { let mut ps = v.paste; ps.set(true) } }
                    }
                }
                if !vertical { div { class: sep, "aria-hidden": "true" } }
            }
            div { class: pill, role: "group", "aria-label": "This browser",
                if let Some(i) = tab_i {
                    Tool { index: i, icon: "arrow-right-to-line", label: "Send Tab to the device", tip: "Tab goes to the device until the screen loses the focus · F6 leaves it", side, off, pressed: Some(send_tab()),
                        onclick: move |_| {
                            let mut st = send_tab;
                            st.set(true);
                            if let Some(e) = engine.peek().clone() { e.act1("setSendTab", true.into()) }
                            focus(v.canvas.peek().clone());
                        }
                    }
                }
                Tool { index: sound_i, icon: snd_icon, label: "Sound in this browser", tip: "The device's sound in this browser", side, pressed: Some(sound()),
                    onclick: move |_| if let Some(e) = engine.peek().clone() { if e.flag("soundOn") { e.act("soundStop") } else { e.act("soundStart") } } }
                Tool { index: rec_i, icon: rec_icon, label: "Record the screen", tip: "Record the screen to a video file", side, pressed: Some(rec()), red: rec(),
                    onclick: move |_| if let Some(e) = engine.peek().clone() { e.act("toggleRec") } }
                ToolLink { index: shot_i, icon: "camera", label: "Screenshot", tip: "Screenshot (PNG)", side, href: shot }
                MenuButton { label: "More tools", index: Some(more_i), side, tip: "More tools", class: "btn ghost icon-sm muted hover:text-zinc-950 dark:hover:text-zinc-50",
                    if has_siri { MenuItem { disabled: off, onclick: move |_| press("siri"), "Siri" } }
                    if ios { MenuItem { disabled: off, onclick: move |_| press("action"), "Action button" } }
                    if ios { MenuItem { disabled: off, onclick: move |_| send(json!({"t": "shake"})), "Shake" } }
                    MenuItem { tip: "Every element's @ref drawn on it", onclick: move |_| download(&marks), "Screenshot with marks" }
                }
            }
        }
    }
}

/// Where on the device's screen (its points) the pointer is over the inspector's layer
fn layer_pt(e: &PointerEvent) -> (f64, f64) {
    let ev: web_sys::Event = e.as_web_event().into();
    let r = ev.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).map(|t| t.get_bounding_client_rect());
    let c = e.client_coordinates();
    match r {
        Some(r) if r.width() > 0.0 && r.height() > 0.0 => ((c.x - r.left()) / r.width(), (c.y - r.top()) / r.height()),
        _ => (0.0, 0.0),
    }
}

const TOOL: &str = "btn ghost icon-sm muted hover:text-zinc-950 dark:hover:text-zinc-50";

/// A press without a pointer (an accessibility action, an agent's click): the click's `detail` is 0
fn pointerless(e: &MouseEvent) -> bool {
    let ev: web_sys::MouseEvent = e.as_web_event();
    js_sys::Reflect::get(&ev, &"detail".into()).ok().and_then(|d| d.as_f64()) == Some(0.0)
}

/// A hardware button: held while the pointer, Enter or Space is down (a long press is a long hold); an accessibility
/// press (a click with no pointer) is a short press. Released when the pointer leaves or is cancelled, or the focus
/// goes. `off`: the device is off (it says so, and does nothing). `index`: its place in the Toolbar around it.
#[component]
pub fn HoldButton(
    #[props(default)] index: Option<usize>,
    icon: &'static str,
    #[props(into)] label: String,
    #[props(default)] side: &'static str,
    #[props(default)] off: bool,
    #[props(default = TOOL.to_string(), into)] class: String,
    down: EventHandler<()>,
    up: EventHandler<()>,
) -> Element {
    let tool = use_tool_item(index);
    let mut held = use_signal(|| false);
    let mut press = move || {
        if !off && !*held.peek() {
            held.set(true);
            down.call(())
        }
    };
    let mut release = move || {
        if *held.peek() {
            held.set(false);
            up.call(())
        }
    };
    let tip = if off { format!("{label} · the device is off") } else { label.clone() };
    rsx! {
        Tip { text: tip, side,
            button { class: "{class}", r#type: "button", "aria-label": "{label}", "aria-disabled": off.then_some("true"), tabindex: tool.tabindex(),
                onmounted: move |e| tool.mounted(e),
                onfocus: move |_| tool.focused(),
                onpointerdown: move |e| if e.trigger_button().is_none_or(|b| b == MouseButton::Primary) { e.prevent_default(); press() },
                onpointerup: move |_| release(),
                onpointercancel: move |_| release(),
                onpointerleave: move |_| release(),
                onblur: move |_| release(),
                onkeydown: move |e| {
                    if tool.key(&e) { return; }
                    if e.key() == Key::Enter || e.code() == Code::Space {
                        e.prevent_default();
                        if !e.is_auto_repeating() { press() }
                    }
                },
                onkeyup: move |e| if e.key() == Key::Enter || e.code() == Code::Space { e.prevent_default(); release() },
                onclick: move |e| if pointerless(&e) && !*held.peek() { press(); release() },
                Icon { name: icon }
            }
        }
    }
}

/// An icon tool: an action, or a toggle (`pressed`)
#[component]
fn Tool(
    #[props(default)] index: Option<usize>,
    icon: &'static str,
    #[props(into)] label: String,
    #[props(default, into)] tip: String,
    #[props(default)] side: &'static str,
    #[props(default)] off: bool,
    #[props(default)] pressed: Option<bool>,
    /// a red icon (recording)
    #[props(default)]
    red: bool,
    #[props(default = TOOL.to_string(), into)] class: String,
    onclick: EventHandler<()>,
) -> Element {
    let tool = use_tool_item(index);
    let tip = if tip.is_empty() { label.clone() } else { tip };
    let tip = if off { format!("{tip} · the device is off") } else { tip };
    let cls = if pressed == Some(true) { "btn ghost icon-sm on".to_string() } else { class };
    rsx! {
        Tip { text: tip, side,
            button { class: "{cls}", r#type: "button", "aria-label": "{label}", "aria-pressed": pressed.map(|b| b.to_string()), "aria-disabled": off.then_some("true"), tabindex: tool.tabindex(),
                onmounted: move |e| tool.mounted(e),
                onfocus: move |_| tool.focused(),
                onkeydown: move |e| { tool.key(&e); },
                onclick: move |_| if !off { onclick.call(()) },
                Icon { name: icon, class: if red { "text-red-600 dark:text-red-500" } else { "" } }
            }
        }
    }
}

/// An icon tool that is a link (a file to save)
#[component]
fn ToolLink(#[props(default)] index: Option<usize>, icon: &'static str, #[props(into)] label: String, #[props(into)] tip: String, #[props(default)] side: &'static str, href: String) -> Element {
    let tool = use_tool_item(index);
    rsx! {
        Tip { text: tip, side,
            a { class: TOOL, href: "{href}", download: "", "aria-label": "{label}", tabindex: tool.tabindex(),
                onmounted: move |e| tool.mounted(e),
                onfocus: move |_| tool.focused(),
                onkeydown: move |e| { tool.key(&e); },
                Icon { name: icon }
            }
        }
    }
}

#[component]
fn PasteDialog(onclose: EventHandler<Option<String>>) -> Element {
    let mut t = use_signal(String::new);
    let tid = use_id("paste");
    rsx! {
        Modal { title: "Type into the device", onclose: move |_| onclose.call(None),
            onsubmit: move |_| if !t().is_empty() { onclose.call(Some(t())) },
            footer: rsx! {
                button { class: "btn ghost", r#type: "button", onclick: move |_| onclose.call(None), "Cancel" }
                button { class: "btn", r#type: "submit", disabled: t().is_empty(), "Type it" }
            },
            label { r#for: "{tid}", class: "mb-1.5 block text-xs font-medium muted", "Text to type" }
            Tip { text: "US keyboard characters", class: "block",
                textarea { id: "{tid}", class: "input", rows: "5", autofocus: true, value: "{t}", oninput: move |e| t.set(e.value()) }
            }
        }
    }
}

/// The paired device's small screen beside the big one (pairview.js), with its buttons
#[component]
fn PairBox(partner: Phone, control: bool, first: bool) -> Element {
    let v = use_context::<View>();
    let watch = partner.platform == "watchos";
    // root, canvas, overlay, tools
    let mut els = use_signal(|| [const { None::<web_sys::HtmlElement> }; 4]);
    let mut put = move |i: usize, e: MountedEvent| {
        let el: web_sys::Element = e.as_web_event();
        if let Ok(x) = el.dyn_into::<web_sys::HtmlElement>() {
            els.write()[i] = Some(x);
        }
    };
    let pscreen = use_signal(|| "connecting".to_string());
    let mut pv = use_signal(|| None::<Js>);
    let keep: Keep = use_hook(|| Rc::new(RefCell::new(vec![])));
    let k2 = keep.clone();
    let p2 = partner.clone();
    use_effect(move || {
        let [Some(root), Some(canvas), Some(overlay), tools] = els.read().clone() else { return };
        if pv.peek().is_some() || (control && tools.is_none()) {
            return;
        }
        let o = js_sys::Object::new();
        let set = |k: &str, val: &JsValue| {
            let _ = js_sys::Reflect::set(&o, &k.into(), val);
        };
        set("el", &root);
        set("canvas", &canvas);
        set("overlay", &overlay);
        if let Some(t) = tools {
            set("tools", &t);
        }
        set("control", &control.into());
        set("partner", &js(&serde_json::to_value(&p2).unwrap_or_default()));
        let engine = v.engine;
        set("onResize", &keep_fn(&k2, move |_| if let Some(e) = engine.peek().clone() { e.act("fit") }));
        set("onScreen", &keep_fn(&k2, move |s| { let s = s.as_string().unwrap_or_default(); if *pscreen.peek() != s { let mut x = pscreen; x.set(s) } }));
        if let Ok(ctor) = js_sys::Reflect::get(&api::window(), &"X86simPairView".into()).and_then(|c| c.dyn_into::<js_sys::Function>()) {
            if let Ok(x) = js_sys::Reflect::construct(&ctor, &js_sys::Array::of1(&o)) {
                pv.set(Some(Js(x.clone())));
                let mut slot = v.pair_view;
                slot.set(Some(Js(x)));
            }
        }
    });
    use_drop(move || {
        if let Some(Js(x)) = pv.peek().clone() {
            js_call(&x, "close", &[]);
        }
        keep.borrow_mut().clear();
        let mut slot = v.pair_view;
        if let Ok(mut w) = slot.try_write() {
            *w = None;
        };
    });
    let send = move |m: Value| {
        if let Some(Js(x)) = pv.peek().clone() {
            js_call(&x, "send", &[js(&m)]);
        }
    };
    let order = if first { "-1" } else { "1" };
    let word = screen_word(&pscreen(), &partner.state, false);
    let sid = use_id("pair-state");
    let off = partner.state != "running";
    let small = "btn ghost icon-xs muted hover:text-zinc-950 dark:hover:text-zinc-50";
    let hold = move |n: &'static str, icon: &'static str, label: &'static str, i: usize| rsx! {
        HoldButton { key: "{n}", index: Some(i), icon, label, side: "bottom", off, class: small,
            down: move |_| send(json!({"t": "button", "n": n, "d": true})),
            up: move |_| send(json!({"t": "button", "n": n, "d": false})),
        }
    };
    rsx! {
        div { class: "flex shrink-0 flex-col gap-1.5", order: "{order}", onmounted: move |e| put(0, e),
            div { class: "flex items-center gap-2 text-xs",
                Tip { text: format!("{} · {}", partner.name, partner.model),
                    a { href: "#/phone/{api::enc(&partner.id)}", "aria-label": "Open {partner.name}", class: "truncate font-medium hover:underline", "{partner.name}" }
                }
                DeviceState { state: partner.state.clone() }
            }
            div { class: "flex items-center gap-1.5",
                div { class: "relative", line_height: "0",
                    canvas { class: "pairscreen", width: "198", height: "242", tabindex: "-1", role: "img",
                        "aria-roledescription": "device screen", "aria-label": "{partner.name} screen", "aria-describedby": "{sid}",
                        onmounted: move |e| put(1, e),
                    }
                    div { class: "pointer-events-none absolute inset-0 grid place-items-center rounded-[var(--sr,24px)] bg-black/55 text-xs text-white",
                        hidden: word == "Running", "aria-hidden": "true", onmounted: move |e| put(2, e),
                        if word == "Off" { "Off" } else { "{word}…" }
                    }
                    span { id: "{sid}", class: "sr-only", "{word}" }
                }
                if control {
                    div { onmounted: move |e| put(3, e),
                        Toolbar { label: "{partner.name} buttons", vertical: true, class: "flex flex-col gap-0.5",
                            if watch {
                                {hold("home", "circle-dot", "Digital Crown: press", 1)}
                                Tool { index: 2, icon: "chevron-up", label: "Digital Crown: turn up", side: "bottom", off, class: small, onclick: move |_| send(json!({"t": "crown", "d": -120})) }
                                Tool { index: 3, icon: "chevron-down", label: "Digital Crown: turn down", side: "bottom", off, class: small, onclick: move |_| send(json!({"t": "crown", "d": 120})) }
                                {hold("side", "lock", "Side button", 4)}
                            } else {
                                {hold("home", "house", "Home", 1)}
                                {hold("lock", "lock", "Side button", 2)}
                            }
                        }
                    }
                }
            }
        }
    }
}
