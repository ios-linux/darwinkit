//! The hub's building blocks, styled with Tailwind's default palette (style.css). DioxusLabs' headless components
//! (dioxus-primitives) where they run no JavaScript strings through eval and set no inline style, both of which the
//! page's CSP refuses: a radio group for segmented choices, a collapsible for the device page's folds; a toolbar with
//! their toolbar's ARIA and one Tab stop for the device's buttons. Native elements for the rest: a switch button, <dialog> for modals (focus trap and Esc by the
//! browser), <select>, <input type=range>, the popover attribute for menus. Labels, values, badges and buttons only:
//! explanations go into tooltips (Tip), which are also the accessible descriptions of what they explain.
//!
//! Accessibility (WCAG 2.2 AA; people with assistive technology and AI agents read the same tree): every control
//! named, states as ARIA (aria-checked, aria-pressed, aria-expanded, aria-current), dialogs named and giving the focus
//! back, menus as role=menu with arrow keys, status messages in live regions.
use dioxus::prelude::*;
use dioxus::web::WebEventExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

/// An id for an element of this page (labels, descriptions, menus)
pub fn use_id(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    let p = prefix.to_string();
    use_hook(move || format!("{p}-{}", N.fetch_add(1, Relaxed)))
}

// ---- icons ----

#[component]
pub fn Icon(name: &'static str, #[props(default)] class: String) -> Element {
    let inner = crate::icons::ICONS.iter().find(|(n, _)| *n == name).map(|(_, s)| *s).unwrap_or("");
    rsx! {
        svg {
            class: "lucide shrink-0 {class}",
            xmlns: "http://www.w3.org/2000/svg",
            width: "24",
            height: "24",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            "aria-hidden": "true",
            dangerous_inner_html: inner,
        }
    }
}

// ---- toasts ----

#[derive(Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub text: String,
    pub kind: &'static str,
}

pub static TOASTS: GlobalSignal<Vec<Toast>> = Signal::global(Vec::new);
/// toasts the pointer or the keyboard is on: they stay
static TOAST_HOLD: GlobalSignal<bool> = Signal::global(|| false);

/// A short message at the bottom of the page ("", "error", "success", "warning"). Errors stay until dismissed; the
/// others go after a few seconds, not while the pointer or the focus is on them.
pub fn toast_kind(text: impl Into<String>, kind: &'static str) {
    static N: AtomicU64 = AtomicU64::new(1);
    let id = N.fetch_add(1, Relaxed);
    TOASTS.write().push(Toast { id, text: text.into(), kind });
    if kind == "error" {
        return;
    }
    dioxus::dioxus_core::spawn_forever(async move {
        let mut left = 5000i32;
        while left > 0 {
            gloo_timers::future::TimeoutFuture::new(250).await;
            if !*TOAST_HOLD.peek() {
                left -= 250;
            }
        }
        TOASTS.write().retain(|t| t.id != id);
    });
}
pub fn toast(text: impl Into<String>) {
    toast_kind(text, "")
}
pub fn toast_err(text: impl std::fmt::Display) {
    toast_kind(text.to_string(), "error")
}

/// The toasts: polite ones in a status region, errors in an alert region (both there from the start, so screen
/// readers announce what is added)
#[component]
pub fn Toasts() -> Element {
    let list = TOASTS.read().clone();
    let item = |t: Toast| {
        let id = t.id;
        rsx! {
            div { key: "{t.id}", class: "toast {t.kind} flex items-start gap-2",
                span { class: "min-w-0 flex-1 break-words", "{t.text}" }
                button { class: "btn ghost icon-xs -me-1", r#type: "button", "aria-label": "Dismiss: {t.text}",
                    onclick: move |_| { TOASTS.write().retain(|x| x.id != id); *TOAST_HOLD.write() = false; },
                    Icon { name: "x" }
                }
            }
        }
    };
    rsx! {
        div { class: "pointer-events-none fixed inset-x-0 bottom-4 z-[80] flex flex-col items-center gap-2 px-4 [&>*]:w-full [&>*]:max-w-md",
            onmouseenter: move |_| *TOAST_HOLD.write() = true,
            onmouseleave: move |_| *TOAST_HOLD.write() = false,
            onfocusin: move |_| *TOAST_HOLD.write() = true,
            onfocusout: move |_| *TOAST_HOLD.write() = false,
            div { role: "status", "aria-live": "polite", class: "flex flex-col items-center gap-2",
                for t in list.iter().filter(|t| t.kind != "error").cloned() { {item(t)} }
            }
            div { role: "alert", "aria-live": "assertive", class: "flex flex-col items-center gap-2",
                for t in list.iter().filter(|t| t.kind == "error").cloned() { {item(t)} }
            }
        }
    }
}

/// Moves the focus to a mounted element (from a handler)
pub fn focus(m: Option<Rc<MountedData>>) {
    if let Some(m) = m {
        spawn(async move {
            let _ = m.set_focus(true).await;
        });
    }
}

pub fn copy(text: String) {
    spawn(async move {
        if crate::api::copy_text(&text).await {
            toast("Copied")
        } else {
            toast_err("Couldn't copy")
        }
    });
}

/// Text only assistive technology reads (a live announcement or a state the eye gets from an icon)
#[component]
pub fn SrOnly(#[props(into)] text: String, #[props(default)] live: bool) -> Element {
    if live {
        rsx! { span { class: "sr-only", role: "status", "{text}" } }
    } else {
        rsx! { span { class: "sr-only", "{text}" } }
    }
}

// ---- tooltips ----

/// The tooltip showing now: its text, the box of the element it explains, the side it prefers
#[derive(Clone, PartialEq)]
pub struct TipReq {
    pub n: u64,
    pub text: String,
    pub side: &'static str,
    pub at: (f64, f64, f64, f64),
}

pub static TIP: GlobalSignal<Option<TipReq>> = Signal::global(|| None);
/// the pointer is on the tooltip itself (it stays: WCAG 1.4.13 hoverable)
static TIP_HOVER: GlobalSignal<bool> = Signal::global(|| false);

const FOCUSABLE: &str = "button, a[href], input, select, textarea, [tabindex]:not([tabindex='-1']), [role=switch], [role=radio]";

/// A tooltip on its children: on hover (after a moment) or keyboard focus; gone on leave, blur, a press or Esc. Its
/// text is the accessible description of the control inside (aria-describedby to a hidden copy), or, around plain text,
/// read after it (sr-only), so assistive technology and agents get every explanation. TipLayer draws it.
#[component]
pub fn Tip(#[props(into)] text: String, #[props(default)] side: &'static str, #[props(default)] class: String, children: Element) -> Element {
    static N: AtomicU64 = AtomicU64::new(1);
    let did = use_id("tip");
    let mut me = use_signal(|| None::<Rc<MountedData>>);
    // the focusable element inside, if any (it gets aria-describedby); none: the text is read after the content
    let mut control = use_signal(|| None::<bool>);
    // which of this Tip's showings is current (a leave cancels a pending show)
    let mut mine = use_signal(|| 0u64);
    // focus that came from a press (a click focuses a button too): no tooltip for it
    let mut pressed = use_signal(|| false);
    // gone with its element (or a re-render without text): its tooltip too
    use_drop(move || {
        if TIP.peek().as_ref().is_some_and(|t| t.n == *mine.peek()) {
            *TIP.write() = None;
        }
    });
    if text.is_empty() {
        return rsx! { span { class: "{class}", {children} } };
    }
    let mut open = move |text: String, delay: u32| {
        let n = N.fetch_add(1, Relaxed);
        mine.set(n);
        spawn(async move {
            if delay > 0 {
                gloo_timers::future::TimeoutFuture::new(delay).await;
            }
            let Some(m) = me.peek().clone() else { return };
            let Ok(r) = m.get_client_rect().await else { return };
            if *mine.peek() == n {
                *TIP.write() = Some(TipReq { n, text, side, at: (r.origin.x, r.origin.y, r.size.width, r.size.height) });
            }
        });
    };
    let mut close = move || {
        let n = *mine.peek();
        mine.set(0);
        if TIP.peek().as_ref().is_some_and(|t| t.n == n) {
            *TIP.write() = None;
        }
    };
    let showing = move || TIP.peek().as_ref().is_some_and(|t| t.n == *mine.peek());
    let (t1, t2) = (text.clone(), text.clone());
    let d2 = did.clone();
    rsx! {
        span { class: "{class}", "data-tip": "{text}",
            onmounted: move |e| {
                // the control it explains: described by the tooltip's text
                let el: web_sys::Element = e.as_web_event();
                let c = if el.matches(FOCUSABLE).unwrap_or(false) { Some(el.clone()) } else { el.query_selector(FOCUSABLE).ok().flatten() };
                if let Some(c) = &c {
                    let old = c.get_attribute("aria-describedby").unwrap_or_default();
                    if !old.split(' ').any(|x| x == d2) {
                        let _ = c.set_attribute("aria-describedby", old.split(' ').filter(|x| !x.is_empty()).chain([d2.as_str()]).collect::<Vec<_>>().join(" ").as_str());
                    }
                }
                control.set(Some(c.is_some()));
                me.set(Some(e.data()));
            },
            onmouseenter: move |_| open(t1.clone(), 350),
            onmouseleave: move |_| {
                // a moment to reach the tooltip itself
                let n = *mine.peek();
                spawn(async move {
                    gloo_timers::future::TimeoutFuture::new(150).await;
                    if *mine.peek() == n && !*TIP_HOVER.peek() { close() }
                });
            },
            onfocusin: move |_| if !pressed() { open(t2.clone(), 0) },
            onfocusout: move |_| { pressed.set(false); close() },
            onmousedown: move |_| { pressed.set(true); close() },
            onkeydown: move |e| if e.key() == Key::Escape && showing() { e.stop_propagation(); e.prevent_default(); close() },
            {children}
            match control() {
                Some(true) => rsx! { span { id: "{did}", hidden: true, "{text}" } },
                Some(false) => rsx! { span { id: "{did}", class: "sr-only", " ({text})" } },
                None => rsx! {},
            }
        }
    }
}

/// What a tooltip must not cover: the device screens
fn screens() -> Vec<(f64, f64, f64, f64)> {
    let Some(list) = crate::api::window().document().and_then(|d| d.query_selector_all("canvas.screen, canvas.pairscreen, canvas.duo3d").ok()) else { return vec![] };
    (0..list.length())
        .filter_map(|i| list.item(i).and_then(|n| n.dyn_into::<web_sys::Element>().ok()))
        .map(|e| e.get_bounding_client_rect())
        .filter(|r| r.width() > 0.0 && r.height() > 0.0)
        .map(|r| (r.left(), r.top(), r.width(), r.height()))
        .collect()
}

/// Where a tooltip of size `(w, h)` goes for an element at `t` in a `vw` × `vh` window: on its preferred side, else
/// another one, inside the window, never over a `screen`, over the element itself only when nothing else is free.
pub fn place(t: (f64, f64, f64, f64), (w, h): (f64, f64), (vw, vh): (f64, f64), side: &str, screens: &[(f64, f64, f64, f64)]) -> Option<(f64, f64)> {
    const GAP: f64 = 6.0;
    const EDGE: f64 = 8.0;
    let hits = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
    let cx = |x: f64| x.max(EDGE).min((vw - EDGE - w).max(EDGE));
    let cy = |y: f64| y.max(EDGE).min((vh - EDGE - h).max(EDGE));
    let (tx, ty, tw, th) = t;
    let at = |s: &str| -> Option<(f64, f64, f64, f64)> {
        let (x, y, fits) = match s {
            "top" => (tx + tw / 2.0 - w / 2.0, ty - GAP - h, ty - GAP - h >= EDGE),
            "bottom" => (tx + tw / 2.0 - w / 2.0, ty + th + GAP, ty + th + GAP + h <= vh - EDGE),
            "left" => (tx - GAP - w, ty + th / 2.0 - h / 2.0, tx - GAP - w >= EDGE),
            _ => (tx + tw + GAP, ty + th / 2.0 - h / 2.0, tx + tw + GAP + w <= vw - EDGE),
        };
        fits.then(|| (cx(x), cy(y), w, h))
    };
    let order: &[&str] = match side {
        "left" => &["left", "right", "top", "bottom"],
        "right" => &["right", "left", "top", "bottom"],
        "bottom" => &["bottom", "top", "right", "left"],
        _ => &["top", "bottom", "right", "left"],
    };
    let free = |r: &(f64, f64, f64, f64)| !screens.iter().any(|s| hits(*r, *s));
    order.iter().filter_map(|s| at(s)).find(|r| free(r) && !hits(*r, t)).or_else(|| order.iter().filter_map(|s| at(s)).find(free)).map(|r| (r.0, r.1))
}

/// The one tooltip box (Tip asks for it): measured where it can't be seen, then placed
#[component]
pub fn TipLayer() -> Element {
    let req = TIP.read().clone();
    let Some(req) = req else { return rsx! {} };
    rsx! { TipBox { key: "{req.n}", req } }
}

#[component]
fn TipBox(req: TipReq) -> Element {
    let mut pos = use_signal(|| None::<(f64, f64)>);
    // Esc hides a tooltip the pointer opened while the focus is elsewhere (WCAG 1.4.13): a listener that lives only
    // as long as the tooltip, and lets the key through (the device's screen still gets it)
    dioxus::dioxus_core::use_hook_with_cleanup(
        || {
            let f = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(|e: web_sys::KeyboardEvent| {
                if e.key() == "Escape" {
                    *TIP.write() = None;
                }
            });
            let _ = crate::api::window().add_event_listener_with_callback("keydown", f.as_ref().unchecked_ref());
            Rc::new(f)
        },
        |f| {
            let _ = crate::api::window().remove_event_listener_with_callback("keydown", AsRef::<wasm_bindgen::JsValue>::as_ref(&*f).unchecked_ref());
            *TIP_HOVER.write() = false;
        },
    );
    let w = crate::api::window();
    let vw = w.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(1024.0);
    let vh = w.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(768.0);
    let (left, top, vis) = match pos() {
        Some((x, y)) => (format!("{x}px"), format!("{y}px"), "visible"),
        None => ("0px".into(), "0px".into(), "hidden"),
    };
    let side = req.side;
    let at = req.at;
    rsx! {
        // the text is already the description of what it explains (Tip): not read twice
        div { id: "x86sim-tip", class: "tip", role: "tooltip", "aria-hidden": "true",
            left, top, visibility: vis, max_width: "{(vw - 16.0).min(320.0)}px",
            onmouseenter: move |_| *TIP_HOVER.write() = true,
            onmouseleave: move |_| { *TIP_HOVER.write() = false; *TIP.write() = None; },
            onmounted: move |e| {
                spawn(async move {
                    let Ok(r) = e.data().get_client_rect().await else { return };
                    match place(at, (r.size.width, r.size.height), (vw, vh), side, &screens()) {
                        Some(p) => pos.set(Some(p)),
                        // nowhere free of a screen: no tooltip
                        None => *TIP.write() = None,
                    }
                });
            },
            "{req.text}"
        }
    }
}

// ---- small pieces ----

#[component]
pub fn Dot(#[props(into)] state: String, #[props(default)] class: String) -> Element {
    let c = match state.as_str() {
        // running: green with a soft glow (style.css .dot-glow)
        "running" => "dot-glow bg-green-500",
        "starting" | "stopping" => "bg-amber-500 motion-safe:animate-pulse",
        "failed" => "bg-red-600 dark:bg-red-500",
        _ => "bg-zinc-400 dark:bg-zinc-500",
    };
    rsx! { span { class: "inline-block size-2 shrink-0 rounded-full {c} {class}", "aria-hidden": "true" } }
}

#[component]
pub fn DeviceState(#[props(into)] state: String, #[props(default)] class: String) -> Element {
    let l = crate::fmt::state_label(&state);
    rsx! { span { class: "inline-flex items-center gap-1.5 text-xs text-zinc-600 dark:text-zinc-400 {class}", Dot { state: state.clone() } "{l}" } }
}

#[component]
pub fn Badge(#[props(into)] tone: String, #[props(default, into)] tip: String, children: Element) -> Element {
    rsx! { Tip { text: tip, span { class: "badge {tone}", {children} } } }
}

/// Waiting: a spinner and what for (announced)
#[component]
pub fn Busy(#[props(default, into)] text: String) -> Element {
    rsx! {
        span { class: "inline-flex items-center gap-2 text-sm text-zinc-600 dark:text-zinc-400", role: "status",
            Icon { name: "refresh-cw", class: "size-4 motion-safe:animate-spin" }
            "{text}"
        }
    }
}

/// A progress bar: a fraction 0–1, or indeterminate; `label` names it ("Downloading iOS 27.2")
#[component]
pub fn Bar(value: Option<f64>, #[props(default, into)] label: String, #[props(default)] class: String) -> Element {
    let label = if label.is_empty() { "Progress".to_string() } else { label };
    match value {
        Some(v) => {
            let p = (v.clamp(0.0, 1.0) * 100.0).round();
            let w = format!("{:.1}%", (v.clamp(0.0, 1.0) * 100.0));
            rsx! {
                div { class: "h-1.5 w-full overflow-hidden rounded-full bg-zinc-200 dark:bg-zinc-700 {class}", role: "progressbar",
                    "aria-label": "{label}", "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": "{p}",
                    div { class: "h-full rounded-full bg-zinc-900 motion-safe:transition-[width] dark:bg-zinc-50", width: "{w}" }
                }
            }
        }
        None => rsx! {
            div { class: "h-1.5 w-full overflow-hidden rounded-full bg-zinc-200 dark:bg-zinc-700 {class}", role: "progressbar", "aria-label": "{label}",
                div { class: "h-full w-1/3 rounded-full bg-zinc-900 motion-safe:animate-pulse dark:bg-zinc-50" }
            }
        },
    }
}

/// A fact: its name and value (a row of a `dl`; KVs go inside `Facts`)
#[component]
pub fn KV(#[props(into)] k: String, #[props(into)] v: String, #[props(default, into)] tip: String, #[props(default)] mono: bool, #[props(default)] class: String) -> Element {
    let m = if mono { "font-mono select-all" } else { "" };
    rsx! {
        div { class: "flex items-baseline gap-3 text-xs",
            dt { class: "w-24 shrink-0 text-zinc-600 dark:text-zinc-400", "{k}" }
            dd { class: "min-w-0 flex-1", Tip { text: tip, class: "block truncate {m} {class}", "{v}" } }
        }
    }
}

/// A list of facts (KV)
#[component]
pub fn Facts(#[props(default)] class: String, children: Element) -> Element {
    rsx! { dl { class: "flex flex-col gap-1.5 {class}", {children} } }
}

/// A problem: one line and an action
#[component]
pub fn ErrorLine(#[props(into)] text: String, action: Option<Element>, #[props(default)] id: String) -> Element {
    rsx! {
        div { class: "flex flex-wrap items-center gap-2 text-xs text-red-700 dark:text-red-400", role: "alert",
            span { id: if id.is_empty() { None } else { Some(id.clone()) }, class: "min-w-0 flex-1 break-words", "{text}" }
            {action}
        }
    }
}

/// A button that runs a check: while it runs it says so (a turning icon, "Checking…", busy, not pressable again)
/// and a status line tells assistive technology; `busy` is the caller's (it knows when the check ended)
#[component]
pub fn CheckButton(
    #[props(into)] label: String,
    busy: bool,
    onclick: EventHandler<()>,
    #[props(default = "btn outline".to_string())] class: String,
    #[props(default, into)] aria_label: String,
) -> Element {
    rsx! {
        button { class: "{class}", r#type: "button", disabled: busy, "aria-busy": "{busy}",
            "aria-label": if aria_label.is_empty() { None } else { Some(if busy { format!("{aria_label}, checking") } else { aria_label.clone() }) },
            onclick: move |_| onclick.call(()),
            Icon { name: "refresh-cw", class: if busy { "motion-safe:animate-spin" } else { "" } }
            if busy { "Checking…" } else { "{label}" }
        }
        if busy { SrOnly { text: "Checking…", live: true } }
    }
}

/// A page-level notice under the header: tone (warning, error, info), one line, one action. It wraps as a unit (the
/// action under the text on a narrow screen), never stray coloured text between controls.
#[component]
pub fn Notice(#[props(into)] tone: String, #[props(into)] text: String, action: Option<Element>, #[props(default)] mono: bool) -> Element {
    let (box_cls, icon) = match tone.as_str() {
        "error" => ("border-red-200 bg-red-50 text-red-800 dark:border-red-900 dark:bg-red-950/40 dark:text-red-300", "circle-alert"),
        "info" => ("border-blue-200 bg-blue-50 text-blue-800 dark:border-blue-900 dark:bg-blue-950/40 dark:text-blue-300", "info"),
        _ => ("border-amber-200 bg-amber-50 text-amber-900 dark:border-amber-900 dark:bg-amber-950/40 dark:text-amber-300", "triangle-alert"),
    };
    // the text takes a line of its own before it squeezes under 14rem: the action then wraps under it
    let text_cls = if mono { "min-w-0 flex-[1_1_14rem] font-mono text-xs break-all" } else { "min-w-0 flex-[1_1_14rem] text-sm" };
    rsx! {
        div { class: "flex flex-wrap items-center gap-x-3 gap-y-2 rounded-lg border px-4 py-2.5 {box_cls}", role: if tone == "error" { "alert" } else { "status" },
            Icon { name: icon, class: "size-4 shrink-0" }
            span { class: "{text_cls}", "{text}" }
            if let Some(a) = action { div { class: "flex shrink-0 items-center gap-2", {a} } }
        }
    }
}

/// Nothing to show: a line, and what to do about it
#[component]
pub fn Empty(#[props(into)] text: String, action: Option<Element>) -> Element {
    rsx! {
        div { class: "flex flex-col items-center gap-3 px-4 py-8 text-center text-sm text-zinc-600 dark:text-zinc-400",
            span { "{text}" }
            {action}
        }
    }
}

/// Rows still on their way (the first read of a list)
#[component]
pub fn Skeleton(#[props(default = 3)] rows: usize) -> Element {
    rsx! {
        div { class: "card divide-y", "aria-busy": "true",
            SrOnly { text: "Loading…", live: true }
            for i in 0..rows { div { key: "{i}", class: "h-11 bg-zinc-50 motion-safe:animate-pulse dark:bg-zinc-800/40" } }
        }
    }
}

// ---- layout ----

/// A page's frame: left-aligned (every page's title at the same place), forms narrower than lists
#[component]
pub fn Page(#[props(default)] wide: bool, children: Element) -> Element {
    let w = if wide { "max-w-7xl" } else { "max-w-4xl" };
    rsx! { div { class: "w-full {w} px-4 py-6 sm:px-6", {children} } }
}

/// A page's title (its h1; it takes the focus when the page was moved to) and its actions
#[component]
pub fn PageHeader(#[props(into)] title: String, #[props(default, into)] sub: String, children: Element) -> Element {
    rsx! {
        div { class: "mb-5 flex min-h-8 flex-wrap items-center gap-3",
            PageTitle { title: title.clone() }
            if !sub.is_empty() { span { class: "text-sm tabular-nums text-zinc-600 dark:text-zinc-400", "{sub}" } }
            div { class: "grow" }
            div { class: "flex flex-wrap items-center gap-2", {children} }
        }
    }
}

/// The h1: focused after a move to its page (so a screen reader says where it is), not on the page's first load
#[component]
pub fn PageTitle(#[props(into)] title: String, #[props(default)] class: String) -> Element {
    let moves = crate::hub().moves;
    let cls = if class.is_empty() { "text-xl font-semibold tracking-tight".to_string() } else { class };
    rsx! {
        h1 { class: "{cls} outline-none", tabindex: "-1",
            onmounted: move |e| async move {
                if *moves.peek() > 0 {
                    let _ = e.set_focus(true).await;
                }
            },
            "{title}"
        }
    }
}

/// A titled group of rows in one card (a list: Row and DeviceRow are its items)
#[component]
pub fn Section(#[props(default, into)] title: String, actions: Option<Element>, #[props(default)] list: bool, children: Element) -> Element {
    let hid = use_id("sec");
    rsx! {
        section { class: "mb-6", "aria-labelledby": if title.is_empty() { None } else { Some(hid.clone()) },
            if !title.is_empty() || actions.is_some() {
                div { class: "mb-2 flex min-h-8 flex-wrap items-center gap-2",
                    if !title.is_empty() { h2 { id: "{hid}", class: "text-sm font-semibold", "{title}" } }
                    div { class: "grow" }
                    {actions}
                }
            }
            if list { ul { class: "card divide-y", role: "list", {children} } } else { div { class: "card divide-y", {children} } }
        }
    }
}

/// A list row: an icon tile, a title and a detail line, trailing controls; `below` under them. `item`: an `li` (in a
/// `Section { list: true }`)
#[component]
pub fn Row(
    #[props(default)] icon: &'static str,
    #[props(into)] title: String,
    #[props(default, into)] detail: String,
    #[props(default, into)] tip: String,
    trailing: Option<Element>,
    below: Option<Element>,
    #[props(default)] item: bool,
) -> Element {
    let body = rsx! {
        div { class: "flex items-center gap-3",
            if !icon.is_empty() {
                Icon { name: icon, class: "size-4 shrink-0 text-zinc-600 dark:text-zinc-400" }
            }
            Tip { text: tip, class: "min-w-0 flex-1",
                div { class: "truncate text-sm font-medium", "{title}" }
                if !detail.is_empty() { div { class: "truncate text-xs text-zinc-600 dark:text-zinc-400", "{detail}" } }
            }
            if let Some(t) = trailing { div { class: "flex shrink-0 flex-wrap items-center justify-end gap-2", {t} } }
        }
        if let Some(b) = below { div { class: if icon.is_empty() { "mt-2" } else { "mt-2 sm:ps-7" }, {b} } }
    };
    if item {
        rsx! { li { class: "min-h-12 px-4 py-2.5", {body} } }
    } else {
        rsx! { div { class: "min-h-12 px-4 py-2.5", {body} } }
    }
}

/// A label and its control on one line (settings forms). `for_id`: the control's id, so the label names it (a click
/// on the label focuses it); controls with their own aria-label need none.
#[component]
pub fn FormRow(#[props(into)] label: String, #[props(default, into)] tip: String, #[props(default, into)] for_id: String, children: Element) -> Element {
    rsx! {
        div { class: "flex min-h-12 flex-wrap items-center gap-x-4 gap-y-2 px-4 py-2.5",
            Tip { text: tip, class: "min-w-40 flex-1 text-sm",
                if for_id.is_empty() { span { "{label}" } } else { label { r#for: "{for_id}", "{label}" } }
            }
            div { class: "flex flex-wrap items-center justify-end gap-2", {children} }
        }
    }
}

// ---- controls ----

/// A choice of one of a few values as a segmented row (DioxusLabs' radio group: arrow keys move, Space picks):
/// (value, label, tooltip). `label` names the group.
#[component]
pub fn Seg(items: Vec<(String, String, String)>, #[props(into)] value: String, onchange: EventHandler<String>, #[props(default)] disabled: bool, #[props(default, into)] label: String) -> Element {
    use dioxus_primitives::radio_group::{RadioGroup, RadioItem};
    let cls = if disabled { "seg opacity-60" } else { "seg" };
    rsx! {
        RadioGroup { class: cls, "aria-label": "{label}", horizontal: true, disabled, value: Some(value.clone()),
            on_value_change: move |v: String| onchange.call(v),
            for (i, (v, l, tip)) in items.into_iter().enumerate() {
                Tip { key: "{v}", text: tip,
                    RadioItem { index: i, value: v.clone(), {seg_label(&l)} }
                }
            }
        }
    }
}

/// A segment's label: "iPhone 4" as the name "iPhone" and a count beside it
fn seg_label(l: &str) -> Element {
    match l.rsplit_once(' ') {
        Some((name, n)) if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => rsx! {
            "{name}"
            span { class: "ms-1.5 font-normal tabular-nums", "aria-hidden": "true", "{n}" }
            span { class: "sr-only", ", {n}" }
        },
        _ => rsx! { "{l}" },
    }
}

/// Items for Seg from (value, label) pairs
pub fn seg_items(v: &[(&str, &str)]) -> Vec<(String, String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string(), String::new())).collect()
}

#[derive(Clone, PartialEq, Default)]
pub struct PickItem {
    pub value: String,
    pub label: String,
    pub disabled: bool,
    pub group: String,
    pub title: String,
}

impl PickItem {
    pub fn new(v: impl Into<String>, l: impl Into<String>) -> PickItem {
        PickItem { value: v.into(), label: l.into(), ..Default::default() }
    }
}

/// A drop-down (native <select>); a run of items with one group gets a heading. `id`: for a FormRow's label.
#[component]
pub fn Pick(
    items: Vec<PickItem>,
    #[props(into)] value: String,
    onchange: EventHandler<String>,
    #[props(default)] disabled: bool,
    #[props(default, into)] label: String,
    #[props(default, into)] placeholder: String,
    #[props(default)] class: String,
    #[props(default, into)] id: String,
    #[props(default)] autofocus: bool,
) -> Element {
    let mut groups: Vec<(String, Vec<PickItem>)> = vec![];
    for i in items.iter().cloned() {
        match groups.last_mut() {
            Some((g, v)) if *g == i.group => v.push(i),
            _ => groups.push((i.group.clone(), vec![i])),
        }
    }
    let known = items.iter().any(|i| i.value == value);
    rsx! {
        select { class: "select {class}", disabled, autofocus,
            id: if id.is_empty() { None } else { Some(id.clone()) },
            "aria-label": if label.is_empty() { None } else { Some(label.clone()) },
            onchange: move |e| onchange.call(e.value()),
            if !known { option { value: "{value}", selected: true, disabled: true, if placeholder.is_empty() { "{value}" } else { "{placeholder}" } } }
            for (g, list) in groups {
                if g.is_empty() {
                    for i in list { option { key: "{i.value}", value: "{i.value}", selected: i.value == value, disabled: i.disabled, title: "{i.title}", "{i.label}" } }
                } else {
                    optgroup { label: "{g}",
                        for i in list { option { key: "{i.value}", value: "{i.value}", selected: i.value == value, disabled: i.disabled, title: "{i.title}", "{i.label}" } }
                    }
                }
            }
        }
    }
}

/// An on/off switch (a button with role switch: DioxusLabs' switch sets an inline style, which the CSP refuses)
#[component]
pub fn Switch(checked: bool, onchange: EventHandler<bool>, #[props(default)] disabled: bool, #[props(default, into)] label: String, #[props(default, into)] id: String) -> Element {
    rsx! {
        button { class: "switch", r#type: "button", role: "switch", "aria-checked": "{checked}", disabled,
            id: if id.is_empty() { None } else { Some(id.clone()) },
            "aria-label": if label.is_empty() { None } else { Some(label.clone()) },
            "data-state": if checked { "checked" } else { "unchecked" },
            onclick: move |_| onchange.call(!checked),
            span { class: "switch-thumb" }
        }
    }
}

/// A range slider; `onchange` when let go; `valuetext` says the value as people read it ("90°", "80%")
#[component]
pub fn Range(
    min: f64,
    max: f64,
    #[props(default = 1.0)] step: f64,
    value: f64,
    oninput: Option<EventHandler<f64>>,
    onchange: EventHandler<f64>,
    #[props(default)] disabled: bool,
    #[props(default, into)] label: String,
    #[props(default, into)] valuetext: String,
    #[props(default)] class: String,
) -> Element {
    rsx! {
        input { class: "range {class}", r#type: "range", min: "{min}", max: "{max}", step: "{step}", value: "{value}", disabled, "aria-label": "{label}",
            "aria-valuetext": if valuetext.is_empty() { None } else { Some(valuetext.clone()) },
            oninput: move |e| if let (Some(f), Ok(v)) = (oninput, e.value().parse::<f64>()) { f.call(v) },
            onchange: move |e| if let Ok(v) = e.value().parse::<f64>() { onchange.call(v) },
        }
    }
}

// ---- toolbars ----

/// A toolbar's items, for its one Tab stop (Toolbar, use_tool_item)
#[derive(Clone, Copy)]
struct ToolbarCtx {
    /// the item the Tab stop is on (an index; none yet: the first)
    cur: Signal<Option<usize>>,
    items: Signal<std::collections::BTreeMap<usize, Rc<MountedData>>>,
}

/// A row or column of tools with one Tab stop (DioxusLabs' toolbar's ARIA, role toolbar; their ToolbarButton makes
/// every button a Tab stop and takes no pointer or key handlers of the caller, which a held button needs): the arrow
/// keys, Home and End move between its items (use_tool_item), Tab leaves it. `onresize`: its size changed.
#[component]
pub fn Toolbar(#[props(into)] label: String, #[props(default)] vertical: bool, #[props(default)] class: String, onresize: Option<EventHandler<ResizeEvent>>, children: Element) -> Element {
    use_context_provider(|| ToolbarCtx { cur: Signal::new(None), items: Signal::new(Default::default()) });
    rsx! {
        div { role: "toolbar", "aria-label": "{label}", "aria-orientation": if vertical { "vertical" } else { "horizontal" }, class: "{class}",
            onresize: move |e| if let Some(f) = onresize { f.call(e) },
            {children}
        }
    }
}

/// An item of the Toolbar around it (none, or `index` None: a plain control): its tabindex, and the handlers that move
/// the Tab stop and the focus. Its focusable element takes `onmounted`, `onfocus` and `onkeydown` from here.
#[derive(Clone, Copy)]
pub struct ToolItem {
    ctx: Option<ToolbarCtx>,
    index: usize,
    me: Signal<Option<Rc<MountedData>>>,
}

pub fn use_tool_item(index: Option<usize>) -> ToolItem {
    let ctx = index.and(try_use_context::<ToolbarCtx>());
    let me = use_signal(|| None::<Rc<MountedData>>);
    let mut at = use_signal(|| None::<usize>);
    // (re)registered under its index once it is there
    use_effect(use_reactive!(|index| {
        let (Some(mut c), Some(m)) = (ctx, me()) else { return };
        if let Some(old) = *at.peek() {
            c.items.write().remove(&old);
        }
        if let Some(i) = index {
            c.items.write().insert(i, m);
            at.set(Some(i));
        }
    }));
    use_drop(move || {
        if let (Some(mut c), Some(i)) = (ctx, *at.peek()) {
            c.items.write().remove(&i);
        }
    });
    ToolItem { ctx, index: index.unwrap_or(0), me }
}

impl ToolItem {
    /// "0" for the toolbar's Tab stop, "-1" for its other items; None outside a toolbar
    pub fn tabindex(&self) -> Option<&'static str> {
        let c = self.ctx?;
        let items = c.items.read();
        let cur = (*c.cur.read()).filter(|i| items.contains_key(i)).or_else(|| items.keys().next().copied());
        Some(if cur.is_none_or(|i| i == self.index) { "0" } else { "-1" })
    }
    pub fn mounted(&self, e: MountedEvent) {
        let mut me = self.me;
        me.set(Some(e.data()));
    }
    pub fn focused(&self) {
        if let Some(mut c) = self.ctx {
            if *c.cur.peek() != Some(self.index) {
                c.cur.set(Some(self.index));
            }
        }
    }
    /// The arrow keys, Home and End: the focus to another item (true: the key was the toolbar's)
    pub fn key(&self, e: &KeyboardEvent) -> bool {
        let Some(mut c) = self.ctx else { return false };
        let keys: Vec<usize> = c.items.peek().keys().copied().collect();
        let n = keys.len();
        let Some(pos) = keys.iter().position(|k| *k == self.index) else { return false };
        let to = match e.key() {
            Key::ArrowDown | Key::ArrowRight => keys[(pos + 1) % n],
            Key::ArrowUp | Key::ArrowLeft => keys[(pos + n - 1) % n],
            Key::Home => keys[0],
            Key::End => keys[n - 1],
            _ => return false,
        };
        e.prevent_default();
        c.cur.set(Some(to));
        focus(c.items.peek().get(&to).cloned());
        true
    }
}

// ---- folds ----

fn folds_get(id: &str) -> Option<bool> {
    let s = crate::api::window().local_storage().ok()??;
    let v: serde_json::Value = serde_json::from_str(&s.get_item("x86sim.folds").ok()??).ok()?;
    v[id].as_bool()
}
fn folds_set(id: &str, open: bool) {
    let Some(s) = crate::api::window().local_storage().ok().flatten() else { return };
    let mut v: serde_json::Value = s.get_item("x86sim.folds").ok().flatten().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::json!({}));
    v[id] = serde_json::Value::Bool(open);
    let _ = s.set_item("x86sim.folds", &v.to_string());
}

/// The heading level of the Folds inside (a group of folds under its own h2 gives 3)
#[derive(Clone, Copy)]
pub struct FoldLevel(pub u8);

/// A fold of the device page's side panel (DioxusLabs' collapsible; its trigger inside an h2, as in an accordion, so
/// the folds are headings to jump between): open or closed as it was left (this browser); its body is only there
/// while it is open. Its summary shows beside the title while closed (`always`: open too).
#[component]
pub fn Fold(
    id: &'static str,
    #[props(into)] title: String,
    #[props(default, into)] summary: String,
    /// the summary's tooltip
    #[props(default, into)]
    summary_tip: String,
    /// the summary shows while open too (the log's line count)
    #[props(default)]
    always: bool,
    #[props(default)] default_open: bool,
    onopen: Option<EventHandler<bool>>,
    /// the trigger's accessible name, when its title alone is ambiguous on the page (it starts with the title)
    #[props(default, into)]
    label: String,
    children: Element,
) -> Element {
    use dioxus_primitives::collapsible::{Collapsible, CollapsibleContent, CollapsibleTrigger};
    let mut open = use_signal(|| folds_get(id).unwrap_or(default_open));
    let level = try_use_context::<FoldLevel>().map(|l| l.0).unwrap_or(2);
    use_hook(move || {
        if let Some(f) = onopen {
            f.call(*open.peek());
        }
    });
    let chev = if open() { "rotate-90" } else { "" };
    let trigger = rsx! {
        CollapsibleTrigger { class: "fold-trigger flex w-full cursor-pointer items-center gap-2 px-4 py-2.5 text-left hover:bg-zinc-100 dark:hover:bg-zinc-800/60",
            "aria-label": if label.is_empty() { None } else { Some(label.clone()) },
            Icon { name: "chevron-right", class: "size-4 text-zinc-600 motion-safe:transition-transform dark:text-zinc-400 {chev}" }
            span { class: "shrink-0", "{title}" }
            span { class: "min-w-0 flex-1 text-right text-xs font-normal text-zinc-600 dark:text-zinc-400", "data-fold-sum": "1",
                if always || !open() { Tip { text: summary_tip.clone(), class: "block truncate", "{summary}" } }
            }
        }
    };
    rsx! {
        Collapsible { class: "fold border-b", "data-fold": id, open: Some(open()),
            on_open_change: move |v: bool| { open.set(v); folds_set(id, v); if let Some(f) = onopen { f.call(v) } },
            if level == 3 { h3 { class: "text-sm font-medium", {trigger} } } else { h2 { class: "text-sm font-medium", {trigger} } }
            if open() { CollapsibleContent { class: "flex flex-col gap-3 px-4 pt-1 pb-4", {children} } }
        }
    }
}

// ---- dialogs and menus ----

/// A modal <dialog>: opened when mounted (the browser traps the focus in it and makes the page behind inert), named
/// by its title, `onclose` when it closes (Esc, Close, a click on the backdrop, or the parent dropping it); the focus
/// goes back to what had it before. `busy` keeps it open. `alert`: a confirmation of something that can't be undone
/// (role alertdialog). `onsubmit`: its body is a form (Enter submits; a `button { r#type: "submit" }` in `footer`).
#[component]
pub fn Modal(
    #[props(into)] title: String,
    onclose: EventHandler<()>,
    #[props(default)] wide: bool,
    #[props(default)] busy: bool,
    #[props(default)] alert: bool,
    onsubmit: Option<EventHandler<()>>,
    children: Element,
    footer: Option<Element>,
) -> Element {
    let cls = if wide { "modal wide" } else { "modal" };
    let hid = use_id("dlg");
    // the dialog and what had the focus before it opened
    let state = use_hook(|| Rc::new(std::cell::RefCell::new((None::<web_sys::HtmlDialogElement>, None::<web_sys::HtmlElement>))));
    let s2 = state.clone();
    use_drop(move || {
        let (d, back) = s2.borrow_mut().clone();
        if let Some(d) = d {
            d.close();
        }
        // back to the element that opened it, where it still is (a menu's item is gone: its menu's button then)
        if let Some(b) = back {
            if b.is_connected() && b.offset_parent().is_some() {
                let _ = b.focus();
            }
        }
    });
    let body = rsx! {
        div { class: "px-5 py-2", {children} }
        if let Some(f) = footer { div { class: "flex flex-wrap items-center justify-end gap-2 px-5 pt-2 pb-5", {f} } }
    };
    rsx! {
        dialog { class: cls, role: if alert { "alertdialog" } else { "dialog" }, "aria-labelledby": "{hid}", "aria-modal": "true",
            onmounted: move |e| {
                let el = e.as_web_event();
                let doc = crate::api::window().document();
                let mut back = doc.and_then(|d| d.active_element()).and_then(|a| a.dyn_into::<web_sys::HtmlElement>().ok());
                // a menu's item: its menu's button
                if let Some(b) = &back {
                    if let Ok(Some(m)) = b.closest("[popover]") {
                        back = crate::api::window().document().and_then(|d| d.query_selector(&format!("[popovertarget='{}']", m.id())).ok().flatten()).and_then(|x| x.dyn_into().ok());
                    }
                }
                if let Ok(d) = el.dyn_into::<web_sys::HtmlDialogElement>() {
                    let _ = d.show_modal();
                    *state.borrow_mut() = (Some(d), back);
                }
            },
            // Esc: the parent drops the dialog (the browser doesn't close it on its own)
            oncancel: move |e| { e.prevent_default(); if !busy { onclose.call(()) } },
            onkeydown: move |e| if e.key() == Key::Escape { e.prevent_default(); e.stop_propagation(); if !busy { onclose.call(()) } },
            // a click that reaches the dialog itself is on its backdrop (the box stops its own)
            onclick: move |_| if !busy { onclose.call(()) },
            div { class: "flex flex-col", onclick: move |e| e.stop_propagation(),
                div { class: "flex items-center gap-2 px-5 pt-5 pb-2",
                    h2 { id: "{hid}", class: "flex-1 text-base font-semibold text-balance", "{title}" }
                    button { class: "btn ghost icon-sm", r#type: "button", "aria-label": "Close", disabled: busy,
                        onclick: move |_| onclose.call(()),
                        Icon { name: "x" }
                    }
                }
                if let Some(f) = onsubmit {
                    form { class: "contents", novalidate: true, onsubmit: move |e| { e.prevent_default(); f.call(()) }, {body} }
                } else {
                    {body}
                }
            }
        }
    }
}

/// The menu a MenuItem belongs to
#[derive(Clone, Copy)]
struct MenuCtx {
    id: Signal<String>,
}

/// A button that opens a menu of actions (a popover: Esc and a click elsewhere close it, the focus comes back to the
/// button): role menu, arrow keys and Home / End between its items, the first focused on open. `label`: the button's
/// accessible name (an icon-only button: "More for f-iphone"); `children`: MenuItem, MenuSep.
#[component]
pub fn MenuButton(
    #[props(into)] label: String,
    #[props(default = "ellipsis")] icon: &'static str,
    /// visible text beside the icon (none: an icon-only button)
    #[props(default, into)]
    text: String,
    #[props(default = "btn ghost icon-xs".to_string(), into)] class: String,
    #[props(default, into)] tip: String,
    /// the tooltip's side
    #[props(default)]
    side: &'static str,
    /// its place in the Toolbar around it (one Tab stop, arrow keys)
    #[props(default)]
    index: Option<usize>,
    children: Element,
) -> Element {
    let id = use_id("menu");
    let tool = use_tool_item(index);
    // where it opens: under the pointer's click (or the button), then kept inside the window
    let mut pos = use_signal(|| (8.0f64, 8.0f64));
    let mut open = use_signal(|| false);
    let mut el = use_signal(|| None::<web_sys::HtmlElement>);
    use_context_provider(|| MenuCtx { id: Signal::new(id.clone()) });
    let items = move || -> Vec<web_sys::HtmlElement> {
        let Some(menu) = el.peek().clone() else { return vec![] };
        let Ok(l) = menu.query_selector_all("[role=menuitem]:not([disabled])") else { return vec![] };
        (0..l.length()).filter_map(|i| l.item(i).and_then(|x| x.dyn_into().ok())).collect()
    };
    let focus_nth = move |k: isize| {
        let l = items();
        if l.is_empty() {
            return;
        }
        let n = l.len() as isize;
        let _ = l[(((k % n) + n) % n) as usize].focus();
    };
    let current = move || -> isize {
        let a = crate::api::window().document().and_then(|d| d.active_element());
        items().iter().position(|x| a.as_ref().is_some_and(|a| a.is_same_node(Some(x)))).map(|x| x as isize).unwrap_or(-1)
    };
    let b = if text.is_empty() {
        rsx! { Icon { name: icon } }
    } else {
        rsx! { Icon { name: icon } "{text}" }
    };
    let label_attr = if text.is_empty() || label != text { Some(label.clone()) } else { None };
    rsx! {
        Tip { text: tip, side,
            button { class: "{class}", r#type: "button", "aria-label": label_attr, "aria-haspopup": "menu", "aria-expanded": "{open()}", "aria-controls": "{id}",
                popovertarget: "{id}", tabindex: tool.tabindex(),
                onmounted: move |e| tool.mounted(e),
                onfocus: move |_| tool.focused(),
                onkeydown: move |e| { tool.key(&e); },
                onclick: move |e: MouseEvent| {
                    let c = e.client_coordinates();
                    // a key's click has no pointer: under the button
                    let (x, y) = if c.x == 0.0 && c.y == 0.0 { let r = e.as_web_event().current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).map(|t| t.get_bounding_client_rect()); r.map(|r| (r.right(), r.bottom())).unwrap_or((8.0, 8.0)) } else { (c.x, c.y) };
                    pos.set(((x - 180.0).max(8.0), y + 4.0));
                },
                {b}
            }
        }
        div { id: "{id}", class: "menu", popover: "auto", role: "menu", "aria-label": "{label}",
            position: "fixed", left: "{pos().0}px", top: "{pos().1}px",
            onmounted: move |e| el.set(e.as_web_event().dyn_into::<web_sys::HtmlElement>().ok()),
            ontoggle: move |_| {
                let is_open = el.peek().as_ref().is_some_and(|m| m.matches(":popover-open").unwrap_or(false));
                open.set(is_open);
                if let (true, Some(m)) = (is_open, el.peek().clone()) {
                    let w = crate::api::window();
                    let vw = w.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(1200.0);
                    let vh = w.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(800.0);
                    let r = m.get_bounding_client_rect();
                    let (x, y) = *pos.peek();
                    let left = x.clamp(8.0, (vw - r.width() - 8.0).max(8.0));
                    let top = if y + r.height() > vh - 8.0 { (y - r.height() - 40.0).max(8.0) } else { y };
                    pos.set((left, top));
                    focus_nth(0);
                }
            },
            onkeydown: move |e| {
                let k = match e.key() {
                    Key::ArrowDown => current() + 1,
                    Key::ArrowUp => current() - 1,
                    Key::Home => 0,
                    Key::End => -1,
                    Key::Tab => { if let Some(m) = el.peek().clone() { let _ = m.hide_popover(); } return; }
                    _ => return,
                };
                e.prevent_default();
                focus_nth(k);
            },
            {children}
        }
    }
}

/// An action in a MenuButton's menu; it closes the menu
#[component]
pub fn MenuItem(onclick: EventHandler<MouseEvent>, #[props(default)] danger: bool, #[props(default)] disabled: bool, #[props(default, into)] tip: String, children: Element) -> Element {
    let ctx = use_context::<MenuCtx>();
    let id = ctx.id.read().clone();
    let item = rsx! {
        button { class: if danger { "danger" } else { "" }, r#type: "button", role: "menuitem", tabindex: "-1", disabled,
            popovertarget: "{id}", popovertargetaction: "hide",
            onclick: move |e| onclick.call(e),
            {children}
        }
    };
    if tip.is_empty() {
        item
    } else {
        rsx! { Tip { text: tip, class: "block", {item} } }
    }
}

#[component]
pub fn MenuSep() -> Element {
    rsx! { hr { role: "separator" } }
}

/// Shows a popover menu at a point (a right click), kept inside the window
pub fn show_menu_at(menu_id: &str, x: f64, y: f64) {
    let Some(doc) = crate::api::window().document() else { return };
    let Some(m) = doc.get_element_by_id(menu_id) else { return };
    let m: web_sys::HtmlElement = m.unchecked_into();
    let _ = m.show_popover();
    let w = crate::api::window();
    let vw = w.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(1200.0);
    let vh = w.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(800.0);
    let r = m.get_bounding_client_rect();
    let s = m.style();
    let _ = s.set_property("position", "fixed");
    let _ = s.set_property("left", &format!("{}px", x.min(vw - r.width() - 8.0).max(8.0)));
    let _ = s.set_property("top", &format!("{}px", y.min(vh - r.height() - 8.0).max(8.0)));
}

pub fn hide_menu(menu_id: &str) {
    if let Some(m) = crate::api::window().document().and_then(|d| d.get_element_by_id(menu_id)) {
        let _ = m.unchecked_into::<web_sys::HtmlElement>().hide_popover();
    }
}
