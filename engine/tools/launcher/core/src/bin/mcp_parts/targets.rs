//! x86sim mcp: `role` beside `target` on every tool that takes a target (tap, wait_for, expect, long_press, ...):
//! role=icon target=Siri is the target `icon:Siri` (x86sim_core::ax::parse_target), matched only by elements of that
//! role. Kept apart from mcp.rs: tools() extends each schema, call() folds the role into the target.
use serde_json::{json, Value};

const ROLE_DESC: &str = "only elements of this role match target: icon (home screen), button, link, switch, adjustable / slider, field (text or search field), textfield, searchfield, key, tabbar, cell, heading, image, text, node, element, or control (anything that acts, not plain text). The same as writing the target as role:text (icon:Siri).";

/// Adds `role` to a tool whose schema has a `target`
pub fn extend_role(t: &mut Value) {
    let props = &mut t["inputSchema"]["properties"];
    if props.get("target").is_some() && props.get("role").is_none() {
        props["role"] = json!({"type": "string", "description": ROLE_DESC});
    }
}

/// The arguments with `role` folded into `target` (`role:target`); None without both
pub fn apply_role(a: &Value) -> anyhow::Result<Option<Value>> {
    let Some(role) = a["role"].as_str().map(str::trim).filter(|r| !r.is_empty()) else { return Ok(None) };
    let role = role.to_lowercase();
    anyhow::ensure!(x86sim_core::ax::TARGET_ROLES.contains(&role.as_str()), "role {role:?} is not one of {}", x86sim_core::ax::TARGET_ROLES.join(", "));
    let Some(target) = a["target"].as_str().filter(|t| !t.is_empty()) else { return Ok(None) };
    let mut b = a.clone();
    b["target"] = json!(format!("{role}:{target}"));
    if let Some(o) = b.as_object_mut() {
        o.remove("role");
    }
    Ok(Some(b))
}
