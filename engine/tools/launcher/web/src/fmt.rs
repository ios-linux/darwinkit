//! The hub's units: 1.2 GB / 640 MB, 35%, 13 min
pub fn mem(mb: f64) -> String {
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{} MB", mb.round()) }
}
pub fn gb(b: f64) -> String {
    format!("{:.1} GB", b / 1e9)
}
pub fn up(s: Option<f64>) -> String {
    let Some(s) = s else { return "–".into() };
    let trim = |v: f64| { let t = format!("{v:.1}"); t.trim_end_matches(".0").to_string() };
    if s < 60.0 { format!("{} s", s.round()) } else if s < 3600.0 { format!("{} min", (s / 60.0).round()) } else if s < 86400.0 { format!("{} h", trim(s / 3600.0)) } else { format!("{} d", trim(s / 86400.0)) }
}
/// "12 s", "4 min", "1 h 5 min"
pub fn secs(s: f64) -> String {
    let s = s.round() as u64;
    if s < 60 { format!("{s} s") } else if s < 3600 { format!("{} min", (s as f64 / 60.0).round()) } else {
        let (h, m) = (s / 3600, ((s % 3600) as f64 / 60.0).round() as u64);
        if m > 0 { format!("{h} h {m} min") } else { format!("{h} h") }
    }
}
pub fn ago(unix: f64) -> String {
    let d = (crate::api::now_s() - unix).max(0.0);
    if d < 60.0 { "just now".into() } else if d < 3600.0 { format!("{} min ago", (d / 60.0) as u64) } else if d < 86400.0 { format!("{} h ago", (d / 3600.0) as u64) } else { format!("{} days ago", (d / 86400.0) as u64) }
}
pub fn state_label(s: &str) -> String {
    match s { "running" => "Running", "starting" => "Starting", "stopping" => "Stopping", "off" => "Off", o => o }.to_string()
}
pub fn plural(n: usize, w: &str) -> String {
    format!("{n} {w}{}", if n == 1 { "" } else { "s" })
}
pub fn when(t: f64) -> String {
    let d = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(t * 1000.0));
    let o = js_sys::Object::new();
    for (k, v) in [("month", "short"), ("day", "numeric"), ("hour", "numeric"), ("minute", "2-digit")] {
        let _ = js_sys::Reflect::set(&o, &k.into(), &v.into());
    }
    d.to_locale_string("default", &o).into()
}
/// "2026-12-01T06.58.07" for file names
pub fn stamp() -> String {
    let s: String = js_sys::Date::new_0().to_iso_string().into();
    s[..19].replace(':', ".")
}
