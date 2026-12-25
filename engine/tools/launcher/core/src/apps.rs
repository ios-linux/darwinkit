//! Apps on a phone, as `xcrun simctl install|uninstall|launch|listapps`: install / uninstall go to the phone's
//! com.x86sim.openurl job (host/openurl) as one line each, launch / listapps / terminate as its JSON requests
//! (crate::simctl). It installs through InstallCoordination -> installd (LaunchServices registers the app, the home
//! screen shows its icon) and launches through FrontBoard. Used by `x86sim install|uninstall` (x86sim ctl simctl),
//! x86sim test, the hub ("Install app…") and the MCP tools app_install / app_uninstall / app_launch / app_list.
use crate::instance::Instance;
use crate::simctl::Dev;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The bundle id in an .app's Info.plist (CFBundleIdentifier), XML or binary plist
pub fn bundle_id(app: &Path) -> Option<String> {
    plist::Value::from_file(app.join("Info.plist")).ok()?.as_dictionary()?.get("CFBundleIdentifier")?.as_string().map(String::from)
}

#[derive(Debug, Clone, Serialize)]
pub struct Installed {
    pub bundle_id: String,
    /// installd's answer line (install <path> (<bundle id>): ok), and the AOT update's
    pub answer: String,
    /// a device build (.ipa, .xcarchive, device .app) converted for the simulator first (crate::devapp)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub converted: Option<crate::devapp::Prepared>,
}

fn line_is_error(l: &str) -> bool {
    l.split_whitespace().any(|tok| {
        let w = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        w.eq_ignore_ascii_case("failed") || w.eq_ignore_ascii_case("error")
    })
}

/// Sends `line` to the device's host/openurl and waits for its answer line in the openurl log (the first new line
/// `is_answer` takes). Retries pre-delivery queue contention cleanly, seeks from `start` instead of re-reading from
/// byte 0, and backs off gently from 20 ms to 250 ms. An answer that says failed / error is an error.
fn line_request(data: &Path, line: &str, is_answer: impl Fn(&str) -> bool, timeout: u64) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let log = crate::openurl::log(data);
    let mut start = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let mut enqueued = false;
    for attempt in 1..=3 {
        match crate::openurl::enqueue(data, line) {
            Ok(()) => {
                enqueued = true;
                break;
            }
            Err(e) if attempt < 3 && e.kind() == std::io::ErrorKind::TimedOut => {
                std::thread::sleep(Duration::from_millis(250 * attempt as u64));
            }
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::ensure!(enqueued, "failed to enqueue openurl request");
    let end = Instant::now() + Duration::from_secs(timeout);
    let mut poll_ms = 20u64;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(poll_ms));
        poll_ms = (poll_ms * 3 / 2).min(250);
        let Ok(mut f) = std::fs::File::open(&log) else { continue };
        if f.metadata().is_ok_and(|m| m.len() < start) {
            start = 0;
        }
        let _ = f.seek(SeekFrom::Start(start));
        let mut b = Vec::new();
        let _ = f.read_to_end(&mut b);
        if b.is_empty() {
            continue;
        }
        let new = String::from_utf8_lossy(&b);
        if let Some(l) = new.lines().find(|l| is_answer(l)) {
            if line_is_error(l) {
                bail!("{l}");
            }
            return Ok(l.to_string());
        }
        if let Some(last_nl) = b.iter().rposition(|&c| c == b'\n') {
            start += (last_nl + 1) as u64;
        }
    }
    bail!("no answer in {timeout} s (is the device booted? see {})", log.display())
}

/// The device's AOT cache dir when installs update it (X86SIM_APP_AOT=0: they don't)
fn app_aot_jc(dev: &Path) -> Option<PathBuf> {
    if std::env::var("X86SIM_APP_AOT").is_ok_and(|v| v != "1") {
        return None;
    }
    Dev::new(dev).sim_env("X86SIM_A64_JITCACHE_DIR").map(PathBuf::from)
}

/// `x86sim aot --jc <jc> --device <dev> app ...` (crate::appcache): the app tier's placement and image for an
/// install / uninstall, in one transaction. Its last output line; None when it failed (the app then runs live).
fn aot_update(dev: &Path, jc: &Path, args: &[&std::ffi::OsStr]) -> Option<String> {
    // its progress goes to stderr; stdout's last line is the result
    let out = crate::aot::tool("aot").arg("--jc").arg(jc).arg("--device").arg(dev).arg("app").args(args).stdin(Stdio::null()).stderr(Stdio::inherit()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).lines().next_back().unwrap_or_default().to_string())
}

/// Installs a simulator .app on a running device: staged into a unique per-invocation temp dir inside its data dir
/// (preventing concurrent installs of the same `.app` name from clobbering each other and cleaning up staged copies
/// unconditionally), installed by installd, then translated ahead of time (aot_update). Returns the answer lines.
fn install_app(dev: &Path, app: &Path) -> Result<String> {
    struct StageCleanup(PathBuf);
    impl Drop for StageCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let base = app.file_name().context("no app name")?.to_string_lossy().into_owned();
    let data = dev.join("data");
    let rel_stage = format!("tmp/x86sim-install-{}-{}", std::process::id(), crate::simctl::rand_hex(8));
    let stage = data.join(&rel_stage);
    std::fs::create_dir_all(&stage)?;
    let _cleanup = StageCleanup(stage.clone());
    let st = Command::new("cp").arg("-a").arg(app).arg(&stage).status()?;
    anyhow::ensure!(st.success(), "copying {} into the device failed", app.display());
    let rel_app = format!("{rel_stage}/{base}");
    let answer = line_request(&data, &format!("install {rel_app}"), |l| l.starts_with("install ") && l.contains(&rel_app), 120)?;
    let Some(jc) = app_aot_jc(dev) else { return Ok(answer) };
    // the installed copy: the newest container holding it
    let Some(inst) = std::fs::read_dir(data.join("Containers/Bundle/Application"))?
        .flatten()
        .map(|c| c.path().join(&base))
        .filter(|p| p.exists())
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
    else {
        return Ok(answer);
    };
    match aot_update(dev, &jc, &["install".as_ref(), inst.as_os_str()]) {
        Some(l) => Ok(format!("{answer}\n{l}")),
        None => {
            eprintln!("x86sim install: no AOT image for {base}: it runs live (placement and image unchanged)");
            Ok(answer)
        }
    }
}

/// Installs an .app, .ipa, .xcarchive, zip / tarball or http(s) URL of one on a running device (simctl install):
/// a device build is made a simulator .app first (crate::devapp; FairPlay-encrypted App Store apps are refused)
pub fn install_at(dev: &Path, input: &str) -> Result<Installed> {
    crate::simctl::need_booted(&Dev::new(dev))?;
    let src = crate::devapp::fetch(input)?;
    let work = crate::devapp::work_dir().join(format!("install-{}-{}", std::process::id(), crate::simctl::rand_hex(8)));
    let r = crate::devapp::prepare(&src, &work).and_then(|p| {
        crate::devapp::validate_simulator_bundle(&p.app)?;
        let answer = install_app(dev, &p.app)?;
        Ok(Installed { bundle_id: bundle_id(&p.app).unwrap_or_default(), answer, converted: p.converted.then_some(p) })
    });
    let _ = std::fs::remove_dir_all(&work);
    r
}

/// Uninstalls an app from a running device (simctl uninstall).
/// #713: skips rewriting the ~4.1 GB shared AOT image/index on uninstall; the next app install
/// or upkeep pass drops stale rows lazily.
pub fn uninstall_at(dev: &Path, bundle_id: &str) -> Result<String> {
    crate::simctl::need_booted(&Dev::new(dev))?;
    let data = dev.join("data");
    line_request(&data, &format!("uninstall {bundle_id}"), |l| l.starts_with(&format!("uninstall {bundle_id}:")), 60)
}

/// Installs an app on a running phone (install_at)
pub fn install(inst: &Instance, app: &Path) -> Result<Installed> {
    install_at(&inst.dir, &app.to_string_lossy())
}

pub fn uninstall(inst: &Instance, bundle_id: &str) -> Result<String> {
    uninstall_at(&inst.dir, bundle_id)
}

/// Opens an app (simctl launch); extra arguments go to the app
pub fn launch(inst: &Instance, bundle_id: &str, args: &[String]) -> Result<String> {
    launch_env(inst, bundle_id, args, &[])
}

/// `launch` with environment variables for the app (simctl launch's SIMCTL_CHILD_*, `x86sim launch --env K=V`).
/// Answers simctl launch's line "<bundle id>: <pid>".
pub fn launch_env(inst: &Instance, bundle_id: &str, args: &[String], env: &[(String, String)]) -> Result<String> {
    for (k, _) in env {
        anyhow::ensure!(!k.is_empty() && !k.contains('=') && !k.contains('\0'), "environment variable name {k:?}: not empty, no '='");
    }
    let mut l = crate::simctl::Launch { bundle: bundle_id.to_string(), args: args.to_vec(), ..Default::default() };
    for (k, v) in env {
        l.env.insert(k.clone(), serde_json::json!(v));
    }
    crate::simctl::simctl_child_env(&mut l.env);
    let pid = crate::simctl::launch(&crate::simctl::Dev::of(inst), &l).map_err(|e| anyhow::anyhow!("launch {bundle_id}: {e}"))?;
    Ok(format!("{bundle_id}: {pid}"))
}

/// An app a device has, read from its files (no running phone needed)
#[derive(Clone, Debug, serde::Serialize)]
pub struct AppEntry {
    pub bundle_id: String,
    pub name: String,
    /// installed by the user (else one of Apple's in the runtime)
    pub user: bool,
}

/// The device's apps from disk: what was installed (data/Containers/Bundle/Application) first, then Apple's visible
/// apps in the runtime (RuntimeRoot/Applications: the ones with an icon, not hidden, launchable, no wallpapers), each
/// list by name
pub fn on_disk(inst: &Instance) -> Vec<AppEntry> {
    let mut plists = vec![];
    let user_root = inst.dir.join("data/Containers/Bundle/Application");
    let apps_in = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|a| a.path()).filter(|p| p.extension().is_some_and(|e| e == "app"));
    for c in std::fs::read_dir(&user_root).into_iter().flatten().flatten() {
        plists.extend(apps_in(&c.path()).map(|a| (true, a.join("Info.plist"))));
    }
    plists.extend(apps_in(&inst.runtime_root.join("Applications")).map(|a| (false, a.join("Info.plist"))));
    let mut v: Vec<AppEntry> = plists
        .into_iter()
        .filter_map(|(user, p)| {
            let d = plist::Value::from_file(p).ok()?.into_dictionary()?;
            let s = |k: &str| d.get(k).and_then(|v| v.as_string()).filter(|s| !s.is_empty());
            let b = s("CFBundleIdentifier")?;
            let hidden = d.get("SBAppTags").and_then(|v| v.as_array()).is_some_and(|t| t.iter().any(|x| x.as_string() == Some("hidden")));
            let prohibited = d.get("LSApplicationLaunchProhibited").is_some_and(|v| v.as_boolean() != Some(false));
            let icon = ["CFBundleIcons", "CFBundleIconFiles", "CFBundleIconName"].iter().any(|k| d.get(k).is_some());
            if !user && (hidden || prohibited || !icon || b.contains("Poster")) {
                return None;
            }
            Some(AppEntry { bundle_id: b.to_string(), name: s("CFBundleDisplayName").or(s("CFBundleName")).unwrap_or(b).to_string(), user })
        })
        .collect();
    v.sort_by(|a, b| b.user.cmp(&a.user).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    v.dedup_by(|a, b| a.bundle_id == b.bundle_id);
    v
}

/// Installed apps (simctl listapps): its table, a line per app (bundle id, type, name)
pub fn list(inst: &Instance) -> Result<String> {
    let apps = crate::simctl::listapps(&crate::simctl::Dev::of(inst)).map_err(|e| anyhow::anyhow!("listapps: {e}"))?;
    Ok(crate::simctl::listapps_text(&apps).trim().to_string())
}

/// Stops a running app (simctl terminate); answers nothing (as the command prints nothing)
pub fn terminate(inst: &Instance, bundle_id: &str) -> Result<String> {
    crate::simctl::terminate(&crate::simctl::Dev::of(inst), bundle_id).map_err(|e| anyhow::anyhow!("terminate {bundle_id}: {e}"))?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::line_is_error;

    #[test]
    fn line_is_error_avoids_app_name_false_positives() {
        assert!(!line_is_error("installed com.foo.error ErrorTracker.app"));
        assert!(!line_is_error("launched com.example.failed-checks ok"));
        assert!(line_is_error("install failed: missing bundle"));
        assert!(line_is_error("error: app not found"));
        assert!(line_is_error("openurl error launching app"));
    }
}
