//! Develop: the toolchain that builds apps on Linux (core dev/: Swift, xtool, the iOS SDK from Xcode's .xip or the
//! no-Xcode sysroot, Swift Build, CocoaPods, device tools) with Install / Update / Repair / Verify, Download Xcode (Apple
//! Account), and the setup job's progress and log.
use crate::api;
use crate::go;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

/// A toolchain piece's status line, terse: the detail up to its first explanation, a size kept ("Not installed · 70 MB")
fn terse(d: &str) -> String {
    let d = d.trim();
    let mut head = match d.find("missing ") {
        Some(i) if d[..i].contains(": ") => d[i..].to_string(),
        _ => {
            let cut = [" (", "; ", ": "].iter().filter_map(|s| d.find(s)).min().unwrap_or(d.len());
            d[..cut].trim().to_string()
        }
    };
    if let Some(i) = d.find("about ") {
        let size = d[i + 6..].split([',', ')', ';']).next().unwrap_or("").trim();
        if (size.ends_with(" MB") || size.ends_with(" GB")) && !head.contains(size) {
            head = format!("{head} · {size}");
        }
    }
    let word = head.split(' ').next().unwrap_or("");
    if ["not", "missing", "installed", "built", "only", "no", "commit"].contains(&word) {
        let mut c = head.chars();
        if let Some(f) = c.next() {
            return f.to_uppercase().collect::<String>() + c.as_str();
        }
    }
    head
}

fn icon_of(id: &str) -> &'static str {
    match id { "packages" => "terminal", "swift" => "code", "xtool" | "swiftbuild" => "hammer", "sdk" | "sysroot" => "apple", "cocoapods" => "package", "tools" => "wrench", _ => "smartphone" }
}

#[component]
pub fn Develop() -> Element {
    let mut show_log = use_signal(|| false);
    let data = use_poll::<Value>(move || Some(format!("/api/hub/develop{}", if show_log() { "?log=1" } else { "" })), 1500);
    let mut xip = use_signal(|| None::<String>);
    let mut keep = use_signal(|| true);
    let start = move |kind: String, extra: Value| { spawn(async move {
        let mut b = json!({"kind": kind});
        if let (Some(o), Some(e)) = (b.as_object_mut(), extra.as_object()) { o.extend(e.clone()); }
        match api::post("/api/hub/develop/start", b).await { Ok(_) => { show_log.set(true); toast(format!("Setup started: {kind}")); } Err(e) => toast_err(e) }
        data.reload();
    }); };
    let Some(v) = data.get() else { return rsx! { Page { PageHeader { title: "Develop" } Busy { text: "Checking the toolchain…" } } } };
    let pieces = v["pieces"].as_array().cloned().unwrap_or_default();
    let job = v["job"].clone();
    let busy = job["running"] == true;
    let signed_in = v["signed_in"] == true;
    let tools: Vec<String> = v["tools"].as_array().cloned().unwrap_or_default().iter().filter_map(|t| t.as_str().map(String::from)).collect();
    let xip_path = xip().unwrap_or_else(|| v["xip"].as_str().unwrap_or("").to_string());
    let swift = v["swift_version"].as_str().unwrap_or("").to_string();
    let xcode = v["xcode_major"].as_u64().unwrap_or(0);
    let log: String = v["log"].as_str().unwrap_or("").lines().rev().take(400).collect::<Vec<_>>().into_iter().rev().map(|l| l.rsplit('\r').find(|s| !s.trim().is_empty()).unwrap_or("")).collect::<Vec<_>>().join("\n");
    rsx! {
        Page {
            PageHeader { title: "Develop", button { class: "btn outline", r#type: "button", onclick: move |_| data.reload(), Icon { name: "refresh-cw" } "Check again" } }
            Section { title: "Toolchain", list: true,
                actions: rsx! {
                    div { class: "flex flex-wrap items-center gap-2",
                        Tip { text: if signed_in { format!("Xcode {xcode} from Apple, then its SDK") } else { "Needs a sign-in: Settings › Apple Account".into() },
                            button { class: "btn outline sm", r#type: "button", disabled: busy || !signed_in, onclick: move |_| start("xcode".into(), json!({"keep_xip": keep()})), Icon { name: "download" } "Download Xcode" }
                        }
                        label { class: "flex items-center gap-1.5 text-xs text-zinc-600 dark:text-zinc-400", input { class: "check", r#type: "checkbox", checked: keep(), onchange: move |e| keep.set(e.checked()) } "keep the .xip" }
                        Tip { text: "Build a new app end to end", button { class: "btn outline sm", r#type: "button", disabled: busy || v["ready_sim"] != true, onclick: move |_| start("verify".into(), json!({})), Icon { name: "circle-check" } "Verify" } }
                        Tip { text: "Re-register the SDK, rewrite the tool files (after a Swift or x86Sim update)", button { class: "btn outline sm", r#type: "button", disabled: busy, onclick: move |_| start("repair".into(), json!({})), Icon { name: "wrench" } "Repair" } }
                    }
                },
                for p in pieces.into_iter() {
                    {
                        let id = p["id"].as_str().unwrap_or("").to_string();
                        let state = p["state"].as_str().unwrap_or("").to_string();
                        let detail = p["detail"].as_str().unwrap_or("").to_string();
                        let fix = p["fix"].as_str().unwrap_or("").to_string();
                        let name = p["title"].as_str().unwrap_or("").to_string();
                        let line = terse(&detail);
                        let (word, tone) = match state.as_str() { "ok" => ("Ready", "success"), "warn" => ("Optional", "warning"), "stale" => ("Update", "warning"), _ => ("Needed", "error") };
                        let action: Element = if busy { rsx! {} } else {
                            let (i2, s2) = (id.clone(), state.clone());
                            match (id.as_str(), state.as_str()) {
                                ("swift", "missing" | "stale") => rsx! { Tip { text: format!("Swift {swift} from swift.org · 1.1 GB"), button { class: "btn sm", "aria-label": "Install {name}", onclick: move |_| start("swift".into(), json!({})), Icon { name: "download" } "Install" } } },
                                ("xtool", s) if s != "ok" => rsx! { Tip { text: "xtool, rcodesign, ipsw, pymobiledevice3 · about 7 min", button { class: "btn sm", "aria-label": if s2 == "missing" { format!("Install {name}") } else { format!("Update {name}") }, onclick: move |_| start("toolchain".into(), json!({})), Icon { name: "download" } if s2 == "missing" { "Install" } else { "Update" } } } },
                                ("sysroot", s) if s != "ok" => rsx! { Tip { text: "From an iPhone or Apple's iOS update · about 7 GB while it builds", button { class: "btn sm", "aria-label": "Install {name}", onclick: move |_| start("toolchain".into(), json!({})), Icon { name: "download" } "Install" } } },
                                ("cocoapods", s) if s != "ok" => rsx! { Tip { text: "Ruby and CocoaPods · 70 MB", button { class: "btn sm", "aria-label": if s2 == "stale" { format!("Update {name}") } else { format!("Install {name}") }, onclick: move |_| start("cocoapods".into(), json!({})), Icon { name: "download" } if s2 == "stale" { "Update" } else { "Install" } } } },
                                ("tools", _) => rsx! { Tip { text: "Rewritten for this x86Sim · nothing downloaded", button { class: "btn sm", "aria-label": "Update {name}", onclick: move |_| start("repair".into(), json!({})), Icon { name: "refresh-cw" } "Update" } } },
                                ("swiftbuild", s) if s != "ok" => rsx! { Tip { text: "Swift Build for Xcode projects · 220 MB", button { class: "btn sm", "aria-label": "Install {name}", onclick: move |_| start("swiftbuild".into(), json!({})), Icon { name: "download" } "Install" } } },
                                (i, s) if s != "ok" && tools.iter().any(|t| t == i) => rsx! { button { class: "btn sm", "aria-label": "Install {name}", onclick: move |_| start(i2.clone(), json!({})), Icon { name: "download" } "Install" } },
                                ("device", s) if s != "ok" && fix.contains("account login") => rsx! { Tip { text: "Settings › Apple Account", button { class: "btn outline sm", onclick: move |_| go(crate::Route::Settings {}), Icon { name: "log-in" } "Sign in" } } },
                                ("packages", "missing") => { let f = fix.clone(); rsx! { Tip { text: fix.clone(), button { class: "btn outline sm", onclick: move |_| copy(f.clone()), Icon { name: "copy" } "Copy command" } } } }
                                _ => rsx! {},
                            }
                        };
                        let xp = xip_path.clone();
                        rsx! {
                            Row { key: "{id}", item: true, icon: icon_of(&id), title: p["title"].as_str().unwrap_or("").to_string(), detail: line.clone(), tip: if line == detail { String::new() } else { detail.clone() },
                                trailing: rsx! { Badge { tone, "{word}" } {action} },
                                below: (if id == "sdk" && state != "ok" { rsx! {
                                    form { class: "flex flex-wrap items-center gap-2", onsubmit: move |e| { e.prevent_default(); start("sdk".into(), json!({"xip": xp.trim()})) },
                                        input { class: "input sm min-w-0 flex-1", "aria-label": "Xcode .xip path", autocomplete: "off", spellcheck: "false", placeholder: "/path/to/Xcode_27.xip…", value: "{xip_path}", oninput: move |e| xip.set(Some(e.value())) }
                                        Tip { text: "From Xcode's .xip on this machine · about 3 GB", button { class: "btn sm", r#type: "submit", disabled: xip_path.trim().is_empty() || busy, "Build SDK" } }
                                    }
                                } } else { rsx! {} })
                            }
                        }
                    }
                }
            }
            if job.is_object() {
                Section {
                    {
                        let kind = job["kind"].as_str().unwrap_or("").to_string();
                        let rc = job["rc"].as_i64();
                        let jicon: &'static str = if busy { "hourglass" } else { "terminal" };
                        let title = if busy { format!("Installing: {kind}") } else if rc == Some(0) { format!("Finished: {kind}") } else { format!("Stopped: {kind} · exit {}", rc.unwrap_or(-1)) };
                        let last = job["last"].as_str().unwrap_or("").trim_matches(|c| c == '=' || c == ' ').to_string();
                        let step = job["step"].as_str().unwrap_or("").to_string();
                        let detail = if step.is_empty() || step == last { last } else { format!("{step} · {last}") };
                        rsx! {
                            Row { icon: jicon, title, detail,
                                trailing: rsx! {
                                    if busy { button { class: "btn outline sm", r#type: "button", "aria-label": "Cancel the {kind} setup", onclick: move |_| { spawn(async move { if let Err(e) = api::post("/api/hub/develop/cancel", json!({})).await { toast_err(e) } data.reload(); }); }, "Cancel" } }
                                    if v["sign_in_expired"] == true { Tip { text: "Settings › Apple Account", button { class: "btn sm", onclick: move |_| go(crate::Route::Settings {}), Icon { name: "log-in" } "Sign in again" } } }
                                    button { class: "btn outline sm", r#type: "button", "aria-expanded": "{show_log()}", "aria-controls": "dev-log", onclick: move |_| show_log.set(!show_log()), if show_log() { "Hide log" } else { "Show log" } }
                                },
                                below: rsx! {
                                    div { class: "flex flex-col gap-2",
                                        if busy { Bar { value: Some(job["progress"].as_f64().unwrap_or(0.0).max(0.03)), label: "Setting up {kind}" } }
                                        if show_log() { pre { id: "dev-log", tabindex: "0", role: "log", "aria-label": "Setup log", "aria-live": "off", class: "max-h-64 overflow-auto rounded-lg bg-zinc-100 dark:bg-zinc-800 p-3 font-mono text-[11px] leading-relaxed whitespace-pre-wrap", "{log}" } }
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
