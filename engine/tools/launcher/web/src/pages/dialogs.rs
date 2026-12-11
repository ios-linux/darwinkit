//! The dialogs that change the device list (owner only; share/hub/mod.rs): add, rename, remove, clone, erase. One host
//! shows whichever `Hub::dialog` asks for, so a row's menu or the device page can open them. Each request is a Dioxus
//! action (use_action): busy while it runs, its error in the dialog (an alert), the dialog closed when it is done.
//! Text fields are forms (Enter submits); what can't be undone is an alert dialog.
use crate::api::{self, Phone};
use crate::ui::*;
use crate::{go, hub, Route};
use dioxus::prelude::*;
use serde_json::{json, Value};

#[derive(Clone, PartialEq)]
pub struct DialogReq {
    pub kind: &'static str,
    pub phone: Option<Phone>,
}

pub fn open(kind: &'static str, phone: Option<Phone>) {
    let mut d = hub().dialog;
    d.set(Some(DialogReq { kind, phone }));
}

#[component]
pub fn DeviceDialogHost() -> Element {
    let h = hub();
    let req = h.dialog.read().clone();
    let Some(r) = req else { return rsx! {} };
    let mut d = h.dialog;
    let close = EventHandler::new(move |_: ()| d.set(None));
    match (r.kind, r.phone) {
        ("add", _) => rsx! { AddDevice { onclose: close } },
        ("rename", Some(p)) => rsx! { Rename { phone: p, onclose: close } },
        ("remove", Some(p)) => rsx! { Remove { phone: p, onclose: close } },
        ("clone", Some(p)) => rsx! { CloneDevice { phone: p, onclose: close } },
        ("erase", Some(p)) => rsx! { Erase { phone: p, onclose: close } },
        _ => rsx! {},
    }
}

/// A dialog's request: POST `path` with `body`; `done` gets the answer (the dialog closes there)
fn use_request(mut done: impl FnMut(Value) + 'static) -> (Action<(String, Value), Value>, bool, String) {
    let req = use_action(|path: String, body: Value| async move { api::post(&path, body).await });
    let mut handled = use_signal(|| false);
    use_effect(move || match req.value() {
        Some(Ok(v)) => {
            if !*handled.peek() {
                handled.set(true);
                done(v.read().clone());
            }
        }
        _ => {
            if *handled.peek() {
                handled.set(false);
            }
        }
    });
    let err = match req.value() {
        Some(Err(e)) => e.to_string(),
        _ => String::new(),
    };
    (req, req.pending(), err)
}

#[component]
fn AddDevice(onclose: EventHandler<()>) -> Element {
    let h = hub();
    let models = crate::poll::use_poll::<Vec<Value>>(|| Some("/api/hub/models".into()), 3000);
    let mut model = use_signal(String::new);
    let rt = use_signal(String::new);
    let mut name = use_signal(String::new);
    let (mut req, busy, err) = use_request(move |r| {
        toast(format!("{} added", r["name"].as_str().unwrap_or("Device")));
        h.reload();
        onclose.call(());
        go(Route::phone(r["id"].as_str().unwrap_or("")));
    });
    let list = models.get().unwrap_or_default();
    let m = list.iter().find(|x| x["name"] == model()).or(list.first()).cloned();
    // the newest installed version that takes the model (one made for it first: the iPhone Duo's own build)
    let fits: Vec<Value> = m.as_ref().map(|m| m["runtimes"].as_array().cloned().unwrap_or_default().into_iter().filter(|r| r["present"] == true && r["fits"] == true).collect()).unwrap_or_default();
    let pick = if fits.iter().any(|r| r["root"] == rt()) { rt() } else { fits.iter().find(|r| r["preferred"] == true).or(fits.last()).and_then(|r| r["root"].as_str()).unwrap_or("").to_string() };
    let can = m.is_some() && !pick.is_empty() && !busy;
    let pname = m.as_ref().and_then(|m| m["platform_name"].as_str()).unwrap_or("iOS").to_string();
    let order = ["ios", "tvos", "watchos", "xros"];
    let mut items: Vec<PickItem> = list.iter().map(|x| PickItem { value: x["name"].as_str().unwrap_or("").into(), label: x["name"].as_str().unwrap_or("").into(), group: x["platform_name"].as_str().unwrap_or("").into(), ..Default::default() }).collect();
    items.sort_by_key(|i| order.iter().position(|p| list.iter().find(|x| x["name"] == i.value.as_str()).is_some_and(|x| x["platform"] == *p)).unwrap_or(9));
    let (m_c, pick_c) = (m.clone(), pick.clone());
    let create = move |_| {
        let Some(m) = m_c.clone() else { return };
        if pick_c.is_empty() {
            return;
        }
        req.call("/api/hub/devices".into(), json!({"model": m["name"], "runtime": pick_c, "name": name()}));
    };
    let mm = m.clone();
    rsx! {
        Modal { title: "Add a device", onclose, busy, onsubmit: create,
            footer: rsx! {
                if busy { Busy { text: "Setting it up…" } }
                button { class: "btn ghost", r#type: "button", disabled: busy, onclick: move |_| onclose.call(()), "Cancel" }
                Tip { text: if can { "First start takes a few minutes" } else { "Pick an installed version first" },
                    button { class: "btn", r#type: "submit", "aria-disabled": "{!can}", Icon { name: "plus" } "Add device" }
                }
            },
            if models.get().is_none() { Busy { text: "Reading…" } } else {
                div { class: "grid gap-4 pb-2",
                    div { class: "grid gap-1.5",
                        label { r#for: "add-model", class: "text-sm font-medium", "Model" }
                        Pick { id: "add-model", autofocus: true, items, value: mm.as_ref().and_then(|m| m["name"].as_str()).unwrap_or("").to_string(), onchange: move |v| model.set(v), class: "w-full" }
                    }
                    div { class: "grid gap-1.5",
                        label { r#for: "add-version", class: "text-sm font-medium", "{pname} version" }
                        {version_field(mm.clone(), pick.clone(), rt, models)}
                    }
                    div { class: "grid gap-1.5",
                        label { r#for: "add-name", class: "text-sm font-medium", "Name" }
                        input { id: "add-name", class: "input", placeholder: "Optional", maxlength: "60", autocomplete: "off", spellcheck: "false", value: "{name}", oninput: move |e| name.set(e.value()) }
                    }
                    if !err.is_empty() { ErrorLine { text: err.clone() } }
                }
            }
        }
    }
}

fn version_field(m: Option<Value>, pick: String, mut rt: Signal<String>, models: crate::poll::Poll<Vec<Value>>) -> Element {
    let Some(m) = m else { return rsx! {} };
    let rts = m["runtimes"].as_array().cloned().unwrap_or_default();
    if rts.iter().any(|r| r["present"] == true && r["fits"] == true) {
        let items: Vec<PickItem> = rts.iter().map(|r| {
            let l = r["label"].as_str().unwrap_or("");
            PickItem { value: r["root"].as_str().unwrap_or("").into(), label: if r["present"] == true { l.into() } else { format!("{l} · not downloaded") }, disabled: !(r["present"] == true && r["fits"] == true), ..Default::default() }
        }).collect();
        return rsx! { Pick { id: "add-version", items, value: pick, onchange: move |v| rt.set(v), class: "w-full" } };
    }
    let d = &m["download"];
    if d.is_null() {
        return rsx! {
            div { id: "add-version", class: "flex items-center gap-3",
                span { class: "text-sm text-zinc-600 dark:text-zinc-400", "Not downloaded" }
                button { class: "btn outline sm", r#type: "button", onclick: move |_| { let mut h = hub().dialog; h.set(None); go(Route::Versions {}); }, Icon { name: "download" } "Versions" }
            }
        };
    }
    let (build, label) = (d["build"].as_str().unwrap_or("").to_string(), d["label"].as_str().unwrap_or("").to_string());
    if let Some(f) = d["fetch"].as_object() {
        let phase = f.get("phase").and_then(|v| v.as_str()).unwrap_or("");
        let pct = f.get("pct").and_then(|v| v.as_f64());
        let line = match (phase, pct) { ("downloading", Some(p)) => format!("Downloading · {}%", p.round()), ("decrypting", _) => "Decrypting…".into(), ("unpacking", _) => "Unpacking…".into(), _ => "Downloading…".into() };
        return rsx! { div { id: "add-version", class: "flex w-full flex-col gap-1 text-xs text-zinc-600 dark:text-zinc-400", span { "{label} · {line}" } Bar { value: pct.map(|p| p / 100.0), label: "Downloading {label}" } } };
    }
    rsx! {
        div { id: "add-version", class: "flex items-center gap-3",
            span { class: "text-sm text-zinc-600 dark:text-zinc-400", "Not downloaded" }
            button { class: "btn outline sm", r#type: "button", onclick: move |_| { let (b, l) = (build.clone(), label.clone()); spawn(async move { if let Err(e) = api::post("/api/hub/runtimes/fetch", json!({"build": b, "label": l})).await { toast_err(e) } models.reload(); }); },
                Icon { name: "download" } "Download {label}"
            }
        }
    }
}

#[component]
fn Rename(phone: Phone, onclose: EventHandler<()>) -> Element {
    let h = hub();
    let mut name = use_signal(|| phone.name.clone());
    let (mut req, busy, err) = use_request(move |_| {
        toast(format!("Renamed to {}", name.peek().trim()));
        h.reload();
        onclose.call(());
    });
    let id = phone.id.clone();
    let cur = phone.name.clone();
    let ok = !name().trim().is_empty() && name().trim() != cur && !busy;
    rsx! {
        Modal { title: "Rename {phone.name}", onclose, busy,
            onsubmit: move |_| if ok { req.call(api::phone_path(&id, "rename"), json!({"name": name()})); },
            footer: rsx! {
                button { class: "btn ghost", r#type: "button", disabled: busy, onclick: move |_| onclose.call(()), "Cancel" }
                button { class: "btn", r#type: "submit", disabled: !ok, "Rename" }
            },
            div { class: "grid gap-1.5 pb-2",
                label { r#for: "ren-name", class: "text-sm font-medium", "Name" }
                input { id: "ren-name", class: "input", autofocus: true, maxlength: "60", autocomplete: "off", spellcheck: "false", required: true, value: "{name}", oninput: move |e| name.set(e.value()),
                    "aria-invalid": "{!err.is_empty()}", "aria-describedby": (!err.is_empty()).then_some("ren-err") }
                if !err.is_empty() { ErrorLine { id: "ren-err", text: err.clone() } }
            }
        }
    }
}

#[component]
fn Remove(phone: Phone, onclose: EventHandler<()>) -> Element {
    let h = hub();
    let id = phone.id.clone();
    let plan = use_resource({ let id = id.clone(); move || { let id = id.clone(); async move { api::get_json(&api::phone_path(&id, "remove")).await } } });
    let (mut req, busy, err) = use_request(move |r| {
        toast(r["message"].as_str().unwrap_or("Removed").to_string());
        h.reload();
        onclose.call(());
        if matches!(crate::current(), Route::Phone { .. }) {
            go(Route::Devices {});
        }
    });
    let p = plan.read().clone();
    let (detail, tip, block) = match &p {
        Some(Ok(v)) => {
            let b = v["bytes"].as_f64().unwrap_or(0.0);
            let paths: Vec<String> = v["paths"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str().map(String::from)).collect();
            let block = if v["default"] == true { "The main device stays" } else if v["running"] == true { "Stop it first" } else { "" };
            (format!("Apps, data and settings · {}", if b < 1e6 { "under 1 MB".into() } else { crate::fmt::gb(b) }), paths.join("\n"), block)
        }
        Some(Err(e)) => (e.message.clone(), String::new(), "x"),
        None => (String::new(), String::new(), "x"),
    };
    rsx! {
        Modal { title: "Remove {phone.name}?", onclose, busy, alert: true,
            footer: rsx! {
                button { class: "btn ghost", r#type: "button", autofocus: true, disabled: busy, onclick: move |_| onclose.call(()), "Cancel" }
                Tip { text: if block == "x" { "" } else { block },
                    button { class: "btn danger", r#type: "button", disabled: !block.is_empty() || busy, onclick: move |_| { req.call(api::phone_path(&id, "remove"), json!({})); }, Icon { name: "trash" } "Remove" }
                }
            },
            div { class: "flex flex-col gap-2 pb-2 text-sm text-zinc-600 dark:text-zinc-400",
                if p.is_none() { Busy { text: "Measuring…" } } else { Tip { text: tip, "{detail}" } }
                if busy { Busy { text: "Removing…" } }
                if !err.is_empty() { ErrorLine { text: err.clone() } }
            }
        }
    }
}

#[component]
fn CloneDevice(phone: Phone, onclose: EventHandler<()>) -> Element {
    let h = hub();
    let mut name = use_signal(|| format!("{} copy", phone.name));
    let (mut req, busy, err) = use_request(move |r| {
        toast(r["message"].as_str().unwrap_or("Cloned").to_string());
        h.reload();
        onclose.call(());
    });
    let id = phone.id.clone();
    let ok = !name().trim().is_empty() && !busy;
    rsx! {
        Modal { title: "Clone {phone.name}", onclose, busy,
            onsubmit: move |_| if ok { req.call(api::phone_path(&id, "clone"), json!({"name": name()})); },
            footer: rsx! {
                if busy { Busy { text: "Cloning…" } }
                button { class: "btn ghost", r#type: "button", disabled: busy, onclick: move |_| onclose.call(()), "Cancel" }
                button { class: "btn", r#type: "submit", disabled: !ok, Icon { name: "copy" } "Clone" }
            },
            div { class: "grid gap-1.5 pb-2",
                label { r#for: "clone-name", class: "text-sm font-medium", "Name of the copy" }
                input { id: "clone-name", class: "input", autofocus: true, maxlength: "60", autocomplete: "off", spellcheck: "false", required: true, value: "{name}", oninput: move |e| name.set(e.value()) }
                if !err.is_empty() { ErrorLine { text: err.clone() } }
            }
        }
    }
}

#[component]
fn Erase(phone: Phone, onclose: EventHandler<()>) -> Element {
    let (mut req, busy, err) = use_request(move |r| {
        toast(r["message"].as_str().unwrap_or("Erased").to_string());
        onclose.call(());
    });
    let id = phone.id.clone();
    rsx! {
        Modal { title: "Erase all content and settings of {phone.name}?", onclose, busy, alert: true,
            footer: rsx! {
                if busy { Busy { text: "Erasing…" } }
                button { class: "btn ghost", r#type: "button", autofocus: true, disabled: busy, onclick: move |_| onclose.call(()), "Cancel" }
                button { class: "btn danger", r#type: "button", disabled: busy, onclick: move |_| { req.call(api::phone_path(&id, "erase"), json!({})); }, Icon { name: "eraser" } "Erase" }
            },
            if !err.is_empty() { div { class: "pb-2", ErrorLine { text: err.clone() } } }
        }
    }
}
