//! Share (the server's owner): a new link (one device or all, watch only or watch and drive, how long) and the links
//! handed out. Every link carries a token; the hub itself stays on this machine unless a tunnel is on: the tunnels
//! (Tailscale, Funnel, Cloudflare) are Settings › Remote access (RemoteAccess).
use crate::api;
use crate::fmt;
use crate::hub;
use crate::poll::use_poll;
use crate::ui::*;
use crate::{go, Route};
use dioxus::prelude::*;
use serde_json::{json, Value};

fn kind_label(k: &str) -> &str {
    match k { "local" => "This machine", "lan" => "Local network", "tailscale" => "Tailscale", "funnel" => "Funnel", "cloudflared" => "Cloudflare", o => o }
}

fn role_label(r: &str) -> &'static str {
    match r { "control" => "Watch and drive", "agent" => "AI agent, everything", "agent-devices" => "AI agent, devices", _ => "Watch only" }
}

fn role_icon(r: &str) -> &'static str {
    match r { "control" => "hand", "agent" | "agent-devices" => "bot", _ => "eye" }
}

fn is_agent(r: &str) -> bool {
    r.starts_with("agent")
}

/// A link's own name after its kind ("agent:oauth Claude" -> "oauth Claude"; "" for none)
fn link_name(label: &str) -> String {
    label.trim_start_matches("link:").split_once(':').map(|(_, n)| n.trim().to_string()).unwrap_or_default()
}

#[component]
pub fn ShareDialog(phone: Option<String>) -> Element {
    let h = hub();
    let mut share = h.share;
    let mut dev = use_signal(|| phone.clone().unwrap_or_default());
    let mut role = use_signal(|| "view".to_string());
    let mut ttl = use_signal(|| "3600".to_string());
    let mut made = use_signal(|| None::<Value>);
    let mut err = use_signal(String::new);
    let links = use_poll::<Vec<Value>>(|| Some("/api/links".into()), 60_000);
    let phones = h.phones.read().clone();
    let name = { let phones = phones.clone(); move |id: Option<&str>| match id { Some(i) => phones.iter().find(|p| p.id == i).map(|p| p.name.clone()).unwrap_or(i.to_string()), None => "Every device".to_string() } };
    let make = move || { spawn(async move {
        // a full agent link is for every device
        let phone = if dev().is_empty() || role() == "agent" { Value::Null } else { Value::String(dev()) };
        match api::post("/api/links", json!({"phone": phone, "role": role(), "ttl_s": ttl().parse::<u64>().unwrap_or(3600)})).await {
            Ok(v) => { made.set(Some(v)); err.set(String::new()); }
            Err(e) => { err.set(e.message.clone()); toast_err(e) }
        }
        links.reload();
    }); };
    let mut items = vec![PickItem::new("", "Every device")];
    items.extend(phones.iter().map(|p| PickItem::new(p.id.clone(), match &p.pair { Some(pr) => format!("{} + {}", p.name, pr.peer_name), None => p.name.clone() })));
    let m = made();
    let best_url = m.as_ref().and_then(|m| m["urls"].as_array().and_then(|u| u.iter().find(|x| x["kind"] != "local").or(u.first()).and_then(|x| x["url"].as_str().map(String::from)))).unwrap_or_default();
    let qr = api::with_token(&format!("/api/qr.svg?text={}", api::enc(&best_url)));
    let best = m.as_ref().and_then(|m| m["urls"].as_array().and_then(|u| u.iter().find(|x| x["kind"] != "local").or(u.first()).cloned()));
    rsx! {
        Modal { title: "Share", wide: true, onclose: move |_| share.set(None), onsubmit: move |_| make(),
            div { class: "flex flex-col gap-5 pb-4",
                section { class: "flex flex-col gap-3", "aria-labelledby": "share-new",
                    h3 { id: "share-new", class: "text-sm font-semibold", "New link" }
                    // what the link may do first: it decides whether a device applies
                    Pick { items: vec![
                            PickItem::new("view", "Watch only"),
                            PickItem::new("control", "Watch and drive"),
                            PickItem::new("agent-devices", "AI agent: devices"),
                            PickItem::new("agent", "AI agent: everything"),
                        ], value: role(), label: "Access", class: "w-full min-w-0", autofocus: true, onchange: move |v| role.set(v) }
                    div { class: "grid gap-2 sm:grid-cols-2",
                        Pick { items, value: if role() == "agent" { String::new() } else { dev() }, label: "Device", disabled: role() == "agent", class: "w-full min-w-0", onchange: move |v| dev.set(v) }
                        Pick { items: [("900", "15 min"), ("3600", "1 hour"), ("28800", "8 hours"), ("86400", "1 day"), ("604800", "1 week")].iter().map(|(v, l)| PickItem::new(*v, format!("Expires in {l}"))).collect(), value: ttl(), label: "Expires", class: "w-full min-w-0", onchange: move |v| ttl.set(v) }
                    }
                    div { class: "flex justify-end",
                        button { class: "btn", r#type: "submit", Icon { name: "link" } "Make link" }
                    }
                    if !err().is_empty() { ErrorLine { text: err() } }
                    if let Some(m) = m.clone().filter(|m| is_agent(m["role"].as_str().unwrap_or(""))) {
                        AgentMade { made: m.clone(), name: name(m["phone"].as_str()) }
                    } else if let (Some(m), Some(b)) = (m.clone(), best) {
                        div { class: "flex gap-3 rounded-lg border p-3", role: "status",
                            Tip { text: format!("Scan to open {}", b["url"].as_str().unwrap_or("")),
                                img { class: "size-28 shrink-0 rounded bg-white p-1", alt: "QR code of the link", width: "112", height: "112", src: "{qr}" }
                            }
                            div { class: "flex min-w-0 flex-1 flex-col gap-2 text-xs",
                                span { b { "{role_label(m[\"role\"].as_str().unwrap_or(\"\"))}" } " · {name(m[\"phone\"].as_str())} · until {fmt::when(m[\"expires\"].as_f64().unwrap_or(0.0))}" }
                                ul { class: "flex flex-col gap-2",
                                    for x in m["urls"].as_array().cloned().unwrap_or_default() {
                                        {
                                            let url = x["url"].as_str().unwrap_or("").to_string();
                                            let kind = kind_label(x["kind"].as_str().unwrap_or("")).to_string();
                                            let u2 = url.clone();
                                            rsx! {
                                                li { key: "{url}", class: "flex items-center gap-2",
                                                    span { class: "rounded border px-1.5 py-0.5 text-xs text-zinc-600 dark:text-zinc-400", "{kind}" }
                                                    Tip { text: url.clone(), class: "min-w-0 flex-1 truncate", code { "{url}" } }
                                                    button { class: "btn outline xs", r#type: "button", "aria-label": "Copy the {kind} link", onclick: move |_| copy(u2.clone()), Icon { name: "copy" } "Copy" }
                                                }
                                            }
                                        }
                                    }
                                }
                                if m["urls"].as_array().is_some_and(|u| u.iter().all(|x| x["kind"] == "local")) {
                                    div { class: "flex flex-wrap items-center gap-2",
                                        span { class: "text-zinc-600 dark:text-zinc-400", "This machine only" }
                                        Tip { text: "A tunnel makes links reach other machines",
                                            button { class: "btn outline xs", r#type: "button", onclick: move |_| { share.set(None); go(Route::Settings {}); }, Icon { name: "globe" } "Remote access" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                AgentSessions {}
                section { class: "flex flex-col gap-2", "aria-labelledby": "share-made",
                    h3 { id: "share-made", class: "flex items-baseline gap-2 text-sm font-semibold", "Links made"
                        if let Some(n) = links.get().map(|l| l.len()).filter(|n| *n > 0) { span { class: "text-xs font-normal tabular-nums text-zinc-600 dark:text-zinc-400", "{n}" } }
                    }
                    match links.get() {
                        None => rsx! { div { class: "rounded-lg border p-3", Busy { text: "Reading…" } } },
                        Some(l) if l.is_empty() => rsx! { div { class: "rounded-lg border p-3 text-sm text-zinc-600 dark:text-zinc-400", "No links yet" } },
                        Some(l) => rsx! {
                            ul { class: "divide-y rounded-lg border",
                                for x in l {
                                    {
                                        let id = x["id"].as_str().unwrap_or("").to_string();
                                        let until = match x["expires"].as_f64() { Some(e) => format!("until {}", fmt::when(e)), None => "until the server stops".into() };
                                        let what = format!("{} · {} · {until}", role_label(x["role"].as_str().unwrap_or("")), name(x["phone"].as_str()));
                                        rsx! {
                                            li { key: "{id}", class: "flex items-center gap-3 px-3 py-2.5 text-sm",
                                                Icon { name: role_icon(x["role"].as_str().unwrap_or("")), class: "size-4 text-zinc-600 dark:text-zinc-400" }
                                                div { class: "min-w-0 flex-1",
                                                    div { "{role_label(x[\"role\"].as_str().unwrap_or(\"\"))}"
                                                        if !link_name(x["label"].as_str().unwrap_or("")).is_empty() { span { class: "text-zinc-600 dark:text-zinc-400", " · {link_name(x[\"label\"].as_str().unwrap_or(\"\"))}" } }
                                                    }
                                                    div { class: "truncate text-xs text-zinc-600 dark:text-zinc-400", "{name(x[\"phone\"].as_str())} · {until}" }
                                                }
                                                button { class: "btn danger-outline xs", r#type: "button", "aria-label": "Revoke the link {what}",
                                                    onclick: move |_| { let id = id.clone(); spawn(async move { if let Err(e) = api::post("/api/links/revoke", json!({"id": id})).await { toast_err(e) } else { toast("Link revoked") } links.reload(); }); },
                                                    "Revoke"
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        },
                    }
                }
            }
        }
    }
}

/// Settings › Remote access: the tunnels that make links reach other machines (each one's scope beside its name, how
/// it works in its tooltip; its address while it is up)
#[component]
pub fn RemoteAccess() -> Element {
    let urls = use_poll::<Value>(|| Some("/api/urls".into()), 3000);
    let mut busy = use_signal(|| None::<String>);
    let tunnel = move |kind: String, on: bool| { spawn(async move {
        busy.set(Some(kind.clone()));
        if let Err(e) = api::post("/api/tunnel", json!({"kind": kind, "on": on})).await { toast_err(e) }
        busy.set(None);
        urls.reload();
    }); };
    let u = urls.get();
    let a = u.as_ref().map(|u| u["available"].clone()).unwrap_or(Value::Null);
    let rows: Vec<(&str, &str, &str, bool, String)> = if a.is_null() { vec![] } else { vec![
        ("tailscale", "Tailscale", "your tailnet only", a["tailscale_ready"] == true, if a["tailscale"] == true { a["tailscale_detail"].as_str().unwrap_or("").to_string() } else { "Not installed".into() }),
        ("funnel", "Funnel", "public", a["tailscale_ready"] == true, "Tailscale Funnel: public, through Tailscale".into()),
        ("cloudflared", "Cloudflare", "public", a["cloudflared"] == true, if a["cloudflared"] == true { "A trycloudflare.com address".into() } else { "Not installed".into() }),
    ] };
    rsx! {
        Section { title: "Remote access", list: true,
            if u.is_none() { li { class: "px-4 py-3", Busy { text: "Looking…" } } }
            for (kind, label, scope, ok, detail) in rows {
                {
                    let t = u.as_ref().and_then(|u| u["tunnels"].as_array().and_then(|ts| ts.iter().find(|x| x["kind"] == kind).cloned()));
                    let tstate = t.as_ref().and_then(|t| t["state"].as_str().map(String::from)).unwrap_or_default();
                    let on = tstate == "up" || tstate == "starting";
                    let starting = busy().as_deref() == Some(kind) || tstate == "starting";
                    let failed = (tstate == "failed").then(|| format!("Failed: {}", t.as_ref().and_then(|t| t["error"].as_str()).unwrap_or("unknown error")));
                    let dot = match tstate.as_str() { "up" => "running", "failed" => "failed", _ if starting => "starting", _ => "off" };
                    let url = t.as_ref().and_then(|t| t["url"].as_str().map(String::from)).filter(|_| tstate == "up");
                    let k = kind.to_string();
                    let any_busy = busy().is_some();
                    let fact = match (&url, starting) { (Some(u), _) => u.clone(), (None, true) => "Starting…".into(), _ => scope.to_string() };
                    rsx! {
                        li { key: "{kind}", class: "flex min-h-12 flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2.5",
                            Dot { state: dot }
                            Tip { text: format!("{detail} · links still need their token"), class: "min-w-0 flex-1 truncate text-sm",
                                label { r#for: "tun-{kind}", "{label}" }
                                span { class: "ms-2 text-xs text-zinc-600 dark:text-zinc-400", "{fact}" }
                            }
                            if let Some(u) = url { button { class: "btn outline xs", r#type: "button", "aria-label": "Copy the {label} address", onclick: move |_| copy(u.clone()), Icon { name: "copy" } "Copy" } }
                            Switch { id: "tun-{kind}", checked: on, disabled: (!ok && !on) || starting || any_busy, onchange: move |v| tunnel(k.clone(), v) }
                            if let Some(f) = failed { div { class: "w-full", ErrorLine { text: f } } }
                        }
                    }
                }
            }
        }
    }
}

/// The MCP clients a new agent link can be added to: (id, name, where the snippet goes, the snippet)
fn agent_setups(url: &str, tok: &str) -> Vec<(&'static str, &'static str, &'static str, String)> {
    let auth = format!("Bearer {tok}");
    let pretty = |v: Value| serde_json::to_string_pretty(&v).unwrap_or_default();
    let headers = json!({"Authorization": auth});
    vec![
        ("claude", "Claude Code", "Terminal", format!("claude mcp add --transport http x86sim {url} --header \"Authorization: {auth}\"")),
        ("codex", "Codex", "~/.codex/config.toml", format!("[mcp_servers.x86sim]\nurl = \"{url}\"\nhttp_headers = {{ Authorization = \"{auth}\" }}")),
        ("gemini", "Gemini CLI", "Terminal", format!("gemini mcp add --transport http x86sim {url} --header \"Authorization: {auth}\"")),
        ("cursor", "Cursor", "~/.cursor/mcp.json", pretty(json!({"mcpServers": {"x86sim": {"url": url, "headers": headers}}}))),
        ("vscode", "VS Code", "Terminal", format!("code --add-mcp '{}'", json!({"name": "x86sim", "type": "http", "url": url, "headers": headers}))),
        ("windsurf", "Windsurf", "~/.codeium/windsurf/mcp_config.json", pretty(json!({"mcpServers": {"x86sim": {"serverUrl": url, "headers": headers}}}))),
        ("zed", "Zed", "~/.config/zed/settings.json", pretty(json!({"context_servers": {"x86sim": {"url": url, "headers": headers}}}))),
        ("cline", "Cline", "cline_mcp_settings.json", pretty(json!({"mcpServers": {"x86sim": {"type": "streamableHttp", "url": url, "headers": headers}}}))),
        ("opencode", "opencode", "opencode.json", pretty(json!({"$schema": "https://opencode.ai/config.json", "mcp": {"x86sim": {"type": "remote", "url": url, "headers": headers}}}))),
        ("desktop", "Claude Desktop", "claude_desktop_config.json", pretty(json!({"mcpServers": {"x86sim": {"command": "npx", "args": ["-y", "mcp-remote", url, "--header", format!("Authorization: {auth}")]}}}))),
    ]
}

/// A new agent link: its MCP address, token and how to add it to an agent (the snippet for the client picked)
#[component]
fn AgentMade(made: Value, name: String) -> Element {
    let tok = made["token"].as_str().unwrap_or("").to_string();
    let url = made["urls"].as_array().and_then(|u| u.iter().find(|x| x["kind"] != "local").or(u.first()).and_then(|x| x["url"].as_str().map(String::from))).unwrap_or_default();
    let mut client = use_signal(|| "claude".to_string());
    let setups = agent_setups(&url, &tok);
    let (_, cname, place, snippet) = setups.iter().find(|s| s.0 == client()).cloned().unwrap_or_else(|| setups[0].clone());
    // on screen the token is shortened; Copy copies it whole
    let short = format!("{}…", tok.chars().take(6).collect::<String>());
    let shown = if tok.is_empty() { snippet.clone() } else { snippet.replace(&tok, &short) };
    let phone = made["phone"].as_str().map(String::from);
    let (t2, u2, c2) = (tok.clone(), url.clone(), snippet.clone());
    let place_icon: &'static str = if place == "Terminal" { "terminal" } else { "code" };
    let where_tip = if place == "Terminal" { "Run it in a terminal".to_string() } else { format!("Add it to {place}") };
    rsx! {
        div { class: "flex flex-col gap-3 rounded-lg border p-3 text-xs", role: "status",
            div { class: "flex items-center gap-2",
                Icon { name: "bot", class: "size-4 text-zinc-600 dark:text-zinc-400" }
                span { class: "min-w-0 flex-1 truncate", b { "{role_label(made[\"role\"].as_str().unwrap_or(\"\"))}" } " · {phone.as_deref().map(|_| name.clone()).unwrap_or_else(|| \"Every device\".into())} · until {fmt::when(made[\"expires\"].as_f64().unwrap_or(0.0))}" }
            }
            dl { class: "grid grid-cols-[auto_1fr_auto] items-center gap-x-2 gap-y-1.5",
                dt { class: "text-zinc-600 dark:text-zinc-400", "MCP" }
                dd { class: "min-w-0", Tip { text: url.clone(), class: "block truncate", code { "{url}" } } }
                dd { button { class: "btn ghost xs", r#type: "button", "aria-label": "Copy the MCP address", onclick: move |_| copy(u2.clone()), Icon { name: "copy" } "Copy" } }
                dt { class: "text-zinc-600 dark:text-zinc-400", "Token" }
                dd { class: "min-w-0 truncate", code { "{short}" } }
                dd { button { class: "btn ghost xs", r#type: "button", "aria-label": "Copy the token", onclick: move |_| copy(t2.clone()), Icon { name: "copy" } "Copy" } }
            }
            div { class: "flex flex-col gap-2 border-t pt-3",
                div { class: "flex flex-wrap items-center gap-2",
                    label { r#for: "share-client", class: "text-zinc-600 dark:text-zinc-400", "Add to" }
                    Pick { id: "share-client", items: setups.iter().map(|s| PickItem::new(s.0, s.1)).collect(), value: client(), class: "sm min-w-0 flex-1 sm:flex-none", onchange: move |v| client.set(v) }
                    Tip { text: where_tip, class: "min-w-0 flex-1 truncate text-zinc-600 dark:text-zinc-400", Icon { name: place_icon, class: "me-1 inline size-3.5 align-[-2px]" } "{place}" }
                    button { class: "btn outline xs", r#type: "button", "aria-label": "Copy the {cname} setup", onclick: move |_| copy(c2.clone()), Icon { name: "copy" } "Copy" }
                }
                pre { class: "rounded-md bg-zinc-100 p-2.5 font-mono text-xs leading-relaxed whitespace-pre-wrap break-all text-zinc-950 dark:bg-zinc-800 dark:text-zinc-50", "{shown}" }
            }
        }
    }
}

/// The agents connected over MCP now, and their last calls
#[component]
fn AgentSessions() -> Element {
    let sessions = use_poll::<Vec<Value>>(|| Some("/api/mcp/sessions".into()), 5000);
    let audit = use_poll::<Value>(|| Some("/api/mcp/audit?n=12".into()), 5000);
    let list = sessions.get().unwrap_or_default();
    let calls: Vec<Value> = audit.get().and_then(|a| a["entries"].as_array().cloned()).unwrap_or_default().into_iter().filter(|e| e.get("tool").is_some()).rev().take(8).collect();
    if list.is_empty() && calls.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "flex flex-col gap-2", "aria-labelledby": "share-agents",
            // none connected: a word beside the title, not an empty box
            h3 { id: "share-agents", class: "flex items-baseline gap-2 text-sm font-semibold", "Agents"
                if list.is_empty() { span { class: "text-xs font-normal text-zinc-600 dark:text-zinc-400", "None connected" } }
            }
            if list.is_empty() {
            } else {
                ul { class: "divide-y rounded-lg border",
                    for (i, x) in list.iter().enumerate() {
                        li { key: "{i}", class: "flex items-center gap-3 px-3 py-2.5 text-sm",
                            div { class: "min-w-0 flex-1",
                                div { class: "truncate", "{x[\"who\"].as_str().unwrap_or(\"\")}" }
                                div { class: "truncate text-xs tabular-nums text-zinc-600 dark:text-zinc-400",
                                    "{x[\"scope\"].as_str().unwrap_or(\"\")} · {x[\"calls\"].as_u64().unwrap_or(0)} running · {x[\"pool_devices\"].as_u64().unwrap_or(0)} pool devices · idle {x[\"idle_s\"].as_u64().unwrap_or(0)} s"
                                }
                            }
                        }
                    }
                }
            }
            if !calls.is_empty() {
                Fold { id: "share-calls", title: "Recent calls",
                    ul { class: "flex flex-col gap-1 px-1 py-2 text-xs",
                        for (i, c) in calls.iter().enumerate() {
                            li { key: "{i}", class: "flex min-w-0 items-center gap-2",
                                Badge { tone: if c["ok"].as_bool() == Some(true) { "green" } else { "red" }, if c["ok"].as_bool() == Some(true) { "ok" } else { "failed" } }
                                code { "{c[\"tool\"].as_str().unwrap_or(\"\")}" }
                                span { class: "min-w-0 flex-1 truncate text-zinc-600 dark:text-zinc-400",
                                    "{c[\"phone\"].as_str().unwrap_or(\"\")} · {c[\"who\"].as_str().unwrap_or(\"\")} · {fmt::when(c[\"t\"].as_f64().unwrap_or(0.0))}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
