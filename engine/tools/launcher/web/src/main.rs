//! x86Sim hub: the page x86sim serve serves, x86Sim's only GUI (Dioxus, compiled to WebAssembly). A sidebar of pages
//! (Devices, Develop, Versions, Pre-translate; Setup and Settings at its foot) for the server's owner, a device's page
//! for everyone a link lets in; routes in route.rs. The hub has no keys of its own: keyboard input goes to the device's
//! screen (engine.js) and to the browser's own focus and dialog keys.
//!
//! People with a screen reader and AI agents read the hub through the browser's accessibility tree: every control
//! named (uniquely on its page), states as ARIA, explanations (Tip) as descriptions, status changes in live regions.
//! tests/hub-web/a11y.mjs checks it.
// rsx! props need `prop: (if … { rsx!{…} } else { rsx!{} })` to parse; rustc calls the parentheses unnecessary
#![allow(unused_parens)]

mod api;
mod fmt;
mod icons;
mod pages;
mod phone;
mod poll;
mod route;
mod ui;

use api::{HubState, Me, Phone, PhoneList};
use dioxus::prelude::*;
pub use route::{go, Route};
use std::rc::Rc;
use ui::*;

fn main() {
    // before the router writes the address: the link's token (out of the address) and ?phone=
    let _ = api::token();
    let start = api::start_phone();
    dioxus::LaunchBuilder::web()
        .with_cfg(dioxus::web::Config::new().history(Rc::new(route::HubHistory::new())))
        .with_context_provider(|| Box::new(Rc::new(route::CspDocument) as Rc<dyn dioxus::document::Document>))
        .with_context(StartPhone(start))
        .launch(App);
}

#[derive(Clone)]
struct StartPhone(Option<String>);

/// What every page shares (context, from Root)
#[derive(Clone, Copy)]
pub struct Hub {
    pub me: Signal<Me>,
    pub phones: Signal<Vec<Phone>>,
    /// the device list has been read once (until then: no "No devices")
    pub loaded: Signal<bool>,
    pub hub: Signal<Option<HubState>>,
    /// a device dialog to show (pages/dialogs.rs)
    pub dialog: Signal<Option<pages::dialogs::DialogReq>>,
    /// the Share dialog: Some(device or None)
    pub share: Signal<Option<Option<String>>>,
    /// bumped to read the device list again now
    pub kick: Signal<u64>,
    /// pages moved to since the page loaded: a page's heading takes the focus after a move (not on load)
    pub moves: Signal<u32>,
}

/// The page's shared state; works in components, event handlers and tasks
pub fn hub() -> Hub {
    consume_context::<Hub>()
}

impl Hub {
    pub fn control(&self) -> bool {
        self.me.read().role == "control"
    }
    pub fn owner(&self) -> bool {
        self.me.read().owner
    }
    pub fn reload(&self) {
        let mut k = self.kick;
        *k.write() += 1;
    }
    pub fn phone(&self, id: &str) -> Option<Phone> {
        self.phones.read().iter().find(|p| p.id == id || p.name == id).cloned()
    }
}

/// The page showing now (in handlers too)
pub fn current() -> Route {
    router().current::<Route>()
}

#[component]
fn App() -> Element {
    let me = use_resource(|| async { api::get::<Me>("/api/me").await });
    rsx! {
        Toasts {}
        TipLayer {}
        match &*me.read() {
            None => rsx! { div { class: "grid h-full place-items-center", Busy { text: "Loading…" } } },
            Some(Err(e)) => {
                let (t, s) = if e.status == 401 { ("This link needs a valid token", "Expired or revoked".to_string()) } else { ("Can't reach the server", e.message.clone()) };
                rsx! {
                    document::Title { "{t} · x86Sim" }
                    main { class: "grid h-full place-items-center p-8 text-center",
                        div {
                            div { role: "alert", h1 { class: "text-base font-semibold", "{t}" } p { class: "mt-1 text-sm text-zinc-600 dark:text-zinc-400", "{s}" } }
                            if e.status == 401 { pages::oauth::SignIn {} }
                        }
                    }
                }
            }
            Some(Ok(m)) => rsx! { Root { me: m.clone() } },
        }
    }
}

/// The shared state, its polling, and the router
#[component]
fn Root(me: Me) -> Element {
    let m2 = me.clone();
    let hubctx = use_context_provider(move || Hub {
        me: Signal::new(m2.clone()),
        phones: Signal::new(vec![]),
        loaded: Signal::new(false),
        hub: Signal::new(None),
        dialog: Signal::new(None),
        share: Signal::new(None),
        kick: Signal::new(0),
        moves: Signal::new(0),
    });
    let Hub { mut phones, mut loaded, hub: mut hubstate, kick, .. } = hubctx;
    let owner = me.owner;
    // the device list every 2 s, at once when kicked (a resource restarts when kick changes)
    let list = use_resource(move || async move {
        let _ = kick();
        api::get::<PhoneList>("/api/phones").await.map(|l| l.phones)
    });
    use_effect(move || match &*list.read() {
        Some(Ok(v)) => {
            if *phones.peek() != *v {
                phones.set(v.clone());
            }
            if !*loaded.peek() {
                loaded.set(true);
            }
        }
        Some(Err(e)) if e.status == 401 => {
            let _ = api::window().location().reload();
        }
        _ => {}
    });
    use_future(move || async move {
        let mut list = list;
        loop {
            gloo_timers::future::TimeoutFuture::new(2000).await;
            if !api::window().document().map(|d| d.hidden()).unwrap_or(false) {
                list.restart();
            }
        }
    });
    // the hub's state (owner) with its messages
    use_future(move || async move {
        if !owner {
            return;
        }
        let mut seen = 0u64;
        let mut first = true;
        loop {
            if let Ok(s) = api::get::<HubState>(&format!("/api/hub/state?after={seen}")).await {
                if !first {
                    for m in &s.messages {
                        toast(m.text.clone());
                    }
                }
                first = false;
                seen = s.n;
                if hubstate.peek().as_ref() != Some(&s) {
                    hubstate.set(Some(s));
                }
            }
            gloo_timers::future::TimeoutFuture::new(2000).await;
        }
    });
    rsx! { Router::<Route> {} }
}

/// The frame of every page: the sidebar (owner), the header, the page (Outlet)
#[component]
fn Shell() -> Element {
    let h = hub();
    let Hub { phones, hub: hubstate, mut moves, .. } = h;
    let owner = h.owner();
    let me = h.me.read().clone();
    let route = use_route::<Route>();
    let start = use_context::<StartPhone>();
    // the start: a ?phone= link, or a link for one device
    use_hook(|| {
        if let Some(p) = start.0.clone().or(me.phone.clone()) {
            if matches!(current(), Route::Devices {}) && api::window().location().hash().unwrap_or_default().is_empty() {
                go(Route::phone(&p));
            }
        }
    });
    // a move to another page: its heading takes the focus (PageHeader, PhoneHeader)
    let mut last = use_signal(|| route.clone());
    if *last.peek() != route {
        last.set(route.clone());
        *moves.write() += 1;
    }
    // the first visit with nothing set up yet: the setup steps
    let setup_needed = use_memo(move || hubstate.read().as_ref().is_some_and(|s| s.setup_needed));
    use_effect(move || {
        if setup_needed() && moves.peek().eq(&0) && api::window().location().hash().unwrap_or_default().is_empty() {
            go(Route::Setup {});
        }
    });
    // the look: Settings › Appearance (system, dark, light)
    let appearance = use_memo(move || hubstate.read().as_ref().map(|h| h.hub.appearance.clone()).unwrap_or_else(|| "system".into()));
    use_effect(move || {
        let a = appearance();
        let w = api::window();
        let sys_dark = w.match_media("(prefers-color-scheme: dark)").ok().flatten().map(|m| m.matches()).unwrap_or(false);
        let dark = a == "dark" || (a != "light" && sys_dark);
        if let Some(e) = w.document().and_then(|d| d.document_element()) {
            let _ = e.class_list().toggle_with_force("dark", dark);
        }
    });
    // Settings › Open a device when it starts
    let mut prev = use_signal(std::collections::HashMap::<String, String>::new);
    let open_on_start = use_memo(move || hubstate.read().as_ref().is_some_and(|h| h.hub.open_on_start));
    use_effect(move || {
        let list = phones.read().clone();
        if open_on_start() && matches!(current(), Route::Devices {}) {
            if let Some(p) = list.iter().find(|p| p.state == "starting" && prev.peek().get(&p.id).map(String::as_str) == Some("off")) {
                go(Route::phone(&p.id));
            }
        }
        prev.set(list.iter().map(|p| (p.id.clone(), p.state.clone())).collect());
    });
    // the drawer (the sidebar below lg): opened by Pages, closed by Close, Esc, a click beside it or a page link
    let mut nav = use_signal(|| false);
    let mut pages_btn = use_signal(|| None::<Rc<MountedData>>);
    let mut close_btn = use_signal(|| None::<Rc<MountedData>>);
    let mut close_nav = move |back: bool| {
        if nav() {
            nav.set(false);
            if back {
                focus(pages_btn.peek().clone());
            }
        }
    };
    let share_open = h.share.read().clone();
    let drawer = if nav() { "translate-x-0 shadow-lg" } else { "-translate-x-full max-lg:invisible" };
    rsx! {
        a { href: "#content", class: "sr-only z-50 rounded-md bg-white px-3 py-2 text-sm font-medium shadow-lg focus:not-sr-only focus:fixed focus:top-2 focus:left-2 dark:bg-zinc-900",
            onclick: move |e| { e.prevent_default(); focus(MAIN.peek().clone()); },
            "Skip to content"
        }
        div { class: "flex h-full",
            if owner {
                aside { id: "pages", "aria-label": "x86Sim",
                    class: "fixed inset-y-0 left-0 z-40 flex w-56 shrink-0 flex-col border-r bg-zinc-50 text-zinc-700 motion-safe:transition-[transform,visibility] lg:visible lg:relative lg:translate-x-0 lg:shadow-none dark:bg-zinc-900 dark:text-zinc-300 {drawer}",
                    onkeydown: move |e| if e.key() == Key::Escape && nav() { e.stop_propagation(); close_nav(true) },
                    div { class: "flex h-12 items-center gap-2 px-4",
                        img { src: "icon.png", alt: "", width: "20", height: "20", class: "size-5 rounded" }
                        span { class: "font-semibold text-zinc-950 dark:text-zinc-50", "x86Sim" }
                        div { class: "grow" }
                        if nav() {
                            button { class: "btn ghost icon-sm lg:hidden", r#type: "button", "aria-label": "Close pages",
                                onmounted: move |e| close_btn.set(Some(e.data())),
                                onclick: move |_| close_nav(true),
                                Icon { name: "x" }
                            }
                        }
                    }
                    nav { "aria-label": "Pages", class: "flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto px-2 pb-2",
                        for (target, label, icon) in pages()[..4].iter().cloned() {
                            NavLink { key: "{label}", target, label, icon, onpick: move |_| close_nav(false) }
                        }
                        div { class: "grow" }
                        // links to the hub or a device: the one place for them besides a device's own panel
                        button { class: "flex h-8 cursor-pointer items-center gap-2.5 rounded-md px-2.5 text-left text-sm hover:bg-zinc-200/60 hover:text-zinc-950 dark:hover:bg-zinc-800/60 dark:hover:text-zinc-50",
                            r#type: "button", "aria-haspopup": "dialog", "data-share": "1",
                            onclick: move |_| { close_nav(false); let mut s = h.share; s.set(Some(if let Route::Phone { id } = current() { Some(id) } else { None })); },
                            Icon { name: "share-2", class: "size-4" }
                            span { class: "flex-1", "Share" }
                        }
                        for (target, label, icon) in pages()[4..].iter().cloned() {
                            NavLink { key: "{label}", target, label, icon, onpick: move |_| close_nav(false) }
                        }
                    }
                    SidebarFoot {}
                }
                if nav() { div { class: "fixed inset-0 z-30 bg-black/30 lg:hidden", "aria-hidden": "true", onclick: move |_| close_nav(true) } }
            }
            div { class: "flex min-w-0 flex-1 flex-col", inert: nav().then_some(true),
                // the app bar: only where it carries something. The owner's pages button below lg (the sidebar is a
                // drawer there); a link visitor's name of the app and what the link allows. Page titles and actions
                // are the pages' own (a device's: its header row, PhoneView).
                header { class: if owner { "flex h-12 shrink-0 items-center gap-2 border-b px-3 sm:px-4 lg:hidden" } else { "flex h-12 shrink-0 items-center gap-2 border-b px-3 sm:px-4" },
                    if owner {
                        button { class: "btn ghost icon-sm", r#type: "button", "aria-label": "Pages", "aria-expanded": "{nav()}", "aria-controls": "pages",
                            onmounted: move |e| pages_btn.set(Some(e.data())),
                            onclick: move |_| { nav.set(true); spawn(async move { gloo_timers::future::TimeoutFuture::new(0).await; if let Some(m) = close_btn.peek().clone() { let _ = m.set_focus(true).await; } }); },
                            Icon { name: "menu" }
                        }
                        span { class: "font-semibold", "x86Sim" }
                    } else {
                        span { class: "font-semibold", "x86Sim" }
                        div { class: "flex-1" }
                        span { class: "rounded-md border px-2 py-0.5 text-xs text-zinc-600 dark:text-zinc-400", if me.role == "control" { "Watch and drive" } else { "Watch only" } }
                    }
                }
                main { id: "content", tabindex: "-1", class: "relative min-h-0 flex-1 overflow-y-auto outline-none", "data-scroll": "1",
                    onmounted: move |e| *MAIN.write() = Some(e.data()),
                    onscroll: move |_| *TIP.write() = None,
                    Outlet::<Route> {}
                }
            }
            if owner {
                pages::dialogs::DeviceDialogHost {}
                if let Some(p) = share_open { pages::share::ShareDialog { phone: p } }
            }
        }
    }
}

/// The page area (for the skip link)
static MAIN: GlobalSignal<Option<Rc<MountedData>>> = Signal::global(|| None);

/// Pages in the sidebar: daily ones first, Setup and Settings at the foot
fn pages() -> [(Route, &'static str, &'static str); 6] {
    [
        (Route::Devices {}, "Devices", "layout-grid"),
        (Route::Develop {}, "Develop", "hammer"),
        (Route::Versions {}, "Versions", "download"),
        (Route::Pretranslate {}, "Pre-translate", "zap"),
        (Route::Setup {}, "Setup", "wrench"),
        (Route::Settings {}, "Settings", "settings-2"),
    ]
}

#[component]
fn NavLink(target: Route, label: &'static str, icon: &'static str, onpick: EventHandler<()>) -> Element {
    let h = hub();
    let route = use_route::<Route>();
    let to = target;
    // Devices stays marked on a device's page
    let on = route == to.clone() || (matches!(to, Route::Devices {}) && matches!(route, Route::Phone { .. } | Route::Elsewhere { .. }));
    let count = use_memo(move || h.phones.read().len());
    let building = use_memo(move || h.hub.read().as_ref().is_some_and(|s| s.aot.building));
    let (badge, sr) = match to {
        Route::Devices {} if count() > 0 => (count().to_string(), format!(", {} devices", count())),
        Route::Pretranslate {} if building() => ("•".to_string(), ", running".to_string()),
        _ => (String::new(), String::new()),
    };
    let cls =
        if on { "bg-zinc-200/70 font-medium text-zinc-950 dark:bg-zinc-800 dark:text-zinc-50" } else { "hover:bg-zinc-200/60 hover:text-zinc-950 dark:hover:bg-zinc-800/60 dark:hover:text-zinc-50" };
    rsx! {
        Link { to: to.clone(), class: "flex h-8 items-center gap-2.5 rounded-md px-2.5 text-sm {cls}",
            // Link marks its own route; Devices is also the current page on a device's page
            "aria-current": (on && route != to).then_some("page"),
            onclick: move |_| onpick.call(()),
            Icon { name: icon, class: "size-4" }
            span { class: "flex-1", "{label}" }
            if !badge.is_empty() {
                span { class: "text-xs tabular-nums text-zinc-600 dark:text-zinc-400", "aria-hidden": "true", "{badge}" }
                span { class: "sr-only", "{sr}" }
            }
        }
    }
}

#[component]
fn SidebarFoot() -> Element {
    let h = hub();
    let Some(s) = h.hub.read().clone() else { return rsx! {} };
    let u = s.update.clone();
    let act = move |what: &'static str| {
        spawn(async move {
            match api::post(&format!("/api/hub/update/{what}"), serde_json::json!({})).await {
                Ok(_) => {
                    if what == "restart" {
                        toast("Restarting x86Sim…")
                    }
                }
                Err(e) => toast_err(e),
            }
        });
    };
    let tag = u.release.as_ref().map(|r| r.tag.clone()).unwrap_or_default();
    let pct = (u.progress.unwrap_or(0.0) * 100.0).round();
    let aot_line = if s.aot.building {
        let p = s.aot.progress.clone().unwrap_or_default();
        let (d, t) = (p["chunks_done"].as_f64().unwrap_or(0.0), p["chunks_total"].as_f64().unwrap_or(0.0));
        if t > 0.0 {
            format!("Pre-translating · {}%", (d / t * 100.0).round())
        } else {
            "Pre-translating".into()
        }
    } else {
        String::new()
    };
    rsx! {
        div { class: "flex flex-col gap-2 border-t p-3 text-xs",
            if u.check && u.phase == "available" { button { class: "btn sm", r#type: "button", onclick: move |_| act("download"), Icon { name: "download" } "Update to {tag}" } }
            if u.phase == "downloading" { div { class: "flex flex-col gap-1", span { "Downloading {tag} · {pct}%" } Bar { value: u.progress, label: "Downloading {tag}" } } }
            if u.phase == "ready" {
                Tip { text: if s.running > 0 { "Running devices keep running" } else { "" },
                    button { class: "btn sm w-full", r#type: "button", onclick: move |_| act("restart"), Icon { name: "refresh-cw" } "Restart for {tag}" }
                }
            }
            if !aot_line.is_empty() { span { class: "text-zinc-600 dark:text-zinc-400", "{aot_line}" } }
            span { class: "flex items-center gap-2 text-zinc-600 dark:text-zinc-400",
                Dot { state: if s.running > 0 { "running" } else { "off" } }
                if s.running > 0 { "{s.running} running · {fmt::mem(s.memory_mb)}" } else { "Nothing running" }
            }
        }
    }
}
