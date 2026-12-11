//! `x86sim check` / MCP host_check: can a phone run on this machine, and what is missing. One report from the probes
//! the launcher already has: the first-run checks (setup::checks: processor, kernel, memory, disk, Vulkan, programs,
//! libraries, systemd user manager, Darling and its no-root mode), the GPU a phone would render on (gpu::list), the
//! runtimes on disk with their pre-translated (AOT) image (aot::plan), and each device's state (instance::summaries:
//! booted, home screen, SpringBoard answering).
use crate::setup::Level;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Item {
    pub name: String,
    pub level: Level,
    pub detail: String,
    /// what to do about it (empty when nothing)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub fix: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Phone {
    pub name: String,
    pub model: String,
    /// its OS version
    pub os: String,
    /// off | starting | running | stopping | unresponsive
    pub state: String,
    pub home: bool,
    /// SpringBoard answers (None: not known: not at home, or not asked yet)
    pub responsive: Option<bool>,
    pub level: Level,
    pub detail: String,
}

/// `x86sim check --json`, MCP host_check: can phones run on this host
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Report {
    pub schema: crate::json::Schema<1>,
    /// nothing failed: a phone can boot here
    pub ready: bool,
    pub checks: Vec<Item>,
    pub phones: Vec<Phone>,
    /// the host limits and their use (crate::limits::status)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::limits::Status>,
}

fn item(name: impl Into<String>, level: Level, detail: impl Into<String>, fix: impl Into<String>) -> Item {
    Item { name: name.into(), level, detail: detail.into(), fix: fix.into() }
}

/// The report. `aot`: also read each runtime's AOT plan (a second or two per runtime: it opens the dyld cache)
pub fn run(aot: bool) -> Report {
    let mut checks: Vec<Item> = crate::setup::checks().into_iter().map(|c| item(c.name, c.level, c.detail, c.fix)).collect();
    // Darling's mode: the setup check says installed / no-root; say which isolation a phone gets
    if !crate::setup::userns() && !crate::setup::nonroot() {
        if let Some(why) = crate::setup::userns_blocker() {
            checks.push(item("User namespaces", Level::Warn, why, "Darling runs setuid root instead (installed once with your password)."));
        } else {
            checks.push(item("User namespaces", Level::Ok, "available (Darling here is the setuid build)", ""));
        }
    }
    // the GPU a phone gets by default (its GPU setting "auto")
    checks.push(match crate::gpu::list() {
        Ok(l) => match l.iter().find(|g| g.auto) {
            Some(g) => item(
                "GPU for phones",
                if g.kind == "cpu" { Level::Warn } else { Level::Ok },
                format!("{} ({} usable)", g.label(), l.iter().filter(|g| g.usable).count()),
                if g.kind == "cpu" { "No usable GPU: phones draw on the CPU (lavapipe), slower." } else { "" },
            ),
            None => item("GPU for phones", Level::Warn, "no usable Vulkan device", "Install your GPU's Vulkan driver; else phones need lavapipe (CPU)."),
        },
        Err(e) => item("GPU for phones", Level::Warn, format!("{e:#}"), "x86sim gpu lists the GPUs the helper sees."),
    });
    // the installed translator against the images x86sim aot names (its symbol table only: cheap, also with --no-aot)
    checks.extend(translator_item(crate::key::translator().exists(), crate::key::translator_mismatch(), crate::key::translator_behind_source()));
    // runtimes on disk and their AOT image
    let rts = crate::host::runtimes();
    if !rts.iter().any(|r| r.present) {
        checks.push(item("Runtimes", Level::Fail, "none installed", "Download one: x86sim runtime list, then x86sim runtime fetch BUILD (or the launcher's Versions page)."));
    }
    // each runtime's AOT plan opens its dyld cache: read them side by side
    std::thread::scope(|sc| {
        let hs: Vec<_> = rts.iter().map(|r| sc.spawn(move || runtime_item(r, aot))).collect();
        checks.extend(hs.into_iter().filter_map(|h| h.join().ok()));
    });
    let phones = crate::instance::summaries(0)
        .into_iter()
        .map(|s| {
            let (level, detail) = if !s.installed {
                (Level::Warn, format!("its iOS {} is not installed", s.os))
            } else if let Some(u) = &s.unavailable {
                (Level::Warn, u.clone())
            } else if s.hung {
                (Level::Fail, format!("unresponsive: SpringBoard does not answer ({}); restart it (sim_restart)", s.hung_reason))
            } else {
                match (s.state.as_str(), s.home, s.responsive) {
                    ("off", ..) => (Level::Ok, "off".to_string()),
                    ("running", true, Some(true)) => (Level::Ok, format!("running, SpringBoard answers, {:.0} MB", s.memory_mb)),
                    ("running", true, Some(false)) => (Level::Warn, format!("running, SpringBoard slow to answer now ({})", s.hung_reason)),
                    ("running", true, None) => (Level::Ok, format!("running, at home, {:.0} MB", s.memory_mb)),
                    ("running", false, _) | ("starting", ..) => (Level::Ok, "starting (home screen not reached yet)".to_string()),
                    (st, ..) => (Level::Ok, st.to_string()),
                }
            };
            Phone { name: s.name, model: s.model, os: s.os, state: s.state, home: s.home, responsive: s.responsive, level, detail }
        })
        .collect();
    // the host limits (crate::limits): a Warn while a boot would be refused now (not a Fail: it passes with time)
    let limits = crate::limits::status_now().ok();
    match &limits {
        Some(l) => checks.push(limits_item(l)),
        None => checks.push(item("Limits", Level::Warn, "the limits state could not be read", "x86sim limits status")),
    }
    let ready = !checks.iter().any(|c| c.level == Level::Fail);
    Report { ready, checks, phones, limits, ..Default::default() }
}

/// "Limits: 2 of 3 devices, 6.1 GB free (needs 5.0), load 12.0 (under 32.0), all devices 9.8 of 24 GB"
fn limits_item(st: &crate::limits::Status) -> Item {
    let (l, u) = (&st.limits, &st.usage);
    let mut parts = vec![if l.max_devices > 0 { format!("{} of {} devices", u.devices, l.max_devices) } else { format!("{} devices (no limit)", u.devices) }];
    let free = u.mem_available_mb as f64 / 1024.0;
    let floor = l.min_free_mb as f64 / 1024.0;
    parts.push(if floor > 0.0 { format!("{free:.1} GB free (needs {floor:.1})") } else { format!("{free:.1} GB free") });
    parts.push(if l.max_load > 0.0 { format!("load {:.1} (under {:.1})", u.load1, l.max_load) } else { format!("load {:.1}", u.load1) });
    if !l.total_mem_max.is_empty() {
        let cur = u.slice.memory_current.map_or_else(|| "0".into(), |b| format!("{:.1} GB", b as f64 / 1073741824.0));
        parts.push(format!("all devices {cur} of {}", l.total_mem_max));
    }
    if st.reasons.is_empty() {
        item("Limits", Level::Ok, parts.join(", "), "")
    } else {
        item("Limits", Level::Warn, parts.join(", "), format!("A boot now is refused: {}. Settings: ~/.config/x86sim/limits.env or x86sim limits set (docs/LIMITS.md).", st.reasons.join("; ")))
    }
}

/// The "Translator" line: a Warn when phones can't use any AOT image (they boot, but every process translates all of its
/// code itself) or the install is older than the source; nothing without an installed translator (Darling's setup check
/// covers that).
fn translator_item(installed: bool, mismatch: Option<String>, behind: Option<String>) -> Option<Item> {
    if !installed {
        return None;
    }
    Some(match (mismatch, behind) {
        (Some(m), _) => item("Translator", Level::Warn, "installed translator can't use the AOT images", format!("Phones boot but translate everything live: {m}.")),
        (None, Some(b)) => item("Translator", Level::Warn, "installed translator is older than the source", format!("{b}.")),
        (None, None) => item("Translator", Level::Ok, "installed, uses the AOT images", ""),
    })
}

fn runtime_item(r: &crate::host::Runtime, aot: bool) -> Item {
    let name = format!("Runtime {}", r.label());
    if !r.present {
        return item(
            name,
            Level::Warn,
            if r.partial { "incomplete (an interrupted download)" } else { "not on disk" },
            "Fetch it again (x86sim runtime fetch BUILD) or delete it (x86sim runtime delete BUILD).",
        );
    }
    if !aot {
        return item(name, Level::Ok, format!("{} installed", r.build), "");
    }
    let p = crate::aot::Paths::new(&r.jc);
    let mut cfg = p.load_config();
    cfg.runtime_root = r.root.clone();
    match crate::aot::plan(&p, &cfg) {
        Ok(plan) => {
            let st = plan.status(&p);
            if st.translator_mismatch.is_some() {
                item(name, Level::Warn, format!("{}, AOT image not usable by the installed translator", r.build), "Reinstall the translator: linux/arm64jit/install.sh")
            } else if let Some(w) = st.coverage_low.as_ref().filter(|_| st.image_present) {
                item(name, Level::Warn, format!("{}, AOT image small: {w}", r.build), format!("Update it: x86sim aot --jc {} update", r.jc.display()))
            } else if st.image_present && st.image_current {
                item(name, Level::Ok, format!("{}, AOT image current ({} chunks)", r.build, st.total), "")
            } else if st.image_present {
                item(
                    name,
                    Level::Warn,
                    format!("{}, AOT image out of date ({} of {} chunks current)", r.build, st.up_to_date, st.total),
                    format!("Phones boot, partly translated live. Update it: the launcher's Pre-translate, or x86sim aot --jc {} update", r.jc.display()),
                )
            } else {
                item(
                    name,
                    Level::Warn,
                    format!("{}, no AOT image", r.build),
                    format!("Phones boot but translate everything live (slow first boots). Build it: the launcher's Pre-translate, or x86sim aot --jc {} build", r.jc.display()),
                )
            }
        }
        Err(e) => item(name, Level::Warn, format!("{}, AOT state unknown: {e:#}", r.build), ""),
    }
}

/// The report as short lines (`x86sim check`)
pub fn text(r: &Report) -> String {
    let mark = |l: Level| match l {
        Level::Ok => "ok  ",
        Level::Warn => "warn",
        Level::Fail => "FAIL",
    };
    let mut out = String::new();
    for c in &r.checks {
        out += &format!("{} {}: {}\n", mark(c.level), c.name, c.detail);
        if !c.fix.is_empty() && c.level != Level::Ok {
            out += &format!("       {}\n", c.fix);
        }
    }
    let up: Vec<&Phone> = r.phones.iter().filter(|p| p.state != "off" || p.level != Level::Ok).collect();
    let off = r.phones.len() - up.len();
    for p in &up {
        out += &format!("{} phone {} ({}, {}): {}\n", mark(p.level), p.name, p.model, p.os, p.detail);
    }
    if off > 0 {
        out += &format!("ok   {off} other device(s) off\n");
    }
    out += if r.ready { "ready: a phone can boot here\n" } else { "not ready: fix the FAIL lines first\n" };
    out
}

#[cfg(test)]
mod translator_tests {
    use super::*;

    #[test]
    fn translator_line() {
        assert!(translator_item(false, Some("x".into()), None).is_none());
        let m = translator_item(true, Some("installed translator is older than the image".into()), None).unwrap();
        assert_eq!((m.level, m.name.as_str()), (Level::Warn, "Translator"));
        assert!(m.fix.contains("older than the image"));
        assert_eq!(translator_item(true, None, Some("older than the source".into())).unwrap().level, Level::Warn);
        assert_eq!(translator_item(true, None, None).unwrap().level, Level::Ok);
    }
}
