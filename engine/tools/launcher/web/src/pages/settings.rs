//! Settings: the hub (appearance, open on start), the Apple Account, updates, limits, remote access (tunnels), this
//! computer (GPU helpers, disk use). The Apple ID and password go to this machine's own server only (core share/hub/account.rs):
//! the section shows only in this machine's browser.
use crate::api;
use crate::fmt;
use crate::hub;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn acct_icon(expired: bool) -> &'static str {
    if expired { "user-round" } else { "user-round-check" }
}

pub async fn save_hub(b: Value) {
    if let Err(e) = api::post("/api/hub/settings", b).await {
        toast_err(e);
    }
}

#[component]
pub fn Settings() -> Element {
    let h = hub();
    let data = use_poll::<Value>(|| Some("/api/hub/settings".into()), 2000);
    let save = move |b: Value| { spawn(async move { save_hub(b).await; data.reload(); }); };
    let upd = move |what: &'static str| { spawn(async move {
        if let Err(e) = api::post(&format!("/api/hub/update/{what}"), json!({})).await { toast_err(e) }
        data.reload();
    }); };
    let Some(v) = data.get() else { return rsx! { Page { PageHeader { title: "Settings" } Busy { text: "Reading…" } } } };
    let hs = &v["hub"];
    let u = &v["update"];
    // the Apple Account: this machine's browser, or the owner on their tailnet
    let account = h.hub.read().as_ref().is_some_and(|s| s.account || s.local);
    let sizes = v["sizes"].as_array().cloned().unwrap_or_default();
    let max = sizes.iter().filter_map(|s| s["bytes"].as_f64()).fold(1.0, f64::max);
    let free_gb = v["disk"]["free_gb"].as_f64().unwrap_or(0.0);
    let free = if free_gb >= 1000.0 { format!("{:.1} TB", free_gb / 1000.0) } else { format!("{} GB", free_gb.round()) };
    let gpu = v["gpu_helpers"].as_u64().unwrap_or(0);
    let phase = u["phase"].as_str().unwrap_or("").to_string();
    let tag = u["release"]["tag"].as_str().unwrap_or("").to_string();
    let version = u["version"].as_str().unwrap_or("").to_string();
    let supported = u["supported"] == true;
    let vline = match phase.as_str() {
        "checking" => "Checking…".to_string(),
        "up-to-date" => format!("{version} · Up to date"),
        "available" => format!("{tag} available"),
        "downloading" => format!("Downloading {tag}…"),
        "ready" => format!("{tag} ready · Restart to use"),
        _ => version.clone(),
    };
    let measuring = v["measuring"] == true;
    rsx! {
        Page {
            PageHeader { title: "Settings" }
            Section { title: "Hub",
                FormRow { label: "Appearance", tip: "System follows the desktop's light or dark setting",
                    Seg { items: seg_items(&[("system", "System"), ("dark", "Dark"), ("light", "Light")]), value: hs["appearance"].as_str().unwrap_or("system").to_string(), label: "Appearance", onchange: move |a: String| save(json!({"appearance": a})) }
                }
                FormRow { label: "Open a device when it starts", for_id: "set-open", Switch { id: "set-open", checked: hs["open_on_start"] == true, onchange: move |b: bool| save(json!({"open_on_start": b})) } }
            }
            if account { AccountSection {} } else {
                Section { title: "Apple Account", div { class: "px-4 py-3 text-sm text-zinc-600 dark:text-zinc-400", Tip { text: "Apple ID sign-in stays on the machine x86Sim runs on and your tailnet", "This machine's browser or your tailnet only" } } }
            }
            Section { title: "Updates",
                FormRow { label: "Check for updates", tip: if supported { "At start and every 6 hours" } else { "AppImage only" }, for_id: "set-upd",
                    Switch { id: "set-upd", checked: hs["check_updates"] == true, disabled: !supported, onchange: move |b: bool| save(json!({"check_updates": b})) }
                }
                if supported {
                    FormRow { label: "Channel", tip: "Pre-release adds test builds, which may break things",
                        Seg { items: seg_items(&[("stable", "Stable"), ("pre", "Pre-release")]), value: u["channel"].as_str().unwrap_or("stable").to_string(), label: "Channel", onchange: move |c: String| save(json!({"channel": c})) }
                    }
                }
                FormRow { label: "Version",
                    span { class: "text-sm text-zinc-600 dark:text-zinc-400", role: "status", "{vline}" }
                    if supported {
                        if phase == "available" { Tip { text: "Replaces this AppImage; devices and data stay", button { class: "btn sm", r#type: "button", onclick: move |_| upd("download"), Icon { name: "download" } "Update to {tag}" } } }
                        else if phase == "ready" { Tip { text: "Restarts x86Sim; running devices keep running", button { class: "btn sm", r#type: "button", onclick: move |_| upd("restart"), Icon { name: "refresh-cw" } "Restart for {tag}" } } }
                        else { Tip { text: "Look for a newer release now", button { class: "btn outline sm", r#type: "button", "aria-label": "Check for updates now", disabled: phase == "checking" || phase == "downloading", onclick: move |_| upd("check"), Icon { name: "refresh-cw" } "Check now" } } }
                    }
                }
                if phase == "downloading" { div { class: "px-4 pb-3", Bar { value: u["progress"].as_f64(), label: "Downloading {tag}" } } }
                if let Some(e) = u["error"].as_str() { div { class: "px-4 pb-3", ErrorLine { text: e.to_string() } } }
            }
            crate::pages::limits::LimitsSection {}
            crate::pages::share::RemoteAccess {}
            Section { title: "This computer",
                FormRow { label: "GPU helpers", tip: "Metal on Vulkan (mtlvk); one may serve several devices",
                    span { class: "text-sm text-zinc-600 dark:text-zinc-400", if gpu > 0 { "{gpu} running" } else { "None running" } }
                }
                FormRow { label: "Disk use", tip: v["disk"]["path"].as_str().unwrap_or("").to_string(),
                    span { class: "text-sm tabular-nums text-zinc-600 dark:text-zinc-400", "{free} free" }
                    Tip { text: "Size of each cache and device",
                        button { class: "btn outline sm", r#type: "button", "aria-label": "Measure disk use", disabled: measuring, onclick: move |_| { spawn(async move { let _ = api::post("/api/hub/measure", json!({})).await; data.reload(); }); }, Icon { name: "hard-drive" } if measuring { "Measuring…" } else { "Measure" } }
                    }
                }
                if !sizes.is_empty() {
                    ul { class: "flex flex-col gap-1.5 px-4 pt-1 pb-4", "aria-label": "Disk use",
                        for s in sizes {
                            {
                                let b = s["bytes"].as_f64().unwrap_or(0.0);
                                let w = format!("{:.1}%", (b / max * 100.0).max(1.0));
                                rsx! {
                                    li { key: "{s[\"path\"].as_str().unwrap_or(\"\")}",
                                        Tip { text: s["path"].as_str().unwrap_or("").to_string(), class: "block",
                                            div { class: "grid grid-cols-[minmax(0,10rem)_7rem_1fr_4.5rem] items-center gap-3 text-xs",
                                                span { class: "truncate font-medium", "{s[\"name\"].as_str().unwrap_or(\"\")}" }
                                                span { class: "text-zinc-600 dark:text-zinc-400", "{s[\"what\"].as_str().unwrap_or(\"\")}" }
                                                span { class: "h-1 rounded bg-zinc-100 dark:bg-zinc-800", "aria-hidden": "true", span { class: "block h-1 rounded bg-zinc-900 dark:bg-zinc-50", width: "{w}" } }
                                                span { class: "text-right tabular-nums text-zinc-600 dark:text-zinc-400", "{fmt::gb(b)}" }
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

/// Settings › Apple Account: sign in (Apple ID, password, the two-factor code), the session's state, sign out
#[component]
pub fn AccountSection() -> Element {
    let data = use_poll::<Value>(|| Some("/api/hub/account".into()), 1500);
    let mut id = use_signal(|| None::<String>);
    let mut pw = use_signal(String::new);
    // renewal: keep the password in the keyring (None: as it is now); the form also shows to turn it on
    let mut remember = use_signal(|| None::<bool>);
    let mut want_form = use_signal(|| false);
    // Check pressed: busy at once (the server's own "checking" comes with the next poll), at least a moment
    let mut clicked = use_signal(|| false);
    let mut code = use_signal(String::new);
    let post = move |what: &'static str, body: Value| { spawn(async move {
        match api::post(&format!("/api/hub/account/{what}"), body).await {
            Ok(v) => data.set(v),
            Err(e) => toast_err(e),
        }
    }); };
    // a sign-in that ends well closes itself on the server: say so here
    let mut was_running = use_signal(|| false);
    let v = data.get();
    use_effect(move || {
        let v = data.data.read();
        let running = v.as_ref().is_some_and(|v| v["run"].is_object() && v["run"]["done"].is_null());
        if *was_running.peek() && v.as_ref().is_some_and(|v| v["run"].is_null()) {
            toast_kind("Signed in to the Apple Account", "success");
        }
        if *was_running.peek() != running {
            was_running.set(running);
        }
    });
    let Some(v) = v else { return rsx! { Section { title: "Apple Account", div { class: "p-4", Busy { text: "Checking the Apple Account…" } } } } };
    let st = &v["status"];
    let s = if st.is_object() && st["error"].is_null() { Some(st.clone()) } else { None };
    let signed_in = s.as_ref().is_some_and(|s| s["signed_in"] == true);
    let expired = s.as_ref().is_some_and(|s| s["session_ok"] == false);
    let signing_ok = s.as_ref().is_some_and(|s| s["signing_ok"] == true);
    let run = v["run"].clone();
    let busy_run = run.is_object() && run["done"].is_null();
    let renews = s.as_ref().is_some_and(|s| s["renews"] == true);
    let keyring = st["keyring"] == true;
    let renew_error = s.as_ref().and_then(|s| s["renew_error"].as_str()).filter(|e| !e.is_empty()).map(String::from);
    let renew_on = remember().unwrap_or(renews);
    let show_form = (!signed_in || expired || (s.is_some() && !signing_ok) || want_form()) && !busy_run;
    let apple_id = id().unwrap_or_else(|| v["apple_id"].as_str().unwrap_or("").to_string());
    let a2 = apple_id.clone();
    let mut login = move |only: bool| {
        let a = a2.trim().to_string();
        if a.is_empty() || pw().is_empty() { return; }
        let p = pw();
        pw.set(String::new());
        post("login", json!({"apple_id": a, "password": p, "signing": true, "signing_only": only, "remember": remember().unwrap_or(renews)}));
        want_form.set(false);
    };
    let mut l2 = login.clone();
    let prompt = run["waiting"]["code"].clone();
    let choice = run["waiting"]["choice"].clone();
    let len = prompt["length"].as_u64().filter(|n| *n > 0).unwrap_or(6);
    let sent = prompt["sent"].as_str().unwrap_or("").to_string();
    let what = match sent.as_str() { "sms" => format!("Code texted to {}", prompt["sms_to"].as_str().unwrap_or("")), "xtool" => "Code for xtool's sign-in".into(), _ => "Code from your Apple devices".into() };
    let phones = prompt["phones"].as_array().cloned().unwrap_or_default();
    let mut verify = move || {
        let c = code().trim().to_string();
        if !c.is_empty() {
            code.set(String::new());
            post("code", json!({"code": c}));
        }
    };
    let mut v2 = verify;
    // what the sign-in is doing, for a screen reader (the visible line changes in place)
    let announce = if prompt.is_object() {
        if prompt["retry"] == true { "Wrong code. ".to_string() + &what } else { what.clone() }
    } else if choice.is_object() {
        choice["title"].as_str().unwrap_or("").to_string()
    } else if let Some(e) = run["error"].as_str() {
        e.to_string()
    } else if run.is_object() {
        run["last"].as_str().unwrap_or("Contacting Apple…").to_string()
    } else {
        String::new()
    };
    let retry = prompt["retry"] == true;
    rsx! {
        Section { title: "Apple Account",
            actions: rsx! { Tip { text: "Ask Apple whether the session still works",
                CheckButton { label: "Check", class: "btn outline sm", aria_label: "Check the Apple Account", busy: clicked() || v["checking"] == true,
                    onclick: move |_| {
                        clicked.set(true);
                        post("check", json!({}));
                        spawn(async move { gloo_timers::future::TimeoutFuture::new(1500).await; clicked.set(false); });
                    }
                }
            } },
            SrOnly { text: announce, live: true }
            if let Some(e) = st["error"].as_str() { div { class: "px-4 py-3", ErrorLine { text: e.to_string() } } }
            if let Some(s) = s.clone().filter(|_| signed_in) {
                Row { icon: acct_icon(s["expired"] == true), title: s["apple_id"].as_str().unwrap_or("").to_string(),
                    detail: format!("Signed in {}{}", s["signed_in_on"].as_str().unwrap_or(""), if expired && s["expired"] != true { " · Not working" } else { "" }),
                    tip: if s["store"] == "keyring" { "Kept in the Secret Service keyring" } else { "Kept in a 0600 file in ~/.config/x86sim" },
                    trailing: rsx! {
                        if s["expired"] == true { Badge { tone: "warning", "Expired" } }
                        Tip { text: "Forgets the session; xtool's sign-in stays", button { class: "btn outline sm", r#type: "button", onclick: move |_| post("logout", json!({})), "Sign out" } }
                    }
                }
                Row { icon: "download", title: "Developer downloads",
                    trailing: rsx! { Badge { tone: if s["downloads"] == "ok" { "success" } else { "warning" }, tip: if s["downloads"] == "ok" { String::new() } else { s["downloads"].as_str().unwrap_or("").to_string() }, if s["downloads"] == "ok" { "Ready" } else if s["expired"] == true { "Expired" } else { "Check" } } }
                }
                Row { icon: "hammer", title: "Signing (xtool)", detail: s["signing_line"].as_str().unwrap_or("").to_string(), tip: s["signing"].as_str().unwrap_or("").to_string(),
                    trailing: rsx! { Badge { tone: if signing_ok { "success" } else { "warning" }, if signing_ok { "Ready" } else { "Off" } } }
                }
                Row { icon: "clock", title: "Renewal",
                    tip: if renews { "The password is in the Secret Service keyring: when Apple ends the session (about daily) the hub signs in again. A two-factor code is needed again once this computer's trust runs out" } else { "Apple ends sign-ins after about a day · On its own: keeps the password in the Secret Service keyring and signs in again" },
                    detail: match (renews, s["trusted_until"].as_str().filter(|t| !t.is_empty())) {
                        (true, Some(t)) => format!("On its own · No code until {t}"),
                        (true, None) => "On its own · Needs a sign-in with a code".into(),
                        (false, Some(t)) => format!("By hand · No code until {t}"),
                        (false, None) => "By hand · Password and code".into(),
                    },
                    trailing: rsx! {
                        Tip { text: if keyring { "" } else { "Needs the Secret Service keyring" },
                            Switch { checked: renews || want_form(), label: "Renewal", disabled: !keyring,
                                onchange: move |on: bool| if on { remember.set(Some(true)); want_form.set(true) } else { remember.set(Some(false)); want_form.set(false); post("renew", json!({"on": false})) } }
                        }
                    },
                    below: (if let Some(e) = renew_error.clone() { rsx! { ErrorLine { text: format!("Renewal: {e}") } } } else { rsx! {} })
                }
            } else if st.is_null() { div { class: "px-4 py-3", Busy { text: "Checking the Apple Account…" } } }
            if !signed_in && !run.is_object() && st["error"].is_null() && !st.is_null() { div { class: "px-4 py-3 text-sm text-zinc-600 dark:text-zinc-400", "Not signed in" } }
        }
        // the sign-in: a card of its own under the account's state
        // the sign-in's progress (code, choice, error) takes the form's place in the same card: it never moves
        if show_form || run.is_object() {
            Section { title: if expired { "Sign in again" } else { "Sign in" },
            if run.is_object() {
                Row { icon: "log-in", title: "Signing in", detail: run["last"].as_str().unwrap_or("Contacting Apple…").to_string(),
                    trailing: (if !run["done"].is_null() { rsx! { button { class: "btn outline xs", r#type: "button", "aria-label": "Close the sign-in", onclick: move |_| post("dismiss", json!({})), "Close" } } } else { rsx! {} }),
                    below: (if prompt.is_object() {
                        rsx! {
                            div { class: "flex flex-col gap-2",
                                if retry { span { id: "acct-code-err", class: "text-xs text-red-700 dark:text-red-400", "Wrong code" } }
                                label { id: "acct-code-what", r#for: "acct-code", class: "text-xs text-zinc-600 dark:text-zinc-400", "{what}" }
                                div { class: "flex flex-wrap items-center gap-2",
                                    input { id: "acct-code", class: "input w-40 text-center font-mono tracking-[0.4em]", inputmode: "numeric", autocomplete: "one-time-code", maxlength: "{len}", placeholder: "{\"0\".repeat(len as usize)}", autofocus: true,
                                        "aria-invalid": "{retry}", "aria-describedby": if retry { Some("acct-code-err") } else { None },
                                        value: "{code}",
                                        oninput: move |e| { let c: String = e.value().chars().filter(|c| c.is_ascii_digit()).collect(); let full = c.len() as u64 == len; code.set(c); if full { v2() } },
                                        onkeydown: move |e| if e.key() == Key::Enter { verify() } }
                                    button { class: "btn sm", r#type: "button", disabled: code().trim().is_empty(), onclick: move |_| { let c = code().trim().to_string(); code.set(String::new()); post("code", json!({"code": c})); }, "Verify" }
                                }
                                if sent != "xtool" && !phones.is_empty() {
                                    div { class: "flex flex-wrap items-center gap-2 text-xs text-zinc-600 dark:text-zinc-400", role: "group", "aria-label": "Text the code to", "Text it to"
                                        for ph in phones { { let pid = ph["id"].as_u64().unwrap_or(0); let num = ph["number"].as_str().unwrap_or("").to_string(); rsx! { button { key: "{pid}", class: "btn outline xs", r#type: "button", "aria-label": "Text the code to {num}", onclick: move |_| post("code", json!({"sms": pid})), "{num}" } } } }
                                    }
                                }
                            }
                        }
                    } else if choice.is_object() {
                        rsx! {
                            div { class: "flex flex-col gap-2",
                                span { class: "text-xs text-zinc-600 dark:text-zinc-400", "{choice[\"title\"].as_str().unwrap_or(\"\")}" }
                                div { class: "flex flex-wrap gap-2", role: "group", "aria-label": "{choice[\"title\"].as_str().unwrap_or(\"\")}",
                                    for (i, o) in choice["options"].as_array().cloned().unwrap_or_default().into_iter().enumerate() { button { key: "{i}", class: "btn outline sm", r#type: "button", onclick: move |_| post("choice", json!({"i": i})), "{o.as_str().unwrap_or(\"\")}" } }
                                }
                            }
                        }
                    } else if run["done"].is_null() { rsx! { Bar { value: None, label: "Signing in" } } }
                    else if let Some(e) = run["error"].as_str() { rsx! { ErrorLine { text: e.to_string() } } }
                    else { rsx! {} })
                }
            }
                // the device-signing sign-in (xtool) always comes with it
                if show_form { form { id: "acct-form", class: "divide-y", autocomplete: "on", onsubmit: move |e| { e.prevent_default(); login(false) },
                    FormRow { label: "Apple ID", tip: "Any free Apple ID", for_id: "acct-id",
                        input { id: "acct-id", class: "input w-full sm:w-64", r#type: "email", name: "username", spellcheck: "false", required: true, autocomplete: "username", placeholder: "you@example.com", value: "{apple_id}", oninput: move |e| id.set(Some(e.value())) }
                    }
                    FormRow { label: "Password", tip: "Sent only to this machine's x86Sim, which turns it into Apple's SRP proof; never stored or logged", for_id: "acct-pw",
                        input { id: "acct-pw", class: "input w-full sm:w-64", r#type: "password", required: true, name: "password", autocomplete: "current-password", value: "{pw}", oninput: move |e| pw.set(e.value()) }
                    }
                    FormRow { label: "Renew on its own", for_id: "acct-renew",
                        tip: if keyring { "Keeps the password in the Secret Service keyring and signs in again when Apple ends the session (about daily) · Off: the password is never stored" } else { "Needs the Secret Service keyring (the password never goes to a file)" },
                        Switch { id: "acct-renew", checked: renew_on, disabled: !keyring, onchange: move |b| remember.set(Some(b)) }
                    }
                    // its buttons after the fields, where Enter and Tab lead
                    div { class: "flex flex-wrap items-center justify-end gap-2 px-4 py-3",
                        if signed_in && !expired { button { class: "btn outline sm", r#type: "button", disabled: pw().is_empty() || apple_id.trim().is_empty(), onclick: move |_| l2(true), "Sign in xtool only" } }
                        button { class: "btn sm", r#type: "submit", disabled: pw().is_empty() || apple_id.trim().is_empty(), Icon { name: "log-in" } if expired { "Sign in again" } else { "Sign in" } }
                    }
                } }
            }
        }
    }
}
