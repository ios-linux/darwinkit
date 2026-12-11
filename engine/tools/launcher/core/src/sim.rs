//! Devices, models and runtimes on disk, and a device's start / stop / restart (crate::instance).
use crate::aot::{repo_root, scratch};
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn runtimes() -> Vec<(String, PathBuf)> {
    let dir = repo_root().join("runtimes");
    let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let rr = e.path().join("RuntimeRoot");
            crate::dyldcache::Cache::cache_dir(&rr).join(crate::dyldcache::CACHE_NAME).exists().then(|| (runtime_label(&e.file_name().to_string_lossy()), rr))
        })
        .collect();
    v.sort();
    v
}

pub fn devices() -> Vec<(String, PathBuf)> {
    let dir = repo_root().join("var");
    let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("device-a64") && e.path().join("sim.env").exists())
        .map(|e| (device_label(&e.path()), e.path()))
        .collect();
    v.sort();
    v
}

/// Models 2: the device types a runtime is limited to (its profile's restrictedToDeviceTypes; empty: any model of
/// its supported families). iOS 27.2 24B91016s is the iPhone Duo's (iPhone19,4) build; 24B8117 lists the Duo as
/// unsupported. The profile is a binary plist whose strings are plain ASCII: the model ids in a profile with that
/// key are its restriction (a restricted profile has no unsupportedDeviceTypes).
pub fn runtime_restricted_to(runtime_root: &Path) -> Vec<String> {
    profile_models(runtime_root, b"restrictedToDeviceTypes")
}

/// The device types a runtime's profile lists as unsupported (unsupportedDeviceTypes): iOS 27.2 24B8117 leaves out
/// the iPhone Duo, which has a build of its own. Same reading as runtime_restricted_to (a profile has one or the other).
pub fn runtime_unsupported(runtime_root: &Path) -> Vec<String> {
    profile_models(runtime_root, b"unsupportedDeviceTypes")
}

fn profile_models(runtime_root: &Path, key: &[u8]) -> Vec<String> {
    let Some(profile) = std::fs::canonicalize(runtime_root).ok().and_then(|r| r.parent().map(|p| p.join("profile.plist"))) else { return vec![] };
    let Ok(b) = std::fs::read(profile) else { return vec![] };
    if !b.windows(key.len()).any(|w| w == key) {
        return vec![];
    }
    let mut out = plist_model_ids(&b);
    out.sort();
    out.dedup();
    out
}

/// Every model id ("iPhone19,4", "Watch8,4", "AppleTV18,1", "RealityDevice14,1") stored as a string in a binary plist:
/// its ASCII string objects (marker 0x5N, N = length; 0x5F then an int 0x10 LEN for 15 and up). Read as objects, not
/// by name prefix: a scan for "iPhone"/"iPad" missed the other platforms' ids, so a tvOS / watchOS / visionOS build
/// limited to some devices looked like one that takes them all.
fn plist_model_ids(b: &[u8]) -> Vec<String> {
    let is_id = |t: &[u8]| {
        let l = t.iter().take_while(|c| c.is_ascii_alphabetic()).count();
        let rest = &t[l..];
        let Some(k) = rest.iter().position(|&c| c == b',') else { return false };
        l > 0 && k > 0 && rest[..k].iter().all(u8::is_ascii_digit) && rest.len() > k + 1 && rest[k + 1..].iter().all(u8::is_ascii_digit)
    };
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let (n, s) = match b[i] & 0x0f {
            _ if b[i] & 0xf0 != 0x50 => (usize::MAX, 0),
            0x0f if b.get(i + 1) == Some(&0x10) => (b.get(i + 2).copied().unwrap_or(0) as usize, i + 3),
            0x0f => (usize::MAX, 0),
            n => (n as usize, i + 1),
        };
        // past a string read: its own bytes can look like markers ("W" is 0x57: "atch8,4" inside "Watch8,4")
        match b.get(s..s.saturating_add(n)).filter(|t| is_id(t)) {
            Some(t) => {
                out.push(String::from_utf8_lossy(t).into_owned());
                i = s + n;
            }
            None => i += 1,
        }
    }
    out
}

/// A model id's name ("iPhone19,4" -> "iPhone Duo"), else the id itself
pub fn model_name(model_id: &str) -> String {
    model_list().iter().find(|m| m.1 == model_id).map_or_else(|| model_id.to_string(), |m| m.0.clone())
}

/// Whether a device of `model_id` can run on this runtime, as CoreSimulator decides it from the runtime's profile
/// (families are not checked: a model only meets runtimes of its own platform): in its restrictedToDeviceTypes when it
/// has one, and not in its unsupportedDeviceTypes. `simctl create` refuses the rest ("Incompatible device"). iOS 27.2
/// 24B8117 refuses the iPhone Duo: a Duo on it boots, but its SpringBoard predates the Duo and treats the inner screen
/// as a second display to activate by hand ("Activate Display" / "Power Off Display" on every unfold).
pub fn runtime_allows(runtime_root: &Path, model_id: &str) -> bool {
    let r = runtime_restricted_to(runtime_root);
    (r.is_empty() || r.iter().any(|m| m == model_id)) && !runtime_unsupported(runtime_root).iter().any(|m| m == model_id)
}

/// Why a device can't run on its runtime (CoreSimulator lists such a device as unavailable and won't boot it), None
/// when it can: the runtime's profile refuses the device's model (runtime_allows)
pub fn device_unavailable(dev: &Path) -> Option<String> {
    let model = std::fs::read_to_string(dev.join("model")).map(|s| s.trim().to_string()).ok()?;
    let model_id = &model_list().iter().find(|m| m.0 == model || m.1 == model)?.1;
    let rt = device_runtime(dev);
    if !rt.exists() || runtime_allows(&rt, model_id) {
        return None;
    }
    let d = rt_dir(&rt);
    let os = parse_runtime_dir(&d).map(|(p, v, b)| format!("{} {v} ({b})", platform_name(p))).unwrap_or(d);
    Some(format!("{os} does not support {model} (Apple's simulator refuses it): make a new {model}, it gets the build that supports it"))
}

/// The RuntimeRoot a device boots on: its `runtime` file (a runtimes/ dir name, device create --ios), else 27.0
pub fn device_runtime(dev: &Path) -> PathBuf {
    let d = std::fs::read_to_string(dev.join("runtime")).map(|s| s.trim().to_string()).unwrap_or_default();
    let d = if d.is_empty() { "ios-27.2-24B8117-arm64".to_string() } else { d };
    repo_root().join("runtimes").join(d).join("RuntimeRoot")
}

/// Platforms 1: the runtimes/ dir prefixes ("ios", "tvos", "watchos"), as crate::runtimefetch names them
pub const PLATFORMS: [&str; 4] = ["ios", "tvos", "watchos", "xros"];

/// Platforms 1: "ios" -> "iOS", "tvos" -> "tvOS", "watchos" -> "watchOS"
pub fn platform_name(platform: &str) -> &'static str {
    match platform {
        "tvos" => "tvOS",
        "watchos" => "watchOS",
        "xros" => "visionOS",
        _ => "iOS",
    }
}

/// Platforms 1: the build Add-phone offers to download when no runtime of a platform is installed
pub fn platform_default_build(platform: &str) -> (&'static str, &'static str) {
    match platform {
        "tvos" => ("27.2", "24K150"),
        "watchos" => ("27.2", "24S118"),
        "xros" => ("27.2", "24N120"),
        _ => (crate::setup::DEFAULT_VERSION, crate::setup::DEFAULT_BUILD),
    }
}

/// Platforms 1: (platform, version, build) of a runtimes/ dir name ("tvos-27.2-24K150-arm64"), None for other dirs
pub fn parse_runtime_dir(dir: &str) -> Option<(&'static str, String, String)> {
    let mut it = dir.split('-');
    let (plat, version, build) = (it.next()?, it.next()?, it.next()?);
    let p = PLATFORMS.iter().find(|p| **p == plat)?;
    Some((p, version.to_string(), build.to_string()))
}

fn rt_dir(runtime_root: &Path) -> String {
    runtime_root.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The JIT/AOT cache dir of a runtime, as the boot picks it: 27.0 the default one, others $SCRATCH/jc-<build>
/// (tvOS / watchOS runtimes too)
pub fn jc_for(runtime_root: &Path) -> PathBuf {
    match parse_runtime_dir(&rt_dir(runtime_root)) {
        Some((_, _, build)) if build != "24A434" => scratch().join(format!("jc-{build}")),
        _ => crate::aot::Paths::default_jc(),
    }
}

/// "ios-27.2-24B8117-arm64" -> "iOS 27.2 (24B8117)"
fn runtime_label(dir: &str) -> String {
    match parse_runtime_dir(dir) {
        Some((p, ver, build)) => format!("{} {ver} ({build})", platform_name(p)),
        None => dir.to_string(),
    }
}

/// Platforms 1: a model's platform ("ios", "tvos", "watchos"): its devicetypes-a64.json entry's "platform" (by model
/// identifier), else from the identifier itself
pub fn model_platform(model_id: &str) -> &'static str {
    static M: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    let m = M.get_or_init(|| {
        let txt = std::fs::read_to_string(repo_root().join("cli/lib/devicetypes-a64.json")).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
        v.as_object().into_iter().flat_map(|o| o.values()).filter_map(|t| Some((t["model"].as_str()?.to_string(), t["platform"].as_str()?.to_string()))).collect()
    });
    match m.get(model_id).map(|s| s.as_str()) {
        Some("tvos") => "tvos",
        Some("watchos") => "watchos",
        Some("xros") => "xros",
        Some(_) => "ios",
        None if model_id.starts_with("AppleTV") => "tvos",
        None if model_id.starts_with("Watch") => "watchos",
        None if model_id.starts_with("RealityDevice") => "xros",
        None => "ios",
    }
}

/// The phone models a device can be made of (cli/lib/devicetypes-a64.json, from Xcode's device types): (name, model id)
pub fn models() -> Vec<(String, String)> {
    model_list().to_vec()
}

/// [`models`], without a copy (read once)
pub(crate) fn model_list() -> &'static [(String, String)] {
    static M: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    M.get_or_init(load_models)
}

fn load_models() -> Vec<(String, String)> {
    let txt = std::fs::read_to_string(repo_root().join("cli/lib/devicetypes-a64.json")).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
    let out: Vec<(String, String)> = v.as_object().into_iter().flatten().map(|(name, t)| (name.clone(), t["model"].as_str().unwrap_or("").to_string())).collect();
    // newest to oldest, as cli/lib/devicetypes-a64.json lists them (serde_json's map is sorted by name, so the file's
    // own order is read from where each name sits in it), iPhones before iPads, then Apple TV, then Apple Watch
    let at = |name: &str| txt.find(&format!("\"{name}\": {{")).unwrap_or(usize::MAX);
    // models the runtime lists as unsupported (with a "note": the iPhone Duo) are appended at the end of the file: they
    // go right after the last model of their own generation ("iPhone19,4" after the other iPhone19s)
    let generation = |id: &str| id.split(',').next().unwrap_or("").to_string();
    let noted = |name: &str| v.get(name).is_some_and(|t| t.get("note").is_some());
    let pos = |m: &(String, String)| -> (usize, usize) {
        let own = at(&m.0);
        if !noted(&m.0) {
            return (own, 0);
        }
        let g = generation(&m.1);
        let last = out.iter().filter(|o| !noted(&o.0) && generation(&o.1) == g).map(|o| at(&o.0)).max();
        last.map(|l| (l, 1)).unwrap_or((own, 0))
    };
    let group = |m: &(String, String)| match v.get(&m.0).and_then(|t| t["platform"].as_str()) {
        Some("tvos") => 2,
        Some("watchos") => 3,
        Some("xros") => 4,
        _ if m.0.starts_with("iPhone") => 0,
        _ => 1,
    };
    let mut keyed: Vec<_> = out.iter().map(|m| ((group(m), pos(m)), m.clone())).collect();
    keyed.sort_by_key(|k| k.0);
    keyed.into_iter().map(|k| k.1).collect()
}

/// "iPhone 17 Pro Max · Pro Max" from the device's sim.env (model) and name file (else the folder name)
fn device_label(dir: &Path) -> String {
    let folder = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let name = std::fs::read_to_string(dir.join("name")).map(|s| s.trim().to_string()).unwrap_or(folder);
    let env = std::fs::read_to_string(dir.join("sim.env")).unwrap_or_default();
    let model = env.lines().find_map(|l| l.strip_prefix("SIMULATOR_MODEL_IDENTIFIER=")).unwrap_or("");
    if model.is_empty() {
        return name;
    }
    let product = model_list().iter().find(|m| m.1 == model).map_or_else(|| model.to_string(), |m| m.0.clone());
    if product == name {
        product
    } else {
        format!("{product} · {name}")
    }
}

/// A device's folder: `device create` (or clone, the pool, saved restore) wrote its `runtime`, or a boot its sim.env
pub fn is_device(dir: &Path) -> bool {
    dir.join("runtime").is_file() || dir.join("sim.env").is_file()
}

/// The error (exit 2) for a folder that is no device: nothing makes one but `device create`
pub fn no_device(dir: &Path) -> anyhow::Error {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    crate::exit::fail(2, format!("no device {name} ({}): make one with `x86sim device create --model MODEL NAME` (x86sim device list)", dir.display()))
}

/// New device of a model on a runtime (crate::devices::create): var/device-a64-<name>
pub fn create_device(model: &str, name: &str, runtime_root: &Path) -> Result<PathBuf> {
    let rt = rt_dir(runtime_root);
    let name = Some(name.trim()).filter(|n| !n.is_empty());
    crate::devices::create(model, Some(&rt), name, &mut std::io::sink())
}

/// Boots a device in its own prefix / state dir / ring (crate::instance); the default device keeps the default dirs
pub fn start(device: &Path) -> Result<u32> {
    start_wait(device, 0)
}

/// `start`, waiting up to `wait_s` for room at a host limit (crate::limits)
pub fn start_wait(device: &Path, wait_s: u64) -> Result<u32> {
    start_as(device, wait_s, &crate::queue::Who::me("cli"))
}

/// `start_wait` as `who` in the queue (crate::queue)
pub fn start_as(device: &Path, wait_s: u64, who: &crate::queue::Who) -> Result<u32> {
    let inst = crate::instance::load(device);
    let others = crate::instance::Monitor::default().poll(&crate::instance::list());
    crate::instance::start_as(&inst, &others, wait_s, who)
}

pub fn stop(device: &Path) -> Result<()> {
    let inst = crate::instance::load(device);
    let sts = crate::instance::Monitor::default().poll(std::slice::from_ref(&inst));
    crate::instance::stop(&inst, sts.first())
}

/// A systemd user manager this process can reach (`systemd-run --user` works). Not there: a distro without systemd
/// (Devuan, Void, Gentoo/OpenRC, MX on sysvinit, ...), or a session without one (ssh, containers, sudo -u).
pub fn user_systemd() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| Command::new("systemctl").args(["--user", "show-environment"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()))
}

/// Stop and start again, keeping the phone's GPU helper.
pub fn restart(device: &Path) -> Result<u32> {
    let inst = crate::instance::load(device);
    let all = crate::instance::list();
    let sts = crate::instance::Monitor::default().poll(&all);
    let st = sts.iter().find(|s| s.id == inst.id);
    let others: Vec<_> = sts.iter().filter(|s| s.id != inst.id).cloned().collect();
    crate::instance::restart(&inst, st, &others)
}

#[cfg(test)]
mod profile_tests {
    // bplist ASCII strings: 0x5N + N bytes, or 0x5F 0x10 LEN for 15 and up
    fn s(t: &str) -> Vec<u8> {
        let mut v = if t.len() < 15 { vec![0x50 | t.len() as u8] } else { vec![0x5f, 0x10, t.len() as u8] };
        v.extend_from_slice(t.as_bytes());
        v
    }

    #[test]
    fn every_platforms_model_ids() {
        let mut b = b"bplist00".to_vec();
        for t in ["restrictedToDeviceTypes", "iPhone19,4", "Watch8,4", "AppleTV18,1", "RealityDevice14,1", "iPad17,4", "com.apple.carplay"] {
            b.extend(s(t));
        }
        let mut got = super::plist_model_ids(&b);
        got.sort();
        assert_eq!(got, ["AppleTV18,1", "RealityDevice14,1", "Watch8,4", "iPad17,4", "iPhone19,4"]);
    }
}
