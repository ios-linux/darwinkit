//! x86sim ctl framecheck [RING] stats | home | app [ref.json] | wait home|app <secs> [ref.json]: coarse checks of the
//! device's newest frame (core framecheck.rs); `wait` polls every 2 s until it passes (home: the input too). RING: a
//! path ending in .ring (checked as its device's), else $SIMFB_RING_LINUX's or the device's framebuffer.bgra. Exit 0
//! when the check passes.
use anyhow::{Context, Result};
use std::path::PathBuf;
use x86sim_core::framecheck::Source;

pub fn main(mut a: Vec<String>) -> Result<i32> {
    let ring = a.first().filter(|x| x.ends_with(".ring")).map(PathBuf::from);
    if ring.is_some() {
        a.remove(0);
    }
    let src = Source::new(ring);
    let reference = |p: Option<&String>| -> Result<Option<serde_json::Value>> { p.map(|p| serde_json::from_slice(&std::fs::read(p)?).with_context(|| format!("framecheck: {p}"))).transpose() };
    let (ok, info) = match a.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["stats"] => {
            let st = src.stats();
            (st.is_some(), st.map_or("no frame".into(), |s| serde_json::to_string(&s).unwrap_or_default()))
        }
        ["wait", kind, secs, ..] => src.wait(kind, secs.parse().with_context(|| format!("framecheck: wait: not a number of seconds: {secs}"))?, reference(a.get(3))?.as_ref()),
        [kind @ ("home" | "app"), ..] => src.check(kind, reference(a.get(1))?.as_ref()),
        _ => return Err(x86sim_core::exit::fail(2, "usage: x86sim ctl framecheck [RING] stats | home | app [ref.json] | wait home|app <secs> [ref.json]")),
    };
    println!("{info}");
    Ok(if ok { 0 } else { 1 })
}
