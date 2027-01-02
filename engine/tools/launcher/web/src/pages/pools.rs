//! The Devices page's pool groups: one per pool (x86sim pool, core pool.rs: devices kept booted for agents) with its
//! values and actions (add a device, give each a watch, start, stop) and a row per member (state, holder, time left,
//! its watch; Release while taken). The page reads the pools (it needs to know who is in one) and passes the filter.
use crate::api;
use crate::fmt;
use crate::hub;
use crate::poll::use_poll;
use crate::ui::*;
use dioxus::prelude::*;
use serde_json::{json, Value};

fn look(m: &Value) -> (&'static str, &'static str) {
    let phase = m["phase"].as_str().unwrap_or("");
    if m["hung"] == true {
        ("Hung", "error")
    } else if m["state"] == "leased" && m["parked"] == true {
        ("Parked", "warning")
    } else if m["state"] == "leased" {
        ("Taken", "info")
    } else if m["state"] == "resetting" {
        ("Resetting", "warning")
    } else if phase.eq_ignore_ascii_case("off") {
        ("Off", "secondary")
    } else if m["ready"] != true {
        ("Booting", "warning")
    } else {
        ("Ready", "success")
    }
}

/// The pools (the hub's state says whether there are any; read on each poll, so a pool made later shows)
pub fn use_pools() -> crate::poll::Poll<Vec<Value>> {
    use_poll::<Vec<Value>>(move || hub().hub.peek().as_ref().is_some_and(|s| s.pools).then(|| "/api/hub/pools".to_string()), 3000)
}

/// Every device in a pool (its members and their watches)
pub fn pooled(list: &[Value]) -> std::collections::HashSet<String> {
    list.iter().flat_map(|s| s["members"].as_array().cloned().unwrap_or_default()).flat_map(|m| [m["id"].as_str().map(String::from), m["watch"]["id"].as_str().map(String::from)]).flatten().collect()
}

/// Filter and sort pool entries before rendering so a non-matching pool is omitted without aborting the entire component.
fn visible_pool_entries(
    list: &[Value],
    visible: &std::collections::HashSet<String>,
    filtering: bool,
    order: &[String],
) -> Vec<(Value, Vec<Value>, Vec<Value>)> {
    let pass = |m: &Value| {
        !filtering
            || [m["id"].as_str(), m["watch"]["id"].as_str()]
                .into_iter()
                .flatten()
                .any(|id| visible.contains(id))
    };
    let rank = |m: &Value| {
        m["id"]
            .as_str()
            .and_then(|id| order.iter().position(|o| o == id))
            .unwrap_or(usize::MAX)
    };
    let mut entries = Vec::with_capacity(list.len());
    for s in list {
        let members = s["members"].as_array().cloned().unwrap_or_default();
        let mut shown: Vec<Value> = members.iter().filter(|m| pass(m)).cloned().collect();
        shown.sort_by_key(|m| rank(m));
        if filtering && shown.is_empty() {
            continue;
        }
        entries.push((s.clone(), members, shown));
    }
    entries
}

/// The pool groups. `visible`: the devices that pass the page's search and type filter (a member passes when it or
/// its watch does); `filtering`: a pool none of whose members passes is left out; `order`: the page's sort, by id;
/// `acted`: a pool action finished (read the pools again)
#[component]
pub fn PoolGroups(list: Vec<Value>, visible: std::collections::HashSet<String>, filtering: bool, order: Vec<String>, acted: EventHandler<()>) -> Element {
    let act = move |p: String, what: &'static str, body: Value| {
        spawn(async move {
            if let Err(e) = api::post(&format!("/api/hub/pools/{}/{what}", api::enc(&p)), body).await {
                toast_err(e);
            }
            acted.call(());
            hub().reload();
        });
    };
    let entries = visible_pool_entries(&list, &visible, filtering, &order);
    rsx! {
        for (s, members, shown) in entries {
            {
                let name = s["pool"].as_str().unwrap_or("").to_string();
                let n = members.len();
                let on = members.iter().filter(|m| !m["phase"].as_str().unwrap_or("").eq_ignore_ascii_case("off")).count();
                let leased = members.iter().filter(|m| m["state"] == "leased").count();
                let busy = s["busy"] == true;
                let room = s["room_for"].as_u64().unwrap_or(0);
                let watch = !s["watch_model"].as_str().unwrap_or("").is_empty();
                let info = [s["model"].as_str().unwrap_or("").to_string(), if n > 0 { format!("{} free", s["free"].as_u64().unwrap_or(0)) } else { String::new() }, if n > 0 { format!("{} each", fmt::mem(s["cost_mb"].as_f64().unwrap_or(0.0))) } else { String::new() }].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
                let (a, b, c, d) = (name.clone(), name.clone(), name.clone(), name.clone());
                rsx! {
                    Group { key: "{name}", title: name.clone(), count: n,
                        actions: rsx! {
                            div { class: "flex flex-wrap items-center gap-2",
                                span { class: "text-xs tabular-nums text-zinc-600 dark:text-zinc-400", "{info}" }
                                if busy { Busy {} }
                                Tip { text: if room > 0 { format!("Make it {} devices", n + 1) } else { "No memory for another device".into() },
                                    button { class: "btn outline xs", r#type: "button", "aria-label": "Add a device to {name}", disabled: busy || room == 0, onclick: move |_| act(a.clone(), "up", json!({"n": n + 1, "watch": watch})), Icon { name: "plus" } "Add" }
                                }
                                if n > 0 && !watch {
                                    Tip { text: "Give each device a paired watch", button { class: "btn outline xs", r#type: "button", "aria-label": "Watches for {name}", disabled: busy, onclick: move |_| act(b.clone(), "up", json!({"n": n, "watch": true})), Icon { name: "watch" } "Watches" } }
                                }
                                if n > on {
                                    Tip { text: "Boot its stopped devices, one at a time, while memory allows", button { class: "btn outline xs", r#type: "button", "aria-label": "Start {name}", disabled: busy, onclick: move |_| act(c.clone(), "up", json!({"n": n, "watch": watch})), Icon { name: "play" } "Start" } }
                                }
                                // nothing running: nothing to stop (no disabled button for it)
                                if on > 0 {
                                    Tip { text: if leased > 0 { "Taken: release it first" } else { "Stop its devices" },
                                        button { class: "btn outline xs", r#type: "button", "aria-label": "Stop {name}", disabled: busy || leased > 0, onclick: move |_| act(d.clone(), "down", json!({})), Icon { name: "square" } "Stop" }
                                    }
                                }
                            }
                        },
                        if members.is_empty() { li { class: "px-4 py-3 text-sm text-zinc-600 dark:text-zinc-400", "No devices" } }
                        for m in shown {
                            {
                                let (l, tone) = look(&m);
                                let id = m["id"].as_str().unwrap_or("").to_string();
                                let phase = m["phase"].as_str().unwrap_or("").to_string();
                                let st = if phase.eq_ignore_ascii_case("off") { "off" } else if m["ready"] == true { "running" } else { "starting" };
                                let left = m["expires_in_ms"].as_i64().map(|ms| ms / 1000).map(|s| format!("{}:{:02} left", s / 60, s.max(0) % 60)).unwrap_or_default();
                                let holder = m["holder"].as_str().map(String::from);
                                let mem = m["memory_mb"].as_f64().unwrap_or(0.0);
                                let p = name.clone();
                                let id2 = id.clone();
                                let phone = m["phone"].as_str().unwrap_or("").to_string();
                                rsx! {
                                    li { key: "{id}", class: "flex min-h-11 flex-wrap items-center gap-3 px-4 py-1.5 text-sm hover:bg-zinc-50 dark:hover:bg-zinc-800/40",
                                        Dot { state: st }
                                        Link { class: "min-w-0 flex-1 truncate font-medium hover:underline", to: crate::Route::phone(&id), "{phone}" }
                                        if let Some(w) = m["watch"]["phone"].as_str() { span { class: "inline-flex items-center gap-1 text-xs text-zinc-600 dark:text-zinc-400", Icon { name: "watch", class: "size-3.5" } span { class: "sr-only", "Watch " } "{w}" } }
                                        if mem > 0.0 { span { class: "text-xs text-zinc-600 dark:text-zinc-400 tabular-nums", "{fmt::mem(mem)}" } }
                                        if let Some(h) = holder { Tip { text: format!("Reset on release: {}", m["reset"].as_str().unwrap_or("none")), span { class: "text-xs text-zinc-600 dark:text-zinc-400", "{h} · {left}" } } }
                                        // the dot already says off / running: a badge only for what needs a look
                                        if l != "Off" && l != "Ready" { Badge { tone, tip: m["note"].as_str().unwrap_or("").to_string(), "{l}" } }
                                        if l == "Off" || l == "Ready" { span { class: "sr-only", "{l}" } }
                                        if m["state"] == "leased" {
                                            {
                                                let parked = m["parked"] == true;
                                                let (id3, what) = (id.clone(), if parked { "unpark" } else { "park" });
                                                rsx! {
                                                    Tip { text: if parked { "Its holder's again" } else { "Stays with its holder until a take waits; then reset and handed over" },
                                                        button { class: "btn outline xs", r#type: "button", "aria-label": if parked { format!("Take back {phone}") } else { format!("Park {phone}") }, disabled: busy,
                                                            onclick: move |_| {
                                                                let id = id3.clone();
                                                                spawn(async move {
                                                                    if let Err(e) = api::post(&api::phone_path(&id, what), json!({})).await {
                                                                        toast_err(e);
                                                                    }
                                                                    acted.call(());
                                                                });
                                                            },
                                                            if parked { "Take back" } else { "Park" }
                                                        }
                                                    }
                                                }
                                            }
                                            Tip { text: "Give it back now; it is reset as its holder asked", button { class: "btn outline xs", r#type: "button", "aria-label": "Release {phone}", disabled: busy, onclick: move |_| act(p.clone(), "release", json!({"id": id2})), "Release" } }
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

/// A titled group of rows (a pool, Standalone, Offline): a section headed like every other page's (h2, its count
/// beside it), its rows a list
#[component]
pub fn Group(#[props(into)] title: String, #[props(default)] count: usize, actions: Option<Element>, children: Element) -> Element {
    let hid = use_id("grp");
    rsx! {
        section { class: "mb-6", "data-pool-group": "{title}", "aria-labelledby": "{hid}",
            div { class: "mb-2 flex min-h-8 flex-wrap items-center gap-x-2 gap-y-1",
                h2 { id: "{hid}", class: "text-sm font-semibold", "{title}" }
                span { class: "text-xs tabular-nums text-zinc-600 dark:text-zinc-400", "aria-hidden": "true", "{count}" }
                div { class: "grow" }
                {actions}
            }
            ul { class: "card divide-y", role: "list", {children} }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn filter_omits_non_matching_pool_without_wiping_later_pools() {
        let pools = vec![
            json!({"pool": "pool-a", "members": [{"id": "d1", "phone": "iPhone-1"}]}),
            json!({"pool": "pool-b", "members": [{"id": "d2", "phone": "iPhone-2"}, {"id": "d3", "phone": "iPhone-3"}]}),
            json!({"pool": "pool-c", "members": [{"id": "d4", "watch": {"id": "w4"}}]}),
        ];
        let visible: HashSet<String> = ["d3", "w4"].into_iter().map(String::from).collect();
        let order = vec!["d4".into(), "d3".into(), "d2".into(), "d1".into()];
        let out = visible_pool_entries(&pools, &visible, true, &order);
        let names: Vec<&str> = out.iter().map(|(s, _, _)| s["pool"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["pool-b", "pool-c"]);
        assert_eq!(out[0].2.len(), 1);
        assert_eq!(out[0].2[0]["id"], "d3");
        assert_eq!(out[1].2.len(), 1);
        assert_eq!(out[1].2[0]["id"], "d4");
    }

    #[test]
    fn unfiltered_preserves_empty_pools() {
        let pools = vec![
            json!({"pool": "empty", "members": []}),
            json!({"pool": "full", "members": [{"id": "d1"}]}),
        ];
        let out = visible_pool_entries(&pools, &HashSet::new(), false, &[]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0["pool"], "empty");
    }
}
