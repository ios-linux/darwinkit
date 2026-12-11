//! The core's logging (tracing): each binary's main calls `init(component)`, then code logs with tracing's macros.
//!
//! A line goes to stderr (a boot's and a host service's stderr is its log: launcher-boot-<id>.log, <state>/<name>.log)
//! and to the files `to_file` adds for its component (<state>/bootwatch.log, mtlvk-watch.log). It names its device and
//! component: the event's own `component` / `device` fields, else the nearest span's (`component(name)`, a span with a
//! `device` field), else the process's (`init`; the device of A64_DEVICE, which a boot and its services have).
//!
//! X86SIM_LOG: the level, also per target (`debug`, `warn,x86sim_core::pool=debug`; default info).
//! X86SIM_LOG_FORMAT=json: one JSON object per line: ts (Unix seconds), level, component, device, target, message and
//! the event's and its spans' other fields. Else `HH:MM:SS [device] component: LEVEL: message key=value` (no time on
//! a terminal, no level for info).
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use tracing::field::{Field, Visit};
use tracing::{span, Event, Level, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

/// Sets up the process's logging (a second call changes nothing)
pub fn init(component: &str) {
    let filter = std::env::var("X86SIM_LOG").unwrap_or_default();
    let (targets, bad) = targets(&filter);
    let lines = Lines {
        component: component.into(),
        device: std::env::var_os("A64_DEVICE").map(|d| device_name(Path::new(&d))),
        json: std::env::var("X86SIM_LOG_FORMAT").as_deref() == Ok("json"),
        // SAFETY: plain libc call
        time: unsafe { libc::isatty(2) } == 0,
    };
    if tracing::subscriber::set_global_default(tracing_subscriber::registry().with(lines.with_filter(targets))).is_ok() && bad {
        tracing::warn!("X86SIM_LOG={filter:?} is not a level list (e.g. debug, or info,x86sim_core::pool=debug): info");
    }
}

/// X86SIM_LOG's filter, and whether it was not one (then: info). An empty one, or one naming targets only, shows the
/// rest at info ("" parses as everything off).
fn targets(s: &str) -> (Targets, bool) {
    let (t, bad) = match s.trim() {
        "" => (Targets::new(), false),
        f => f.parse::<Targets>().map_or((Targets::new(), true), |t| (t, false)),
    };
    (if t.default_level().is_none() { t.with_default(Level::INFO) } else { t }, bad)
}

/// A span naming the component of the lines logged in it (on this thread)
pub fn component(name: &'static str) -> span::EnteredSpan {
    tracing::info_span!("component", component = name).entered()
}

/// Also writes `component`'s lines to `path`: appended, or a new file at its first line (none without one)
pub fn to_file(component: &str, path: &Path, append: bool) {
    files().push(Sink { component: component.into(), path: path.into(), append, file: None });
}

/// A device's display name (<device>/name), else its dir's
pub fn device_name(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("name")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into_owned())
}

struct Sink {
    component: String,
    path: std::path::PathBuf,
    append: bool,
    file: Option<File>,
}

static FILES: Mutex<Vec<Sink>> = Mutex::new(Vec::new());

fn files() -> std::sync::MutexGuard<'static, Vec<Sink>> {
    FILES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A field's value as text: a string as it is, anything else as JSON
fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

#[derive(Default)]
struct Fields {
    message: String,
    component: Option<String>,
    device: Option<String>,
    rest: Vec<(&'static str, Value)>,
}

impl Fields {
    fn put(&mut self, f: &Field, v: Value) {
        match f.name() {
            "message" => self.message = text(&v),
            "component" => self.component = Some(text(&v)),
            "device" => self.device = Some(text(&v)),
            n => self.rest.push((n, v)),
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        self.put(f, format!("{v:?}").into())
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.put(f, v.into())
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.put(f, v.into())
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.put(f, v.into())
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.put(f, v.into())
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.put(f, v.into())
    }
}

struct Lines {
    component: String,
    device: Option<String>,
    json: bool,
    time: bool,
}

impl Lines {
    /// The line for stderr and the line for files (always timed)
    fn format(&self, level: Level, target: &str, f: Fields) -> (String, String) {
        let component = f.component.as_deref().unwrap_or(&self.component);
        let device = f.device.as_deref().or(self.device.as_deref());
        if self.json {
            let mut m = Map::new();
            m.insert("ts".into(), ((crate::services::now() * 1000.0).round() / 1000.0).into());
            m.insert("level".into(), level.as_str().to_ascii_lowercase().into());
            m.insert("component".into(), component.into());
            if let Some(d) = device {
                m.insert("device".into(), d.into());
            }
            m.insert("target".into(), target.into());
            m.insert("message".into(), f.message.as_str().into());
            m.extend(f.rest.into_iter().map(|(k, v)| (k.to_string(), v)));
            let l = Value::Object(m).to_string() + "\n";
            return (l.clone(), l);
        }
        let mut l = String::new();
        if let Some(d) = device {
            let _ = write!(l, "[{d}] ");
        }
        let _ = write!(l, "{component}: ");
        match level {
            Level::INFO => {}
            Level::WARN => l += "WARNING: ",
            _ => l += &format!("{level}: "),
        }
        l += &f.message;
        for (k, v) in &f.rest {
            let _ = write!(l, " {k}={}", text(v));
        }
        l.push('\n');
        let timed = format!("{} {l}", crate::services::hms());
        (if self.time { timed.clone() } else { l }, timed)
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Lines {
    fn on_new_span(&self, a: &span::Attributes<'_>, id: &span::Id, cx: Context<'_, S>) {
        let mut f = Fields::default();
        a.record(&mut f);
        if let Some(s) = cx.span(id) {
            s.extensions_mut().insert(f);
        }
    }

    fn on_record(&self, id: &span::Id, v: &span::Record<'_>, cx: Context<'_, S>) {
        if let Some(s) = cx.span(id) {
            if let Some(f) = s.extensions_mut().get_mut::<Fields>() {
                v.record(f);
            }
        }
    }

    fn on_event(&self, e: &Event<'_>, cx: Context<'_, S>) {
        let mut f = Fields::default();
        e.record(&mut f);
        for s in cx.event_scope(e).into_iter().flatten() {
            if let Some(sf) = s.extensions().get::<Fields>() {
                f.component = f.component.or_else(|| sf.component.clone());
                f.device = f.device.or_else(|| sf.device.clone());
                f.rest.extend(sf.rest.iter().cloned());
            }
        }
        let component = f.component.clone().unwrap_or_else(|| self.component.clone());
        let (line, timed) = self.format(*e.metadata().level(), e.metadata().target(), f);
        let _ = std::io::stderr().write_all(line.as_bytes());
        for s in files().iter_mut().filter(|s| s.component == component) {
            if s.file.is_none() {
                s.file = File::options().create(true).write(true).append(s.append).truncate(!s.append).open(&s.path).ok();
            }
            if let Some(f) = &mut s.file {
                let _ = f.write_all(timed.as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        use tracing::level_filters::LevelFilter;
        let at = |s: &str, target: &str| targets(s).0.iter().find(|(t, _)| *t == target).map(|(_, l)| l).or(targets(s).0.default_level());
        assert_eq!(at("", "x"), Some(LevelFilter::INFO));
        assert_eq!(at("debug", "x"), Some(LevelFilter::DEBUG));
        assert_eq!(at("x86sim_core::pool=trace", "x"), Some(LevelFilter::INFO));
        assert_eq!(at("x86sim_core::pool=trace", "x86sim_core::pool"), Some(LevelFilter::TRACE));
        assert!(targets("a==").1);
    }

    #[test]
    fn lines() {
        let dir = std::env::temp_dir().join(format!("x86sim-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (human, json) = (dir.join("human.log"), dir.join("json.log"));
        to_file("t-human", &human, false);
        to_file("t-json", &json, false);
        to_file("t-none", &dir.join("none.log"), false);
        let sub = |json, component: &str| {
            tracing_subscriber::registry().with(Lines { component: component.into(), device: Some("phone".into()), json, time: false }.with_filter(Targets::new().with_default(Level::INFO)))
        };
        tracing::subscriber::with_default(sub(false, "t-human"), || {
            tracing::info!("up");
            tracing::debug!("hidden");
            let _s = tracing::info_span!("x", device = "watch", session = 7).entered();
            tracing::warn!(pid = 3, "gone {}", "now");
        });
        tracing::subscriber::with_default(sub(true, "other"), || {
            let _c = component("t-json");
            tracing::info!(n = 2, "ok");
        });
        let h = std::fs::read_to_string(&human).unwrap();
        let h: Vec<&str> = h.lines().map(|l| &l[9..]).collect();
        assert_eq!(h, ["[phone] t-human: up", "[watch] t-human: WARNING: gone now pid=3 session=7"]);
        let j: Value = serde_json::from_str(std::fs::read_to_string(&json).unwrap().trim()).unwrap();
        assert_eq!((j["component"].as_str(), j["device"].as_str(), j["message"].as_str(), j["n"].as_u64(), j["level"].as_str()), (Some("t-json"), Some("phone"), Some("ok"), Some(2), Some("info")));
        assert!(!dir.join("none.log").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
