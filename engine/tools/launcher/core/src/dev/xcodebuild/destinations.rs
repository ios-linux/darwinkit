//! Destinations: x86Sim's devices as Xcode's simulators (-showdestinations, -destination name= / id= / OS=), booted
//! as Xcode boots a simulator for a run; Xcode's refusal of a destination no device matches; the runtime's root.
use super::{die, note, Ctx};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// An x86Sim device as Xcode's simulator
#[derive(Clone, Debug)]
pub struct Dev {
    pub name: String,
    pub model: String,
    /// "iOS Simulator"
    pub platform: String,
    /// "27.2"
    pub os: String,
    /// the UDID result bundles give the device
    pub udid: String,
    pub path: PathBuf,
    pub id: String,
    pub running: bool,
}

/// The devices (a device pool's template is the pool's, not a destination)
pub fn devices() -> Vec<Dev> {
    crate::instance::summaries_unprobed(0)
        .into_iter()
        .filter_map(|d| {
            let (os, ver) = d.os.split_once(' ').unwrap_or((&d.os, ""));
            if !matches!(os, "iOS" | "tvOS" | "watchOS" | "visionOS") || !d.installed || d.id.ends_with("-template") {
                return None;
            }
            let (platform, os) = (format!("{os} Simulator"), ver.to_string());
            let abs = std::path::absolute(&d.path).unwrap_or_else(|_| d.path.clone());
            Some(Dev { udid: crate::mksimdevice::uuid5_url(abs.to_string_lossy().as_bytes()), running: d.state != "off", name: d.name, model: d.model, platform, os, path: d.path, id: d.id })
        })
        .collect()
}

fn line(d: &Dev) -> String {
    format!("{{ platform:{}, arch:arm64, id:{}, OS:{}, name:{} }}", d.platform, d.udid, d.os, d.name)
}

/// The device a simulator destination names, as Xcode matches it: platform, OS (a version, or latest), id (the UDID;
/// here also the device's folder or name), name (the device's name; here also its model, as Apple's simulators are
/// named after theirs): a running one first
fn matching<'a>(kv: &[(String, String)], devs: &'a [Dev]) -> Option<&'a Dev> {
    let get = |k: &str| kv.iter().rev().find(|(x, _)| x == k).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    let mut c: Vec<&Dev> = devs.iter().filter(|d| get("platform").is_none_or(|p| d.platform == p)).collect();
    match get("OS").filter(|v| *v != "latest") {
        Some(w) => c.retain(|d| d.os == w || d.os.starts_with(&format!("{w}."))),
        None => {
            if let Some(top) = c.iter().map(|d| crate::devices::vkey(&d.os)).max() {
                c.retain(|d| crate::devices::vkey(&d.os) == top);
            }
        }
    }
    if let Some(i) = get("id") {
        c.retain(|d| i.to_uppercase() == d.udid || i == d.id || i == d.name || Path::new(i) == d.path);
    }
    if let Some(n) = get("name") {
        let by_name: Vec<&Dev> = c.iter().filter(|d| d.name == n).copied().collect();
        c = if by_name.is_empty() { c.into_iter().filter(|d| d.model == n).collect() } else { by_name };
    }
    c.sort_by_key(|d| !d.running);
    c.first().copied()
}

/// xcodebuild's list of a scheme's destinations (Xcode 27.2): the placeholders, then every simulator by name
pub fn compatible(scheme: &str, devs: Option<&[Dev]>) -> String {
    let mut out = vec![format!("\tDestinations compatible with the \"{scheme}\" scheme:")];
    for (plat, ph) in [
        ("iOS", "DVTiPhonePlaceholder-iphoneos"),
        ("iOS Simulator", "DVTiOSDeviceSimulatorPlaceholder-iphonesimulator"),
        ("tvOS", "DVTiOSDevicePlaceholder-appletvos"),
        ("tvOS Simulator", "DVTiOSDeviceSimulatorPlaceholder-appletvsimulator"),
        ("visionOS", "DVTiOSDevicePlaceholder-xros"),
        ("visionOS Simulator", "DVTiOSDeviceSimulatorPlaceholder-xrsimulator"),
        ("watchOS", "DVTiOSDevicePlaceholder-watchos"),
        ("watchOS Simulator", "DVTiOSDeviceSimulatorPlaceholder-watchsimulator"),
    ] {
        out.push(format!("\t\t{{ platform:{plat}, id:dvtdevice-{ph}:placeholder, name:Any {plat} Device }}"));
    }
    let mut all: Vec<Dev> = devs.map(<[Dev]>::to_vec).unwrap_or_else(devices);
    all.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(all.iter().map(|d| format!("\t\t{}", line(d))));
    // (then Xcode's incompatible ones: on a Mac, the Mac itself for an iOS scheme; x86Sim has no Mac to list)
    out.extend([String::new(), format!("\tDestinations incompatible with the \"{scheme}\" scheme:")]);
    out.join("\n")
}

fn pairs(dest: &str) -> Vec<(String, String)> {
    dest.split(',').filter_map(|x| x.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn names_device(dest: &str, kv: &[(String, String)]) -> bool {
    !dest.starts_with("generic/") && kv.iter().any(|(k, v)| (k == "name" || k == "id") && !v.is_empty())
}

/// The devices the destinations name, in order ($XCODEBUILD_PHONE first): one that is off is booted (boot), none
/// matching is xcodebuild's error (exit 70) with the bundle of a run that failed to start
pub fn phones(x: &mut Ctx, boot: bool) -> Result<Vec<String>> {
    let mut out: Vec<String> = std::env::var("XCODEBUILD_PHONE").ok().filter(|p| !p.is_empty()).into_iter().collect();
    let mut devs: Option<Vec<Dev>> = None;
    for dest in x.a.destinations.clone() {
        let kv = pairs(&dest);
        if !names_device(&dest, &kv) {
            continue;
        }
        let all = devs.get_or_insert_with(devices);
        let Some(d) = matching(&kv, all).cloned() else {
            // Xcode 27.2: the error (no echo of the specifier), the scheme's destinations, the bundle of a run that
            // failed to start with that error as its issue; exit 70
            let scheme = x.a.scheme().map(String::from).or_else(|| x.a.opt("-xctestrun").and_then(|r| super::console::xctestrun_scheme(Path::new(r)))).unwrap_or_default();
            let msg = format!(
                "Unable to find a device matching the provided destination specifier:\n\n\tThe requested device could not be found because no available devices matched the request.\n\n{}",
                compatible(&scheme, Some(all))
            );
            use std::io::Write;
            let _ = std::io::stdout().flush();
            eprintln!("xcodebuild: error: {msg}");
            failed_start_bundle(x, &msg, None)?;
            return Err(crate::exit::fail(70, ""));
        };
        if boot && !d.running {
            boot_device(&d)?;
            if let Some(m) = devs.as_mut().and_then(|v| v.iter_mut().find(|v| v.path == d.path)) {
                m.running = true;
            }
        }
        let p = d.path.display().to_string();
        if !out.contains(&p) {
            out.push(p);
        }
    }
    Ok(out)
}

/// a device's start to its home screen: measured 40-120 s (cold, a loaded host up to ~200 s)
fn boot_limit() -> f64 {
    std::env::var("X86SIM_BOOT_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(300.0)
}

/// Starts a device that is off and waits for its home screen, as Xcode boots a simulator for a run. Fails at once when
/// it stops while booting, else after the limit
fn boot_device(d: &Dev) -> Result<()> {
    note(&format!("booting {} ({} {})", d.name, d.platform, d.os));
    let t0 = std::time::Instant::now();
    if let Err(e) = crate::sim::start_wait(&d.path, 0) {
        let why = format!("{e:#}");
        return die(&format!("{} did not start: {}", d.name, why.lines().last().unwrap_or("?")), 70);
    }
    let inst = crate::instance::load(&d.path);
    let src = crate::framecheck::Source { ring: Some(inst.ring.clone()), device: inst.dir.clone() };
    while t0.elapsed().as_secs_f64() < boot_limit() {
        if src.wait("home", 10.0, None).0 {
            return Ok(());
        }
        let st = crate::instance::Monitor::default().poll(std::slice::from_ref(&inst));
        if st.first().is_some_and(|s| s.phase == crate::instance::Phase::Off)
            && t0.elapsed().as_secs() > 20
            && !crate::bootwatch::restarted_recently(&inst.dir)
        {
            return die(&format!("{} stopped while booting (its logs: {})", d.name, state_dir(d).display()), 70);
        }
    }
    die(&format!("{} did not reach its home screen in {} s (its logs: {})", d.name, boot_limit() as u64, state_dir(d).display()), 70)
}

/// A device's run folder (var/run-a64-<name>, next to var/device-a64-<name>): its boot and launchd logs
fn state_dir(d: &Dev) -> PathBuf {
    let base = d.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    base.strip_prefix("device-").map(|rest| d.path.with_file_name(format!("run-{rest}"))).filter(|r| r.is_dir()).unwrap_or(d.path.clone())
}

/// The simulator runtime's RuntimeRoot (Xcode names the runtime's Main Thread Checker in the .xctestrun by its path
/// on the machine): the destination device's, else x86Sim's newest of the SDK's version
pub fn runtime_root(x: &Ctx, sdk: &str, version: &str) -> Option<PathBuf> {
    let root = crate::aot::repo_root();
    let mut devs = None;
    for dest in &x.a.destinations {
        let kv = pairs(dest);
        if !names_device(dest, &kv) {
            continue;
        }
        let rt = matching(&kv, devs.get_or_insert_with(devices)).and_then(|d| std::fs::read_to_string(d.path.join("runtime")).ok()).map(|s| s.trim().to_string());
        if let Some(r) = rt.map(|rt| root.join("runtimes").join(rt).join("RuntimeRoot")).filter(|r| r.is_dir()) {
            return Some(r);
        }
    }
    let prefix = match sdk {
        "appletvsimulator" => "tvos",
        "watchsimulator" => "watchos",
        "xrsimulator" => "xros",
        _ => "ios",
    };
    let mut hits = super::args::glob(root.join(format!("runtimes/{prefix}-{version}-*/RuntimeRoot")));
    // a release build (24B8117) over a seed's (24B91016s)
    static REL: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| regex_lite::Regex::new(r"-\d+[A-Z]\d+-").unwrap());
    hits.sort_by_key(|p| (!REL.is_match(&p.to_string_lossy()), p.clone()));
    hits.into_iter().next()
}

/// The result bundle Xcode writes for a test run it refused before starting (-resultBundlePath): the action failed to
/// start, the error its issue
pub fn failed_start_bundle(x: &Ctx, message: &str, title: Option<&str>) -> Result<()> {
    let Some(rb) = x.a.opt("-resultBundlePath").map(|r| r.trim_end_matches('/').to_string()).filter(|r| !r.is_empty() && !Path::new(r).exists()) else { return Ok(()) };
    let mut argv = vec!["--start-error".to_string(), message.into(), "--result-bundle".into(), rb.clone(), "--out".into(), format!("{rb}.x86sim"), "--quiet".into()];
    if let Some(t) = title.map(String::from).or_else(|| x.a.first_testable()) {
        argv.extend(["--start-title".into(), t]);
    }
    if let Some(xr) = x.a.opt("-xctestrun").map(PathBuf::from).or_else(|| super::newest_xctestrun(&x.a)) {
        argv.extend(["--xctestrun".into(), xr.display().to_string()]);
    }
    let mut ctx = x.xcb.clone();
    ctx.project = Some(x.a.container_name().0);
    ctx.scheme = Some(x.a.scheme().unwrap_or("").to_string());
    ctx.source = Some(std::env::current_dir()?.display().to_string());
    // (a scheme with test plans: the bundle names its default plan, as Xcode's)
    if let Some(p) = x.a.default_plan() {
        ctx.plan = Some(p);
    }
    super::xctest_run(None, argv, &ctx);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, model: &str, os: &str, running: bool) -> Dev {
        Dev {
            name: name.into(),
            model: model.into(),
            platform: "iOS Simulator".into(),
            os: os.into(),
            udid: format!("U-{}", name.to_uppercase()),
            path: format!("/v/device-a64-{name}").into(),
            id: format!("device-a64-{name}"),
            running,
        }
    }

    #[test]
    fn match_like_xcode() {
        let devs = vec![dev("a", "iPhone 17 Pro", "27.2", false), dev("b", "iPhone 17 Pro", "27.2", true), dev("old", "iPhone 16", "26.0", true)];
        let m = |d: &str| matching(&pairs(d), &devs).map(|d| d.name.clone());
        assert_eq!(m("platform=iOS Simulator,name=iPhone 17 Pro").as_deref(), Some("b")); // (a running one first)
        assert_eq!(m("platform=iOS Simulator,name=a").as_deref(), Some("a"));
        assert_eq!(m("platform=iOS Simulator,OS=26.0,name=old").as_deref(), Some("old"));
        assert_eq!(m("platform=iOS Simulator,name=old"), None); // (latest OS only)
        assert_eq!(m("platform=iOS Simulator,id=u-a").as_deref(), Some("a"));
        assert_eq!(m("platform=tvOS Simulator,name=a"), None);
        assert!(!names_device("generic/platform=iOS Simulator", &pairs("generic/platform=iOS Simulator")));
        assert!(compatible("S", Some(&devs)).contains("\t\t{ platform:iOS Simulator, arch:arm64, id:U-A, OS:27.2, name:a }\n\t\t{ platform:iOS Simulator, arch:arm64, id:U-B"));
    }
}
