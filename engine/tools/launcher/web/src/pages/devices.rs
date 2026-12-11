//! Devices: search, device type (with counts) and sort over every device, then the groups: each pool (pools.rs),
//! Standalone (running, in no pool) and Offline (off, in no pool), one row per device with its state, values and
//! actions (Start / Stop, Open, "Get <version>" for a version not on this computer, and the owner's menu: restart, own
//! window, rename, clone, erase, remove). An .app / .ipa / .xcarchive dropped on a running device's row installs it.
//! A link viewer (no pools) sees Running and Offline. Rows are list items whose controls name their device ("Start
//! f-iphone"), so assistive technology and agents can tell them apart.
use crate::api::{self, Phone};
use crate::fmt;
use crate::pages::dialogs;
use crate::pages::pools::Group;
use crate::ui::*;
use crate::{go, hub, Route};
use dioxus::prelude::*;
use serde_json::json;

const KINDS: [(&str, &str); 6] = [("all", "All"), ("iphone", "iPhone"), ("ipad", "iPad"), ("tv", "TV"), ("watch", "Watch"), ("vision", "Vision")];
const SORTS: [(&str, &str); 7] = [("name", "Name"), ("kind", "Device type"), ("newest", "Newest first"), ("oldest", "Oldest first"), ("memory", "Memory"), ("cpu", "CPU"), ("uptime", "Recently started")];

fn kind_rank(k: &str) -> usize {
    ["iphone", "ipad", "tv", "watch", "vision"].iter().position(|x| *x == k).unwrap_or(9)
}

fn by_name(a: &Phone, b: &Phone) -> std::cmp::Ordering {
    a.name.to_lowercase().cmp(&b.name.to_lowercase())
}

fn sorter(s: &str) -> fn(&Phone, &Phone) -> std::cmp::Ordering {
    match s {
        "kind" => |a, b| kind_rank(a.kind()).cmp(&kind_rank(b.kind())).then(by_name(a, b)),
        "newest" => |a, b| b.created.cmp(&a.created).then(by_name(a, b)),
        "oldest" => |a, b| a.created.cmp(&b.created).then(by_name(a, b)),
        "memory" => |a, b| b.memory_mb.unwrap_or(0.0).total_cmp(&a.memory_mb.unwrap_or(0.0)).then(by_name(a, b)),
        "cpu" => |a, b| b.cpu_pct.unwrap_or(0.0).total_cmp(&a.cpu_pct.unwrap_or(0.0)).then(by_name(a, b)),
        "uptime" => |a, b| a.uptime_ms.unwrap_or(u64::MAX).cmp(&b.uptime_ms.unwrap_or(u64::MAX)).then(by_name(a, b)),
        _ => by_name,
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Pref {
    q: String,
    kind: String,
    sort: String,
}

impl Default for Pref {
    fn default() -> Pref {
        Pref { q: String::new(), kind: "all".into(), sort: "name".into() }
    }
}

fn load_pref() -> Pref {
    api::window().local_storage().ok().flatten().and_then(|s| s.get_item("x86sim.dash").ok().flatten()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub async fn power(p: Phone, what: &'static str) {
    match api::post(&api::phone_path(&p.id, what), json!({})).await {
        Ok(_) => toast(format!(
            "{} {}",
            match what {
                "start" => "Starting",
                "stop" => "Stopping",
                "park" => "Parked",
                "unpark" => "Took back",
                "keep" => "Keeping",
                "unkeep" => "No longer keeping",
                _ => "Restarting",
            },
            p.name
        )),
        Err(e) => toast_err(e),
    }
    hub().reload();
}

/// Downloads a device's version (its build) onto this computer
pub async fn fetch_version(build: String, label: String) {
    match api::post("/api/hub/runtimes/fetch", json!({"build": build, "label": label})).await {
        Ok(_) => toast(format!("Downloading {label}")),
        Err(e) => toast_err(e),
    }
    hub().reload();
}

#[component]
pub fn Devices() -> Element {
    let h = hub();
    let owner = h.owner();
    let mut pref = use_signal(load_pref);
    let mut set = move |f: &dyn Fn(&mut Pref)| {
        let mut p = pref.write();
        f(&mut p);
        if let Some(s) = api::window().local_storage().ok().flatten() {
            let _ = s.set_item("x86sim.dash", &serde_json::to_string(&*p).unwrap_or_default());
        }
    };
    let pools = crate::pages::pools::use_pools();
    let pool_list = if owner { pools.get().unwrap_or_default() } else { vec![] };
    let pooled = crate::pages::pools::pooled(&pool_list);
    let phones = h.phones.read().clone();
    let loaded = (h.loaded)();
    let pr = pref();
    // search first: the type counts are of what it leaves, across every group
    let q = pr.q.trim().to_lowercase();
    let found: Vec<Phone> = phones.iter().filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q) || p.model.to_lowercase().contains(&q)).cloned().collect();
    let count = |k: &str| if k == "all" { found.len() } else { found.iter().filter(|p| p.kind() == k).count() };
    let kind = if pr.kind != "all" && count(&pr.kind) == 0 { "all".to_string() } else { pr.kind.clone() };
    let mut shown: Vec<Phone> = found.iter().filter(|p| kind == "all" || p.kind() == kind).cloned().collect();
    shown.sort_by(sorter(&pr.sort));
    let filtering = !q.is_empty() || kind != "all";
    let visible: std::collections::HashSet<String> = shown.iter().map(|p| p.id.clone()).collect();
    let order: Vec<String> = shown.iter().map(|p| p.id.clone()).collect();
    let pool_rows = pool_list.iter().filter(|s| s["members"].as_array().into_iter().flatten().any(|m| [m["id"].as_str(), m["watch"]["id"].as_str()].into_iter().flatten().any(|id| visible.contains(id)))).count();
    let shown_pools = if filtering { pool_rows } else { pool_list.len() };
    let on: Vec<Phone> = shown.iter().filter(|p| p.state != "off" && !pooled.contains(&p.id)).cloned().collect();
    let off: Vec<Phone> = shown.iter().filter(|p| p.state == "off" && !pooled.contains(&p.id)).cloned().collect();
    let running: Vec<&Phone> = phones.iter().filter(|p| p.state == "running").collect();
    let sub = if phones.is_empty() { String::new() } else { format!("{} devices · {} running{}", phones.len(), running.len(), if running.is_empty() { String::new() } else { format!(" · {}", fmt::mem(running.iter().map(|p| p.memory_mb.unwrap_or(0.0)).sum())) }) };
    let kinds: Vec<(String, String, String)> = KINDS.iter().filter(|(k, _)| *k == "all" || count(k) > 0).map(|(k, t)| (k.to_string(), format!("{t} {}", count(k)), String::new())).collect();
    let kind_items: Vec<PickItem> = KINDS.iter().filter(|(k, _)| *k == "all" || count(k) > 0).map(|(k, t)| PickItem::new(*k, format!("{t} ({})", count(k)))).collect();
    let nothing = !phones.is_empty() && on.is_empty() && off.is_empty() && shown_pools == 0;
    // versions some devices need and this computer hasn't got: one line each, with its download
    let mut missing: Vec<(String, String, usize)> = vec![];
    for p in phones.iter().filter(|p| !p.installed && p.fetch.is_none() && !p.build.is_empty()) {
        match missing.iter_mut().find(|m| m.0 == p.build) {
            Some(m) => m.2 += 1,
            None => missing.push((p.build.clone(), format!("{} ({})", p.os, p.build), 1)),
        }
    }
    let n_shown = on.len() + off.len() + pool_rows;
    rsx! {
        Page { wide: true,
            PageHeader { title: "Devices", sub,
                if h.control() { crate::pages::limits::LimitsBadge {} }
                if owner {
                    Tip { text: "Add an iPhone, iPad, Apple TV, Apple Watch or Vision Pro", side: "bottom",
                        button { class: "btn", r#type: "button", "aria-haspopup": "dialog", onclick: move |_| dialogs::open("add", None), Icon { name: "plus" } "Add device" }
                    }
                }
            }
            if owner {
                for (build, os, n) in missing {
                    div { key: "{build}", class: "mb-3",
                        Notice { tone: "warning", text: format!("{os} is missing · {n} {} it", if n == 1 { "device needs" } else { "devices need" }),
                            action: rsx! {
                                button { class: "btn outline sm", r#type: "button",
                                    onclick: { let (b, o) = (build.clone(), os.clone()); move |_| { spawn(fetch_version(b.clone(), o.clone())); } },
                                    Icon { name: "download" } "Download {os}"
                                }
                            }
                        }
                    }
                }
            }
            if !phones.is_empty() || !pool_list.is_empty() {
                div { class: "mb-5 flex flex-wrap items-center gap-2", role: "search", "aria-label": "Devices",
                    div { class: "relative w-full sm:w-64",
                        Icon { name: "search", class: "pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-zinc-600 dark:text-zinc-400" }
                        input { class: "input ps-8", r#type: "search", placeholder: "Search name or model…", "aria-label": "Search devices", autocomplete: "off", spellcheck: "false", value: "{pr.q}", oninput: move |e| set(&|p| p.q = e.value()) }
                    }
                    // the device type: a segmented choice, a drop-down on a phone's width
                    div { class: "hidden sm:block", Seg { items: kinds, value: kind.clone(), label: "Device type", onchange: move |k: String| set(&|p| p.kind = k.clone()) } }
                    div { class: "min-w-0 flex-1 sm:hidden", Pick { items: kind_items, value: kind.clone(), label: "Device type", class: "w-full min-w-0", onchange: move |k: String| set(&|p| p.kind = k.clone()) } }
                    div { class: "hidden grow sm:block" }
                    div { class: "min-w-0 flex-1 sm:flex-none", Pick { items: SORTS.iter().map(|(v, l)| PickItem::new(*v, format!("Sort: {l}"))).collect(), value: pr.sort.clone(), label: "Sort", class: "w-full min-w-0 sm:w-auto", onchange: move |s: String| set(&|p| p.sort = s.clone()) } }
                    if filtering { SrOnly { text: format!("{n_shown} {}", if n_shown == 1 { "device" } else { "devices" }), live: true } }
                }
            }
            if !loaded {
                Skeleton { rows: 4 }
            } else if phones.is_empty() {
                section { class: "card", "aria-label": "Devices",
                    Empty { text: "No devices",
                        action: (if owner { rsx! { button { class: "btn", r#type: "button", onclick: move |_| dialogs::open("add", None), Icon { name: "plus" } "Add device" } } } else { rsx! {} })
                    }
                }
            }
            if nothing {
                div { class: "flex flex-col items-center gap-2 py-16 text-sm text-zinc-600 dark:text-zinc-400", "data-empty": "1",
                    Icon { name: "search", class: "size-6" }
                    "No matches"
                }
            }
            div { "data-groups": "1",
                if h.control() { crate::pages::limits::Waiting {} }
                if owner {
                    crate::pages::pools::PoolGroups { list: pool_list.clone(), visible: visible.clone(), filtering, order: order.clone(), acted: move |_| pools.reload() }
                }
                if !on.is_empty() {
                    Group { title: if owner { "Standalone" } else { "Running" }, count: on.len(),
                        for p in on { DeviceRow { key: "{p.id}", p: p.clone() } }
                    }
                }
                if !off.is_empty() {
                    Group { title: "Offline", count: off.len(),
                        for p in off { DeviceRow { key: "{p.id}", p: p.clone() } }
                    }
                }
            }
        }
    }
}

/// A device in no pool: state, name (its model and version beside it from md up), values (memory, CPU, GPU) while it
/// runs, badges, and its actions. An app file dropped on it installs it (owner).
#[component]
fn DeviceRow(p: Phone) -> Element {
    let h = hub();
    let owner = h.owner();
    let mut over = use_signal(|| false);
    let running = p.state == "running";
    let mem = p.memory_mb.unwrap_or(0.0);
    let ring = if over() { "ring-2 ring-inset ring-blue-600 dark:ring-blue-500" } else { "" };
    let pd = p.clone();
    // memory and CPU while it runs (its GPU in the tooltip)
    let stats = [(mem > 0.0).then(|| fmt::mem(mem)), running.then(|| format!("{}% CPU", p.cpu_pct.unwrap_or(0.0).round()))].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let gpu_tip = p.gpu.as_ref().map(|g| format!("GPU {}", g.name)).unwrap_or_default();
    let state = crate::fmt::state_label(&p.state);
    rsx! {
        li { class: "flex min-h-11 items-center gap-3 px-4 py-1.5 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-800/40 {ring}", "data-device": "{p.id}",
            ondragover: move |e| if owner { e.prevent_default(); over.set(true) },
            ondragleave: move |_| over.set(false),
            ondrop: move |e| if owner { e.prevent_default(); over.set(false); drop_install(pd.clone(), e) },
            // the name first: it keeps 10rem and grows with the model column, which gives way before it does; its state
            // is the dot before it (green and glowing while it runs), and words for assistive technology
            div { class: "flex min-w-0 flex-1 flex-wrap items-center gap-x-2.5 sm:flex-nowrap",
                Dot { state: p.state.clone() }
                Tip { text: format!("{} · {} · {}", p.name, p.model, p.os), class: "max-w-full shrink-0 truncate",
                    Link { to: Route::phone(&p.id), class: "font-medium hover:underline", "{p.name}" }
                }
                SrOnly { text: format!(", {state}") }
                Badges { p: p.clone() }
                // its model and version beside the name, giving way first; on a phone's width a line of its own under the
                // name (lined up with it past the dot)
                span { class: "block min-w-0 basis-full truncate ps-[1.125rem] text-xs text-zinc-600 sm:basis-auto sm:ps-0 dark:text-zinc-400", "{p.model} · {p.os}" }
            }
            if running {
                Tip { text: gpu_tip, class: "hidden w-32 shrink-0 truncate text-right text-xs tabular-nums text-zinc-600 lg:block dark:text-zinc-400", "{stats}" }
            } else {
                span { class: "hidden w-32 shrink-0 lg:block" }
            }
            Actions { p: p.clone() }
        }
    }
}

#[component]
fn Badges(p: Phone) -> Element {
    let fetch = p.fetch.clone().map(|f| match (f.phase.as_str(), f.pct) {
        ("downloading", Some(x)) => format!("Downloading · {}%", x.round()),
        ("decrypting", _) => "Decrypting…".into(),
        ("unpacking", _) => "Unpacking…".into(),
        _ => "Downloading…".into(),
    });
    rsx! {
        if let Some(pr) = &p.pair {
            Badge { tone: "outline", tip: format!("Paired with {}{}", pr.peer_name, if p.pair_pending { " · restart pending" } else { "" }),
                Icon { name: "arrow-left-right", class: "size-3" }
                span { class: "sr-only", "Paired with " }
                // the name beside the icon from sm up (a phone's width keeps the device's own name)
                span { class: "sr-only sm:not-sr-only", "{pr.peer_name}" }
            }
        } else if !p.pairs.is_empty() {
            Badge { tone: "outline", tip: "Paired, not active", Icon { name: "arrow-left-right", class: "size-3" } "Inactive" }
        }
        if p.needs_restart { Badge { tone: "warning", tip: "Settings changed: restart to apply", "Restart to apply" } }
        if let Some(h) = &p.hold {
            match h.state.as_str() {
                "parked" => rsx! { Badge { tone: "warning", tip: format!("By {} · Stopped when a boot waits for room", h.holder), "Parked" } },
                "kept" => rsx! { Badge { tone: "outline", tip: format!("By {} · Never stopped for a boot that waits", h.holder), "Kept" } },
                _ => rsx! { Badge { tone: "outline", tip: format!("By {}", h.holder), "Held" } },
            }
        }
        if let Some(f) = fetch { Badge { tone: "info", "{f}" } }
    }
}

#[component]
fn Actions(p: Phone) -> Element {
    let h = hub();
    let control = h.control();
    let owner = h.owner();
    let (p1, p2, p4, p5, p6, p7, p8) = (p.clone(), p.clone(), p.clone(), p.clone(), p.clone(), p.clone(), p.clone());
    let (p9, p10) = (p.clone(), p.clone());
    let hold = p.hold.as_ref().map(|h| h.state.clone());
    let off = p.state == "off";
    let name = p.name.clone();
    let id = p.id.clone();
    let id2 = p.id.clone();
    let stop_first = if off { "" } else { "Stop it first" };
    rsx! {
        div { class: "flex w-36 shrink-0 items-center justify-end gap-1", onclick: move |e| e.stop_propagation(),
            if p.live() {
                Tip { text: "Open its screen", Link { to: Route::phone(&p.id), class: "btn outline xs", "aria-label": "Open {name}", "Open" } }
            }
            if control && off && p.installed {
                Tip { text: "Start this device", button { class: "btn outline xs", r#type: "button", "aria-label": "Start {name}", onclick: move |_| { spawn(power(p1.clone(), "start")); }, Icon { name: "play" } "Start" } }
            }
            if owner && off && !p.installed && p.fetch.is_none() && !p.build.is_empty() {
                Tip { text: "Download {p.os} onto this computer",
                    button { class: "btn outline xs", r#type: "button", "aria-label": "Get {p.os} for {name}",
                        onclick: { let (b, o) = (p.build.clone(), p.os.clone()); move |_| { spawn(fetch_version(b.clone(), o.clone())); } },
                        Icon { name: "download" } "Get {p.os}"
                    }
                }
            }
            if control && p.live() {
                Tip { text: "Shut this device down; its apps and data are kept", button { class: "btn outline xs", r#type: "button", "aria-label": "Stop {name}", disabled: p.state == "stopping", onclick: move |_| { spawn(power(p2.clone(), "stop")); }, Icon { name: "square" } "Stop" } }
            }
            if owner {
                MenuButton { label: "More for {name}",
                    MenuItem { onclick: move |_| go(Route::phone(&id)), "Open" }
                    if p.state == "running" { MenuItem { onclick: move |_| { spawn(power(p4.clone(), "restart")); }, "Restart" } }
                    MenuItem { onclick: move |_| { let _ = api::window().open_with_url_and_target_and_features(&format!("#/phone/{}", api::enc(&id2)), &format!("x86sim-{id2}"), "popup,width=520,height=980"); }, "Open in own window" }
                    if let Some(st) = hold {
                        MenuSep {}
                        if st == "held" {
                            MenuItem { tip: "Stopped when a boot waits for room", onclick: move |_| { spawn(power(p9.clone(), "park")); }, "Park" }
                        } else if st == "parked" {
                            MenuItem { onclick: move |_| { spawn(power(p9.clone(), "unpark")); }, "Take back" }
                        }
                        if st == "kept" {
                            MenuItem { onclick: move |_| { spawn(power(p10.clone(), "unkeep")); }, "Stop keeping" }
                        } else {
                            MenuItem { tip: "Never stopped for a boot that waits", onclick: move |_| { spawn(power(p10.clone(), "keep")); }, "Keep" }
                        }
                    }
                    MenuSep {}
                    MenuItem { onclick: move |_| dialogs::open("rename", Some(p5.clone())), "Rename…" }
                    MenuItem { disabled: !off, tip: stop_first, onclick: move |_| dialogs::open("clone", Some(p6.clone())), "Clone…" }
                    MenuItem { disabled: !off, tip: stop_first, onclick: move |_| dialogs::open("erase", Some(p8.clone())), "Erase…" }
                    MenuItem { danger: true, disabled: !off || p.default, tip: if p.default { "The main device stays" } else { stop_first }, onclick: move |_| dialogs::open("remove", Some(p7.clone())), "Remove…" }
                }
            }
        }
    }
}

/// Dropping an app file on a running device installs it (owner only)
fn drop_install(p: Phone, e: DragEvent) {
    use dioxus::html::HasFileData;
    use dioxus::web::WebFileExt;
    // the browser's File behind the drop
    let Some(wf) = e.files().first().and_then(|f| f.get_web_file()) else { return };
    let name = wf.name();
    if p.state != "running" {
        return toast_kind(format!("Start {} first", p.name), "warning");
    }
    let lower = name.to_lowercase();
    if ![".ipa", ".zip", ".app", ".xcarchive"].iter().any(|x| lower.ends_with(x)) {
        return toast_kind(format!("{name} is not an .app, .ipa or .xcarchive"), "warning");
    }
    toast(format!("Installing {name} on {}…", p.name));
    spawn(async move {
        match api::upload(&api::phone_path(&p.id, "install"), wf, |_| {}).await {
            Ok(r) => toast_kind(r["message"].as_str().unwrap_or("Installed").to_string(), "success"),
            Err(e) => toast_err(e),
        }
    });
}
