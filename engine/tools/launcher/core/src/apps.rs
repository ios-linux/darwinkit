//! Apps on a phone, as `xcrun simctl install|uninstall|launch|listapps`: install / uninstall go to the phone's
//! com.x86sim.openurl job (host/openurl) as one line each, launch / listapps / terminate as its JSON requests
//! (crate::simctl). It installs through InstallCoordination -> installd (LaunchServices registers the app, the home
//! screen shows its icon) and launches through FrontBoard. Used by `x86sim install|uninstall` (x86sim ctl simctl),
//! x86sim test, the hub ("Install app…") and the MCP tools app_install / app_uninstall / app_launch / app_list.
use crate::instance::Instance;
use crate::simctl::Dev;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const APP_MAX_ATTEMPTS: usize = 3;
const APP_RETRY_BACKOFF_MS: [u64; 2] = [350, 750];
const APP_BRIDGE_RECOVER_MS: u64 = 750;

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

fn token_is_error(tok: &str) -> bool {
    let w = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    w.eq_ignore_ascii_case("failed") || w.eq_ignore_ascii_case("error")
}

fn line_is_error(l: &str) -> bool {
    if let Some((prefix, rest)) = l.split_once(": ") {
        let status = rest.trim();
        if status.eq_ignore_ascii_case("ok") {
            return false;
        }
        let prefix_err = prefix.split_whitespace().last().is_some_and(token_is_error);
        return prefix_err || status.split_whitespace().any(token_is_error);
    }
    l.split_whitespace().any(token_is_error)
}

/// Sends `line` to the device's host/openurl and waits for its complete `\n`-terminated answer line in the openurl
/// log (the first new line `is_answer` takes). Retries pre-delivery queue contention cleanly, cleans up any
/// unconsumed queue line on timeout, seeks from `start` instead of re-reading from byte 0, and backs off gently
/// from 20 ms to 250 ms. An answer that says failed / error is an error.
fn line_request_within(data: &Path, line: &str, is_answer: impl Fn(&str) -> bool, timeout: Duration) -> Result<String> {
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
    let end = Instant::now() + timeout;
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
        let Some(last_nl) = b.iter().rposition(|&c| c == b'\n') else {
            continue;
        };
        let complete = String::from_utf8_lossy(&b[..last_nl]);
        if let Some(l) = complete.lines().find(|l| is_answer(l)) {
            if line_is_error(l) {
                bail!("{l}");
            }
            return Ok(l.to_string());
        }
        start += (last_nl + 1) as u64;
    }
    crate::openurl::remove_if_owned(data, &format!("{line}\n"));
    bail!("no answer in {} s (is the device booted? see {})", timeout.as_secs(), log.display())
}

fn line_request(data: &Path, line: &str, is_answer: impl Fn(&str) -> bool, timeout: u64) -> Result<String> {
    line_request_within(data, line, is_answer, Duration::from_secs(timeout))
}

#[derive(Debug, Clone)]
struct AppRpcErr {
    msg: String,
    nserror: Option<Value>,
}

impl AppRpcErr {
    fn plain(msg: impl Into<String>) -> Self {
        Self { msg: msg.into(), nserror: None }
    }
}

fn nserror_code(e: &Value) -> Option<i64> {
    e.get("error_code")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
}

fn nserror_any(e: &Value, depth: usize, pred: &impl Fn(&Value) -> bool) -> bool {
    if depth == 0 || !e.is_object() {
        return false;
    }
    if pred(e) {
        return true;
    }
    let Some(ui) = e.get("userInfo").and_then(Value::as_object) else {
        return false;
    };
    if let Some(u) = ui.get("NSUnderlyingError") {
        if nserror_any(u, depth - 1, pred) {
            return true;
        }
    }
    if let Some(arr) = ui.get("NSMultipleUnderlyingErrorsKey").and_then(Value::as_array) {
        if arr.iter().any(|u| nserror_any(u, depth - 1, pred)) {
            return true;
        }
    }
    false
}

fn is_xpc_disconnect_nserror(e: &Value) -> bool {
    nserror_any(e, 6, &|obj| {
        obj.get("error_domain").and_then(Value::as_str) == Some("NSCocoaErrorDomain")
            && matches!(nserror_code(obj), Some(4097 | 4099))
    })
}

fn is_xpc_disconnect_msg(msg: &str) -> bool {
    (msg.contains("NSCocoaErrorDomain")
        && (msg.contains("code=4097")
            || msg.contains("code=4099")
            || msg.contains(" 4097")
            || msg.contains(" 4099")))
        || (msg.contains("connection to service")
            && (msg.contains("interrupted") || msg.contains("invalidated")))
}

fn is_transient_nserror(e: &Value) -> bool {
    if is_xpc_disconnect_nserror(e) {
        return true;
    }
    nserror_any(e, 6, &|obj| {
        let dom = obj.get("error_domain").and_then(Value::as_str).unwrap_or("");
        let code = nserror_code(obj);
        if dom == "NSPOSIXErrorDomain" && matches!(code, Some(4 | 16 | 35 | 66)) {
            return true;
        }
        if matches!(dom, "IXErrorDomain" | "MIInstallerErrorDomain") {
            let desc = obj.get("description").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let reason = obj
                .get("userInfo")
                .and_then(|u| u.get("NSLocalizedFailureReason"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let text = format!("{desc} {reason}");
            if (text.contains("connection") && (text.contains("interrupted") || text.contains("invalidated") || text.contains("lost")))
                || text.contains("in progress")
                || text.contains("currently being")
            {
                return true;
            }
        }
        false
    })
}

fn is_transient_app_error(err: &AppRpcErr) -> bool {
    let msg = &err.msg;
    if msg.contains("MIG error -303") || msg.contains("MIG error -304") {
        return false;
    }
    if crate::simctl::is_transient_openurl_error(msg)
        || msg.contains("CoreSimulatorBridge undecodable reply")
        || is_xpc_disconnect_msg(msg)
    {
        return true;
    }
    if msg.contains("NSPOSIXErrorDomain")
        && (msg.contains("code=4,")
            || msg.contains("code=4)")
            || msg.contains("code=16,")
            || msg.contains("code=16)")
            || msg.contains("code=35,")
            || msg.contains("code=35)")
            || msg.contains("code=66,")
            || msg.contains("code=66)"))
    {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    if (msg.contains("IXErrorDomain") || msg.contains("MIInstallerErrorDomain"))
        && ((lower.contains("connection") && (lower.contains("interrupted") || lower.contains("invalidated") || lower.contains("lost")))
            || lower.contains("in progress")
            || lower.contains("currently being"))
    {
        return true;
    }
    err.nserror.as_ref().is_some_and(is_transient_nserror)
}

fn should_restart_bridge_for_app_error(err: &AppRpcErr, attempt: usize) -> bool {
    let msg = &err.msg;
    if msg.contains("CoreSimulatorBridge did not answer")
        || msg.contains("no answer in ")
        || msg.contains("CoreSimulatorBridge unexpected reply id")
    {
        return true;
    }
    // On repeated XPC disconnect (4097/4099), CoreSimulatorBridge's cached IXServerConnection may be poisoned:
    // wait for installcoordinationd/installd respawn on attempt 1 first, then reset CoreSimulatorBridge once on attempt 2.
    attempt >= 2
        && (is_xpc_disconnect_msg(msg) || err.nserror.as_ref().is_some_and(is_xpc_disconnect_nserror))
}

fn rpc_from_openurl(
    data: &Path,
    cmd: &str,
    kw: Value,
    timeout: Duration,
    ok_answer: impl FnOnce(&Value) -> String,
    fallback: impl FnOnce() -> Result<String>,
) -> std::result::Result<String, AppRpcErr> {
    match crate::openurl::request(data, cmd, &kw, timeout) {
        Ok(Some(v)) => {
            if v["ok"].as_bool() == Some(true) {
                return Ok(ok_answer(&v));
            }
            let err_s = v["error"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| v.to_string());
            if err_s.contains(&format!("unknown cmd {cmd}")) {
                return fallback().map_err(|e| AppRpcErr::plain(format!("{e:#}")));
            }
            Err(AppRpcErr {
                msg: err_s,
                nserror: v.get("nserror").filter(|n| n.is_object()).cloned(),
            })
        }
        Ok(None) => Err(AppRpcErr::plain(format!(
            "no answer in {} s (is the device booted? see {})",
            timeout.as_secs(),
            crate::openurl::log(data).display()
        ))),
        Err(e) => Err(AppRpcErr::plain(e.to_string())),
    }
}

fn enrich_app_err(dev: &Dev, verb: &str, target: &str, err: AppRpcErr) -> anyhow::Error {
    let alive = crate::simctl::openurl_alive(dev);
    let q = crate::openurl::queue_summary(&dev.data()).unwrap_or_else(|| "empty".to_string());
    let detail = if err.msg.starts_with(&format!("{verb} ")) {
        err.msg
    } else {
        format!("{verb} {target}: {}", err.msg)
    };
    anyhow::anyhow!("{detail} [openurl_alive={alive}, queue={q}]")
}

fn app_installed_on_disk(dev: &Path, bundle_id: &str) -> bool {
    let canon = crate::devlife::realpath(dev);
    let inst = crate::instance::load(&canon);
    crate::appstate::installed_on_disk_in(&canon, &inst.runtime_root, Some(bundle_id)).contains_key(bundle_id)
}

fn wait_app_exited(dev: &Dev, bundle_id: &str, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if !app_installed_on_disk(&dev.dir, bundle_id) {
            return;
        }
        match crate::simctl::pidof(dev, bundle_id, 0.0) {
            Ok(Some(_)) => std::thread::sleep(Duration::from_millis(100)),
            _ => return,
        }
    }
}

fn confirm_app_removed(dev: &Dev, bundle_id: &str) -> bool {
    if app_installed_on_disk(&dev.dir, bundle_id) {
        return false;
    }
    match crate::openurl::request(&dev.data(), "container", &json!({"bundle": bundle_id}), Duration::from_secs(15)) {
        Ok(Some(v)) if v["ok"].as_bool() == Some(false) => {
            v["error"].as_str().is_some_and(|e| e.contains("no app ") && e.contains("installed"))
        }
        _ => false,
    }
}

fn install_with_recovery<T, St, F, S, R>(
    mut stage: St,
    mut call: F,
    mut sleep: S,
    mut recover_bridge: R,
) -> std::result::Result<String, AppRpcErr>
where
    St: FnMut() -> std::result::Result<(String, T), AppRpcErr>,
    F: FnMut(&str) -> std::result::Result<String, AppRpcErr>,
    S: FnMut(Duration),
    R: FnMut(&AppRpcErr) -> bool,
{
    let mut recovered_bridge = false;
    for attempt in 1..=APP_MAX_ATTEMPTS {
        let (rel_app, _cleanup) = stage()?;
        match call(&rel_app) {
            Ok(ans) => return Ok(ans),
            Err(err) => {
                if attempt < APP_MAX_ATTEMPTS && is_transient_app_error(&err) {
                    if !recovered_bridge && should_restart_bridge_for_app_error(&err, attempt) && recover_bridge(&err) {
                        recovered_bridge = true;
                        sleep(Duration::from_millis(APP_BRIDGE_RECOVER_MS));
                    } else {
                        sleep(Duration::from_millis(APP_RETRY_BACKOFF_MS[attempt - 1]));
                    }
                    continue;
                }
                return Err(err);
            }
        }
    }
    unreachable!()
}

fn uninstall_with_recovery<F, S, R, W, C>(
    bundle_id: &str,
    was_installed_on_disk: bool,
    mut call: F,
    mut sleep: S,
    mut recover_bridge: R,
    mut wait_exited: W,
    mut confirm_removed: C,
) -> std::result::Result<String, AppRpcErr>
where
    F: FnMut() -> std::result::Result<String, AppRpcErr>,
    S: FnMut(Duration),
    R: FnMut(&AppRpcErr) -> bool,
    W: FnMut(),
    C: FnMut() -> bool,
{
    let mut recovered_bridge = false;
    let mut saw_transient = false;
    for attempt in 1..=APP_MAX_ATTEMPTS {
        match call() {
            Ok(ans) => return Ok(ans),
            Err(err) => {
                // If a previous attempt hit a transient error after installd already removed the app,
                // confirm absence on both disk and LaunchServices/Bridge and succeed idempotently.
                if saw_transient && was_installed_on_disk && confirm_removed() {
                    return Ok(format!("uninstall {bundle_id}: ok"));
                }
                if attempt < APP_MAX_ATTEMPTS && is_transient_app_error(&err) {
                    saw_transient = true;
                    wait_exited();
                    if !recovered_bridge && should_restart_bridge_for_app_error(&err, attempt) && recover_bridge(&err) {
                        recovered_bridge = true;
                        sleep(Duration::from_millis(APP_BRIDGE_RECOVER_MS));
                    } else {
                        sleep(Duration::from_millis(APP_RETRY_BACKOFF_MS[attempt - 1]));
                    }
                    if was_installed_on_disk && confirm_removed() {
                        return Ok(format!("uninstall {bundle_id}: ok"));
                    }
                    continue;
                }
                return Err(err);
            }
        }
    }
    unreachable!()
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

struct StageCleanup(PathBuf);
impl Drop for StageCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stage_app_copy(data: &Path, app: &Path, base: &str) -> Result<(String, StageCleanup)> {
    let rel_stage = format!("tmp/x86sim-install-{}-{}", std::process::id(), crate::simctl::rand_hex(8));
    let stage = data.join(&rel_stage);
    std::fs::create_dir_all(&stage)?;
    let cleanup = StageCleanup(stage.clone());
    let st = Command::new("cp").arg("-a").arg(app).arg(&stage).status()?;
    anyhow::ensure!(st.success(), "copying {} into the device failed", app.display());
    Ok((format!("{rel_stage}/{base}"), cleanup))
}

/// Installs a simulator .app on a running device: staged into a unique per-invocation temp dir inside its data dir
/// (preventing concurrent installs of the same `.app` name from clobbering each other, re-staging freshly on retry
/// if installd consumed the source, and cleaning up staged copies unconditionally), installed by installd, then
/// translated ahead of time (aot_update). Returns the answer lines.
fn install_app(dev: &Path, app: &Path) -> Result<String> {
    let base = app.file_name().context("no app name")?.to_string_lossy().into_owned();
    let d = Dev::new(dev);
    let data = d.data();
    let answer = install_with_recovery(
        || stage_app_copy(&data, app, &base).map_err(|e| AppRpcErr::plain(format!("{e:#}"))),
        |rel_app| {
            rpc_from_openurl(
                &data,
                "install",
                json!({"path": rel_app}),
                Duration::from_secs(120),
                |v| {
                    let bid = v["bundle_id"].as_str().unwrap_or("?");
                    format!("install {rel_app} ({bid}): ok")
                },
                || line_request(&data, &format!("install {rel_app}"), |l| l.starts_with("install ") && l.contains(rel_app), 120),
            )
        },
        std::thread::sleep,
        |_| crate::simctl::restart_bridge(&d),
    )
    .map_err(|e| enrich_app_err(&d, "install", &base, e))?;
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

/// Uninstalls an app from a running device (simctl uninstall), retrying transient installd / InstallCoordination /
/// CoreSimulatorBridge IPC failures with bounded backoff and one-shot bridge recovery (issue #91).
/// #713: skips rewriting the ~4.1 GB shared AOT image/index on uninstall; the next app install
/// or upkeep pass drops stale rows lazily.
pub fn uninstall_at(dev: &Path, bundle_id: &str) -> Result<String> {
    let d = Dev::new(dev);
    crate::simctl::need_booted(&d)?;
    let data = d.data();
    let was_installed_on_disk = app_installed_on_disk(dev, bundle_id);
    uninstall_with_recovery(
        bundle_id,
        was_installed_on_disk,
        || {
            rpc_from_openurl(
                &data,
                "uninstall",
                json!({"bundle": bundle_id}),
                Duration::from_secs(60),
                |_| format!("uninstall {bundle_id}: ok"),
                || line_request(&data, &format!("uninstall {bundle_id}"), |l| l.starts_with(&format!("uninstall {bundle_id}:")), 60),
            )
        },
        std::thread::sleep,
        |_| crate::simctl::restart_bridge(&d),
        || wait_app_exited(&d, bundle_id, Duration::from_millis(1500)),
        || confirm_app_removed(&d, bundle_id),
    )
    .map_err(|e| enrich_app_err(&d, "uninstall", bundle_id, e))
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
    use super::*;

    #[test]
    fn line_is_error_avoids_app_name_false_positives() {
        assert!(!line_is_error("installed com.foo.error ErrorTracker.app"));
        assert!(!line_is_error("launched com.example.failed-checks ok"));
        assert!(!line_is_error("install tmp/x/My Error App.app (com.foo.error): ok"));
        assert!(!line_is_error("uninstall com.example.failed: ok "));
        assert!(line_is_error("install failed: missing bundle"));
        assert!(line_is_error("error: app not found"));
        assert!(line_is_error("openurl error launching app"));
        assert!(line_is_error("uninstall me.parlor.ios.debug: failed NSCocoaErrorDomain 4097"));
        assert!(line_is_error("install tmp/x/App.app (com.foo): failed CoreSimulatorBridge did not answer"));
    }

    #[test]
    fn line_request_waits_for_complete_line_and_cleans_up_timeout() {
        let dir = std::env::temp_dir().join(format!("x86sim-apps-line-{}-{}", std::process::id(), crate::simctl::rand_hex(6)));
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        std::fs::create_dir_all(dir.join("var/log")).unwrap();

        // 1. Timeout removes unconsumed queue line so subsequent callers are not blocked.
        let err = line_request_within(&dir, "uninstall com.example.stale", |l| l.starts_with("uninstall com.example.stale:"), Duration::from_millis(80)).unwrap_err();
        assert!(err.to_string().contains("no answer in "), "{err}");
        assert!(!crate::openurl::queue(&dir).exists(), "timed-out line_request must clean up its queue file");

        // 2. Partial line without trailing '\n' is not matched prematurely until '\n' is flushed.
        let d2 = dir.clone();
        let helper = std::thread::spawn(move || {
            use std::io::Write;
            let q = crate::openurl::queue(&d2);
            for _ in 0..200 {
                if q.exists() {
                    let _ = std::fs::remove_file(&q);
                    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(crate::openurl::log(&d2)).unwrap();
                    write!(f, "uninstall com.example.ok:").unwrap();
                    f.flush().unwrap();
                    std::thread::sleep(Duration::from_millis(60));
                    writeln!(f, " ok").unwrap();
                    f.flush().unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let ans = line_request_within(&dir, "uninstall com.example.ok", |l| l.starts_with("uninstall com.example.ok:"), Duration::from_secs(3)).unwrap();
        helper.join().unwrap();
        assert_eq!(ans, "uninstall com.example.ok: ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_app_error_and_bridge_restart_classification() {
        let nested_4097 = AppRpcErr {
            msg: "Could not uninstall app (domain=IXErrorDomain, code=2)".into(),
            nserror: Some(json!({
                "error_domain": "IXErrorDomain",
                "error_code": 2,
                "description": "Failed to uninstall",
                "userInfo": {
                    "NSUnderlyingError": {
                        "error_domain": "NSCocoaErrorDomain",
                        "error_code": 4097,
                        "description": "connection to service named com.apple.installcoordinationd was interrupted"
                    }
                }
            })),
        };
        assert!(is_transient_app_error(&nested_4097));
        assert!(!should_restart_bridge_for_app_error(&nested_4097, 1), "attempt 1 waits for daemon respawn first");
        assert!(should_restart_bridge_for_app_error(&nested_4097, 2), "attempt 2 resets CoreSimulatorBridge");

        let posix_ebusy = AppRpcErr {
            msg: "Failed to remove container".into(),
            nserror: Some(json!({"error_domain": "NSPOSIXErrorDomain", "error_code": 16})),
        };
        assert!(is_transient_app_error(&posix_ebusy));
        assert!(!should_restart_bridge_for_app_error(&posix_ebusy, 2));

        let legacy_4099 = AppRpcErr::plain("uninstall me.parlor.ios.debug: failed (domain=NSCocoaErrorDomain, code=4099)");
        assert!(is_transient_app_error(&legacy_4099));
        assert!(should_restart_bridge_for_app_error(&legacy_4099, 2));

        let bridge_timeout = AppRpcErr::plain("CoreSimulatorBridge did not answer");
        assert!(is_transient_app_error(&bridge_timeout));
        assert!(should_restart_bridge_for_app_error(&bridge_timeout, 1));

        for permanent in [
            AppRpcErr::plain("CoreSimulatorBridge: MIG error -304"),
            AppRpcErr::plain("Cannot uninstall system app (domain=MIInstallerErrorDomain, code=13)"),
            AppRpcErr {
                msg: "Invalid bundle".into(),
                nserror: Some(json!({"error_domain": "MIInstallerErrorDomain", "error_code": 13, "description": "Invalid bundle"})),
            },
        ] {
            assert!(!is_transient_app_error(&permanent), "must not retry permanent error: {permanent:?}");
        }
    }

    #[test]
    fn uninstall_with_recovery_retries_restarts_bridge_and_confirms_idempotent_removal() {
        // 1. Transient 4097 on attempt 1 -> succeeds on attempt 2 without restarting bridge.
        let mut calls = 0;
        let mut sleeps = vec![];
        let mut restarts = 0;
        let mut waits = 0;
        let out = uninstall_with_recovery(
            "me.parlor.ios.debug",
            true,
            || {
                calls += 1;
                if calls == 1 {
                    Err(AppRpcErr::plain("uninstall me.parlor.ios.debug: failed (domain=NSCocoaErrorDomain, code=4097)"))
                } else {
                    Ok("uninstall me.parlor.ios.debug: ok".into())
                }
            },
            |d| sleeps.push(d),
            |_| { restarts += 1; true },
            || { waits += 1; },
            || false,
        )
        .unwrap();
        assert_eq!(out, "uninstall me.parlor.ios.debug: ok");
        assert_eq!((calls, restarts, waits), (2, 0, 1));
        assert_eq!(sleeps, vec![Duration::from_millis(350)]);

        // 2. Repeated 4099 poisons CoreSimulatorBridge -> attempt 2 restarts bridge once -> attempt 3 succeeds.
        let mut calls2 = 0;
        let mut sleeps2 = vec![];
        let mut restarts2 = 0;
        let out2 = uninstall_with_recovery(
            "me.parlor.ios.debug",
            true,
            || {
                calls2 += 1;
                if calls2 < 3 {
                    Err(AppRpcErr::plain("uninstall me.parlor.ios.debug: failed (domain=NSCocoaErrorDomain, code=4099)"))
                } else {
                    Ok("uninstall me.parlor.ios.debug: ok".into())
                }
            },
            |d| sleeps2.push(d),
            |_| { restarts2 += 1; true },
            || {},
            || false,
        )
        .unwrap();
        assert_eq!(out2, "uninstall me.parlor.ios.debug: ok");
        assert_eq!((calls2, restarts2), (3, 1));
        assert_eq!(sleeps2, vec![Duration::from_millis(350), Duration::from_millis(750)]);

        // 3. Transient bridge disconnect after installd already removed the app -> idempotent success.
        let mut calls3 = 0;
        let out3 = uninstall_with_recovery(
            "me.parlor.ios.debug",
            true,
            || {
                calls3 += 1;
                Err(AppRpcErr::plain("CoreSimulatorBridge did not answer"))
            },
            |_| {},
            |_| true,
            || {},
            || true,
        )
        .unwrap();
        assert_eq!(out3, "uninstall me.parlor.ios.debug: ok");
        assert_eq!(calls3, 1);

        // 4. Permanent failure on a never-installed app fails fast on attempt 1 (never falsely succeeds).
        let mut calls4 = 0;
        let err4 = uninstall_with_recovery(
            "com.does.not.exist",
            false,
            || {
                calls4 += 1;
                Err(AppRpcErr::plain("Application not found (domain=IXErrorDomain, code=13)"))
            },
            |_| {},
            |_| true,
            || {},
            || true,
        )
        .unwrap_err();
        assert_eq!(calls4, 1);
        assert!(err4.msg.contains("Application not found"));
    }

    #[test]
    fn install_with_recovery_restages_fresh_copy_and_rpc_falls_back_on_unknown_cmd() {
        let mut staged = 0;
        let mut calls = 0;
        let mut seen_paths = vec![];
        let ans = install_with_recovery(
            || {
                staged += 1;
                Ok((format!("tmp/stage-{staged}/Parlor.app"), ()))
            },
            |rel| {
                calls += 1;
                seen_paths.push(rel.to_string());
                if calls == 1 {
                    Err(AppRpcErr::plain("install failed (domain=NSCocoaErrorDomain, code=4097)"))
                } else {
                    Ok(format!("install {rel} (me.parlor.ios.debug): ok"))
                }
            },
            |_| {},
            |_| true,
        )
        .unwrap();
        assert_eq!((staged, calls), (2, 2));
        assert_eq!(seen_paths, vec!["tmp/stage-1/Parlor.app", "tmp/stage-2/Parlor.app"]);
        assert!(ans.contains("stage-2/Parlor.app"));

        // Verify backward-compatible fallback when older openurl replies "unknown cmd uninstall".
        let dir = std::env::temp_dir().join(format!("x86sim-apps-fb-{}-{}", std::process::id(), crate::simctl::rand_hex(6)));
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        std::fs::create_dir_all(dir.join("var/log")).unwrap();
        let d2 = dir.clone();
        let helper = std::thread::spawn(move || {
            use std::io::Write;
            let q = crate::openurl::queue(&d2);
            for _ in 0..300 {
                if let Ok(s) = std::fs::read_to_string(&q) {
                    let _ = std::fs::remove_file(&q);
                    let line = s.trim();
                    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(crate::openurl::log(&d2)).unwrap();
                    if let Some(rest) = line.strip_prefix("req ") {
                        let rid = rest.split_whitespace().next().unwrap();
                        writeln!(f, "result {rid} {}", json!({"ok": false, "error": "unknown cmd uninstall"})).unwrap();
                    } else if let Some(bid) = line.strip_prefix("uninstall ") {
                        writeln!(f, "uninstall {bid}: ok ").unwrap();
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let got = rpc_from_openurl(
            &dir,
            "uninstall",
            json!({"bundle": "com.example.legacy"}),
            Duration::from_secs(3),
            |_| "uninstall com.example.legacy: ok".into(),
            || line_request(&dir, "uninstall com.example.legacy", |l| l.starts_with("uninstall com.example.legacy:"), 3),
        )
        .unwrap();
        helper.join().unwrap();
        assert_eq!(got.trim(), "uninstall com.example.legacy: ok");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
