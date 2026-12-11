//! Versions: the iOS / tvOS / watchOS / visionOS runtimes on this computer (download, resume, discard, delete,
//! pre-translate) and what Apple offers (its catalogue, betas on request), with each download's progress.
use crate::api::{self, Fetch};
use crate::fmt;
use crate::go;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn fetch_of(v: &Value) -> Option<Fetch> {
    if v.is_null() { None } else { serde_json::from_value(v.clone()).ok() }
}

/// A download's progress under its row: bar, amount, speed, time left, Cancel
#[component]
pub fn FetchProgress(f: Fetch, #[props(into)] title: String, oncancel: EventHandler<()>) -> Element {
    let line = match (f.phase.as_str(), f.total_bytes) {
        ("downloading", Some(t)) if t > 0 => {
            let mut l = format!("{} of {}", fmt::gb(f.done_bytes.unwrap_or(0) as f64), fmt::gb(t as f64));
            if let Some(s) = f.speed.filter(|s| *s > 0) {
                l += &format!(" · {} MB/s", (s as f64 / 1e6).round());
            }
            if let Some(e) = f.eta_ms {
                l += &format!(" · about {} left", fmt::secs(e as f64 / 1000.0));
            }
            l
        }
        ("downloading", _) => "Downloading…".into(),
        ("decrypting", _) => "Downloaded · decrypting…".into(),
        ("unpacking", _) => "Unpacking…".into(),
        _ => "Asking Apple…".into(),
    };
    let frac = if f.phase == "downloading" { f.pct.map(|p| p / 100.0) } else { None };
    rsx! {
        div { class: "flex flex-col gap-1.5",
            div { class: "flex items-center gap-2 text-xs text-zinc-600 dark:text-zinc-400",
                span { class: "flex-1 tabular-nums", "{line}" }
                Tip { text: "Stop the download; what's downloaded is kept", button { class: "btn outline xs", r#type: "button", "aria-label": "Cancel the {title} download", onclick: move |_| oncancel.call(()), Icon { name: "x" } "Cancel" } }
            }
            Bar { value: frac, label: "Downloading {title}" }
        }
    }
}

pub async fn fetch_build(build: String, label: String) {
    if let Err(e) = api::post("/api/hub/runtimes/fetch", json!({"build": build, "label": label})).await {
        toast_err(e);
    }
}
pub async fn cancel_fetch(build: String) {
    match api::post("/api/hub/runtimes/cancel", json!({"build": build})).await {
        Ok(_) => toast("Download stopped"),
        Err(e) => toast_err(e),
    }
}

#[component]
pub fn Versions() -> Element {
    let mut betas = use_signal(|| false);
    let data = use_poll::<Value>(move || Some(format!("/api/hub/runtimes{}", if betas() { "?betas=1" } else { "" })), 1500);
    let mut del = use_signal(|| None::<Value>);
    let mut discard = use_signal(|| None::<Value>);
    let v = data.get();
    let checking = v.as_ref().is_some_and(|v| v["checking"] == true);
    let check = move |_| { spawn(async move {
        if let Err(e) = api::post("/api/hub/runtimes/check", json!({})).await { toast_err(e) }
        data.reload();
    }); };
    let installed = v.as_ref().and_then(|v| v["installed"].as_array().cloned()).unwrap_or_default();
    let cat = v.as_ref().map(|v| v["catalogue"].clone()).unwrap_or(Value::Null);
    let notes: Vec<String> = cat["notes"].as_array().cloned().unwrap_or_default().iter().filter_map(|n| n.as_str().map(String::from)).collect();
    rsx! {
        Page {
            PageHeader { title: "Versions",
                Tip { text: "Ask Apple for its current list", side: "bottom",
                    button { class: "btn outline", r#type: "button", disabled: v.is_none() || checking, onclick: check, Icon { name: "refresh-cw" } if checking { "Checking…" } else { "Check for updates" } }
                }
            }
            Section { title: "On this computer", list: true,
                if v.is_none() { li { class: "p-4", Busy { text: "Reading…" } } } else if installed.is_empty() { li { Empty { text: "No version yet" } } }
                for r in installed {
                    {
                        let present = r["present"] == true;
                        let fetch = fetch_of(&r["fetch"]);
                        let partial = r["partial"].as_f64();
                        let mut parts = vec![];
                        if let Some(s) = r["scope"].as_str().filter(|s| !s.is_empty()) { parts.push(s.to_string()); }
                        parts.push(format!("Build {}", r["build"].as_str().unwrap_or("")));
                        parts.push(fmt::plural(r["devices"].as_u64().unwrap_or(0) as usize, "device"));
                        if let Some(t) = r["translated"].as_f64() { parts.push(format!("{:.1} GB translated", t / 1e9)); }
                        let detail = parts.join(" · ");
                        let (b1, b2, b3) = (r["build"].as_str().unwrap_or("").to_string(), r["build"].as_str().unwrap_or("").to_string(), r["title"].as_str().unwrap_or("").to_string());
                        let root = r["root"].as_str().unwrap_or("").to_string();
                        let (r1, r2) = (r.clone(), r.clone());
                        let total = r["total_gb"].as_f64();
                        rsx! {
                            Row { key: "{r[\"dir\"].as_str().unwrap_or(\"\")}", item: true, title: r["title"].as_str().unwrap_or("").to_string(), detail,
                                trailing: rsx! {
                                    if fetch.is_none() && !present { Badge { tone: "warning", if partial.is_some() { "Stopped" } else { "Files missing" } } }
                                    if present {
                                        Tip { text: "Get this version's apps ready ahead of time",
                                            button { class: "btn outline sm", r#type: "button", "aria-label": "Pre-translate {b3}", onclick: move |_| { let root = root.clone(); spawn(async move { match api::post("/api/hub/aot/select", json!({"root": root})).await { Ok(_) => go(crate::Route::Pretranslate {}), Err(e) => toast_err(e) } }); }, Icon { name: "zap" } "Pre-translate" }
                                        }
                                        Tip { text: "Delete this version (asks first)", button { class: "btn outline sm", r#type: "button", "aria-label": "Delete {b3}", "aria-haspopup": "dialog", onclick: move |_| del.set(Some(r1.clone())), Icon { name: "trash" } "Delete" } }
                                    } else if fetch.is_none() {
                                        button { class: "btn sm", r#type: "button", "aria-label": if partial.is_some() { format!("Resume {b3}") } else { format!("Download {b3}") }, onclick: move |_| { let (b, t) = (b1.clone(), b3.clone()); spawn(async move { fetch_build(b, t).await; data.reload(); }); }, Icon { name: "download" } if partial.is_some() { "Resume" } else { "Download" } }
                                        if partial.is_some() { Tip { text: "Delete what was downloaded", button { class: "btn outline sm", r#type: "button", "aria-label": "Discard the {b3} download", "aria-haspopup": "dialog", onclick: move |_| discard.set(Some(r2.clone())), "Discard" } } }
                                    }
                                },
                                below: (if let Some(f) = fetch { rsx! { FetchProgress { f, title: r["title"].as_str().unwrap_or("").to_string(), oncancel: move |_| { let b = b2.clone(); spawn(async move { cancel_fetch(b).await; data.reload(); }); } } } }
                                    else if let (Some(p), false) = (partial, present) { rsx! { span { class: "text-xs tabular-nums text-zinc-600 dark:text-zinc-400", if let Some(t) = total { "{p / 1e9:.1} of {t:.1} GB" } else { "{fmt::gb(p)}" } } } }
                                    else { rsx! {} })
                            }
                        }
                    }
                }
            }
            Section { title: "Available from Apple", list: true,
                actions: rsx! {
                    Tip { text: notes.join("\n\n"), span { class: "flex items-center gap-2 text-xs text-zinc-600 dark:text-zinc-400", label { r#for: "ver-betas", "Show betas" } Switch { id: "ver-betas", checked: betas(), onchange: move |b| betas.set(b) } } }
                },
                if v.is_none() || cat.is_null() { li { class: "p-4", Busy { text: "Asking Apple…" } } }
                else if cat["empty"] == true { li { class: "flex items-center gap-2 p-4 text-sm text-zinc-600 dark:text-zinc-400", Icon { name: "wifi-off", class: "size-4" } "Couldn't reach Apple" } }
                else if cat["items"].as_array().is_none_or(|a| a.is_empty()) { li { class: "flex items-center gap-2 p-4 text-sm text-zinc-600 dark:text-zinc-400", Icon { name: "circle-check", class: "size-4 text-green-600 dark:text-green-500" } "Nothing new" } }
                for c in cat["items"].as_array().cloned().unwrap_or_default() {
                    {
                        let need = c["need"].as_u64().unwrap_or(0) as usize;
                        let mut parts = vec![];
                        if let Some(s) = c["scope"].as_str().filter(|s| !s.is_empty()) { parts.push(s.to_string()); }
                        parts.push(format!("Build {} · {:.1} GB download", c["build"].as_str().unwrap_or(""), c["gb"].as_f64().unwrap_or(0.0)));
                        if need > 0 { parts.push(format!("{} need{} it", fmt::plural(need, "device"), if need == 1 { "s" } else { "" })); }
                        let fetch = fetch_of(&c["fetch"]);
                        let (b1, b2, t) = (c["build"].as_str().unwrap_or("").to_string(), c["build"].as_str().unwrap_or("").to_string(), c["title"].as_str().unwrap_or("").to_string());
                        let cls = if need > 0 { "btn sm" } else { "btn outline sm" };
                        let t2 = t.clone();
                        rsx! {
                            Row { key: "{b1}", item: true, icon: "cloud-download", title: t.clone(), detail: parts.join(" · "),
                                trailing: (if fetch.is_none() { rsx! { button { class: cls, r#type: "button", "aria-label": "Download {t}", onclick: move |_| { let (b, t) = (b1.clone(), t.clone()); spawn(async move { fetch_build(b, t).await; data.reload(); }); }, Icon { name: "download" } "Download" } } } else { rsx! {} }),
                                below: (if let Some(f) = fetch { rsx! { FetchProgress { f, title: t2.clone(), oncancel: move |_| { let b = b2.clone(); spawn(async move { cancel_fetch(b).await; data.reload(); }); } } } } else { rsx! {} })
                            }
                        }
                    }
                }
                if !betas() && cat["hidden_betas"].as_u64().unwrap_or(0) > 0 { li { class: "px-4 py-2.5 text-xs text-zinc-600 dark:text-zinc-400", "{fmt::plural(cat[\"hidden_betas\"].as_u64().unwrap_or(0) as usize, \"beta\")} hidden" } }
            }
            if let Some(r) = del() { DeleteVersion { r, onclose: move |_| { del.set(None); data.reload(); } } }
            if let Some(r) = discard() {
                Modal { title: format!("Discard the {} downloaded so far?", fmt::gb(r["partial"].as_f64().unwrap_or(0.0))), onclose: move |_| discard.set(None), alert: true,
                    footer: rsx! {
                        button { class: "btn ghost", r#type: "button", autofocus: true, onclick: move |_| discard.set(None), "Keep" }
                        button { class: "btn danger", r#type: "button", onclick: move |_| { let r = r.clone(); spawn(async move {
                            match api::post("/api/hub/runtimes/discard", json!({"build": r["build"]})).await { Ok(_) => toast(format!("Discarded the stopped {} download", r["title"].as_str().unwrap_or(""))), Err(e) => toast_err(e) }
                            discard.set(None); data.reload();
                        }); }, "Discard" }
                    },
                }
            }
        }
    }
}

#[component]
fn DeleteVersion(r: Value, onclose: EventHandler<()>) -> Element {
    let build = r["build"].as_str().unwrap_or("").to_string();
    let mut plan = use_signal(|| None::<Value>);
    let mut busy = use_signal(|| false);
    // measured once (a runtime is tens of GB to walk); again while something it waits for (a running device) goes away
    let b0 = build.clone();
    use_future(move || {
        let b = b0.clone();
        async move {
            loop {
                if plan.peek().as_ref().is_none_or(|p| !p["blocker"].is_null()) {
                    match api::get_json(&format!("/api/hub/runtimes/plan?build={}", api::enc(&b))).await {
                        Ok(p) => plan.set(Some(p)),
                        Err(e) => { toast_err(e); return; }
                    }
                }
                gloo_timers::future::TimeoutFuture::new(4000).await;
            }
        }
    });
    let p = plan();
    let blocker = p.as_ref().and_then(|p| p["blocker"].as_str().map(String::from));
    let devices: Vec<String> = p.as_ref().and_then(|p| p["devices"].as_array().cloned()).unwrap_or_default().iter().filter_map(|d| d["name"].as_str().map(String::from)).collect();
    let running = p.as_ref().and_then(|p| p["devices"].as_array().cloned()).unwrap_or_default().iter().filter(|d| d["state"] != "off").count();
    let (rb, cb) = (p.as_ref().and_then(|p| p["runtime_bytes"].as_f64()).unwrap_or(0.0), p.as_ref().and_then(|p| p["caches_bytes"].as_f64()).unwrap_or(0.0));
    let blocked = p.is_none() || blocker.is_some() || busy();
    let mut go2 = move |all: bool| {
        let b = build.clone();
        busy.set(true);
        spawn(async move {
            match api::post("/api/hub/runtimes/delete", json!({"build": b, "all": all})).await {
                Ok(x) => { toast(x["message"].as_str().unwrap_or("Deleted").to_string()); onclose.call(()); }
                Err(e) => { toast_err(e); busy.set(false); }
            }
        });
    };
    let mut g2 = go2.clone();
    let b3 = r["build"].as_str().unwrap_or("").to_string();
    rsx! {
        Modal { title: format!("Delete {}?", r["title"].as_str().unwrap_or("")), onclose, busy: busy(), wide: true, alert: true,
            footer: rsx! {
                if busy() { Busy { text: "Deleting…" } }
                button { class: "btn ghost", r#type: "button", autofocus: true, disabled: busy(), onclick: move |_| onclose.call(()), "Cancel" }
                Tip { text: "Pre-translated code stays, so a new download starts fast", button { class: "btn danger-outline", r#type: "button", disabled: blocked, onclick: move |_| go2(false), if p.is_some() { "Version only · {fmt::gb(rb)}" } else { "Version only" } } }
                Tip { text: "Also its pre-translated code and caches; data other versions use stays", button { class: "btn danger", r#type: "button", disabled: blocked, onclick: move |_| g2(true), if p.is_some() { "Everything · {fmt::gb(rb + cb)}" } else { "Everything" } } }
            },
            div { class: "flex flex-col gap-2 pb-2 text-sm",
                if p.is_none() { Busy { text: "Measuring…" } }
                if !devices.is_empty() { Tip { text: "They can't start until it is downloaded again", span { class: "text-zinc-600 dark:text-zinc-400", "Used by {devices.join(\", \")}" } } }
                if let Some(b) = blocker {
                    div { class: "flex items-center gap-2 text-xs text-amber-800 dark:text-amber-400", role: "status",
                        span { class: "flex-1", "{b}" }
                        if running > 0 {
                            button { class: "btn outline xs", r#type: "button", onclick: move |_| { let b = b3.clone(); spawn(async move { match api::post("/api/hub/runtimes/stop-devices", json!({"build": b})).await { Ok(_) => toast("Stopping"), Err(e) => toast_err(e) } }); }, if running > 1 { "Stop them" } else { "Stop it" } }
                        }
                    }
                }
            }
        }
    }
}
