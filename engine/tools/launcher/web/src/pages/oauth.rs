//! Connect an agent: the owner's consent to an MCP client that signs in with OAuth (claude.ai, ChatGPT ...; core
//! share/mcphttp/oauth.rs). The client, where it returns to and what it asks for; the owner picks what it may do
//! (devices only, optionally one device, or everything), for how long, and allows or denies. The answer sends this
//! tab back to the client.
use crate::api;
use crate::hub;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

#[component]
pub fn Consent(id: String) -> Element {
    let h = hub();
    let id2 = id.clone();
    let req = use_resource(move || {
        let id = id2.clone();
        async move { api::get_json(&format!("/oauth/request/{id}")).await }
    });
    let mut scope = use_signal(|| None::<String>);
    let mut dev = use_signal(String::new);
    let mut ttl = use_signal(|| "604800".to_string());
    let mut busy = use_signal(|| false);
    let mut err = use_signal(String::new);
    let answer = move |approve: bool| {
        let id = id.clone();
        spawn(async move {
            busy.set(true);
            let sc = scope().unwrap_or_else(|| "mcp:devices".into());
            let body = json!({"id": id, "scope": sc, "phone": if sc == "mcp:devices" && !dev().is_empty() { Value::String(dev()) } else { Value::Null }, "ttl_s": ttl().parse::<u64>().unwrap_or(604800)});
            match api::post(if approve { "/oauth/approve" } else { "/oauth/deny" }, body).await {
                Ok(v) => {
                    if let Some(to) = v["redirect"].as_str() {
                        let _ = api::window().location().set_href(to);
                    }
                }
                Err(e) => {
                    err.set(e.message.clone());
                    busy.set(false);
                }
            }
        });
    };
    let answer2 = answer.clone();
    let phones = h.phones.read().clone();
    let r = req.read();
    let body = match &*r {
        None => rsx! { PageHeader { title: "Connect an agent" } Busy { text: "Reading…" } },
        Some(Err(e)) => rsx! {
            PageHeader { title: "Connect an agent" }
            ErrorLine { text: if e.status == 404 { "This request expired or was answered".to_string() } else { e.message.clone() } }
        },
        Some(Ok(v)) => {
            let client = v["client"].as_str().unwrap_or("MCP client").to_string();
            let asked = v["scope"].as_str().unwrap_or("mcp:devices").to_string();
            let sc = scope().unwrap_or_else(|| asked.clone());
            let mut items = vec![PickItem::new("", "Every device")];
            items.extend(phones.iter().map(|p| PickItem::new(p.id.clone(), p.name.clone())));
            rsx! {
                PageHeader { title: "Connect {client}" }
                Section { title: "Request",
                    Facts { class: "px-4 py-3",
                        KV { k: "Client", v: client.clone() }
                        KV { k: "Returns to", v: v["redirect"].as_str().unwrap_or("").to_string(), mono: true }
                        KV { k: "Asks for", v: if asked == "mcp" { "Everything" } else { "Devices only" } }
                    }
                }
                Section { title: "Access",
                    FormRow { label: "Scope", tip: "Devices only: device and app tools, no builds, debugger, sharing or this computer's files. Everything: every tool, as you.",
                        Seg { items: seg_items(&[("mcp:devices", "Devices only"), ("mcp", "Everything")]), value: sc.clone(), label: "Scope", disabled: busy(), onchange: move |v| scope.set(Some(v)) }
                    }
                    if sc == "mcp:devices" {
                        FormRow { label: "Device", for_id: "oauth-dev",
                            Pick { id: "oauth-dev", items, value: dev(), disabled: busy(), onchange: move |v| dev.set(v) }
                        }
                    }
                    FormRow { label: "Expires", for_id: "oauth-ttl",
                        Pick { id: "oauth-ttl", items: [("86400", "In 1 day"), ("604800", "In 1 week"), ("2592000", "In 30 days")].iter().map(|(v, l)| PickItem::new(*v, *l)).collect(), value: ttl(), disabled: busy(), onchange: move |v| ttl.set(v) }
                    }
                }
                if !err().is_empty() { ErrorLine { text: err() } }
                div { class: "flex flex-wrap gap-2",
                    button { class: "btn", r#type: "button", disabled: busy(), "aria-busy": "{busy()}", onclick: move |_| answer(true), Icon { name: "check" } "Allow {client}" }
                    button { class: "btn outline", r#type: "button", disabled: busy(), onclick: move |_| answer2(false), "Deny" }
                }
            }
        }
    };
    rsx! {
        document::Title { "Connect an agent · x86Sim" }
        Page { {body} }
    }
}

/// The owner's sign-in where a page has no token (a link without one, an agent's consent opened on another computer):
/// the owner token, then this page again with it (the server keeps it in a cookie)
#[component]
pub fn SignIn() -> Element {
    let mut tok = use_signal(String::new);
    let fid = use_id("signin");
    rsx! {
        form { class: "mt-4 flex flex-wrap items-center justify-center gap-2",
            onsubmit: move |e| {
                e.prevent_default();
                let t = tok().trim().to_string();
                if t.is_empty() {
                    return;
                }
                let w = api::window();
                let hash = w.location().hash().unwrap_or_default();
                let _ = w.location().set_href(&format!("/?t={}{hash}", api::enc(&t)));
            },
            label { class: "sr-only", r#for: "{fid}", "Owner token" }
            input { id: "{fid}", class: "input w-64", r#type: "password", autocomplete: "current-password", placeholder: "Owner token", value: "{tok}", oninput: move |e| tok.set(e.value()) }
            button { class: "btn", r#type: "submit", Icon { name: "log-in" } "Sign in" }
        }
    }
}
