//! A device's test environment in one command (x86sim env; MCP sim_env): appearance, Dynamic Type, accessibility
//! switches, languages / locale, time zone, status bar, location, privacy and the keychain, each set by the x86sim
//! command that sets it (devctl's ui / locale / timezone / keychain / status_bar, simctl's location / privacy, run in
//! this process), boot-time settings first. A device that is off takes ui / locale / timezone / keychain for its next
//! boot; status bar, location and privacy need it running. --restart restarts a running device at the end when a
//! time zone or language changed. The clock cannot be set (neither can Apple's simctl).
use crate::devlife;
use crate::exit::fail;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// `--restart` waits up to this long for room under the host limits
const RESTART_WAIT_S: u64 = 120;

/// The settings, from flags, a JSON / TOML file or the MCP call (unset: unchanged)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Spec {
    pub appearance: Option<String>,
    pub content_size: Option<String>,
    pub increase_contrast: Option<Switch>,
    pub reduce_motion: Option<Switch>,
    pub reduce_transparency: Option<Switch>,
    pub languages: Option<Langs>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub status_bar: Option<Bar>,
    pub location: Option<Loc>,
    pub privacy: Vec<Privacy>,
    pub keychain_reset: bool,
    pub clock: Option<Value>,
}

/// on / off: true, 1, "on", "enabled", ...
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Switch {
    Bool(bool),
    Num(f64),
    Text(String),
}

impl Switch {
    fn value(&self, key: &str) -> Result<&'static str> {
        let t = match self {
            Switch::Bool(b) => b.to_string(),
            Switch::Num(n) => n.to_string(),
            Switch::Text(s) => s.trim().to_lowercase(),
        };
        match t.as_str() {
            "1" | "on" | "true" | "yes" | "enabled" => Ok("enabled"),
            "0" | "off" | "false" | "no" | "disabled" => Ok("disabled"),
            _ => Err(fail(2, format!("{key}: on or off, not {t:?}"))),
        }
    }
}

/// a list, or "fr-CA,en"
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Langs {
    List(Vec<String>),
    Text(String),
}

/// "clear", or the fields to override
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Bar {
    Clear(String),
    Fields(BTreeMap<String, Value>),
}

/// [lat, lon], "clear" or {"scenario": NAME}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Loc {
    Point([f64; 2]),
    Clear(String),
    Scenario { scenario: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Privacy {
    pub action: String,
    pub service: String,
    #[serde(default)]
    pub bundle_id: Option<String>,
}

impl Spec {
    /// The settings of a JSON or TOML (.toml) file
    pub fn load(path: &str) -> Result<Spec> {
        let text = std::fs::read_to_string(path).map_err(|e| fail(2, format!("{path}: {e}")))?;
        let r = if path.ends_with(".toml") { toml::from_str(&text).map_err(|e| e.to_string()) } else { serde_json::from_str(&text).map_err(|e| e.to_string()) };
        r.map_err(|e| fail(2, format!("{path}: {e}")))
    }

    /// `over`'s settings over these (privacy entries add up)
    pub fn merge(self, over: Spec) -> Result<Spec> {
        let (mut a, b) = (serde_json::to_value(&self)?, serde_json::to_value(&over)?);
        for (k, v) in b.as_object().into_iter().flatten().filter(|(_, v)| !v.is_null() && *v != false) {
            match (k.as_str(), a[k].as_array_mut()) {
                ("privacy", Some(p)) => p.extend(v.as_array().into_iter().flatten().cloned()),
                _ => a[k] = v.clone(),
            }
        }
        Ok(serde_json::from_value(a)?)
    }
}

/// One x86sim command of the plan: the setting, its arguments, when it applies (live: now on a running device, else at
/// the next boot; app: each app's next start; boot: the next boot; running: needs a running device)
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub name: String,
    pub args: Vec<String>,
    pub when: &'static str,
}

fn step(name: impl Into<String>, args: &[&str], when: &'static str) -> Step {
    Step { name: name.into(), args: args.iter().map(|s| s.to_string()).collect(), when }
}

/// The commands that set `spec`, in the order they run
pub fn plan(spec: &Spec) -> Result<Vec<Step>> {
    let bad = |m: String| Err(fail(2, m));
    if spec.clock.is_some() {
        return bad("clock: the device's clock cannot be set (Apple's simctl has no override for it either); status_bar time changes only the time the status bar shows".into());
    }
    let mut steps = vec![];
    for (k, v) in [("appearance", &spec.appearance), ("content_size", &spec.content_size)] {
        if let Some(v) = v {
            steps.push(step(format!("ui.{k}"), &["ui", k, v], "live"));
        }
    }
    for (k, v) in [("increase_contrast", &spec.increase_contrast), ("reduce_motion", &spec.reduce_motion), ("reduce_transparency", &spec.reduce_transparency)] {
        if let Some(v) = v {
            steps.push(step(format!("ui.{k}"), &["ui", k, v.value(k)?], "live"));
        }
    }
    if spec.languages.is_some() || spec.locale.is_some() {
        let langs = match &spec.languages {
            Some(Langs::List(l)) => l.join(","),
            Some(Langs::Text(t)) => t.clone(),
            None => String::new(),
        };
        let mut a = vec!["locale"];
        if !langs.is_empty() {
            a.extend(["--language", &langs]);
        }
        if let Some(l) = spec.locale.as_deref().filter(|l| !l.is_empty()) {
            a.extend(["--locale", l]);
        }
        steps.push(step("locale", &a, "app"));
    }
    if let Some(tz) = &spec.timezone {
        steps.push(step("timezone", &["timezone", tz], "boot"));
    }
    if spec.keychain_reset {
        steps.push(step("keychain_reset", &["keychain", "reset"], "live"));
    }
    match &spec.status_bar {
        None => {}
        Some(Bar::Clear(c)) if c == "clear" => steps.push(step("status_bar", &["status_bar", "clear"], "running")),
        Some(Bar::Fields(f)) if !f.is_empty() => {
            let unknown: Vec<&str> = f.keys().map(String::as_str).filter(|k| !crate::devctl::SB_OPTS.contains(k)).collect();
            if !unknown.is_empty() {
                return bad(format!("status_bar: unknown field(s) {}; known: {}", unknown.join(", "), crate::devctl::SB_OPTS.join(", ")));
            }
            let opts: Vec<String> = f.iter().map(|(k, v)| format!("--{k}={}", v.as_str().map_or_else(|| v.to_string(), String::from))).collect();
            let mut s = step("status_bar", &["status_bar", "override"], "running");
            s.args.extend(opts);
            steps.push(s);
        }
        Some(_) => return bad("status_bar: a table of fields or \"clear\"".into()),
    }
    match &spec.location {
        None => {}
        Some(Loc::Clear(c)) if c == "clear" => steps.push(step("location", &["location", "clear"], "running")),
        Some(Loc::Scenario { scenario }) => steps.push(step("location", &["location", "run", scenario], "running")),
        Some(Loc::Point([lat, lon])) if (-90.0..=90.0).contains(lat) && (-180.0..=180.0).contains(lon) => steps.push(step("location", &["location", "set", &format!("{lat},{lon}")], "running")),
        Some(Loc::Point([lat, lon])) => return bad(format!("location {lat},{lon}: out of range")),
        Some(_) => return bad("location: [lat, lon], \"clear\" or {\"scenario\": NAME}".into()),
    }
    for p in &spec.privacy {
        let bid = p.bundle_id.as_deref().filter(|b| !b.is_empty());
        if !matches!(p.action.as_str(), "grant" | "revoke" | "reset") || p.service.is_empty() || (p.action != "reset" && bid.is_none()) {
            return bad(format!("privacy {p:?}: action grant|revoke|reset, service, and bundle_id (optional for reset)"));
        }
        if let Some(b) = bid.filter(|b| b.starts_with('-')) {
            return bad(format!("privacy: bundle id {b:?}"));
        }
        let mut s = step(format!("privacy.{}.{}", p.action, p.service), &["privacy", &p.action, &p.service], "running");
        s.args.extend(bid.map(String::from));
        steps.push(s);
    }
    if steps.is_empty() {
        return bad("nothing to set (x86sim env --help)".into());
    }
    Ok(steps)
}

/// The device's short name (device-a64-NAME -> NAME)
pub fn phone_name(dev: &Path) -> String {
    dev.file_name().unwrap_or_default().to_string_lossy().replace("device-a64-", "")
}

/// `x86sim --phone DEV <args>` in this process: (it worked, its stdout and stderr together, trimmed)
pub fn run_x86sim(dev: &Path, args: &[String]) -> (bool, String) {
    let Some((cmd, rest)) = args.split_first() else { return (false, "no command".into()) };
    let d = crate::simctl::Dev::new(dev);
    let r = match cmd.as_str() {
        "ui" | "locale" | "timezone" | "keychain" | "status_bar" => {
            let (mut o, mut e) = (Vec::new(), Vec::new());
            let ok = crate::devctl::run(dev, cmd, rest, &mut crate::devctl::Io { out: &mut o, err: &mut e, stdin: &mut std::io::empty(), stop: &|| false }) == 0;
            return (ok, format!("{}\n{}", String::from_utf8_lossy(&o).trim(), String::from_utf8_lossy(&e).trim()).trim().to_string());
        }
        "location" => crate::simctl::location_cmd(&d, rest, &mut std::io::empty()),
        "privacy" => crate::simctl::privacy_cmd(&d, rest).map(|_| None),
        _ => return (false, format!("x86sim env: no step runs x86sim {cmd}")),
    };
    match r {
        Ok(t) => (true, t.unwrap_or_default().trim().to_string()),
        Err(e) => (false, format!("{e:#}")),
    }
}

/// A setting's text now, or {"error": ...}
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Shown {
    Text(String),
    Error { error: String },
}

/// `x86sim env show --json`: the device's settings now, each as its command prints it
#[derive(Debug, Serialize, Default, schemars::JsonSchema)]
pub struct Settings {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    /// ui, locale, timezone, status_bar
    pub settings: BTreeMap<String, Shown>,
}

/// The settings now (`x86sim env show`): ui, locale, timezone, status_bar
pub fn show(dev: &Path) -> Settings {
    let settings = [("ui", vec!["ui"]), ("locale", vec!["locale"]), ("timezone", vec!["timezone"]), ("status_bar", vec!["status_bar", "list"])]
        .into_iter()
        .map(|(name, args)| match run_x86sim(dev, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()) {
            (true, t) => (name.to_string(), Shown::Text(t)),
            (false, error) => (name.to_string(), Shown::Error { error }),
        })
        .collect();
    Settings { phone: phone_name(dev), settings, ..Default::default() }
}

/// A step of the plan (--dry-run) or of its run
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct StepResult {
    pub setting: String,
    /// --dry-run: the command it would run
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applies: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `x86sim env --json`, MCP sim_env: what it did (or, dry run, would do)
#[derive(Debug, Serialize, Default, schemars::JsonSchema)]
pub struct Summary {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    pub ok: bool,
    pub failed: usize,
    pub restarted: bool,
    pub restart_needed: bool,
    pub steps: Vec<StepResult>,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for s in &self.steps {
            match (&s.command, s.ok) {
                (Some(c), _) => writeln!(f, "{:<28} {c}", s.setting)?,
                (None, ok) => {
                    let tail = s.error.as_deref().and_then(|e| e.lines().next_back()).map(|l| format!("  {l}")).unwrap_or_default();
                    writeln!(f, "{:<4} {:<28} {}{tail}", if ok == Some(true) { "ok" } else { "FAIL" }, s.setting, s.applies.unwrap_or(""))?
                }
            }
        }
        if self.restarted {
            writeln!(f, "restarted {}", self.phone)?;
        }
        if self.restart_needed {
            writeln!(f, "restart the device for the time zone / language to take effect everywhere (or pass --restart)")?;
        }
        Ok(())
    }
}

/// `--dry-run`: the commands it would run
pub fn dry_run(dev: &Path, steps: &[Step]) -> Summary {
    let steps =
        steps.iter().map(|s| StepResult { setting: s.name.clone(), command: Some(format!("x86sim {}", s.args.join(" "))), ok: None, applies: Some(s.when), output: None, error: None }).collect();
    Summary { phone: phone_name(dev), ok: true, steps, ..Default::default() }
}

/// Runs the plan on the device (`restart`: a running device is restarted at the end when a time zone or language
/// changed); ok=false when a step failed (the others still ran)
pub fn apply(dev: &Path, steps: &[Step], restart: bool) -> Summary {
    let running = devlife::running(dev);
    let mut results = vec![];
    let mut needs_restart = false;
    for s in steps {
        let (ok, out) = if s.when == "running" && !running { (false, format!("needs a running device (x86sim start {})", phone_name(dev))) } else { run_x86sim(dev, &s.args) };
        let applies = match s.when {
            "live" if running => "now",
            "live" | "boot" => "next boot",
            "app" => "each app's next start",
            _ => "now",
        };
        needs_restart |= ok && running && (s.when == "boot" || s.when == "app");
        let out = Some(out).filter(|o| !o.is_empty());
        let (output, error) = if ok { (out, None) } else { (None, out) };
        results.push(StepResult { setting: s.name.clone(), command: None, ok: Some(ok), applies: Some(applies), output, error });
    }
    let mut restarted = false;
    if restart && needs_restart {
        match crate::sim::stop(dev).and_then(|_| crate::sim::start_wait(dev, RESTART_WAIT_S)) {
            Ok(_) => restarted = true,
            Err(e) => results.push(StepResult { setting: "restart".into(), command: None, ok: Some(false), applies: None, output: None, error: Some(format!("x86sim-aot: {e:#}")) }),
        }
    }
    let failed = results.iter().filter(|r| r.ok == Some(false)).count();
    Summary { phone: phone_name(dev), running: Some(running), ok: failed == 0, failed, restarted, restart_needed: needs_restart && !restarted, steps: results, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(j: Value) -> Result<Spec> {
        Ok(serde_json::from_value(j)?)
    }

    #[test]
    fn spec_to_plan() {
        let s = spec(serde_json::json!({"appearance": "dark", "reduce_motion": true, "status_bar": {"time": "9:41", "batteryLevel": 100}, "languages": ["fr-CA", "en"],
            "location": [48.85, 2], "privacy": [{"action": "grant", "service": "photos", "bundle_id": "com.x"}]}))
        .unwrap();
        let st = plan(&s).unwrap();
        let names: Vec<&str> = st.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["ui.appearance", "ui.reduce_motion", "locale", "status_bar", "location", "privacy.grant.photos"]);
        assert_eq!(st[1].args, ["ui", "reduce_motion", "enabled"]);
        assert_eq!(st[2].args, ["locale", "--language", "fr-CA,en"]);
        assert_eq!(st[3].args, ["status_bar", "override", "--batteryLevel=100", "--time=9:41"]);
        assert_eq!(st[4].args, ["location", "set", "48.85,2"]);
        assert_eq!(st[5].args, ["privacy", "grant", "photos", "com.x"]);
        // flags over a file: the later wins, privacy adds up
        let file = spec(serde_json::json!({"appearance": "light", "timezone": "Europe/Paris", "privacy": [{"action": "reset", "service": "all"}]})).unwrap();
        let m = file.merge(s).unwrap();
        assert_eq!((m.appearance.as_deref(), m.timezone.as_deref(), m.privacy.len()), (Some("dark"), Some("Europe/Paris"), 2));
    }

    #[test]
    fn refusals() {
        let e = |j: Value| spec(j).and_then(|s| plan(&s)).unwrap_err().to_string();
        assert_eq!(e(serde_json::json!({"reduce_motion": "maybe"})), "reduce_motion: on or off, not \"maybe\"");
        assert!(e(serde_json::json!({"clock": "9:41"})).starts_with("clock: the device's clock cannot be set"));
        assert_eq!(e(serde_json::json!({"location": [91, 0]})), "location 91,0: out of range");
        assert!(e(serde_json::json!({"privacy": [{"action": "grant", "service": "photos"}]})).contains("bundle_id (optional for reset)"));
        assert!(e(serde_json::json!({"status_bar": {"frob": 1}})).starts_with("status_bar: unknown field(s) frob"));
        assert!(e(serde_json::json!({"frob": 1})).contains("unknown field `frob`"));
        assert_eq!(e(serde_json::json!({})), "nothing to set (x86sim env --help)");
    }

    #[test]
    fn steps_in_process() {
        assert_eq!(run_x86sim(Path::new("/nonexistent"), &["frob".to_string()]), (false, "x86sim env: no step runs x86sim frob".to_string()));
        let (ok, t) = run_x86sim(Path::new("/nonexistent/device-a64-x"), &["privacy", "grant", "nosuch", "com.x"].map(String::from));
        assert!(!ok && t.starts_with("usage: x86sim privacy grant|revoke|reset"), "{t}");
    }
}
