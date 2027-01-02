//! simctl's device settings and lifecycle (ui, status_bar, pbcopy / pbpaste, keychain, erase, clone) plus language,
//! time zone, fidelity and an app's logs: `x86sim ctl devctl`, and in-process for the MCP server, the hub and simenv.
//! A running device is changed through host/openurl (devctl.m: what CoreSimulatorBridge does on a Mac); one that is
//! off gets the same preferences written into its data, read at its next boot.
use crate::aot::repo_root;
use crate::exit::fail;
use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Where a command's output goes, what it reads as stdin, and when one that runs until interrupted (pbsync, applog
/// --follow / --relaunch) stops
pub struct Io<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub stdin: &'a mut dyn Read,
    pub stop: &'a dyn Fn() -> bool,
}

pub const WHATS: [&str; 5] = ["appearance", "content_size", "increase_contrast", "reduce_transparency", "reduce_motion"];
pub const SB_OPTS: [&str; 9] = ["time", "dataNetwork", "wifiMode", "wifiBars", "cellularMode", "cellularBars", "operatorName", "batteryState", "batteryLevel"];

#[derive(Parser)]
#[command(name = "x86sim")]
enum Cmd {
    /// No VALUE: print the setting(s). appearance light|dark; content_size a Dynamic Type size, increment or
    /// decrement; the others enabled|disabled
    Ui {
        #[arg(value_parser = WHATS)]
        what: Option<String>,
        value: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// override [--time T] [--dataNetwork N] [--wifiMode M] [--wifiBars 0-3] [--cellularMode M] [--cellularBars 0-4]
    /// [--operatorName S] [--batteryState S] [--batteryLevel 0-100] | clear | list (a running device, as simctl)
    #[command(name = "status_bar")]
    StatusBar {
        #[arg(value_parser = ["override", "clear", "list"])]
        action: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        opts: Vec<String>,
    },
    /// The device's pasteboard from TEXT, stdin, or (--host) the host clipboard
    Pbcopy {
        #[arg(long)]
        host: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// The device's pasteboard (--host: also onto the host clipboard)
    Pbpaste {
        #[arg(long)]
        host: bool,
    },
    /// Keep the device's pasteboard and the host clipboard the same until Ctrl-C
    Pbsync {
        #[arg(long, default_value_t = 1.0)]
        interval: f64,
    },
    /// reset: delete every keychain item
    Keychain {
        #[arg(value_parser = ["reset"])]
        action: String,
    },
    /// AppleLanguages / AppleLocale (apps pick them up at their next start)
    Locale {
        #[arg(long, alias = "languages", value_delimiter = ',')]
        language: Vec<String>,
        #[arg(long)]
        locale: Option<String>,
    },
    /// The device's time zone (an Olson name, or host: the host's); applies at its next boot
    Timezone { zone: Option<String> },
    /// 1x: 1x scale (fast CI) + Reduce Transparency/Motion; fast: 3x iPhone at 2x + reduced effects; high: native
    Fidelity {
        #[arg(value_parser = ["1x", "fast", "high"])]
        mode: Option<String>,
    },
    /// The device back to a new one (it must be off)
    Erase {
        #[arg(long)]
        force: bool,
    },
    /// A copy of the device as a new device (it must be off)
    Clone {
        #[arg(required = true)]
        name: Vec<String>,
    },
    /// An app's os_log and the crash report of its last run, symbolicated
    Applog {
        bundle: String,
        #[arg(long, short)]
        follow: bool,
        #[arg(long)]
        relaunch: bool,
        #[arg(long, default_value_t = 40, allow_negative_numbers = true)]
        lines: i64,
    },
}

/// Runs devctl `cmd` with `args` on `dev`: its exit status (a failure's message written to io.err)
pub fn run(dev: &Path, cmd: &str, args: &[String], io: &mut Io) -> i32 {
    // Fast-path `ui` through persistent `simctld` when active (re-entrancy guarded inside simctld; HIGH-2/MEDIUM-1).
    if cmd == "ui" && args.iter().all(|a| a == "--json" || !a.starts_with('-')) {
        let mut params = Map::new();
        let mut pos = Vec::new();
        for a in args {
            if a == "--json" {
                params.insert("json".into(), Value::Bool(true));
            } else if !a.starts_with('-') {
                pos.push(a.as_str());
            }
        }
        if pos.len() <= 2 {
            if let Some(w) = pos.first() {
                params.insert("what".into(), Value::String((*w).into()));
            }
            if let Some(v) = pos.get(1) {
                params.insert("value".into(), Value::String((*v).into()));
            }
            match crate::simctld::try_call(dev, "ui", Value::Object(params), Duration::from_secs(30)) {
                Ok(Some(ans)) => {
                    if let Some(stdout) = ans.get("stdout").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        let _ = writeln!(io.out, "{stdout}");
                        let _ = io.out.flush();
                    }
                    return ans.get("rc").and_then(Value::as_i64).unwrap_or(0) as i32;
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = writeln!(io.err, "{e:#}");
                    let _ = io.err.flush();
                    return 1;
                }
            }
        }
    }
    let argv: Vec<String> = std::iter::once(cmd.to_string()).chain(args.iter().cloned()).collect();
    let mut c = Ctx { dev: crate::devlife::realpath(dev), io };
    let r = crate::exit::parse::<Cmd>("x86sim", &argv).and_then(|cmd| c.run(cmd));
    let _ = c.io.out.flush();
    match r {
        Ok(()) => 0,
        Err(e) if crate::exit::code(&e) == 0 => {
            let _ = writeln!(c.io.out, "{e}");
            0
        }
        Err(e) => {
            // (an empty message: what failed said why already)
            if !e.to_string().is_empty() {
                let _ = writeln!(c.io.err, "{e:#}");
            }
            crate::exit::code(&e)
        }
    }
}

/// `run` with its output collected: stdout (trimmed at the end), else the error (stderr, or stdout when that is empty)
pub fn run_captured(dev: &Path, cmd: &str, args: &[String], stop: &dyn Fn() -> bool) -> Result<String> {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = run(dev, cmd, args, &mut Io { out: &mut o, err: &mut e, stdin: &mut std::io::empty(), stop });
    let text = String::from_utf8_lossy(&o).trim_end().to_string();
    let err = String::from_utf8_lossy(&e).trim().to_string();
    anyhow::ensure!(code == 0, "{}", if err.is_empty() { text } else { err });
    Ok(text)
}

/// The device's platform: ios, tvos, watchos or xros (its runtimes/ dir name)
pub fn platform(dev: &Path) -> &'static str {
    match crate::devlife::runtime_dir(dev).split('-').next().unwrap_or("") {
        "tvos" => "tvos",
        "watchos" => "watchos",
        "xros" => "xros",
        _ => "ios",
    }
}

/// Apple's tvOS and watchOS simulators have no appearance setting and no status bar overrides (ENOTSUP, exit 45)
fn no_style(p: &str) -> Option<&'static str> {
    match p {
        "tvos" => Some("tvOS"),
        "watchos" => Some("watchOS"),
        _ => None,
    }
}

pub const SIZES: [&str; 12] = [
    "extra-small",
    "small",
    "medium",
    "large",
    "extra-large",
    "extra-extra-large",
    "extra-extra-extra-large",
    "accessibility-medium",
    "accessibility-large",
    "accessibility-extra-large",
    "accessibility-extra-extra-large",
    "accessibility-extra-extra-extra-large",
];
const SIZE_CAT: [&str; 12] = ["XS", "S", "M", "L", "XL", "XXL", "XXXL", "AccessibilityM", "AccessibilityL", "AccessibilityXL", "AccessibilityXXL", "AccessibilityXXXL"];

/// Dynamic Type's size name -> UIKit's content size category (UICTContentSizeCategoryL)
pub fn size_category(name: &str) -> Option<String> {
    SIZES.iter().position(|s| *s == name).map(|i| format!("UICTContentSizeCategory{}", SIZE_CAT[i]))
}

// the preferences each setting is kept in (what Apple's simulator writes: see devctl.m), for a device that is off
const AX: &str = "com.apple.Accessibility.plist";
const AX_KEYS: [(&str, &str); 3] = [("increase_contrast", "DarkenSystemColors"), ("reduce_transparency", "EnhancedBackgroundContrastEnabled"), ("reduce_motion", "ReduceMotionEnabled")];
// iOS 27.2 first-boot D22 migration wipes ReduceMotionEnabled back to 0 unless AXSDidResetD22Preferences is true (darwinkit#96).
const AX_D22_RESET_KEY: &str = "AXSDidResetD22Preferences";
// Persisted pending first-boot AX reconciliation keys + cross-process advisory lock so bootwatch, wait home,
// and explicit live `x86sim ui` / `x86sim fidelity` calls never race or clobber explicit overrides (darwinkit#102).
pub(crate) const PREBOOT_AX_INTENT_FILE: &str = ".preboot-ax-intent";
pub(crate) const AX_RECONCILE_LOCK_FILE: &str = ".x86sim-ax-reconcile.lock";
const STYLE: &str = "com.apple.uikitservices.userInterfaceStyleMode.plist";

/// True when `what` is one of the Accessibility boolean settings managed via `com.apple.Accessibility.plist`.
pub fn is_ax_key(what: &str) -> bool {
    AX_KEYS.iter().any(|(k, _)| *k == what)
}

/// Reads explicit enabled Accessibility toggles recorded in `com.apple.Accessibility.plist` BEFORE boot
/// (e.g. from offline `x86sim fidelity fast|1x` or `x86sim ui reduce_motion enabled`) so first-boot home
/// readiness can reconcile them if an iOS first-boot migration wipes a key back to 0 (darwinkit#96).
pub fn preboot_ax_intent(dev: &Path) -> Vec<&'static str> {
    let ax = crate::simctl::plist_dict(&dev.join("data/Library/Preferences").join(AX)).unwrap_or_default();
    AX_KEYS.iter().filter(|(_, key)| pl_on(ax.get(*key))).map(|(what, _)| *what).collect()
}

fn read_preboot_ax_intent_locked(dev: &Path) -> Vec<&'static str> {
    let Ok(raw) = std::fs::read_to_string(dev.join(PREBOOT_AX_INTENT_FILE)) else {
        return Vec::new();
    };
    let lines: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    AX_KEYS.iter().map(|(w, _)| *w).filter(|w| lines.contains(w)).collect()
}

fn write_preboot_ax_intent_locked(dev: &Path, keys: &[&'static str]) {
    let path = dev.join(PREBOOT_AX_INTENT_FILE);
    let canonical: Vec<&'static str> = AX_KEYS.iter().map(|(w, _)| *w).filter(|w| keys.contains(w)).collect();
    if canonical.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let body = format!("{}\n", canonical.join("\n"));
    if let Err(e) = crate::devlife::atomic_write(&path, body.as_bytes()) {
        tracing::warn!(component = "boot", "could not persist pre-boot ax intent at {}: {e:#}", path.display());
    }
}

fn clear_preboot_ax_keys_locked(dev: &Path, keys: &[&str]) {
    let cur = read_preboot_ax_intent_locked(dev);
    if cur.is_empty() {
        let _ = std::fs::remove_file(dev.join(PREBOOT_AX_INTENT_FILE));
        return;
    }
    let next: Vec<&'static str> = cur.into_iter().filter(|k| !keys.contains(k)).collect();
    write_preboot_ax_intent_locked(dev, &next);
}

#[cfg(test)]
fn clear_preboot_ax_keys(dev: &Path, keys: &[&str]) {
    match crate::devlife::flock_exclusive(&dev.join(AX_RECONCILE_LOCK_FILE)) {
        Ok(_guard) => clear_preboot_ax_keys_locked(dev, keys),
        Err(e) => tracing::warn!(component = "boot", "could not lock pre-boot ax intent for {}: {e:#}", dev.display()),
    }
}

/// Records (on first boot) or clears (on warm boot) the persisted `<device>/.preboot-ax-intent` state right
/// before `launchd_sim` starts. On a first boot, unions on-disk `com.apple.Accessibility.plist` with any
/// existing `.preboot-ax-intent` so a stall-restart after iOS D22 wipes `ReduceMotionEnabled` on disk still
/// reconciles the original pre-boot intent unless the user explicitly cleared it offline. When
/// `preserve_existing_on_restart` is true (e.g., an input-stall restart after `Monitor::poll` already wrote
/// `.home-reached` before `at_home()` ran), keeps any unconsumed `.preboot-ax-intent` intact without re-reading
/// the plist (darwinkit#96, #102).
pub fn prepare_preboot_ax_intent(dev: &Path, is_first_boot: bool, preserve_existing_on_restart: bool) {
    let dev = crate::devlife::realpath(dev);
    let _guard = match crate::devlife::flock_exclusive(&dev.join(AX_RECONCILE_LOCK_FILE)) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(component = "boot", "could not lock pre-boot ax intent for {}: {e:#}", dev.display());
            return;
        }
    };
    if is_first_boot {
        let from_plist = preboot_ax_intent(&dev);
        let existing = read_preboot_ax_intent_locked(&dev);
        let merged: Vec<&'static str> = AX_KEYS
            .iter()
            .map(|(w, _)| *w)
            .filter(|w| from_plist.contains(w) || existing.contains(w))
            .collect();
        write_preboot_ax_intent_locked(&dev, &merged);
    } else if preserve_existing_on_restart {
        let existing = read_preboot_ax_intent_locked(&dev);
        write_preboot_ax_intent_locked(&dev, &existing);
    } else {
        write_preboot_ax_intent_locked(&dev, &[]);
    }
}

/// Reconciles any pending pre-boot enabled Accessibility settings in `<device>/.preboot-ax-intent` against
/// the live running simulator, serialized via `<device>/.x86sim-ax-reconcile.lock` so `wait home`, `bootwatch`,
/// and explicit live `x86sim ui` / `x86sim fidelity` calls never race or clobber user overrides (darwinkit#96, #102).
/// Consumes each already-enabled or successfully-reconciled key so subsequent calls are zero-IPC no-ops.
pub fn reconcile_preboot_ax(dev: &Path) -> Vec<&'static str> {
    let dev = crate::devlife::realpath(dev);
    if !dev.join(PREBOOT_AX_INTENT_FILE).exists() {
        return Vec::new();
    }
    let _guard = match crate::devlife::flock_exclusive(&dev.join(AX_RECONCILE_LOCK_FILE)) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(component = "boot", "could not lock pre-boot ax intent for {}: {e:#}", dev.display());
            return Vec::new();
        }
    };
    if !crate::devlife::running(&dev) {
        return Vec::new();
    }
    if !dev.join("LaunchDaemons/com.x86sim.openurl.plist").exists() {
        tracing::debug!(component = "boot", "skipping pre-boot ax reconciliation: com.x86sim.openurl LaunchDaemon not present");
        return Vec::new();
    }
    reconcile_preboot_ax_locked_with(
        &dev,
        || ui_running_live(&dev, None, None),
        |what| ui_running_live(&dev, Some(what), Some("enabled")).map(|_| ()),
    )
}

fn reconcile_preboot_ax_locked_with(
    dev: &Path,
    mut query_live: impl FnMut() -> Result<Vec<(String, String)>>,
    mut apply: impl FnMut(&'static str) -> Result<()>,
) -> Vec<&'static str> {
    let wanted = read_preboot_ax_intent_locked(dev);
    if wanted.is_empty() {
        let _ = std::fs::remove_file(dev.join(PREBOOT_AX_INTENT_FILE));
        return Vec::new();
    }
    let live = match query_live() {
        Ok(st) => st,
        Err(e) => {
            tracing::warn!(component = "boot", "could not query live ui state for pre-boot ax reconciliation: {e:#}");
            return Vec::new();
        }
    };
    let mut reconciled = Vec::new();
    let mut remaining = Vec::new();
    for what in wanted {
        if ui_field(&live, what) == "enabled" {
            continue;
        }
        match apply(what) {
            Ok(()) => reconciled.push(what),
            Err(e) => {
                tracing::warn!(component = "boot", "could not reconcile pre-boot ui {what}=enabled after first-boot migration: {e:#}");
                remaining.push(what);
            }
        }
    }
    write_preboot_ax_intent_locked(dev, &remaining);
    reconciled
}

/// A JSON value as text (a string without quotes)
fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

/// A plist value as text
fn pl_text(v: &plist::Value) -> String {
    match v {
        plist::Value::String(s) => s.clone(),
        plist::Value::Integer(i) => i.to_string(),
        plist::Value::Real(f) => f.to_string(),
        plist::Value::Boolean(b) => b.to_string(),
        o => format!("{o:?}"),
    }
}

/// A number or true in a plist
fn pl_on(v: Option<&plist::Value>) -> bool {
    match v {
        Some(plist::Value::Boolean(b)) => *b,
        Some(plist::Value::Integer(i)) => i.as_signed() != Some(0),
        Some(plist::Value::Real(f)) => *f != 0.0,
        _ => false,
    }
}

const UI_MAX_SET_ATTEMPTS: usize = 3;
const CONTENT_SIZE_POLL_DELAYS_MS: [u64; 6] = [50, 100, 150, 250, 350, 500];
const APPEARANCE_POLL_DELAYS_MS: [u64; 4] = [50, 100, 150, 250];
const UI_RETRY_BACKOFF_MS: [u64; 2] = [250, 500];

/// Validates `x86sim ui <what> <value>` arguments upfront so malformed values fail fast without calling openurl.
fn validate_ui_value(what: Option<&str>, value: Option<&str>) -> Result<()> {
    let Some(v) = value else { return Ok(()) };
    match what.unwrap_or("") {
        "appearance" => anyhow::ensure!(matches!(v, "light" | "dark"), fail(2, "x86sim ui appearance: light or dark")),
        "content_size" => {
            if !matches!(v, "increment" | "decrement") {
                anyhow::ensure!(
                    size_category(v).is_some(),
                    fail(2, format!("x86sim ui content_size: one of {}, increment, decrement", SIZES.join(", ")))
                );
            }
        }
        w if is_ax_key(w) => {
            anyhow::ensure!(
                matches!(v, "enabled" | "on" | "1" | "disabled" | "off" | "0"),
                fail(2, format!("x86sim ui {w}: enabled or disabled"))
            );
        }
        _ => return Err(fail(2, format!("x86sim ui: {}", WHATS.join(" | ")))),
    }
    Ok(())
}

/// Errors guaranteed to happen before openurl delivered a request to CoreSimulatorBridge (safe to retry even for
/// non-idempotent increment/decrement).
fn is_pre_delivery_ui_error(msg: &str) -> bool {
    crate::simctl::is_pre_delivery_openurl_error(msg)
}

fn is_transient_ui_error(msg: &str) -> bool {
    crate::simctl::is_transient_openurl_error(msg)
}

fn parse_ui_state(r: &Value) -> Vec<(String, String)> {
    WHATS.iter().filter(|k| r.get(**k).is_some()).map(|k| (k.to_string(), text(&r[*k]))).collect()
}

fn ui_field<'a>(st: &'a [(String, String)], key: &str) -> &'a str {
    st.iter().find(|kv| kv.0 == key).map_or("none", |kv| kv.1.as_str())
}

fn content_size_from(st: &[(String, String)]) -> &str {
    ui_field(st, "content_size")
}

/// True when an error indicates `CoreSimulatorBridge` likely wedged and a one-shot bridge restart may unblock retries.
fn should_recover_bridge(msg: &str) -> bool {
    msg.contains("CoreSimulatorBridge did not answer")
        || msg.contains("no answer in ")
        || msg.contains("CoreSimulatorBridge unexpected reply id")
}

/// Executes a live `ui` request against `openurl`, tolerating transient bridge/queue IPC errors and `cfprefsd`
/// asynchronous read-back lag on `content_size` and `appearance` toggles (issues #84, #89).
#[cfg(test)]
fn ui_running_with<F, S>(what: Option<&str>, value: Option<&str>, call: F, sleep: S) -> Result<Vec<(String, String)>>
where
    F: FnMut(Value) -> Result<Value>,
    S: FnMut(Duration),
{
    ui_running_with_recovery(what, value, call, sleep, |_| false)
}

fn ui_running_with_recovery<F, S, R>(
    what: Option<&str>,
    value: Option<&str>,
    mut call: F,
    mut sleep: S,
    mut recover_bridge: R,
) -> Result<Vec<(String, String)>>
where
    F: FnMut(Value) -> Result<Value>,
    S: FnMut(Duration),
    R: FnMut(&str) -> bool,
{
    validate_ui_value(what, value)?;
    let explicit_content_size = match (what, value) {
        (Some("content_size"), Some(v)) if !matches!(v, "increment" | "decrement") => Some(v),
        _ => None,
    };
    let explicit_appearance = match (what, value) {
        (Some("appearance"), Some(v)) => Some(v),
        _ => None,
    };
    let is_relative = matches!((what, value), (Some("content_size"), Some("increment" | "decrement")));
    let req = json!({"what": what.unwrap_or(""), "value": value.unwrap_or("")});
    let mut last_now = String::from("none");
    let mut recovered_bridge = false;

    for attempt in 1..=UI_MAX_SET_ATTEMPTS {
        let r = match call(req.clone()) {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("{e:#}");
                let retryable = if is_relative { is_pre_delivery_ui_error(&msg) } else { is_transient_ui_error(&msg) };
                if retryable && attempt < UI_MAX_SET_ATTEMPTS {
                    if !is_relative && !recovered_bridge && should_recover_bridge(&msg) && recover_bridge(&msg) {
                        recovered_bridge = true;
                        sleep(Duration::from_millis(750));
                    } else {
                        sleep(Duration::from_millis(UI_RETRY_BACKOFF_MS[attempt - 1]));
                    }
                    continue;
                }
                return Err(e);
            }
        };
        let mut st = parse_ui_state(&r);
        if let Some(target_mode) = explicit_appearance {
            let cur_mode = ui_field(&st, "appearance");
            if cur_mode != target_mode && cur_mode != "-1" && cur_mode != "none" {
                for &delay_ms in &APPEARANCE_POLL_DELAYS_MS {
                    sleep(Duration::from_millis(delay_ms));
                    if let Ok(pr) = call(json!({"what": "appearance", "value": ""})) {
                        st = parse_ui_state(&pr);
                        if ui_field(&st, "appearance") == target_mode {
                            break;
                        }
                    }
                }
            }
            return Ok(st);
        }
        let Some(target) = explicit_content_size else {
            return Ok(st);
        };
        let now = content_size_from(&st);
        if now == target {
            return Ok(st);
        }
        last_now = now.to_string();

        // CoreSimulatorBridge writes UIPreferredContentSizeCategoryName asynchronously via cfprefsd; poll
        // read-only state briefly for convergence before deciding the write was dropped and retrying the set.
        for &delay_ms in &CONTENT_SIZE_POLL_DELAYS_MS {
            sleep(Duration::from_millis(delay_ms));
            match call(json!({"what": "content_size", "value": ""})) {
                Ok(pr) => {
                    let pst = parse_ui_state(&pr);
                    let polled = content_size_from(&pst);
                    if polled == target {
                        return Ok(pst);
                    }
                    last_now = polled.to_string();
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if !is_transient_ui_error(&msg) {
                        return Err(e);
                    }
                }
            }
        }
        if attempt < UI_MAX_SET_ATTEMPTS {
            sleep(Duration::from_millis(UI_RETRY_BACKOFF_MS[attempt - 1]));
        }
    }
    anyhow::bail!(
        "x86sim ui: content_size is {last_now}, not {} after {UI_MAX_SET_ATTEMPTS} attempts (cfprefsd/CoreSimulatorBridge did not converge)",
        explicit_content_size.unwrap_or("")
    )
}

/// Executes a live `ui` request against `openurl` WITHOUT acquiring `AX_RECONCILE_LOCK_FILE`.
/// Callers mutating Accessibility keys MUST hold `AX_RECONCILE_LOCK_FILE` around this call.
fn ui_running_live(dev: &Path, what: Option<&str>, value: Option<&str>) -> Result<Vec<(String, String)>> {
    let sim_dev = crate::simctl::Dev::new(dev);
    ui_running_with_recovery(
        what,
        value,
        |kw| crate::simctl::check(crate::simctl::request(&sim_dev, "ui", kw, 30)?, "ui"),
        std::thread::sleep,
        |_| crate::simctl::restart_bridge(&sim_dev),
    )
    .map_err(|e| {
        if crate::exit::code(&e) != 1 {
            return e;
        }
        let alive = crate::simctl::openurl_alive(&sim_dev);
        let q = crate::openurl::queue_summary(&dev.join("data")).unwrap_or_else(|| "empty".to_string());
        anyhow::anyhow!("{e:#} [openurl_alive={alive}, queue={q}]")
    })
}

struct Ctx<'a, 'b> {
    dev: PathBuf,
    io: &'a mut Io<'b>,
}

impl Ctx<'_, '_> {
    fn data(&self) -> PathBuf {
        self.dev.join("data")
    }

    fn out(&mut self, s: &str) {
        let _ = writeln!(self.io.out, "{s}");
    }

    fn note(&mut self, s: &str) {
        let _ = writeln!(self.io.err, "{s}");
    }

    fn running(&self) -> bool {
        crate::devlife::running(&self.dev)
    }

    /// A request to the device's host/openurl with bounded transient IPC retry for idempotent devctl commands.
    fn helper(&self, cmd: &str, kw: Value) -> Result<Value> {
        crate::simctl::check(crate::simctl::request_retry(&crate::simctl::Dev::new(&self.dev), cmd, kw, 30, true)?, cmd)
    }

    fn need_running(&self, what: &str) -> Result<()> {
        anyhow::ensure!(self.running(), "x86sim {what}: the device is not running");
        Ok(())
    }

    fn read_plist(&self, name: &str) -> plist::Dictionary {
        crate::simctl::plist_dict(&self.data().join("Library/Preferences").join(name)).unwrap_or_default()
    }

    /// Sets (Some) or removes (None) keys of a preferences plist in the device's data (cfprefsd reads it at the next
    /// boot), serialized under flock and written atomically as a binary plist with sorted keys.
    fn edit_plist(&self, name: &str, kv: &[(&str, Option<plist::Value>)]) -> Result<()> {
        let dir = self.data().join("Library/Preferences");
        let p = dir.join(name);
        let write = || -> Result<()> {
            std::fs::create_dir_all(&dir)?;
            let _guard = crate::devlife::flock_exclusive(&dir.join(".x86sim-plist.lock"))?;
            let mut d = self.read_plist(name);
            for (k, v) in kv {
                match v {
                    None => d.remove(k),
                    Some(v) => d.insert(k.to_string(), v.clone()),
                };
            }
            d.sort_keys();
            let mut buf = Vec::new();
            plist::Value::Dictionary(d).to_writer_binary(&mut buf)?;
            crate::devlife::atomic_write(&p, &buf)?;
            Ok(())
        };
        write().with_context(|| format!("x86sim: {}", p.display()))
    }

    fn run(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Ui { what, value, json } => self.ui(what.as_deref(), value.as_deref().filter(|v| !v.is_empty()), json),
            Cmd::StatusBar { action, opts } => self.status_bar(&action, &opts),
            Cmd::Pbcopy { host, text } => {
                if host {
                    check_host_clipboard_allowed()?;
                }
                self.need_running("pbcopy")?;
                let s = if host {
                    host_get()?
                } else if !text.is_empty() {
                    text.join(" ")
                } else {
                    let mut b = Vec::new();
                    self.io.stdin.read_to_end(&mut b)?;
                    String::from_utf8_lossy(&b).into_owned()
                };
                self.helper("pasteboard", json!({"action": "set", "string": s})).map(|_| ())
            }
            Cmd::Pbpaste { host } => {
                if host {
                    check_host_clipboard_allowed()?;
                }
                self.need_running("pbpaste")?;
                let r = self.helper("pasteboard", json!({"action": "get"}))?;
                let s = r["string"].as_str().unwrap_or("");
                if host {
                    host_set(s)?;
                }
                Ok(self.io.out.write_all(s.as_bytes())?)
            }
            Cmd::Pbsync { interval } => {
                check_host_clipboard_allowed()?;
                self.pbsync(interval)
            }
            Cmd::Keychain { .. } => self.keychain(),
            Cmd::Locale { language, locale } => self.locale(language, locale.filter(|l| !l.is_empty())),
            Cmd::Timezone { zone } => self.timezone(zone),
            Cmd::Fidelity { mode } => self.fidelity(mode),
            Cmd::Erase { force } => self.erase(force),
            Cmd::Clone { name } => self.clone_to(&name.join(" ")),
            Cmd::Applog { bundle, follow, relaunch, lines } => self.applog(&bundle, follow, relaunch, lines),
        }
    }

    fn ui_offline(&self) -> Vec<(String, String)> {
        let dark = self.read_plist(STYLE).get("UserInterfaceStyleMode").and_then(|v| v.as_signed_integer().or(v.as_real().map(|f| f as i64))) == Some(2);
        let cat = self.read_plist("com.apple.UIKit.plist").get("UIPreferredContentSizeCategoryName").map_or("UICTContentSizeCategoryL".into(), pl_text);
        let size = SIZES.iter().find(|s| size_category(s).as_deref() == Some(cat.as_str())).map_or(cat, |s| s.to_string());
        let ax = self.read_plist(AX);
        let mut st = vec![("appearance".to_string(), if dark { "dark" } else { "light" }.to_string()), ("content_size".into(), size)];
        st.extend(AX_KEYS.iter().map(|(k, key)| (k.to_string(), if pl_on(ax.get(key)) { "enabled" } else { "disabled" }.to_string())));
        st
    }

    fn ui_set_offline(&self, what: &str, value: &str) -> Result<()> {
        let int = |v: i64| Some(plist::Value::Integer(v.into()));
        match what {
            "appearance" => {
                anyhow::ensure!(matches!(value, "light" | "dark"), fail(2, "x86sim ui appearance: light or dark"));
                self.edit_plist(STYLE, &[("UserInterfaceStyleMode", int(if value == "dark" { 2 } else { 1 }))])
            }
            "content_size" => {
                let value = match value {
                    "increment" | "decrement" => {
                        let cur = self.ui_offline().into_iter().find(|kv| kv.0 == "content_size").map(|kv| kv.1).unwrap_or_default();
                        let i = SIZES.iter().position(|s| *s == cur).unwrap_or(3);
                        SIZES[if value == "increment" { (i + 1).min(SIZES.len() - 1) } else { i.saturating_sub(1) }]
                    }
                    v => v,
                };
                let cat = size_category(value).ok_or_else(|| fail(2, format!("x86sim ui content_size: one of {}, increment, decrement", SIZES.join(", "))))?;
                self.edit_plist("com.apple.UIKit.plist", &[("UIPreferredContentSizeCategoryName", Some(cat.into()))])?;
                self.edit_plist(AX, &[("LargeTextUsesExtendedRange", int(i64::from(value.starts_with("accessibility-"))))])?;
                Ok(())
            }
            w => {
                let key = AX_KEYS.iter().find(|k| k.0 == w).map(|k| k.1).ok_or_else(|| fail(2, format!("x86sim ui: {}", WHATS.join(" | "))))?;
                let on = match value {
                    "enabled" | "on" | "1" => 1,
                    "disabled" | "off" | "0" => 0,
                    _ => return Err(fail(2, format!("x86sim ui {w}: enabled or disabled"))),
                };
                // Hold AX_RECONCILE_LOCK_FILE across the plist write + intent update so a concurrent boot
                // startup calling prepare_preboot_ax_intent cannot snapshot stale plist state (darwinkit#102).
                // Lock order: AX_RECONCILE_LOCK_FILE -> .x86sim-plist.lock (never reversed).
                let _ax_guard = crate::devlife::flock_exclusive(&self.dev.join(AX_RECONCILE_LOCK_FILE))
                    .with_context(|| format!("x86sim ui: {}", self.dev.join(AX_RECONCILE_LOCK_FILE).display()))?;
                self.edit_plist(AX, &[(key, int(on)), (AX_D22_RESET_KEY, Some(plist::Value::Boolean(true)))])?;
                if on == 0 {
                    clear_preboot_ax_keys_locked(&self.dev, &[w]);
                }
                Ok(())
            }
        }
    }

    fn ui(&mut self, what: Option<&str>, value: Option<&str>, json: bool) -> Result<()> {
        let no_style = no_style(platform(&self.dev));
        if let (Some("appearance"), Some(pn)) = (what, no_style) {
            anyhow::ensure!(value.is_none(), fail(45, format!("x86sim ui appearance: Operation not supported (the {pn} runtime does not support userInterfaceStyle, as in Apple's simulator)")));
            self.out("unsupported");
            return Ok(());
        }
        let mut st = if self.running() {
            validate_ui_value(what, value)?;
            let mutates_ax = value.is_some() && what.is_some_and(is_ax_key);
            let _ax_guard = if mutates_ax {
                Some(
                    crate::devlife::flock_exclusive(&self.dev.join(AX_RECONCILE_LOCK_FILE))
                        .with_context(|| format!("x86sim ui: {}", self.dev.join(AX_RECONCILE_LOCK_FILE).display()))?,
                )
            } else {
                None
            };
            let st = ui_running_live(&self.dev, what, value)?;
            if mutates_ax {
                if let Some(w) = what {
                    clear_preboot_ax_keys_locked(&self.dev, &[w]);
                }
            }
            st
        } else {
            if let Some(v) = value {
                self.ui_set_offline(what.unwrap_or(""), v)?;
            }
            let mut st = self.ui_offline();
            st.push(("note".into(), "device off: applies at its next boot".into()));
            st
        };
        if no_style.is_some() {
            st.retain(|kv| kv.0 != "appearance");
            st.insert(0, ("appearance".into(), "unsupported".into()));
        }
        match (what, value) {
            (Some(w), None) => {
                let v = st.into_iter().find(|kv| kv.0 == w).with_context(|| format!("x86sim ui: the device did not report {w}"))?.1;
                self.out(&v);
            }
            _ if json => {
                let m: Map<String, Value> = st.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
                self.out(&serde_json::to_string_pretty(&m)?);
            }
            _ => {
                let t: Vec<String> = st.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                self.out(&t.join("\n"));
            }
        }
        Ok(())
    }

    fn status_bar(&mut self, action: &str, opts: &[String]) -> Result<()> {
        if let Some(pn) = no_style(platform(&self.dev)) {
            anyhow::ensure!(action == "list", fail(45, format!("x86sim status_bar: Operation not supported (no status bar overrides on {pn}, as in Apple's simulator)")));
            self.out("Current Status Bar Overrides:\n=============================");
            return Ok(());
        }
        anyhow::ensure!(self.running(), "x86sim status_bar: the device is not running (overrides live in the running SpringBoard, as in Apple's simulator)");
        let mut kw = json!({"action": action});
        let mut rest = opts.iter();
        // --key value or --key=value
        while let Some(o) = rest.next() {
            let (k, v) = o.trim_start_matches('-').split_once('=').map_or((o.trim_start_matches('-'), None), |(k, v)| (k, Some(v.to_string())));
            anyhow::ensure!(SB_OPTS.contains(&k), fail(2, format!("x86sim status_bar: unknown option {o}")));
            let v = v.or_else(|| rest.next().cloned()).ok_or_else(|| fail(2, format!("x86sim status_bar: {o} needs a value")))?;
            kw[k] = match k {
                "wifiBars" | "cellularBars" | "batteryLevel" => json!(v.trim().parse::<i64>().with_context(|| format!("x86sim status_bar: {k}: {v:?} is not a number"))?),
                _ => json!(v),
            };
        }
        let r = self.helper("statusbar", kw)?;
        for (k, v) in r["overrides"].as_object().into_iter().flatten() {
            self.out(&format!("{k}: {}", text(v)));
        }
        Ok(())
    }

    /// Both ways, by polling: the device's changeCount and the host clipboard's text; the newer change wins
    fn pbsync(&mut self, every: f64) -> Result<()> {
        self.need_running("pbsync")?;
        let r = self.helper("pasteboard", json!({"action": "get"}))?;
        let (mut count, mut phone) = (r["changeCount"].clone(), text(&r["string"]));
        let mut host = host_get()?;
        self.note("x86sim pbsync: syncing the device's pasteboard with the host clipboard (Ctrl-C to stop)");
        loop {
            crate::simctl::sleep_unless(crate::safe_duration_secs(every.max(0.05), 0.5, 3600.0), self.io.stop);
            if (self.io.stop)() {
                return Ok(());
            }
            let h = host_get()?;
            if h != host && h != phone {
                count = self.helper("pasteboard", json!({"action": "set", "string": h}))?["changeCount"].clone();
                (phone, host) = (h.clone(), h.clone());
                self.note(&format!("host -> device: {} chars", h.chars().count()));
                continue;
            }
            host = h;
            if self.helper("pasteboard", json!({"action": "count"}))?["changeCount"] != count {
                let r = self.helper("pasteboard", json!({"action": "get"}))?;
                count = r["changeCount"].clone();
                if let Some(s) = r["string"].as_str() {
                    if s != host {
                        host_set(s)?;
                        host = s.to_string();
                        self.note(&format!("device -> host: {} chars", s.chars().count()));
                    }
                    phone = s.to_string();
                }
            }
        }
    }

    fn keychain(&mut self) -> Result<()> {
        if self.running() {
            self.helper("keychain", json!({}))?;
        } else {
            let mut n = 0;
            for e in std::fs::read_dir(self.data().join("Library/Keychains")).into_iter().flatten().flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')) {
                let f = e.path();
                if f.is_dir() && !f.is_symlink() { std::fs::remove_dir_all(&f) } else { std::fs::remove_file(&f) }.with_context(|| format!("x86sim keychain: {}", f.display()))?;
                n += 1;
            }
            self.note(&format!("x86sim keychain: removed {n} keychain files (device off)"));
        }
        self.out("keychain reset");
        Ok(())
    }

    fn locale(&mut self, langs: Vec<String>, loc: Option<String>) -> Result<()> {
        let langs: Vec<String> = langs.into_iter().filter(|l| !l.is_empty()).collect();
        if let Some(l) = langs.iter().find(|l| !valid_language(l)) {
            return Err(fail(2, format!("x86sim locale: {l:?} is not a language code (en, fr-CA, zh-Hans)")));
        }
        if let Some(l) = loc.as_ref().filter(|l| !valid_locale(l)) {
            return Err(fail(2, format!("x86sim locale: {l:?} is not a locale (en_US, fr_FR)")));
        }
        let (now_langs, now_loc): (Vec<String>, String) = if self.running() {
            let mut kw = json!({});
            if !langs.is_empty() {
                kw["languages"] = json!(langs);
            }
            if let Some(l) = &loc {
                kw["locale"] = json!(l);
            }
            let set = kw.as_object().is_some_and(|m| !m.is_empty());
            let r = self.helper("globalprefs", kw)?;
            if set {
                self.note("x86sim locale: set; running apps take it at their next start (SpringBoard: x86sim restart)");
            }
            (r["languages"].as_array().into_iter().flatten().map(text).collect(), r["locale"].as_str().unwrap_or("").to_string())
        } else {
            let mut kv: Vec<(&str, Option<plist::Value>)> = vec![];
            if !langs.is_empty() {
                kv.push(("AppleLanguages", Some(plist::Value::Array(langs.iter().map(|l| l.clone().into()).collect()))));
            }
            if let Some(l) = &loc {
                kv.push(("AppleLocale", Some(l.clone().into())));
            }
            if !kv.is_empty() {
                self.edit_plist(".GlobalPreferences.plist", &kv)?;
            }
            let gp = self.read_plist(".GlobalPreferences.plist");
            (gp.get("AppleLanguages").and_then(|v| v.as_array()).into_iter().flatten().map(pl_text).collect(), gp.get("AppleLocale").map(pl_text).unwrap_or_default())
        };
        self.out(&format!("languages: {}\nlocale: {now_loc}", now_langs.join(",")));
        Ok(())
    }

    fn timezone(&mut self, zone: Option<String>) -> Result<()> {
        let f = self.dev.join("timezone");
        if let Some(z) = zone {
            if z == "host" {
                let _ = std::fs::remove_file(&f);
            } else {
                let known = !z.starts_with(['/', '-']) && !z.contains("..") && Path::new("/usr/share/zoneinfo").join(&z).is_file();
                anyhow::ensure!(known, fail(2, format!("x86sim timezone: unknown zone {z:?} (an Olson name such as Europe/Paris, or host)")));
                std::fs::write(&f, format!("{z}\n")).context("x86sim timezone")?;
            }
            if self.running() {
                self.note("x86sim timezone: applies at the device's next boot (x86sim restart)");
            }
        }
        match std::fs::read_to_string(&f) {
            Ok(t) => self.out(&format!("{} (this device's)", t.trim())),
            Err(_) => self.out(&format!("{} (the host's)", host_zone())),
        }
        Ok(())
    }

    fn fidelity(&mut self, mode: Option<String>) -> Result<()> {
        let f = self.dev.join("fidelity");
        if let Some(p) = mode {
            std::fs::write(&f, format!("{p}\n")).context("x86sim fidelity")?;
            let v = if matches!(p.as_str(), "fast" | "1x") { "enabled" } else { "disabled" };
            let running = self.running();
            if running {
                let _ax_guard = crate::devlife::flock_exclusive(&self.dev.join(AX_RECONCILE_LOCK_FILE))
                    .with_context(|| format!("x86sim fidelity: {}", self.dev.join(AX_RECONCILE_LOCK_FILE).display()))?;
                for w in ["reduce_transparency", "reduce_motion"] {
                    ui_running_live(&self.dev, Some(w), Some(v))?;
                    clear_preboot_ax_keys_locked(&self.dev, &[w]);
                }
                self.note("x86sim fidelity: effects changed now; the screen scale applies at the next boot (x86sim restart)");
            } else {
                for w in ["reduce_transparency", "reduce_motion"] {
                    self.ui_set_offline(w, v)?;
                }
            }
        }
        let p = std::fs::read_to_string(&f).map_or("high".into(), |s| s.trim().to_string());
        let d = crate::simctl::Dev::new(&self.dev);
        let g = |k: &str| d.sim_env(k).unwrap_or_else(|| "?".into());
        let scale = g("SIMULATOR_MAINSCREEN_SCALE");
        let scale = scale.trim_end_matches('0').trim_end_matches('.');
        self.out(&format!("{p} (screen {}x{} at {scale}x)", g("SIMULATOR_MAINSCREEN_WIDTH"), g("SIMULATOR_MAINSCREEN_HEIGHT")));
        Ok(())
    }

    /// erase / clone act on an arm64 device's own dir only (var/device-a64*), never on another configured device
    fn own_phone(&self, what: &str) -> Result<()> {
        let ok = self.dev.file_name().is_some_and(|n| n.to_string_lossy().starts_with("device-a64")) && self.dev.join("runtime").exists();
        anyhow::ensure!(ok, "x86sim {what}: {} is not an arm64 device (x86sim device list)", self.dev.display());
        Ok(())
    }

    fn erase(&mut self, force: bool) -> Result<()> {
        self.own_phone("erase")?;
        anyhow::ensure!(!is_default(&self.dev) || force, "x86sim erase: this is the main device (var/device-a64); add --force to erase it anyway");
        let dev = self.dev.clone();
        let _lock = crate::devlife::Lifecycle::take(&dev, "erase")?;
        let data = dev.join("data");
        if data.is_dir() {
            std::fs::remove_dir_all(&data).with_context(|| format!("x86sim erase: {}", data.display()))?;
        }
        for f in [
            ".home-reached",
            PREBOOT_AX_INTENT_FILE,
            AX_RECONCILE_LOCK_FILE,
            crate::bootwatch::RESTART_MARKER,
            crate::bootwatch::STOPPING_MARKER,
            "capabilities.plist",
            "sim.env",
        ] {
            let _ = std::fs::remove_file(dev.join(f));
        }
        let _ = std::fs::remove_dir_all(dev.join("LaunchDaemons"));
        crate::devlife::regenerate(&dev, &repo_root()).context("x86sim")?;
        // #713: skip synchronous `aot app prune` on erase (avoids rewriting ~4.1 GB of shared AOT image);
        // the next app install or AOT upkeep drops stale rows lazily.
        self.out(&format!("erased {} (its next boot is a first boot)", dev.display()));
        Ok(())
    }

    /// Runs a helper program, its stderr (and with `keep_out` its stdout) passed on to ours
    fn forward(&mut self, cmd: &mut Command, keep_out: bool) -> bool {
        let Ok(o) = cmd.stdin(Stdio::null()).output() else { return false };
        if keep_out {
            let _ = self.io.out.write_all(&o.stdout);
        }
        let _ = self.io.err.write_all(&o.stderr);
        o.status.success()
    }

    fn clone_to(&mut self, name: &str) -> Result<()> {
        self.own_phone("clone")?;
        let dev = self.dev.clone();
        // as simctl clone: not a device its runtime refuses (CoreSimulator's "unavailable")
        if let Some(why) = crate::sim::device_unavailable(&dev) {
            anyhow::bail!("{} is unavailable: {why}", dev.file_name().unwrap_or_default().to_string_lossy());
        }
        let slug = crate::devlife::slug(name);
        anyhow::ensure!(!slug.is_empty(), fail(2, "x86sim clone: give the new device a name"));
        let _lock = crate::devlife::Lifecycle::take(&dev, "clone")?;
        let new = crate::devlife::realpath(&repo_root().join("var")).join(format!("device-a64-{slug}"));
        // made here (atomically: a second clone of the same name fails), then filled
        std::fs::create_dir(&new).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                anyhow::anyhow!("x86sim clone: {} exists", new.display())
            } else {
                anyhow::anyhow!("x86sim clone: {}: {e}", new.display())
            }
        })?;
        // reflinks: a clone costs no space until it changes; the source is never written
        if !self.forward(Command::new("cp").args(["-a", "--reflink=auto"]).arg(dev.join(".")).arg(&new), true) {
            let _ = std::fs::remove_dir_all(&new);
            anyhow::bail!("x86sim clone: copying failed");
        }
        crate::devlife::clean_copy(&new).map_err(|(d, e)| anyhow::anyhow!("x86sim clone: {}: {e}", d.display()))?;
        std::fs::write(new.join("name"), format!("{name}\n")).context("x86sim clone")?;
        // its stores keep the source's absolute paths (lsd's csstore, FrontBoard's db): rewritten to the clone's own,
        // then its sim.env with its own paths and UDID
        let _ = crate::repath::repath(&new, &dev, false, &mut std::io::sink());
        crate::devlife::regenerate(&new, &repo_root()).context("x86sim")?;
        self.out(&new.display().to_string());
        Ok(())
    }

    fn applog(&mut self, bid: &str, mut follow: bool, relaunch: bool, n: i64) -> Result<()> {
        let dev = self.dev.clone();
        let devname = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let (_, exe) = app_bundle(&dev, bid).with_context(|| format!("x86sim logs: no app {bid} on {devname} (x86sim listapps)"))?;
        self.out(&format!("== {bid} ({devname}, executable {exe})"));
        // the crash report of the last run that crashed
        let crash = last_crash(&dev, &exe);
        let reports = apple_reports(&dev, &exe);
        if let Some(r) = reports.last() {
            self.out(&format!("\n== crash report {}", r.display()));
            let t = std::fs::read(r).unwrap_or_default();
            let t = String::from_utf8_lossy(&t);
            let tail: String = t.chars().skip(t.chars().count().saturating_sub(20000)).collect();
            self.io.out.write_all(tail.as_bytes())?;
        }
        if let Some((path, txt)) = &crash {
            let ps = path.display().to_string();
            let pid = ps.rsplit('.').nth(1).unwrap_or("");
            self.out(&format!("\n== crash of {exe} pid {pid}, {} (translator log {ps})", local_time(mtime(path))));
            let mut sym = Symbolizer::new(&repo_root().join("runtimes").join(crate::devlife::runtime_dir(&dev)).join("RuntimeRoot"));
            let start = txt[..crash_at(txt).unwrap_or(0)].rfind('\n').map_or(0, |i| i + 1);
            for l in txt[start..].lines().take(80) {
                let s = sym.line(l);
                self.out(&s);
            }
        } else if reports.is_empty() {
            self.out(&format!("\n== no crash recorded for {exe} (this boot or the last)"));
        }
        // why its last run that aborted did (abort_with_payload / abort_with_reason, dyld's halts)
        if let Some((apath, why)) = last_abort(&dev, &exe) {
            self.out(&format!("\n== abort reason, {} ({})\n{why}", local_time(mtime(&apath)), apath.display()));
        }
        let mut logs: Vec<PathBuf> = logs_of(&[dev.join("data/var/log")], &format!("oslog.{exe}"));
        logs.sort_by_key(|p| mtime(p));
        if relaunch {
            self.need_running("logs --relaunch")?;
            let r = crate::simctl::relaunch_with_oslog(&crate::simctl::Dev::new(&dev), bid)?;
            self.out(&format!("\n== {bid} relaunched with its os_log to a file (pid {})", r["pid"]));
            follow = true;
        } else if let Some(l) = logs.last() {
            self.out(&format!("\n== os_log {} (last {n} lines)", l.display()));
            let t = std::fs::read(l).unwrap_or_default();
            let t = String::from_utf8_lossy(&t);
            let lines: Vec<&str> = t.split_inclusive('\n').collect();
            for l in &lines[lines.len().saturating_sub(n.max(0) as usize)..] {
                self.io.out.write_all(l.as_bytes())?;
            }
        } else {
            self.out(&format!("\n== no os_log file for {exe}: x86sim logs {bid} --relaunch (or x86sim launch --oslog) records it"));
        }
        if follow {
            self.io.out.flush()?;
            let (out, stop) = (&mut *self.io.out, self.io.stop);
            crate::simctl::log_stream(
                &crate::simctl::Dev::new(&dev),
                Some(&exe),
                None,
                &mut |l| {
                    let _ = writeln!(out, "{l}");
                    let _ = out.flush();
                },
                stop,
            );
        }
        Ok(())
    }
}

fn which(p: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| std::fs::metadata(d.join(p)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)))
}

fn host_clip_cmd(write: bool) -> Result<&'static [&'static str]> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    Ok(match (write, wayland && which("wl-copy"), which("xclip"), which("xsel")) {
        (true, true, ..) => &["wl-copy"],
        (false, true, ..) => &["wl-paste", "--no-newline"],
        (true, _, true, _) => &["xclip", "-selection", "clipboard"],
        (false, _, true, _) => &["xclip", "-selection", "clipboard", "-o"],
        (true, _, _, true) => &["xsel", "--clipboard", "--input"],
        (false, _, _, true) => &["xsel", "--clipboard", "--output"],
        _ => anyhow::bail!("x86sim: no host clipboard tool (wl-clipboard, xclip or xsel)"),
    })
}

fn host_get() -> Result<String> {
    let cmd = host_clip_cmd(false)?;
    let o = crate::devlife::run_within(Command::new(cmd[0]).args(&cmd[1..]), Duration::from_secs(5)).with_context(|| format!("x86sim: {}", cmd[0]))?;
    let o = o.with_context(|| format!("x86sim: {} did not answer in 5 s", cmd[0]))?;
    Ok(if o.status.success() { String::from_utf8_lossy(&o.stdout).into_owned() } else { String::new() })
}

fn host_set(s: &str) -> Result<()> {
    let cmd = host_clip_cmd(true)?;
    use std::os::unix::process::CommandExt;
    // wl-copy stays in the background to serve the selection: not waited for (a server reaps it in its own loop)
    // SAFETY: setsid is async-signal-safe
    let mut ch = unsafe {
        Command::new(cmd[0])
            .args(&cmd[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .pre_exec(|| {
                libc::setsid();
                Ok(())
            })
            .spawn()
    }
    .with_context(|| format!("x86sim: {}", cmd[0]))?;
    if let Some(mut i) = ch.stdin.take() {
        let _ = i.write_all(s.as_bytes());
    }
    std::thread::spawn(move || ch.wait());
    Ok(())
}

/// A language code as AppleLanguages takes it: en, fr-CA, zh-Hans
pub fn valid_language(l: &str) -> bool {
    code_parts(l.split(['-', '_']))
}

/// A locale as AppleLocale takes it: en_US, fr_FR, sr_Latn_RS@calendar=gregorian
pub fn valid_locale(l: &str) -> bool {
    code_parts(l.split_once('@').map_or(l, |x| x.0).split('_'))
}

/// a 2-3 letter lower-case language, then non-empty alphanumeric parts
fn code_parts<'a>(mut parts: impl Iterator<Item = &'a str>) -> bool {
    let first = parts.next().unwrap_or("");
    (2..=3).contains(&first.len()) && first.bytes().all(|b| b.is_ascii_lowercase()) && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The host's time zone: /etc/localtime's target below .../zoneinfo/
pub fn host_zone() -> String {
    let p = std::fs::canonicalize("/etc/localtime").unwrap_or_else(|_| "/etc/localtime".into()).to_string_lossy().into_owned();
    p.split_once("/zoneinfo/").map_or_else(|| p.clone(), |x| x.1.to_string())
}

pub fn is_default(dev: &Path) -> bool {
    dev.file_name().is_some_and(|n| n == "device-a64")
}

/// (bundle path, executable) of an installed or system app, from the files (the device may be off)
pub fn app_bundle(dev: &Path, bid: &str) -> Option<(PathBuf, String)> {
    let rr = repo_root().join("runtimes").join(crate::devlife::runtime_dir(dev)).join("RuntimeRoot");
    let ls = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path());
    let installed = ls(dev.join("data/Containers/Bundle/Application")).flat_map(ls);
    let apps = installed.chain(ls(rr.join("Applications"))).chain(ls(rr.join("System/Library/CoreServices")));
    apps.filter(|p| p.extension().is_some_and(|x| x == "app") && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))).find_map(|app| {
        let info = crate::simctl::plist_dict(&app.join("Info.plist"))?;
        (info.get("CFBundleIdentifier")?.as_string()? == bid).then(|| {
            let exe = info.get("CFBundleExecutable").and_then(|v| v.as_string()).filter(|s| !s.is_empty()).map(String::from);
            let exe = exe.unwrap_or_else(|| app.file_stem().unwrap_or_default().to_string_lossy().into_owned());
            (app, exe)
        })
    })
}

/// Files `<dir>/<stem>.*.log` in each dir
fn logs_of(dirs: &[PathBuf], stem: &str) -> Vec<PathBuf> {
    let pre = format!("{stem}.");
    dirs.iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.len() >= pre.len() + 4 && n.starts_with(&pre) && n.ends_with(".log")))
        .map(|e| e.path())
        .collect()
}

fn mtime(p: &Path) -> std::time::SystemTime {
    std::fs::metadata(p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH)
}

fn newest_first(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
    v.sort_by_key(|p| std::cmp::Reverse(mtime(p)));
    v
}

/// Where the first sign of a crash is in a translator log
pub fn crash_at(txt: &str) -> Option<usize> {
    ["no guest handler", "SIGABRT (code", "fatal native fault", "guest fault at pc", "translator fatal: "].iter().filter_map(|m| txt.find(m)).min()
}

/// The translator's log folders of this boot and the last one (in the device's prefix)
fn translator_dirs(dev: &Path) -> Vec<PathBuf> {
    let p = std::env::var_os("A64_DPREFIX").filter(|p| !p.is_empty()).map(PathBuf::from).unwrap_or_else(|| crate::instance::own_prefix(&dev.file_name().unwrap_or_default().to_string_lossy()));
    vec![p.join("private/var/tmp/x86sim-a64"), p.join("private/var/tmp/x86sim-a64.prev")]
}

/// The newest translator log of `exe` that records a crash
fn last_crash(dev: &Path, exe: &str) -> Option<(PathBuf, String)> {
    newest_first(logs_of(&translator_dirs(dev), exe)).into_iter().find_map(|p| {
        let txt = String::from_utf8_lossy(&std::fs::read(&p).ok()?).into_owned();
        crash_at(&txt).map(|_| (p, txt))
    })
}

/// An abort_with_payload / abort_with_reason line as the translator and libsimshim log it: (namespace, code, why)
pub fn parse_abort(l: &str) -> Option<(String, String, String)> {
    l.match_indices("abort_with_").find_map(|(at, m)| {
        let r = &l[at + m.len()..];
        let r = r.strip_prefix("payload").or_else(|| r.strip_prefix("reason"))?;
        let r = r.strip_prefix(':').unwrap_or(r).strip_prefix(" namespace ")?;
        let nd = r.bytes().take_while(u8::is_ascii_digit).count();
        let (ns, r) = (&r[..nd], r[nd..].strip_prefix(" code ")?);
        // the code: the token before ": "
        let (code, why) = r.split_once(": ").filter(|(c, _)| !c.is_empty() && !c.contains(char::is_whitespace) && nd > 0)?;
        // a trailing " (lr 0x<hex>)" is not part of it
        let why = why.rsplit_once(" (lr 0x").filter(|(_, h)| h.strip_suffix(')').is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))).map_or(why, |x| x.0);
        Some((ns.to_string(), code.to_string(), why.to_string()))
    })
}

/// Why the newest run of `exe` that aborted did: libsimshim's records (data/var/log/x86sim-exit) and the translator's
/// process logs (dyld's halts come before libsimshim loads)
fn last_abort(dev: &Path, exe: &str) -> Option<(PathBuf, String)> {
    let mut dirs = vec![dev.join("data/var/log/x86sim-exit")];
    dirs.extend(translator_dirs(dev));
    newest_first(logs_of(&dirs, exe)).into_iter().find_map(|p| {
        let txt = String::from_utf8_lossy(&std::fs::read(&p).ok()?).into_owned();
        // the translator's own fatal message is why that process died: before any abort_with_*
        let why = txt
            .lines()
            .rev()
            .find_map(|l| Some(format!("translator: {}", l.split_once("translator fatal: ")?.1.trim())))
            .or_else(|| txt.lines().rev().find_map(parse_abort).map(|(ns, code, why)| if ns == "6" { format!("dyld: {why}") } else { format!("namespace {ns} code {code}: {why}") }))
            .or_else(|| txt.lines().rev().find_map(|l| Some(format!("crash_info: {}", l.split_once("crash_info ")?.1.trim()))))
            .or_else(|| txt.lines().rev().find_map(|l| Some(format!("objc: {}", l.split_once("last ObjC exception: ")?.1.trim()))))?;
        Some((p, why))
    })
}

fn apple_reports(dev: &Path, exe: &str) -> Vec<PathBuf> {
    let d = dev.join("data/Library/Logs");
    let mut out: Vec<PathBuf> = [("DiagnosticReports", ".ips"), ("DiagnosticReports", ".crash"), ("CrashReporter", "")]
        .iter()
        .flat_map(|(dir, sfx)| std::fs::read_dir(d.join(dir)).into_iter().flatten().flatten().filter(move |e| e.file_name().to_str().is_some_and(|n| n.starts_with(exe) && n.ends_with(sfx))))
        .map(|e| e.path())
        .collect();
    out.sort_by_key(|p| mtime(p));
    out
}

fn local_time(t: std::time::SystemTime) -> String {
    crate::capture::local_time(t.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()))
}

/// Guest backtrace lines symbolicated by the images' symbol tables (crate::profile::symbols): dyld cache addresses
/// by the cache's images, file addresses by the file's
pub struct Symbolizer {
    cache: Option<crate::dyldcache::Cache>,
    /// the cache's images (address, path), sorted
    images: Vec<(u64, String)>,
    /// an image's (end of __TEXT, named symbols sorted), by path
    syms: std::collections::HashMap<String, (u64, Vec<(u64, String)>)>,
}

impl Symbolizer {
    pub fn new(runtime_root: &Path) -> Symbolizer {
        let cache = crate::dyldcache::Cache::open(runtime_root).ok();
        let mut images: Vec<(u64, String)> = cache.iter().flat_map(|c| c.images.iter().map(|i| (i.addr, i.path.clone()))).collect();
        images.sort();
        Symbolizer { cache, images, syms: Default::default() }
    }

    /// "<image>  <symbol> + <offset>" of address `a` in the image at `path` (`load`s its symbols the first time)
    fn sym(&mut self, path: &str, a: u64, load: impl FnOnce() -> Option<(u64, Vec<(u64, String)>)>) -> String {
        let (end, syms) = self.syms.entry(path.to_string()).or_insert_with(|| load().unwrap_or_default());
        let name = path.rsplit('/').next().unwrap_or(path);
        match syms.partition_point(|s| s.0 <= a).checked_sub(1).filter(|_| a < *end) {
            Some(i) => format!("{name}  {} + {}", syms[i].1, a - syms[i].0),
            None => format!("{name}  "),
        }
    }

    /// One line of a translator log: a frame ("#3 0x... cache", "lr 0x... /path+0x...") with its symbol, else as is
    pub fn line(&mut self, l: &str) -> String {
        let Some((pre, hex, rest)) = frame_parts(l) else { return l.to_string() };
        let Ok(a) = u64::from_str_radix(hex, 16) else { return l.to_string() };
        let rest = rest.trim_end();
        let named = |h: &crate::macho::Header, mem: &dyn crate::macho::AddrSpace| {
            let end = h.segments.iter().find(|g| g.name == "__TEXT").map_or(0, |g| g.vmaddr + g.vmsize);
            Some((end, crate::profile::symbols(h, mem, 0).into_iter().filter_map(|(a, n)| Some((a, n?))).collect()))
        };
        if rest == "cache" || rest.starts_with("cache ") {
            let Some(k) = self.images.partition_point(|i| i.0 <= a).checked_sub(1).filter(|_| self.cache.is_some()) else { return format!("{pre}0x{hex}  (dyld cache)") };
            let (mh, path) = self.images[k].clone();
            let cache = self.cache.take();
            let s = self.sym(&path, a, || {
                let c = cache.as_ref()?;
                named(&c.header(c.images.iter().find(|i| i.addr == mh)?)?, c)
            });
            self.cache = cache;
            return format!("{pre}0x{hex}  {s}");
        }
        let file = rest.rsplit_once("+0x").filter(|(p, o)| p.len() > 1 && p.starts_with('/') && !rest.contains(char::is_whitespace) && !o.is_empty() && o.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some((path, off)) = file.and_then(|(p, o)| Some((p.strip_prefix(crate::rundir::DARLING_VIEW).unwrap_or(p), u64::from_str_radix(o, 16).ok()?))) else { return l.to_string() };
        let bytes = std::fs::read(path).unwrap_or_default();
        let fi = crate::macho::FileImage::parse(&bytes);
        let text = fi.as_ref().map_or(0, |f| f.header.text_vmaddr());
        format!("{pre}0x{hex}  {}", self.sym(path, text.wrapping_add(off), || fi.as_ref().and_then(|f| named(&f.header, f))))
    }
}

/// "<space>#N<space>0x<hex><space>REST" or "<space>lr<space>0x<hex><space>REST": (prefix up to 0x, hex, REST)
fn frame_parts(l: &str) -> Option<(&str, &str, &str)> {
    let t = l.trim_start();
    let tag = if let Some(r) = t.strip_prefix('#') {
        let r2 = r.strip_prefix('-').unwrap_or(r);
        let d = r2.bytes().take_while(u8::is_ascii_digit).count();
        (d > 0).then_some(1 + r.len() - r2.len() + d)?
    } else {
        t.starts_with("lr").then_some(2)?
    };
    let after = &t[tag..];
    let r = after.trim_start();
    let pre = &l[..l.len() - r.len()];
    let r = r.strip_prefix("0x").filter(|_| r.len() < after.len())?;
    let h = r.bytes().take_while(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)).count();
    let rest = r[h..].trim_start();
    (h > 0 && rest.len() < r.len() - h).then_some((pre, &r[..h], rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators() {
        for l in ["en", "fr-CA", "zh-Hans", "sr_Latn_RS", "haw"] {
            assert!(valid_language(l), "{l}");
        }
        for l in ["EN", "e", "english", "fr-", "fr--CA", "fr CA", ""] {
            assert!(!valid_language(l), "{l}");
        }
        for l in ["en_US", "fr_FR", "en", "sr_Latn_RS@calendar=gregorian", "en@x"] {
            assert!(valid_locale(l), "{l}");
        }
        for l in ["french", "en-US", "EN_us", "en_", "en__US"] {
            assert!(!valid_locale(l), "{l}");
        }
        assert_eq!(size_category("accessibility-large").as_deref(), Some("UICTContentSizeCategoryAccessibilityL"));
        assert_eq!(size_category("huge"), None);
    }

    #[test]
    fn abort_lines() {
        assert_eq!(
            parse_abort("x86sim: abort_with_reason namespace 1 code 0x2a: x86forms test abort: the reason (lr 0x1c9b17384)"),
            Some(("1".into(), "0x2a".into(), "x86forms test abort: the reason".into()))
        );
        assert_eq!(parse_abort("abort_with_payload: namespace 6 code 4: Library not loaded: @rpath/X"), Some(("6".into(), "4".into(), "Library not loaded: @rpath/X".into())));
        assert_eq!(parse_abort("abort_with_reason namespace x code 1: y"), None);
        assert_eq!(parse_abort("nothing here"), None);
        assert_eq!(crash_at("a\nb SIGABRT (code -6) c\nguest fault at pc"), Some(4));
    }

    #[test]
    fn frames() {
        assert_eq!(frame_parts("  #2 0x1c9b17384 cache"), Some(("  #2 ", "1c9b17384", "cache")));
        assert_eq!(frame_parts("  lr 0x7ffff589b80c /Volumes/SystemRoot/x/libsimshim.dylib+0x1234"), Some(("  lr ", "7ffff589b80c", "/Volumes/SystemRoot/x/libsimshim.dylib+0x1234")));
        assert_eq!(frame_parts("  #-1 0xab  cache  "), Some(("  #-1 ", "ab", "cache  ")));
        assert_eq!(frame_parts("guest pc 0x2fff01adc"), None);
        let mut s = Symbolizer { cache: None, images: vec![], syms: Default::default() };
        assert_eq!(s.line("  #6 0x7ffff5a82800 anon+0x7f800"), "  #6 0x7ffff5a82800 anon+0x7f800");
        assert_eq!(s.line("  #2 0x1c9b17384 cache"), "  #2 0x1c9b17384  (dyld cache)");
        assert_eq!(s.line("  lr 0x10 /nonexistent/libx.dylib+0x10"), "  lr 0x10  libx.dylib  ");
    }

    #[test]
    fn offline_ui_writes_plists() {
        let t = std::env::temp_dir().join(format!("x86sim-devctl-{}", std::process::id()));
        std::fs::create_dir_all(t.join("data")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut std::io::empty(), stop: &|| true };
        let mut run = |a: &[&str]| run(&t, a[0], &a[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut io);
        assert_eq!(run(&["ui", "appearance", "dark"]), 0);
        assert_eq!(run(&["ui", "content_size", "accessibility-large"]), 0);
        assert_eq!(run(&["ui", "content_size", "increment"]), 0);
        assert_eq!(run(&["ui", "reduce_motion", "on"]), 0);
        assert_eq!(run(&["ui", "reduce_motion", "maybe"]), 2);
        assert_eq!(run(&["ui", "frob"]), 2);
        assert_eq!(run(&["locale", "--language", "fr-CA,en", "--locale", "fr_CA"]), 0);
        let s = String::from_utf8(out).unwrap();
        assert!(s.ends_with("appearance: dark\ncontent_size: accessibility-extra-large\nincrease_contrast: disabled\nreduce_transparency: disabled\nreduce_motion: enabled\nnote: device off: applies at its next boot\nlanguages: fr-CA,en\nlocale: fr_CA\n"), "{s}");
        assert!(String::from_utf8(err).unwrap().starts_with("x86sim ui reduce_motion: enabled or disabled\n"));
        let ax = plist::Value::from_file(t.join("data/Library/Preferences").join(AX)).unwrap().into_dictionary().unwrap();
        assert_eq!(ax.keys().cloned().collect::<Vec<_>>(), [AX_D22_RESET_KEY, "LargeTextUsesExtendedRange", "ReduceMotionEnabled"]);
        assert_eq!(ax.get(AX_D22_RESET_KEY), Some(&plist::Value::Boolean(true)));
        assert_eq!(preboot_ax_intent(&t), vec!["reduce_motion"]);
        assert_eq!(std::fs::read(t.join("data/Library/Preferences").join(STYLE)).unwrap()[..8], *b"bplist00");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn offline_fidelity_fast_sets_d22_guard_and_preserves_explicit_override() {
        let t = std::env::temp_dir().join(format!("x86sim-devctl-fid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("data")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut std::io::empty(), stop: &|| true };
        let mut run = |a: &[&str]| run(&t, a[0], &a[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut io);
        assert_eq!(run(&["fidelity", "fast"]), 0);
        let ax = plist::Value::from_file(t.join("data/Library/Preferences").join(AX)).unwrap().into_dictionary().unwrap();
        assert_eq!(ax.get(AX_D22_RESET_KEY), Some(&plist::Value::Boolean(true)));
        assert!(pl_on(ax.get("EnhancedBackgroundContrastEnabled")));
        assert!(pl_on(ax.get("ReduceMotionEnabled")));
        assert_eq!(preboot_ax_intent(&t), vec!["reduce_transparency", "reduce_motion"]);
        // Explicit user override turning reduce_motion off must be respected in preboot_ax_intent.
        assert_eq!(run(&["ui", "reduce_motion", "disabled"]), 0);
        assert_eq!(preboot_ax_intent(&t), vec!["reduce_transparency"]);
        // Reconcile only re-applies keys that first-boot migration wiped back to disabled, and consumes .preboot-ax-intent.
        assert_eq!(run(&["fidelity", "fast"]), 0);
        prepare_preboot_ax_intent(&t, true, false);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency", "reduce_motion"]);
        let mut applied = Vec::new();
        let fixed = reconcile_preboot_ax_locked_with(
            &t,
            || Ok(vec![("reduce_transparency".into(), "enabled".into()), ("reduce_motion".into(), "disabled".into())]),
            |w| {
                applied.push(w);
                Ok(())
            },
        );
        assert_eq!(fixed, vec!["reduce_motion"]);
        assert_eq!(applied, vec!["reduce_motion"]);
        assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists(), "reconciliation must consume .preboot-ax-intent");
        // Second call (e.g. async bootwatch waking up after wait home) must be a zero-IPC no-op even after user disables both!
        let (mut query_calls, mut apply_calls) = (0usize, 0usize);
        let second = reconcile_preboot_ax_locked_with(
            &t,
            || {
                query_calls += 1;
                Ok(vec![("reduce_transparency".into(), "disabled".into()), ("reduce_motion".into(), "disabled".into())])
            },
            |_| {
                apply_calls += 1;
                Ok(())
            },
        );
        assert!(second.is_empty());
        assert_eq!((query_calls, apply_calls), (0, 0));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn issue102_explicit_override_and_stall_restart_and_warm_boot_semantics() {
        let t = std::env::temp_dir().join(format!("x86sim-devctl-i102-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("data")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut std::io::empty(), stop: &|| true };
        let mut run_cmd = |a: &[&str]| run(&t, a[0], &a[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>(), &mut io);

        // 1. Offline fidelity fast -> prepare first-boot intent.
        assert_eq!(run_cmd(&["fidelity", "fast"]), 0);
        prepare_preboot_ax_intent(&t, true, false);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency", "reduce_motion"]);

        // 2. Simulate stall-restart where iOS D22 migration wiped ReduceMotionEnabled=0 on disk before Home:
        //    prepare_preboot_ax_intent(&t, true, true) must preserve reduce_motion from existing .preboot-ax-intent.
        {
            let mut d = crate::simctl::plist_dict(&t.join("data/Library/Preferences").join(AX)).unwrap();
            d.insert("ReduceMotionEnabled".into(), plist::Value::Integer(0i64.into()));
            let mut buf = Vec::new();
            plist::Value::Dictionary(d).to_writer_binary(&mut buf).unwrap();
            crate::devlife::atomic_write(&t.join("data/Library/Preferences").join(AX), &buf).unwrap();
        }
        assert_eq!(preboot_ax_intent(&t), vec!["reduce_transparency"]);
        prepare_preboot_ax_intent(&t, true, true);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency", "reduce_motion"]);

        // 2b. Simulate input-stall restart where Monitor::poll already wrote .home-reached (is_first_boot=false)
        //     before bootwatch restarted for missing input (preserve_existing_on_restart=true): unconsumed intent survives!
        prepare_preboot_ax_intent(&t, false, true);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency", "reduce_motion"]);

        // 3. Offline explicit user disable clears that key from BOTH plist AND .preboot-ax-intent.
        assert_eq!(run_cmd(&["ui", "reduce_motion", "disabled"]), 0);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency"]);
        prepare_preboot_ax_intent(&t, true, false);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency"]);

        // 4. Invalid ui value (exit 2) must NOT clear .preboot-ax-intent.
        assert_eq!(run_cmd(&["ui", "reduce_transparency", "maybe"]), 2);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency"]);

        // 5. Transient live query failure leaves .preboot-ax-intent intact for retry; partial apply failure
        //    keeps ONLY the failed key in .preboot-ax-intent.
        assert_eq!(run_cmd(&["fidelity", "fast"]), 0);
        prepare_preboot_ax_intent(&t, true, false);
        let r_err = reconcile_preboot_ax_locked_with(&t, || anyhow::bail!("openurl not up yet"), |_| Ok(()));
        assert!(r_err.is_empty());
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_transparency", "reduce_motion"]);

        let r_partial = reconcile_preboot_ax_locked_with(
            &t,
            || Ok(vec![("reduce_transparency".into(), "disabled".into()), ("reduce_motion".into(), "disabled".into())]),
            |w| if w == "reduce_motion" { anyhow::bail!("transient timeout") } else { Ok(()) },
        );
        assert_eq!(r_partial, vec!["reduce_transparency"]);
        assert_eq!(read_preboot_ax_intent_locked(&t), vec!["reduce_motion"]);

        // 6. Explicit live override clearing reduce_motion prevents subsequent reconcile from reverting it.
        clear_preboot_ax_keys(&t, &["reduce_motion"]);
        assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists());
        let (mut late_query_calls, mut late_apply_calls) = (0usize, 0usize);
        let r_late = reconcile_preboot_ax_locked_with(
            &t,
            || {
                late_query_calls += 1;
                Ok(vec![("reduce_motion".into(), "disabled".into())])
            },
            |_| {
                late_apply_calls += 1;
                Ok(())
            },
        );
        assert!(r_late.is_empty());
        assert_eq!((late_query_calls, late_apply_calls), (0, 0));

        // 7. Corrupt/empty .preboot-ax-intent self-heals (unlinks) without calling openurl.
        std::fs::write(t.join(PREBOOT_AX_INTENT_FILE), "not_a_real_key\n").unwrap();
        let (mut corrupt_q, mut corrupt_a) = (0usize, 0usize);
        let r_corrupt = reconcile_preboot_ax_locked_with(
            &t,
            || {
                corrupt_q += 1;
                Ok(vec![])
            },
            |_| {
                corrupt_a += 1;
                Ok(())
            },
        );
        assert!(r_corrupt.is_empty());
        assert_eq!((corrupt_q, corrupt_a), (0, 0));
        assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists());

        // 8. Warm boot clears any stale .preboot-ax-intent; warm stall-restart keeps empty intent empty.
        assert_eq!(run_cmd(&["fidelity", "fast"]), 0);
        prepare_preboot_ax_intent(&t, true, false);
        assert!(t.join(PREBOOT_AX_INTENT_FILE).exists());
        prepare_preboot_ax_intent(&t, false, false);
        assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists());
        prepare_preboot_ax_intent(&t, false, true);
        assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists());

        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn issue102_concurrent_reconcile_and_explicit_disable_always_ends_disabled() {
        use std::sync::{Arc, Barrier, Mutex};
        let t = std::env::temp_dir().join(format!("x86sim-devctl-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("data")).unwrap();

        // Run both lock acquisition orders (reconcile-first and override-first): final live state MUST always be disabled.
        for reconcile_first in [true, false] {
            write_preboot_ax_intent_locked(&t, &["reduce_transparency", "reduce_motion"]);
            let live_state = Arc::new(Mutex::new(std::collections::BTreeMap::from([
                ("reduce_transparency".to_string(), "enabled".to_string()),
                ("reduce_motion".to_string(), "disabled".to_string()),
            ])));
            let gate = Arc::new(Barrier::new(2));

            let t1 = t.clone();
            let s1 = Arc::clone(&live_state);
            let g1 = Arc::clone(&gate);
            let h_reconcile = std::thread::spawn(move || {
                g1.wait();
                if !reconcile_first {
                    std::thread::sleep(Duration::from_millis(25));
                }
                let _lock = crate::devlife::flock_exclusive(&t1.join(AX_RECONCILE_LOCK_FILE)).unwrap();
                reconcile_preboot_ax_locked_with(
                    &t1,
                    || {
                        let m = s1.lock().unwrap();
                        Ok(m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                    },
                    |w| {
                        // Simulate slow openurl round-trip while holding lock.
                        std::thread::sleep(Duration::from_millis(35));
                        s1.lock().unwrap().insert(w.to_string(), "enabled".to_string());
                        Ok(())
                    },
                );
            });

            let t2 = t.clone();
            let s2 = Arc::clone(&live_state);
            let g2 = Arc::clone(&gate);
            let h_override = std::thread::spawn(move || {
                g2.wait();
                if reconcile_first {
                    std::thread::sleep(Duration::from_millis(10));
                }
                for key in ["reduce_transparency", "reduce_motion"] {
                    let _lock = crate::devlife::flock_exclusive(&t2.join(AX_RECONCILE_LOCK_FILE)).unwrap();
                    clear_preboot_ax_keys_locked(&t2, &[key]);
                    s2.lock().unwrap().insert(key.to_string(), "disabled".to_string());
                }
            });

            h_reconcile.join().unwrap();
            h_override.join().unwrap();

            let final_state = live_state.lock().unwrap();
            assert_eq!(final_state.get("reduce_transparency").map(String::as_str), Some("disabled"), "reconcile_first={reconcile_first}");
            assert_eq!(final_state.get("reduce_motion").map(String::as_str), Some("disabled"), "reconcile_first={reconcile_first}");
            assert!(!t.join(PREBOOT_AX_INTENT_FILE).exists(), "reconcile_first={reconcile_first}");
        }

        std::fs::remove_dir_all(&t).unwrap();
    }

    fn ui_ok(size: &str) -> Value {
        json!({
            "ok": true,
            "appearance": "light",
            "content_size": size,
            "increase_contrast": "disabled",
            "reduce_transparency": "disabled",
            "reduce_motion": "disabled"
        })
    }

    #[test]
    fn ui_content_size_fast_path_no_poll_or_retry() {
        let mut calls = Vec::new();
        let mut sleeps = Vec::new();
        let st = ui_running_with(
            Some("content_size"),
            Some("large"),
            |kw| {
                calls.push(kw);
                Ok(ui_ok("large"))
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "large");
        assert_eq!(calls.len(), 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn ui_content_size_converges_after_stale_cfprefsd_readback() {
        let mut calls = Vec::new();
        let mut sleeps = Vec::new();
        let mut replies = std::collections::VecDeque::from([
            Ok(ui_ok("accessibility-extra-large")), // immediate stale read-back after set
            Ok(ui_ok("accessibility-extra-large")), // poll 1 still stale
            Ok(ui_ok("large")),                     // poll 2 converged
        ]);
        let st = ui_running_with(
            Some("content_size"),
            Some("large"),
            |kw| {
                calls.push(kw);
                replies.pop_front().unwrap()
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "large");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0], json!({"what": "content_size", "value": "large"}));
        assert_eq!(calls[1], json!({"what": "content_size", "value": ""}));
        assert_eq!(calls[2], json!({"what": "content_size", "value": ""}));
        assert_eq!(sleeps.len(), 2);
    }

    #[test]
    fn ui_content_size_retries_dropped_set_and_converges() {
        let mut set_calls = 0usize;
        let mut poll_calls = 0usize;
        let st = ui_running_with(
            Some("content_size"),
            Some("large"),
            |kw| {
                if kw["value"] == "large" {
                    set_calls += 1;
                    // Attempt 1 dropped; Attempt 2 takes effect immediately.
                    Ok(ui_ok(if set_calls == 1 { "accessibility-extra-large" } else { "large" }))
                } else {
                    poll_calls += 1;
                    Ok(ui_ok("accessibility-extra-large"))
                }
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "large");
        assert_eq!(set_calls, 2);
        assert_eq!(poll_calls, CONTENT_SIZE_POLL_DELAYS_MS.len());
    }

    #[test]
    fn ui_content_size_retries_transient_bridge_error_then_succeeds() {
        let mut calls = 0usize;
        let st = ui_running_with(
            Some("content_size"),
            Some("large"),
            |_| {
                calls += 1;
                if calls == 1 {
                    anyhow::bail!("x86sim ui: CoreSimulatorBridge did not answer")
                }
                Ok(ui_ok("large"))
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "large");
        assert_eq!(calls, 2);
    }

    #[test]
    fn ui_content_size_does_not_retry_permanent_error_or_invalid_value() {
        let mut calls = 0usize;
        let err = ui_running_with(
            Some("content_size"),
            Some("huge"),
            |_| {
                calls += 1;
                Ok(ui_ok("large"))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(crate::exit::code(&err), 2);
        assert_eq!(calls, 0);

        let err2 = ui_running_with(
            Some("content_size"),
            Some("large"),
            |_| {
                calls += 1;
                anyhow::bail!("x86sim ui: CoreSimulatorBridge: MIG error -304")
            },
            |_| {},
        )
        .unwrap_err();
        assert!(format!("{err2:#}").contains("MIG error -304"));
        assert_eq!(calls, 1);
    }

    #[test]
    fn ui_content_size_increment_does_not_blindly_retry_after_timeout() {
        let mut calls = 0usize;
        let err = ui_running_with(
            Some("content_size"),
            Some("increment"),
            |_| {
                calls += 1;
                anyhow::bail!("x86sim ui: CoreSimulatorBridge did not answer")
            },
            |_| {},
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("CoreSimulatorBridge did not answer"));
        assert_eq!(calls, 1);

        // Pre-delivery queue contention IS safe to retry for increment.
        calls = 0;
        let st = ui_running_with(
            Some("content_size"),
            Some("increment"),
            |_| {
                calls += 1;
                if calls == 1 {
                    anyhow::bail!("x86sim ui: openurl queue remained busy for 10s")
                }
                Ok(ui_ok("extra-large"))
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "extra-large");
        assert_eq!(calls, 2);
    }

    #[test]
    fn ui_appearance_converges_after_stale_readback() {
        let mut calls = Vec::new();
        let mut replies = std::collections::VecDeque::from([
            Ok(json!({ "ok": true, "appearance": "light", "content_size": "large" })),
            Ok(json!({ "ok": true, "appearance": "dark", "content_size": "large" })),
        ]);
        let st = ui_running_with(
            Some("appearance"),
            Some("dark"),
            |kw| {
                calls.push(kw);
                replies.pop_front().unwrap()
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(ui_field(&st, "appearance"), "dark");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], json!({"what": "appearance", "value": "dark"}));
        assert_eq!(calls[1], json!({"what": "appearance", "value": ""}));
    }

    #[test]
    fn ui_content_size_exhaustion_reports_clear_diagnostic() {
        let mut set_calls = 0usize;
        let err = ui_running_with(
            Some("content_size"),
            Some("large"),
            |kw| {
                if kw["value"] == "large" {
                    set_calls += 1;
                }
                Ok(ui_ok("accessibility-extra-large"))
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(set_calls, UI_MAX_SET_ATTEMPTS);
        let msg = format!("{err:#}");
        assert!(msg.contains("content_size is accessibility-extra-large, not large"), "{msg}");
        assert!(msg.contains("3 attempts"), "{msg}");
    }

    #[test]
    fn ui_content_size_recovers_wedged_bridge_once_and_succeeds() {
        let mut calls = 0usize;
        let mut recoveries = 0usize;
        let mut sleeps = Vec::new();
        let st = ui_running_with_recovery(
            Some("content_size"),
            Some("large"),
            |_| {
                calls += 1;
                if calls == 1 {
                    anyhow::bail!("x86sim ui: CoreSimulatorBridge did not answer")
                }
                Ok(ui_ok("large"))
            },
            |d| sleeps.push(d),
            |_| {
                recoveries += 1;
                true
            },
        )
        .unwrap();
        assert_eq!(content_size_from(&st), "large");
        assert_eq!(calls, 2);
        assert_eq!(recoveries, 1);
        assert_eq!(sleeps, vec![Duration::from_millis(750)]);

        // Recovery fires at most once even if bridge continues timing out across retries.
        let mut calls2 = 0usize;
        let mut recoveries2 = 0usize;
        let _ = ui_running_with_recovery(
            Some("content_size"),
            Some("large"),
            |_| {
                calls2 += 1;
                anyhow::bail!("x86sim ui: CoreSimulatorBridge did not answer")
            },
            |_| {},
            |_| {
                recoveries2 += 1;
                true
            },
        )
        .unwrap_err();
        assert_eq!(calls2, UI_MAX_SET_ATTEMPTS);
        assert_eq!(recoveries2, 1);
    }

    #[test]
    fn offline_ui_clears_extended_range_when_restoring_large() {
        let t = std::env::temp_dir().join(format!("x86sim-devctl-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("data")).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut io = Io { out: &mut out, err: &mut err, stdin: &mut std::io::empty(), stop: &|| true };
        assert_eq!(run(&t, "ui", &["content_size".into(), "accessibility-extra-large".into()], &mut io), 0);
        let ax1 = plist::Value::from_file(t.join("data/Library/Preferences").join(AX)).unwrap().into_dictionary().unwrap();
        assert_eq!(ax1.get("LargeTextUsesExtendedRange").and_then(|v| v.as_signed_integer()), Some(1));
        assert_eq!(run(&t, "ui", &["content_size".into(), "large".into()], &mut io), 0);
        let ax2 = plist::Value::from_file(t.join("data/Library/Preferences").join(AX)).unwrap().into_dictionary().unwrap();
        assert_eq!(ax2.get("LargeTextUsesExtendedRange").and_then(|v| v.as_signed_integer()), Some(0));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn host_clipboard_is_blocked_in_devices_only_scope() {
        assert!(check_host_clipboard_policy(false).is_ok());
        assert!(check_host_clipboard_policy(true).is_err());
    }
}

/// Defense-in-depth guard: refuses host OS clipboard access (`--host` / `pbsync`) when running inside an
/// `agent-devices` MCP session (`X86SIM_MCP_DEVICES_ONLY=1`).
fn check_host_clipboard_policy(devices_only: bool) -> Result<()> {
    anyhow::ensure!(!devices_only, "host clipboard access is disabled in devices-only scope");
    Ok(())
}

fn check_host_clipboard_allowed() -> Result<()> {
    let devices_only = std::env::var_os("X86SIM_MCP_DEVICES_ONLY").is_some_and(|v| !v.is_empty() && v != "0");
    check_host_clipboard_policy(devices_only)
}
