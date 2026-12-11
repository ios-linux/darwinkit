//! Pre-translate: a version's AOT image (core share/hub/aot.rs): which version and whose apps, the status with Start /
//! Continue / Update / Finish / Redo all / Cancel, the run's progress, the options, and the parts.
use crate::api;
use crate::fmt;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn platform(p: &str) -> &'static str {
    match p { "tvos" => "tvOS", "watchos" => "watchOS", "xros" => "visionOS", _ => "iOS" }
}

#[component]
pub fn Pretranslate() -> Element {
    let data = use_poll::<Value>(|| Some("/api/hub/aot".into()), 2000);
    let mut confirm = use_signal(|| false);
    let mut q = use_signal(String::new);
    let mut attention = use_signal(|| true);
    let mut cores = use_signal(|| None::<f64>);
    let post = move |what: &'static str, body: Value| { spawn(async move {
        if let Err(e) = api::post(&format!("/api/hub/aot/{what}"), body).await { toast_err(e) }
        data.reload();
    }); };
    let Some(v) = data.get() else { return rsx! { Page { PageHeader { title: "Pre-translate" } Busy { text: "Reading…" } } } };
    let versions = v["versions"].as_array().cloned().unwrap_or_default();
    if versions.is_empty() {
        return rsx! { Page { PageHeader { title: "Pre-translate" } Section { Empty { text: "No version yet", action: rsx! { Link { class: "btn outline sm", to: crate::Route::Versions {}, Icon { name: "download" } "Get a version" } } } } } };
    }
    let st = &v["status"];
    let s = if st.is_object() && st["error"].is_null() { Some(st.clone()) } else { None };
    let n = |k: &str| s.as_ref().and_then(|s| s[k].as_u64()).unwrap_or(0);
    let (total, need, upd) = (n("total"), n("stale") + n("missing"), n("up_to_date"));
    let present = s.as_ref().is_some_and(|s| s["image_present"] == true);
    let current = s.as_ref().is_some_and(|s| s["image_current"] == true);
    // the installed translator can't use the image x86sim aot names (key.rs translator_mismatch): nothing to run here
    let mismatch = v["translator_mismatch"].as_str().map(String::from);
    let building = v["building"] == true;
    let auto = v["auto"] == true;
    let paused = v["paused"] == true;
    let p = v["progress"].clone();
    let pstate = p["state"].as_str().unwrap_or("").to_string();
    let (done, ptotal) = (p["chunks_done"].as_u64().unwrap_or(0), p["chunks_total"].as_u64().unwrap_or(0));
    let (head, line, tone) = if building {
        ("Pre-translating", if ptotal > 0 { format!("{done} of {ptotal} parts done") } else { "Getting ready…".into() }, "text-blue-600 dark:text-blue-500")
    } else if mismatch.is_some() {
        ("Translator outdated", "Not in use".into(), "text-red-600 dark:text-red-500")
    } else if s.is_some() && total == 0 {
        ("Nothing to translate yet", "Start a device first".into(), "text-zinc-600 dark:text-zinc-400")
    } else if s.is_some() && current && need == 0 {
        ("Ready", format!("{total} parts"), "text-green-600 dark:text-green-500")
    } else if s.is_some() && need == 0 {
        ("Almost ready", "Needs Finish".into(), "text-amber-500")
    } else if s.is_some() && !auto && present {
        ("Out of date", format!("{need} of {total} parts to redo"), "text-amber-500")
    } else if s.is_some() && !auto {
        ("Not translated", format!("{total} parts to translate"), "text-zinc-600 dark:text-zinc-400")
    } else if s.is_some() && paused {
        ("Paused", if present { format!("{need} of {total} parts to redo") } else { format!("{total} parts to translate") }, "text-amber-500")
    } else if s.is_some() && present {
        ("Update queued", format!("{need} of {total} parts to redo"), "text-zinc-600 dark:text-zinc-400")
    } else if s.is_some() {
        ("Queued", format!("{total} parts to translate"), "text-zinc-600 dark:text-zinc-400")
    } else if st["error"].is_string() {
        ("Couldn't check", String::new(), "text-red-600 dark:text-red-500")
    } else {
        ("Checking…", String::new(), "text-zinc-600 dark:text-zinc-400")
    };
    let empty = s.is_some() && total == 0;
    let resumable = pstate == "cancelled" || pstate == "error";
    let (label, icon, tip) = if mismatch.is_some() {
        ("Start", "zap", "Reinstall the translator first")
    } else if empty {
        ("Start", "zap", "Nothing to translate yet")
    } else if resumable && need > 0 {
        ("Continue", "play", "Pick up where the last run stopped")
    } else if need > 0 && upd > 0 {
        ("Update", "refresh-cw", "Translate only what changed")
    } else if need == 0 && s.is_some() && !current {
        ("Finish", "check", "Put the translated parts together")
    } else if need == 0 && s.is_some() {
        ("Up to date", "check", "Nothing to do")
    } else {
        ("Start", "zap", "Translate now")
    };
    let can = mismatch.is_none() && !empty && (need > 0 || (s.is_some() && !current));
    let several = versions.iter().map(|x| x["platform"].as_str().unwrap_or("")).collect::<std::collections::HashSet<_>>().len() > 1;
    let vitems: Vec<PickItem> = versions.iter().map(|x| PickItem { value: x["root"].as_str().unwrap_or("").into(), label: x["label"].as_str().unwrap_or("").into(), group: if several { platform(x["platform"].as_str().unwrap_or("")).into() } else { String::new() }, ..Default::default() }).collect();
    let root = v["root"].as_str().unwrap_or("").to_string();
    let device = v["device"].as_str().unwrap_or("").to_string();
    let mut ditems = vec![PickItem::new("", "System only")];
    let devs = v["devices"].as_array().cloned().unwrap_or_default();
    ditems.extend(devs.iter().map(|d| PickItem::new(d["dir"].as_str().unwrap_or(""), d["name"].as_str().unwrap_or(""))));
    if !device.is_empty() && !devs.iter().any(|d| d["dir"] == device.as_str()) {
        let short = device.rsplit('/').next().unwrap_or("").trim_start_matches("device-a64").trim_start_matches('-').to_string();
        ditems.push(PickItem::new(device.clone(), if short.is_empty() { "Main device".to_string() } else { short }));
    }
    let frac = if ptotal > 0 { done as f64 / ptotal as f64 } else { 0.0 };
    let max_cores = v["max_cores"].as_f64().unwrap_or(8.0);
    let ncores = cores().unwrap_or(v["cores"].as_f64().unwrap_or(4.0));
    let qq = q().to_lowercase();
    let chunks: Vec<Value> = s.as_ref().and_then(|s| s["chunks"].as_array().cloned()).unwrap_or_default().into_iter().filter(|c| (!attention() || c["state"] != "up-to-date") && (qq.is_empty() || c["name"].as_str().unwrap_or("").to_lowercase().contains(&qq))).collect();
    let r2 = root.clone();
    let message = v["message"].as_str().unwrap_or("").to_string();
    let pmsg = p["message"].as_str().unwrap_or("").to_string();
    let updated = p["updated"].as_f64().unwrap_or(0.0);
    let elapsed = p["elapsed_ms"].as_f64().unwrap_or(0.0) / 1000.0;
    let eta = p["eta_ms"].as_f64().map(|ms| ms / 1000.0);
    let last_run = if ptotal == 0 { "Last run · Nothing to do".to_string() } else { format!("Last run · {done} part{} · {}", if done == 1 { "" } else { "s" }, fmt::secs(elapsed)) };
    let current_parts: Vec<String> = p["current"].as_array().cloned().unwrap_or_default().iter().filter_map(|c| c.as_str().map(String::from)).collect();
    rsx! {
        Page {
            PageHeader { title: "Pre-translate" }
            div { class: "mb-4 flex flex-wrap items-center gap-2",
                Tip { text: "Version to pre-translate", Pick { items: vitems, value: root.clone(), disabled: building, label: "Version", class: "min-w-56", onchange: move |r| post("select", json!({"root": r})) } }
                label { r#for: "aot-from", class: "ms-2 text-sm text-zinc-600 dark:text-zinc-400", "Apps from" }
                Tip { text: "Which device's apps and feature choices to follow", Pick { id: "aot-from", items: ditems, value: device.clone(), class: "min-w-44", onchange: move |d| post("select", json!({"root": r2.clone(), "device": d})) } }
            }
            section { class: "card mb-3 p-4", "aria-labelledby": "aot-head", "aria-busy": "{building}",
                div { class: "flex flex-wrap items-center gap-3",
                    Icon { name: "zap", class: "size-4 shrink-0 {tone}" }
                    div { class: "min-w-0 flex-1", role: "status",
                        h2 { id: "aot-head", class: "text-sm font-semibold", "{head}" }
                        if let Some(m) = mismatch.clone() {
                            Tip { text: m, class: "text-xs text-zinc-600 dark:text-zinc-400", "{line}" }
                        } else if !line.is_empty() { div { class: "text-xs text-zinc-600 dark:text-zinc-400", "{line}" } }
                    }
                    if v["checking"] == true { Busy { text: "Checking…" } } else { Tip { text: "Look at what changed", button { class: "btn outline", r#type: "button", onclick: move |_| post("refresh", json!({})), Icon { name: "refresh-cw" } "Check again" } } }
                    if building {
                        Tip { text: if !v["external"].is_null() { "Stop the run started elsewhere" } else if !auto { "Stop this run" } else { "Automatic runs pause until the hub restarts" },
                            button { class: "btn outline", r#type: "button", "aria-label": "Cancel pre-translating", onclick: move |_| post("cancel", json!({})), Icon { name: "x" } "Cancel" }
                        }
                    } else {
                        Tip { text: "Translate every part again, from scratch", button { class: "btn outline", r#type: "button", "aria-expanded": "{confirm()}", disabled: empty || mismatch.is_some(), onclick: move |_| confirm.set(true), "Redo all" } }
                        Tip { text: tip, button { class: "btn", r#type: "button", disabled: !can, onclick: move |_| post("start", json!({"full": false})), Icon { name: icon } "{label}" } }
                    }
                }
                if confirm() && !building {
                    div { class: "mt-3 flex flex-wrap items-center gap-2 rounded-lg border bg-zinc-100 p-2.5 text-sm dark:bg-zinc-800", role: "group", "aria-label": "Redo all",
                        Tip { text: format!("Takes a while on {ncores} cores"), class: "flex-1", "Redo all {total} parts?" }
                        button { class: "btn ghost sm", r#type: "button", autofocus: true, onclick: move |_| confirm.set(false), "Keep" }
                        Tip { text: "Start over now", button { class: "btn sm", r#type: "button", onclick: move |_| { confirm.set(false); post("start", json!({"full": true})); }, "Redo all" } }
                    }
                }
                if !message.is_empty() { div { class: "mt-2", ErrorLine { text: message } } }
                if !building && pstate == "done" {
                    div { class: "mt-3 flex items-center gap-2 border-t pt-3 text-xs text-zinc-600 dark:text-zinc-400",
                        Icon { name: "circle-check", class: "size-4 text-green-600 dark:text-green-500" }
                        Tip { text: pmsg.clone(), class: "flex-1", "{last_run}" }
                        span { "{fmt::ago(updated)}" }
                    }
                } else if building || resumable {
                    div { class: "mt-4 flex flex-col gap-2",
                        div { class: "flex items-baseline gap-3",
                            span { class: "text-lg font-semibold tabular-nums", "{(frac * 100.0).round()}%" }
                            span { class: "flex-1 text-xs text-zinc-600 dark:text-zinc-400", match pstate.as_str() { "planning" => "Looking at what changed…".to_string(), "assembling" => "Putting it together…".to_string(), _ => format!("{done} of {ptotal} parts") } }
                            Tip { text: if building { String::new() } else { pmsg.clone() },
                                span { class: "text-xs text-zinc-600 dark:text-zinc-400",
                                    if building { if let Some(e) = eta { "about {fmt::secs(e)} left" } else { "{fmt::secs(elapsed)} so far" } }
                                    else if pstate == "cancelled" { "Stopped {fmt::ago(updated)}" } else { "Failed {fmt::ago(updated)}" }
                                }
                            }
                        }
                        Bar { value: Some(frac), label: "Pre-translating" }
                        if building && !current_parts.is_empty() { Tip { text: current_parts.join("\n"), class: "truncate text-xs text-zinc-600 dark:text-zinc-400", "Working on {current_parts.iter().map(|c| c.rsplit('/').next().unwrap_or(c)).collect::<Vec<_>>().join(\", \")}" } }
                        if !building && pstate == "error" && !pmsg.is_empty() { ErrorLine { text: pmsg.clone() } }
                    }
                }
            }
            if let Some(e) = st["error"].as_str() { div { class: "mb-6", Notice { tone: "error", text: e.to_string(), mono: true } } }
            else if total > 0 {
                Tip { text: if n("dropped") > 0 { format!("{} more parts get ready on first use", n("dropped")) } else { String::new() }, class: "mb-6 block text-xs text-zinc-600 dark:text-zinc-400", "{fmt::mem(s.as_ref().and_then(|s| s[\"translated_mb\"].as_f64()).unwrap_or(0.0))} translated" }
            }
            Section { title: "Options",
                FormRow { label: "How much", tip: "Common and More follow what devices use; Everything covers it all",
                    Seg { items: seg_items(&[("hot", "Common"), ("loaded", "More"), ("all", "Everything")]), value: v["scope"].as_str().unwrap_or("hot").to_string(), disabled: building, label: "How much", onchange: move |sc: String| post("options", json!({"scope": sc})) }
                }
                FormRow { label: "Speed", tip: "CPU cores",
                    span { class: "w-16 text-right text-sm tabular-nums", "aria-hidden": "true", "{ncores} cores" }
                    Range { class: "w-48", min: 1.0, max: max_cores, value: ncores, disabled: building, label: "Speed", valuetext: "{ncores} cores", oninput: move |c| cores.set(Some(c)), onchange: move |c: f64| { cores.set(None); post("options", json!({"cores": c as u64})); } }
                }
                FormRow { label: "Automatic", tip: "Update on its own after a device stops and every 30 min, while the hub is open · Off: only when you press Start or Update",
                    Switch { checked: auto, label: "Automatic pre-translating", onchange: move |on: bool| { spawn(async move { if let Err(e) = api::post("/api/hub/settings", json!({"aot_auto": on})).await { toast_err(e) } data.reload(); }); } }
                }
                FormRow { label: "Skip turned-off features",
                    Switch { checked: v["follow_features"] == true, disabled: building, label: "Skip turned-off features", onchange: move |f: bool| post("options", json!({"follow_features": f})) }
                }
            }
            if total > 0 && s.as_ref().is_some_and(|s| s["chunks"].is_array()) {
                Section { title: "Parts",
                    actions: rsx! {
                        div { class: "flex flex-wrap items-center gap-3",
                            span { class: "flex items-center gap-2 text-xs text-zinc-600 dark:text-zinc-400", label { r#for: "aot-attn", "Only what needs work" } Switch { id: "aot-attn", checked: attention(), onchange: move |b| attention.set(b) } }
                            div { class: "relative w-52", role: "search",
                                Icon { name: "search", class: "pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-zinc-600 dark:text-zinc-400" }
                                input { class: "input sm ps-7", r#type: "search", "aria-label": "Search parts", autocomplete: "off", spellcheck: "false", placeholder: "Search…", value: "{q}", oninput: move |e| q.set(e.value()) }
                            }
                        }
                    },
                    if chunks.is_empty() {
                        div { class: "flex items-center gap-2 p-4 text-sm text-zinc-600 dark:text-zinc-400",
                            if attention() && q().is_empty() { Icon { name: "circle-check", class: "size-4 text-green-600 dark:text-green-500" } "Everything is ready" } else { "Nothing matches" }
                        }
                    } else {
                        div { class: "max-h-[60vh] overflow-y-auto", tabindex: "0", role: "region", "aria-label": "Parts",
                            table { class: "w-full text-xs",
                                caption { class: "sr-only", "Parts of the pre-translated image" }
                                thead { class: "sticky top-0 bg-white text-zinc-600 dark:bg-zinc-900 dark:text-zinc-400", tr { th { scope: "col", class: "px-4 py-2 text-left font-medium", "Status" } th { scope: "col", class: "py-2 text-left font-medium", "Name" } th { scope: "col", class: "py-2 pe-4 text-right font-medium", "Size" } th { scope: "col", class: "hidden py-2 text-left font-medium sm:table-cell", "Note" } } }
                                tbody {
                                    for c in chunks.into_iter().take(400) {
                                        {
                                            let (t, stt) = match c["state"].as_str().unwrap_or("") { "up-to-date" => ("Ready", "running"), "stale" => ("Out of date", "starting"), "failed" => ("Failed", "failed"), _ => ("Missing", "off") };
                                            let name = c["name"].as_str().unwrap_or("").to_string();
                                            let reasons: Vec<String> = c["reasons"].as_array().cloned().unwrap_or_default().iter().filter_map(|r| r.as_str().map(String::from)).collect();
                                            rsx! {
                                                tr { key: "{name}", class: "border-t hover:bg-zinc-100/40 dark:hover:bg-zinc-800/40",
                                                    td { class: "px-4 py-1.5 whitespace-nowrap", span { class: "inline-flex items-center gap-1.5", Dot { state: stt } "{t}" } }
                                                    td { class: "max-w-64 py-1.5 font-medium", Tip { text: format!("{name}\n{}", reasons.join("\n")), class: "block truncate", "{name.rsplit('/').next().unwrap_or(&name)}" } }
                                                    td { class: "py-1.5 pe-4 text-right tabular-nums", "{c[\"slot_mb\"].as_f64().unwrap_or(0.0):.1} MB" }
                                                    td { class: "hidden max-w-80 truncate py-1.5 pe-4 text-zinc-600 dark:text-zinc-400 sm:table-cell", "{reasons.join(\"; \")}" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
