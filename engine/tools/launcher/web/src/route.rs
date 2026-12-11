//! The hub's routes (dioxus-router) on the address's fragment, as links in the wild have them: `#/`, `#/settings`,
//! `#/phone/<id>`. HubHistory is dioxus-web's HashHistory that keeps the query (`?nodesync`, `?flat=1`; the token is
//! taken out before launch, api::token()), and CspDocument is dioxus-web's document with a title the page's CSP allows
//! (dioxus-web sets it through eval, which the CSP refuses): `document::Title` works on every page.
use crate::pages;
use crate::phone;
use dioxus::document::{Document, Eval, LinkProps, MetaProps};
use dioxus::prelude::*;
use std::sync::Arc;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};

#[derive(Routable, Clone, PartialEq, Debug)]
#[rustfmt::skip]
pub enum Route {
    #[layout(crate::Shell)]
        #[route("/")]
        Devices {},
        #[route("/versions")]
        Versions {},
        #[route("/aot")]
        Pretranslate {},
        #[route("/settings")]
        Settings {},
        #[route("/setup")]
        Setup {},
        #[route("/develop")]
        Develop {},
        #[route("/phone/:id")]
        Phone { id: String },
        #[route("/oauth/:id")]
        OAuth { id: String },
        #[route("/:..rest")]
        Elsewhere { rest: Vec<String> },
}

impl Route {
    /// The page's name: the sidebar's, the window title's
    pub fn title(&self) -> String {
        match self {
            Route::Devices {} | Route::Elsewhere { .. } => "Devices".into(),
            Route::Versions {} => "Versions".into(),
            Route::Pretranslate {} => "Pre-translate".into(),
            Route::Settings {} => "Settings".into(),
            Route::Setup {} => "Setup".into(),
            Route::Develop {} => "Develop".into(),
            Route::OAuth { .. } => "Connect an agent".into(),
            Route::Phone { id } => crate::hub().phone(id).map(|p| p.name).unwrap_or_else(|| id.clone()),
        }
    }
    pub fn phone(id: &str) -> Route {
        Route::Phone { id: id.to_string() }
    }
}

/// Goes to a page (in event handlers and tasks too)
pub fn go(r: Route) {
    navigator().push(r);
}

/// A page only the server's owner sees (a link visitor gets Devices)
fn owner_page(title: &str, page: Element) -> Element {
    if !crate::hub().owner() {
        return rsx! { DevicesPage {} };
    }
    rsx! {
        document::Title { "{title} · x86Sim" }
        {page}
    }
}

#[component]
fn DevicesPage() -> Element {
    rsx! {
        document::Title { "Devices · x86Sim" }
        pages::devices::Devices {}
    }
}

#[component]
fn Devices() -> Element {
    rsx! { DevicesPage {} }
}
#[component]
fn Elsewhere(rest: Vec<String>) -> Element {
    let _ = rest;
    rsx! { DevicesPage {} }
}
/// An MCP client's sign-in waiting for the owner (core share/mcphttp/oauth.rs); anyone else signs in as the owner first
#[component]
fn OAuth(id: String) -> Element {
    if !crate::hub().owner() {
        return rsx! {
            document::Title { "Connect an agent · x86Sim" }
            main { class: "grid place-items-center p-8 text-center",
                div { h1 { class: "text-base font-semibold", "Owner sign-in" } pages::oauth::SignIn {} }
            }
        };
    }
    rsx! { pages::oauth::Consent { id } }
}
#[component]
fn Versions() -> Element {
    owner_page("Versions", rsx! { pages::versions::Versions {} })
}
#[component]
fn Pretranslate() -> Element {
    owner_page("Pre-translate", rsx! { pages::aot::Pretranslate {} })
}
#[component]
fn Settings() -> Element {
    owner_page("Settings", rsx! { pages::settings::Settings {} })
}
#[component]
fn Setup() -> Element {
    owner_page("Setup", rsx! { pages::setup::Setup {} })
}
#[component]
fn Develop() -> Element {
    owner_page("Develop", rsx! { pages::develop::Develop {} })
}
#[component]
fn Phone(id: String) -> Element {
    let name = crate::hub().phone(&id).map(|p| p.name).unwrap_or_else(|| id.clone());
    rsx! {
        // a one-item list: its key makes another device a new page (dioxus compares keys only in lists)
        for k in [id.clone()] { phone::PhoneView { key: "{k}", id: k.clone() } }
        document::Title { "{name} · x86Sim" }
    }
}

// ---- the address

/// dioxus-web's HashHistory, keeping the address's query (HashHistory writes `pathname#route` and drops it)
pub struct HubHistory {
    window: web_sys::Window,
    history: web_sys::History,
    /// the address without its fragment: `/` or `/?nodesync`
    base: String,
}

impl HubHistory {
    pub fn new() -> HubHistory {
        let window = web_sys::window().expect("window");
        let history = window.history().expect("history");
        let loc = window.location();
        let base = format!("{}{}", loc.pathname().unwrap_or_else(|_| "/".into()), loc.search().unwrap_or_default());
        HubHistory { window, history, base }
    }
    fn url(&self, route: &str) -> String {
        format!("{}#{route}", self.base)
    }
}

impl dioxus::history::History for HubHistory {
    fn current_route(&self) -> String {
        let h = self.window.location().hash().unwrap_or_default();
        let h = h.trim_start_matches('#');
        if h.is_empty() {
            "/".into()
        } else if h.starts_with('/') {
            h.into()
        } else {
            format!("/{h}")
        }
    }
    fn current_prefix(&self) -> Option<String> {
        Some(format!("{}#", self.base))
    }
    fn go_back(&self) {
        let _ = self.history.back();
    }
    fn go_forward(&self) {
        let _ = self.history.forward();
    }
    fn push(&self, route: String) {
        if route != self.current_route() {
            let _ = self.history.push_state_with_url(&JsValue::NULL, "", Some(&self.url(&route)));
        }
    }
    fn replace(&self, route: String) {
        let _ = self.history.replace_state_with_url(&JsValue::NULL, "", Some(&self.url(&route)));
    }
    fn external(&self, url: String) -> bool {
        self.window.location().set_href(&url).is_ok()
    }
    /// Back, forward and a plain `<a href="#/…">` (hashchange): the router reads the address again
    fn updater(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        for ev in ["popstate", "hashchange"] {
            let cb = callback.clone();
            let f = Closure::<dyn Fn(web_sys::Event)>::new(move |_| cb());
            let _ = self.window.add_event_listener_with_callback(ev, f.as_ref().unchecked_ref());
            // the router keeps its updater for the page's lifetime
            f.forget();
        }
    }
}

// ---- the document's head

/// dioxus-web's document with `set_title` through the DOM (the CSP refuses eval)
pub struct CspDocument;

impl Document for CspDocument {
    fn eval(&self, js: String) -> Eval {
        dioxus::web::WebDocument.eval(js)
    }
    fn set_title(&self, title: String) {
        if let Some(d) = web_sys::window().and_then(|w| w.document()) {
            d.set_title(&title);
        }
    }
    fn create_meta(&self, props: MetaProps) {
        dioxus::web::WebDocument.create_meta(props)
    }
    fn create_link(&self, props: LinkProps) {
        dioxus::web::WebDocument.create_link(props)
    }
}
