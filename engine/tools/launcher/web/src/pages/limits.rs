//! Resource limits (core limits.rs, x86sim ctl limits, docs/LIMITS.md): the Devices page's badge (devices running
//! of the limit, free memory, load), Settings › Limits (the host-wide settings, the owner's) and the device page's
//! Limits fold (its own caps). Labels and values only; what each one is goes in its tooltip.
use crate::api;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const LABELS: [(&str, &str); 9] = [
    ("X86SIM_MAX_DEVICES", "Devices at once"),
    ("X86SIM_COUNT_WATCHES", "Count watches"),
    ("X86SIM_MIN_FREE_MEM", "Free memory to boot"),
    ("X86SIM_MAX_LOAD", "Load to boot"),
    ("X86SIM_TOTAL_MEM_MAX", "Memory, all devices"),
    ("X86SIM_MEM_MAX", "Memory per device"),
    ("X86SIM_CPU_QUOTA", "CPU per device"),
    ("X86SIM_CPU_WEIGHT", "CPU weight"),
    ("X86SIM_IO_MAX", "Disk per device"),
];

const DEVICE: [(&str, &str, &str); 5] = [
    ("mem_max", "Memory", "MemoryMax of the device's scope, e.g. 6G · Empty: the host default · Applies at next start"),
    ("cpu_quota", "CPU", "CPUQuota, e.g. 400% = four cores · Empty: the host default · Applies at next start"),
    ("cpu_weight", "CPU weight", "CPUWeight (desktop apps: 100) · Empty: the host default · Applies at next start"),
    ("io_max", "Disk", "Read and write bytes/s, e.g. 40M · Empty: the host default · Applies at next start"),
    ("io_iops", "Disk reads/s", "IOReadIOPSMax · Empty: the host default · Applies at next start"),
];

fn gb(mb: f64) -> String {
    format!("{:.1} GB", mb / 1024.0)
}

/// "2 of 3 · 6.1 GB free · load 12.0" and its tooltip, from limits' status
fn summary(st: &Value) -> (String, String) {
    let (l, u) = (&st["limits"], &st["usage"]);
    let max = l["max_devices"].as_u64().unwrap_or(0);
    let n = u["devices"].as_u64().unwrap_or(0);
    let free = u["mem_available_mb"].as_f64().unwrap_or(0.0);
    let load = u["load1"].as_f64().unwrap_or(0.0);
    let of = if max > 0 { format!(" of {max}") } else { String::new() };
    let text = format!("Host: {n}{of} running · {} free · load {load:.1}", gb(free));
    let mut tip = vec![
        format!("Devices running {n}{of}{}", if l["count_watches"] == false { " (watches not counted)" } else { "" }),
        format!("Free memory {}{}", gb(free), l["min_free_mb"].as_f64().filter(|m| *m > 0.0).map(|m| format!(", boot needs {}", gb(m))).unwrap_or_default()),
        format!("Load {load:.1}{} ({} CPUs)", l["max_load"].as_f64().filter(|m| *m > 0.0).map(|m| format!(", boot needs under {m}")).unwrap_or_default(), u["nproc"].as_u64().unwrap_or(0)),
    ];
    if let Some(t) = l["total_mem_max"].as_str().filter(|t| !t.is_empty()) {
        let cur = u["slice"]["memory_current"].as_f64().unwrap_or(0.0) / 1048576.0;
        tip.push(format!("All devices {} of {t}", gb(cur)));
    }
    let reasons: Vec<String> = st["reasons"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect();
    tip.push(if reasons.is_empty() { "Boot now: yes".into() } else { format!("Boot now: no · {}", reasons.join(" · ")) });
    (text, tip.join(" · "))
}

/// The Devices page's badge; the owner's click opens Settings › Limits
#[component]
pub fn LimitsBadge() -> Element {
    let data = use_poll::<Value>(|| Some("/api/limits".into()), 10_000);
    let Some(v) = data.get() else { return rsx! {} };
    let (text, tip) = summary(&v["status"]);
    let tone = if v["status"]["can_boot"] == false { "warning" } else { "secondary" };
    let owner = v["owner"] == true;
    rsx! {
        Tip { text: tip, side: "bottom",
            if owner {
                Link { class: "badge {tone} tabular-nums hover:underline", to: crate::Route::Settings {}, Icon { name: "gauge", class: "size-3.5" } "{text}" span { class: "sr-only", " · Limits" } }
            } else {
                span { class: "badge {tone} tabular-nums", Icon { name: "gauge", class: "size-3.5" } "{text}" }
            }
        }
    }
}

/// The Devices page's Waiting group (core queue.rs): the boots and pool takes that wait for room, in the order they
/// get it; the owner moves one first or takes it out. Nothing while nobody waits.
#[component]
pub fn Waiting() -> Element {
    let data = use_poll::<Value>(|| Some("/api/limits".into()), 3_000);
    let Some(v) = data.get() else { return rsx! {} };
    let list: Vec<Value> = v["status"]["waiting"].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return rsx! {};
    }
    let owner = v["owner"] == true;
    let act = move |id: String, what: &'static str| {
        spawn(async move {
            if let Err(e) = api::post(&format!("/api/queue/{}/{what}", api::enc(&id)), json!({})).await {
                toast_err(e);
            }
            data.reload();
        });
    };
    rsx! {
        crate::pages::pools::Group { title: "Waiting", count: list.len(),
            for w in list {
                {
                    let id = w["id"].as_str().unwrap_or("").to_string();
                    let (id1, id2) = (id.clone(), id.clone());
                    let phones: Vec<&str> = w["phones"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).collect();
                    let what = if phones.is_empty() { format!("Pool {}", w["pool"].as_str().unwrap_or("")) } else { phones.join(" + ") };
                    let holder = w["holder"].as_str().unwrap_or("").to_string();
                    let group = w["group"].as_str().filter(|g| *g != holder).map(|g| format!(" · {g}")).unwrap_or_default();
                    let s = w["waited_ms"].as_i64().unwrap_or(0) / 1000;
                    rsx! {
                        li { key: "{id}", class: "flex min-h-11 flex-wrap items-center gap-3 px-4 py-1.5 text-sm",
                            span { class: "w-5 shrink-0 text-xs tabular-nums text-zinc-600 dark:text-zinc-400", span { class: "sr-only", "Place " } "{w[\"place\"]}" }
                            span { class: "min-w-32 flex-1 truncate font-medium", "{what}" }
                            span { class: "text-xs tabular-nums text-zinc-600 dark:text-zinc-400", "{holder}{group} · {w[\"priority\"].as_str().unwrap_or(\"\")} · {s / 60}:{s % 60:02}" }
                            if w["front"] == true { Badge { tone: "info", "First" } }
                            if owner {
                                if w["front"] != true {
                                    Tip { text: "Gets the next room", button { class: "btn outline xs", r#type: "button", "aria-label": "Move {what} for {holder} first", onclick: move |_| act(id1.clone(), "front"), "First" } }
                                }
                                Tip { text: "Ends its wait", button { class: "btn outline xs", r#type: "button", "aria-label": "Cancel the wait of {holder} for {what}", onclick: move |_| act(id2.clone(), "cancel"), "Cancel" } }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Settings › Limits: ~/.config/x86sim/limits.env (x86sim.env and the environment override it)
#[component]
pub fn LimitsSection() -> Element {
    let data = use_poll::<Value>(|| Some("/api/limits".into()), 10_000);
    let mut draft = use_signal(BTreeMap::<String, String>::new);
    let mut saving = use_signal(|| false);
    let Some(v) = data.get() else { return rsx! { Section { title: "Limits", div { class: "p-4", Busy { text: "Reading…" } } } } };
    if v["owner"] != true {
        return rsx! {};
    }
    let (text, tip) = summary(&v["status"]);
    let config = v["config"].clone();
    let settings = v["settings"].clone();
    let value = move |k: &str| draft.read().get(k).cloned().unwrap_or_else(|| config[k].as_str().unwrap_or("").to_string());
    let dirty = !draft.read().is_empty();
    let save = move |_| {
        let body: serde_json::Map<String, Value> = draft.read().iter().map(|(k, v)| (k.clone(), json!(v.trim()))).collect();
        spawn(async move {
            saving.set(true);
            match api::post("/api/limits", Value::Object(body)).await {
                Ok(_) => {
                    draft.set(BTreeMap::new());
                    toast("Limits saved");
                }
                Err(e) => toast_err(e),
            }
            saving.set(false);
            data.reload();
        });
    };
    rsx! {
        Section { title: "Limits",
            actions: rsx! {
                Tip { text: tip, span { class: "text-xs text-zinc-600 dark:text-zinc-400 tabular-nums", "{text}" } }
                Tip { text: "~/.config/x86sim/limits.env · x86sim.env and the environment override it",
                    button { class: if dirty { "btn sm" } else { "btn outline sm" }, r#type: "button", "aria-label": "Save limits", disabled: !dirty || saving(), onclick: save, "Save" }
                }
            },
            for (k, label) in LABELS {
                {
                    let d = &settings[k];
                    let tip = format!("{} · {k}", d["tip"].as_str().unwrap_or(""));
                    // "0" devices at once is no limit
                    let ph = d["default"].as_str().filter(|s| !s.is_empty() && !(k == "X86SIM_MAX_DEVICES" && *s == "0")).unwrap_or("none").to_string();
                    let cur = value(k);
                    let fid = format!("lim-{}", k.to_lowercase());
                    // counts and plain numbers: a number keyboard on a phone
                    let numeric = matches!(k, "X86SIM_MAX_DEVICES" | "X86SIM_CPU_WEIGHT");
                    rsx! {
                        FormRow { key: "{k}", label, tip, for_id: fid.clone(),
                            if k == "X86SIM_COUNT_WATCHES" {
                                Pick { id: fid.clone(), class: "w-40",
                                    items: vec![PickItem::new("", "Default (yes)"), PickItem::new("1", "Yes"), PickItem::new("0", "No")],
                                    value: cur.clone(), onchange: move |v: String| { draft.write().insert(k.to_string(), v); } }
                            } else {
                                input { id: "{fid}", class: "input w-40 tabular-nums", spellcheck: "false", autocomplete: "off", placeholder: "{ph}", value: "{cur}",
                                    inputmode: if numeric { "numeric" } else { "text" },
                                    oninput: move |e| { draft.write().insert(k.to_string(), e.value()); } }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The device page's fold: its own caps (the owner edits them)
#[component]
pub fn DeviceLimits() -> Element {
    let v = use_context::<crate::phone::View>();
    let mut open = use_signal(|| false);
    let path = move || open().then(|| api::phone_path(&v.id.read(), "limits"));
    let data = use_poll::<Value>(path, 60_000);
    let mut draft = use_signal(BTreeMap::<String, String>::new);
    let d = data.get().unwrap_or(Value::Null);
    let set: Vec<String> = DEVICE.iter().filter_map(|(k, l, _)| d[*k].as_str().filter(|s| !s.is_empty()).map(|s| format!("{l} {s}"))).collect();
    let owner = d["owner"] == true;
    let dirty = !draft.read().is_empty();
    let save = move |_| {
        let id = v.id.read().clone();
        let body: serde_json::Map<String, Value> = draft.read().iter().map(|(k, v)| (k.clone(), json!(v.trim()))).collect();
        spawn(async move {
            match api::post(&api::phone_path(&id, "limits"), Value::Object(body)).await {
                Ok(_) => {
                    draft.set(BTreeMap::new());
                    toast("Saved · applies at next start");
                }
                Err(e) => toast_err(e),
            }
            data.reload();
        });
    };
    rsx! {
        Fold { id: "limits", title: "Limits", summary: set.join(" · "), onopen: move |o| open.set(o),
            if d.is_null() { Busy { text: "Reading…" } } else {
                for (k, label, tip) in DEVICE {
                    {
                        let cur = draft.read().get(k).cloned().unwrap_or_else(|| d[k].as_str().unwrap_or("").to_string());
                        let ph = d["defaults"][k].as_str().filter(|s| !s.is_empty()).unwrap_or("none").to_string();
                        rsx! {
                            div { key: "{k}", class: "flex items-center gap-3 text-sm",
                                Tip { text: tip, class: "w-28 shrink-0", label { r#for: "dlim-{k}", "{label}" } }
                                input { id: "dlim-{k}", class: "input sm min-w-0 flex-1 tabular-nums", spellcheck: "false", autocomplete: "off", placeholder: "{ph}", value: "{cur}", disabled: !owner,
                                    oninput: move |e| { draft.write().insert(k.to_string(), e.value()); } }
                            }
                        }
                    }
                }
                if owner {
                    div { class: "flex justify-end",
                        Tip { text: "Applies at next start", button { class: if dirty { "btn sm" } else { "btn outline sm" }, r#type: "button", "aria-label": "Save device limits", disabled: !dirty, onclick: save, "Save" } }
                    }
                }
            }
        }
    }
}
