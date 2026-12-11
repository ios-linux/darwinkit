//! The documented JSON outputs (docs/JSON.md): each is an object whose `schema` field is its type's layout version,
//! bumped when a field is renamed, removed or changes meaning (adding a field does not bump it). docs/schema/ holds
//! their JSON Schema and JSON.md their field tables, both made from the types by this module's test
//! (`X86SIM_BLESS=1 cargo test -p x86sim-core json::` writes them).
use anyhow::Result;
use serde::Serialize;

pub use x86sim_hubapi::Schema;

/// The output as a JSON value: an MCP tool's structured result (the same as the CLI's `--json`)
pub fn value<T: Serialize>(t: &T) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(t)?)
}

/// `--json`: the output as pretty JSON on stdout
pub fn print<T: Serialize>(t: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(t)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use schemars::generate::SchemaSettings;
    use serde_json::Value;
    use std::path::PathBuf;

    /// (family, its JSON Schema, a default value as JSON)
    macro_rules! families {
        ($($name:literal => $t:ty),* $(,)?) => {
            vec![$((
                $name,
                serde_json::to_value(SchemaSettings::draft2020_12().for_serialize().into_generator().into_root_schema_for::<$t>()).unwrap(),
                serde_json::to_value(<$t>::default()).unwrap(),
            )),*]
        };
    }

    fn families() -> Vec<(&'static str, Value, Value)> {
        use crate::*;
        families! {
            "snapshot" => ax::Snapshot,
            "outcome" => ax::Outcome,
            "find" => ax::Found,
            "inspect" => axinspect::Inspected,
            "audit" => axaudit::Report,
            "app-state" => appstate::AppStates,
            "ps" => procs::Procs,
            "record" => record::Recording,
            "gpu" => gpu::GpuInfo,
            "translator" => jitconf::TranslatorInfo,
            "capture" => capture::Capture,
            "capture-index" => capture::CaptureIndex,
            "capture-ring" => capture::RingState,
            "capture-dump" => capture::Dump,
            "compare" => compare::Outcome,
            "documents" => documents::Documents,
            "net-capture" => net::CaptureSet,
            "net-log" => net::Log,
            "net-request" => net::Request,
            "device-delete" => devdelete::Deleted,
            "device-prune" => devdelete::Pruned,
            "runtime-list" => runtimefetch::Catalogue,
            "runtime-plan" => rtdelete::Plan,
            "runtime-deleted" => rtdelete::Deleted,
            "limits" => limits::Status,
            "limits-check" => limits::Verdict,
            "limits-device" => limits::DeviceLimits,
            "pairs" => pairs::Pairs,
            "saved" => saved::Saved,
            "env" => simenv::Summary,
            "env-show" => simenv::Settings,
            "listapps" => simctl::Apps,
            "phones" => instance::Phones,
            "host-check" => hostcheck::Report,
            "pool-status" => pool::PoolStatus,
            "pool-take" => pool::Taken,
            "pool-up" => pool::Up,
            "pool-ksm" => pool::Ksm,
            "dev-status" => dev::Status,
            "dev-projects" => dev::Projects,
            "account" => account::Status,
            "devapp" => devapp::Prepared,
            "aot-status" => aot::Status,
            "aot-progress" => aot::Progress,
            "aot-translator" => key::TranslatorCheck,
            "features" => features::Features,
            "setup-check" => setup::Checks,
            "test-results" => xctest::model::Summary,
            "test-destinations" => xctest::model::Destinations,
            "xcresulttool-check" => xctest::xcrt::Check,
            "hub-me" => x86sim_hubapi::Me,
            "hub-phones" => x86sim_hubapi::PhoneList,
            "hub-state" => x86sim_hubapi::HubState,
        }
    }

    fn docs() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../docs")
    }

    /// A field's type in a few words: `string`, `integer or null`, `[El]`, `{string: AppInfo}`
    fn ty(s: &Value) -> String {
        if let Some(r) = s["$ref"].as_str() {
            return r.rsplit('/').next().unwrap_or(r).to_string();
        }
        if let Some(c) = s.get("const") {
            return c.to_string();
        }
        if let Some(e) = s["enum"].as_array() {
            return e.iter().map(Value::to_string).collect::<Vec<_>>().join(" | ");
        }
        if let Some(v) = s["anyOf"].as_array().or(s["oneOf"].as_array()) {
            return v.iter().map(ty).collect::<Vec<_>>().join(" or ");
        }
        let one = |t: &str| match t {
            "array" if s["prefixItems"].is_array() => format!("[{}]", s["prefixItems"].as_array().unwrap().iter().map(ty).collect::<Vec<_>>().join(", ")),
            "array" if s["minItems"].is_u64() && s["minItems"] == s["maxItems"] => format!("[{} × {}]", ty(&s["items"]), s["minItems"]),
            "array" => format!("[{}]", ty(&s["items"])),
            "object" if s["additionalProperties"].is_object() => format!("{{string: {}}}", ty(&s["additionalProperties"])),
            "object" => "object".into(),
            t => t.into(),
        };
        match &s["type"] {
            Value::String(t) => one(t),
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).map(one).collect::<Vec<_>>().join(" or "),
            _ => "any".into(),
        }
    }

    /// The field tables of a JSON Schema: the top level, then each type it names
    fn tables(name: &str, root: &Value) -> String {
        let table = |title: &str, s: &Value| {
            let req: Vec<&str> = s["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let what = s["description"].as_str().map(|d| format!("{}\n\n", d.replace('\n', " "))).unwrap_or_default();
            let mut t = format!("{title}\n\n{what}| field | type | present | meaning |\n|---|---|---|---|\n");
            for (k, v) in s["properties"].as_object().into_iter().flatten() {
                let what = v["description"].as_str().unwrap_or("").replace('\n', " ").replace('|', "\\|");
                // an optional field is left out rather than null
                let always = req.contains(&k.as_str());
                let t1 = ty(v);
                let t1 = if always { t1.as_str() } else { t1.trim_end_matches(" or null") };
                t += &format!("| `{k}` | {} | {} | {what} |\n", t1.replace(" | ", " \\| "), if always { "always" } else { "optional" });
            }
            t
        };
        let mut out = table(&format!("`{name}`"), root);
        for (k, v) in root["$defs"].as_object().into_iter().flatten() {
            if v["properties"].is_object() {
                out += &format!("\n{}", table(&format!("`{k}`"), v));
            } else {
                out += &format!("\n`{k}`: {}\n", ty(v));
            }
        }
        out
    }

    /// docs/schema/<family>.json and JSON.md's tables are what the types say; with X86SIM_BLESS=1 they are written
    #[test]
    fn documented() {
        let bless = std::env::var_os("X86SIM_BLESS").is_some();
        let md_path = docs().join("JSON.md");
        let mut md = std::fs::read_to_string(&md_path).unwrap();
        let mut stale = vec![];
        for (name, schema, _) in families() {
            let file = docs().join(format!("schema/{name}.json"));
            let text = serde_json::to_string_pretty(&schema).unwrap() + "\n";
            if std::fs::read_to_string(&file).ok().as_deref() != Some(&text) {
                stale.push(file.display().to_string());
                if bless {
                    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                    std::fs::write(&file, &text).unwrap();
                }
            }
            let (open, close) = (format!("<!-- fields {name} -->\n"), "<!-- /fields -->");
            let at = md.find(&open).unwrap_or_else(|| panic!("JSON.md has no {open:?}")) + open.len();
            let end = at + md[at..].find(close).unwrap();
            let t = tables(name, &schema);
            if md[at..end] != t {
                stale.push(format!("JSON.md {name}"));
                md.replace_range(at..end, &t);
            }
        }
        if bless {
            std::fs::write(&md_path, md).unwrap();
        }
        assert!(bless || stale.is_empty(), "out of date (X86SIM_BLESS=1 cargo test -p x86sim-core json:: writes them): {stale:?}");
    }

    /// Every family writes its `schema`, and a default value has every field its JSON Schema says is always there
    #[test]
    fn schema_and_required_fields() {
        for (name, schema, v) in families() {
            let n = &schema["properties"]["schema"]["const"];
            assert!(n.is_u64() && v["schema"] == *n, "{name}: schema {} vs {n}", v["schema"]);
            for k in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                assert!(v.get(k).is_some(), "{name}: no {k}");
            }
        }
    }
}
