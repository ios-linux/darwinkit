//! Per-device translator settings: <device>/translator.conf, lines "<program|*> X86SIM_A64_<KEY>=<value> ...".
//! Every process's libarm64jit reads it at its start (linux/arm64jit/host.cpp a64_penv, named by sim.env's
//! X86SIM_A64_DEVICE_CONF), so a setting reaches the device's daemons and apps, which env knobs given to a boot do not.
//! `x86sim translator` and MCP sim_translator write it. A process started after a change has it; one already running
//! keeps what it started with (restart the app, or the device for its daemons).
//!
//! Runtime-only knobs (RUNTIME_ONLY) leave translated code alone and keep the shared AOT image. Any other knob may
//! change translated code: the translator then puts a hash of those settings into its cache key, so the process uses a
//! key of its own (no pre-translated image: it translates all it runs, slower to start; its own .bin files).
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Knobs that never change translated code (keep in step with host.cpp kRuntimeOnly)
#[rustfmt::skip]
pub const RUNTIME_ONLY: &[&str] = &[
    "CODECACHE_MB", "CODECACHE_OVERFLOW_MB", "INTERP", "INTERP_APP", "STATS", "GBT", "PROFILE", "PERFMAP", "THP", "AOT_HUGE", "AOT", "JITCACHE",
    "JITCACHE_AUTOSAVE", "AOT_AUTOSAVE", "TRACE", "DEBUG", "MEMLOG", "RSS", "FAULTLOG", "MADVLOG", "UNMAPLOG", "CHECKLOG", "ICLOG",
    "MSG_STATS", "SVC_TIME", "THUNK_HIST", "GUEST_CORE", "SLIM_PARK", "VMANAME", "FILETRIM", "FILETRIM_LOG", "GHEAP_SCAVENGE",
    "GHEAP_RELEASE", "ABORT_MSG", "ABORT_STRINGS", "ABORT_TSD", "COUNT", "DYLD_API_NATIVE", "DYLD_API_STATS", "DUMP_ARC_PROLOGUE",
    "TBISTATS", "AOT_HOT_ONLY", "ASTC_SIMD", "SWIFT_TYPE_DEBUG", "SWIFT_TYPE_NATIVE", "SWIFT_TYPE_FILTER", "SWIFT_TYPE_INDEX", "SWIFT_ARC_STATS",
];
/// Set by the boot or the translator itself: never from the file
const RESERVED: &[&str] = &["EXE", "LOG", "DEVICE_CONF", "PENV_FILE"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct Setting {
    /// a program's file name (SpringBoard, backboardd, an app's executable) or "*" for every program
    pub program: String,
    /// without the X86SIM_A64_ prefix (CODECACHE_MB)
    pub key: String,
    pub value: String,
    /// may change translated code: that program runs without the shared pre-translated image
    pub code_shaping: bool,
}

/// `x86sim translator --json`, MCP sim_translator: a device's translator settings
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct TranslatorInfo {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    pub settings: Vec<Setting>,
    /// <device>/translator.conf
    pub file: PathBuf,
    pub running: bool,
    /// this call changed them
    pub changed: bool,
    /// the running boot predates per-device settings: the change applies after a restart
    pub needs_restart: bool,
}

/// The settings of `inst` (`changed`: the caller has just changed them)
pub fn info(inst: &crate::instance::Instance, changed: bool) -> TranslatorInfo {
    let running = crate::instance::summaries_unprobed(0).into_iter().find(|s| s.id == inst.id).is_some_and(|s| s.state != "off");
    let needs_restart = changed && running && !boot_reads_it(&inst.dir);
    TranslatorInfo { phone: inst.name.clone(), settings: load(&inst.dir), file: path(&inst.dir), running, changed, needs_restart, ..Default::default() }
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("translator.conf")
}

pub fn code_shaping(key: &str) -> bool {
    !RUNTIME_ONLY.contains(&key)
}

/// KEY or X86SIM_A64_KEY -> KEY
pub fn norm_key(k: &str) -> Result<String> {
    let k = k.trim();
    let k = k.strip_prefix("X86SIM_A64_").unwrap_or(k).to_ascii_uppercase();
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("not a translator setting name: {k:?} (e.g. CODECACHE_MB or X86SIM_A64_CODECACHE_MB)");
    }
    if RESERVED.contains(&k.as_str()) {
        bail!("X86SIM_A64_{k} is set by the device's boot, not here");
    }
    Ok(k)
}

fn check_program(p: &str) -> Result<()> {
    if p.is_empty() || p.starts_with('#') || p.chars().any(|c| c.is_whitespace() || c == '/') {
        bail!("not a program name: {p:?} (its file name, e.g. SpringBoard, or * for every program)");
    }
    Ok(())
}

pub fn parse(text: &str) -> Vec<Setting> {
    let mut v: Vec<Setting> = vec![];
    for l in text.lines() {
        let mut it = l.split_whitespace();
        let Some(p) = it.next().filter(|p| !p.starts_with('#')) else { continue };
        for kv in it {
            let Some((k, val)) = kv.split_once('=') else { continue };
            let Some(k) = k.strip_prefix("X86SIM_A64_") else { continue };
            v.retain(|s| !(s.program == p && s.key == k));
            v.push(Setting { program: p.into(), key: k.into(), value: val.into(), code_shaping: code_shaping(k) });
        }
    }
    v
}

pub fn load(dir: &Path) -> Vec<Setting> {
    parse(&std::fs::read_to_string(path(dir)).unwrap_or_default())
}

fn render(v: &[Setting]) -> String {
    let mut progs: Vec<&str> = v.iter().map(|s| s.program.as_str()).collect();
    progs.sort_by_key(|p| (*p != "*", *p));
    progs.dedup();
    let mut out = String::from("# x86Sim translator settings of this device (x86sim translator / MCP sim_translator); read by every process at its start\n");
    for p in progs {
        out += p;
        for s in v.iter().filter(|s| s.program == p) {
            out += &format!(" X86SIM_A64_{}={}", s.key, s.value);
        }
        out.push('\n');
    }
    out
}

fn save(dir: &Path, v: &[Setting]) -> Result<()> {
    let p = path(dir);
    if v.is_empty() {
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
        }
        return Ok(());
    }
    let tmp = p.with_extension("conf.new");
    std::fs::write(&tmp, render(v))?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Sets KEY=VALUE pairs ("CODECACHE_MB=1024") for `program` ("*" when None); returns the device's settings
pub fn set(dir: &Path, program: Option<&str>, pairs: &[String]) -> Result<Vec<Setting>> {
    let p = program.unwrap_or("*");
    check_program(p)?;
    let mut v = load(dir);
    for kv in pairs {
        let Some((k, val)) = kv.split_once('=') else { bail!("KEY=VALUE expected, got {kv:?}") };
        let k = norm_key(k)?;
        if val.is_empty() || val.chars().any(char::is_whitespace) {
            bail!("{k}: the value can't be empty or hold spaces (unset removes a setting)");
        }
        v.retain(|s| !(s.program == p && s.key == k));
        v.push(Setting { program: p.into(), key: k.clone(), value: val.into(), code_shaping: code_shaping(&k) });
    }
    save(dir, &v)?;
    Ok(v)
}

/// Removes KEYs of `program` ("*" when None; every program's with `all_programs`)
pub fn unset(dir: &Path, program: Option<&str>, keys: &[String], all_programs: bool) -> Result<Vec<Setting>> {
    let p = program.unwrap_or("*");
    let keys: Vec<String> = keys.iter().map(|k| norm_key(k)).collect::<Result<_>>()?;
    let mut v = load(dir);
    v.retain(|s| !((all_programs || s.program == p) && keys.contains(&s.key)));
    save(dir, &v)?;
    Ok(v)
}

pub fn clear(dir: &Path) -> Result<()> {
    save(dir, &[])
}

/// Did this device's current boot point its processes at the file (sim.env from a boot with this feature)?
pub fn boot_reads_it(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("sim.env")).is_ok_and(|t| t.lines().any(|l| l.starts_with("X86SIM_A64_DEVICE_CONF=")))
}

/// One line per setting, for the CLI and MCP text
pub fn describe(v: &[Setting]) -> String {
    if v.is_empty() {
        return "no translator settings (defaults)".into();
    }
    v.iter().map(|s| format!("{} {}={}{}", s.program, s.key, s.value, if s.code_shaping { "  (changes translated code: no shared pre-translated image)" } else { "" })).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_unset_roundtrip() {
        let d = std::env::temp_dir().join(format!("jitconf-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let v = set(&d, None, &["codecache_mb=1024".into(), "X86SIM_A64_INTERP=0".into()]).unwrap();
        assert_eq!(v.len(), 2);
        let v = set(&d, Some("SpringBoard"), &["FUSE_SVC=1".into()]).unwrap();
        assert!(v.iter().any(|s| s.program == "SpringBoard" && s.key == "FUSE_SVC" && s.code_shaping));
        let text = std::fs::read_to_string(path(&d)).unwrap();
        assert!(text.contains("\n* X86SIM_A64_CODECACHE_MB=1024 X86SIM_A64_INTERP=0\nSpringBoard X86SIM_A64_FUSE_SVC=1\n"), "{text}");
        assert_eq!(load(&d), v);
        assert!(set(&d, None, &["LOG=/x".into()]).is_err());
        assert!(set(&d, Some("a b"), &["STATS=1".into()]).is_err());
        let v = unset(&d, None, &["CODECACHE_MB".into(), "FUSE_SVC".into()], false).unwrap();
        assert_eq!(v.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["INTERP", "FUSE_SVC"]);
        let v = unset(&d, None, &["FUSE_SVC".into()], true).unwrap();
        assert_eq!(v.len(), 1);
        clear(&d).unwrap();
        assert!(!path(&d).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn wave_r_knobs_classify_runtime_vs_code_shaping() {
        assert!(!code_shaping("TBISTATS"));
        assert!(!code_shaping("AOT_HOT_ONLY"));
        assert!(!code_shaping("ASTC_SIMD"));
        assert!(!code_shaping("SWIFT_TYPE_DEBUG"));
        assert!(code_shaping("SWIFT_ARC"));
        assert!(code_shaping("TBI_ADAPTIVE"));
    }
}
