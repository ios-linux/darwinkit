//! A device's data dir and launchd setup for launchd_sim, laid out as CoreSimulator makes them on a Mac
//! (research/macref/launchd_bootstrap.xml): LaunchDaemons, its LaunchAngels dir, capabilities.plist,
//! launchd_bootstrap.plist and sim.env. Run at every boot and by device create / erase / clone / restore / the pool.
use crate::devlife::realpath;
use crate::host::{HostInterface, ip_json};
use crate::rundir::DARLING_VIEW as DV;
use anyhow::{Context, Result};
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Jobs that stay eager (RunAtLoad / KeepAlive as Apple ships them); others with MachServices start at first lookup.
/// sleepd: cold-boot stability; Pineboard / Carousel / SurfBoard / vhmdd / wakeboardd / RealityEnvironment: the
/// other platforms' home screens. `com.apple.sharingd` moved to on-demand (Wave P / E8; opt back in via
/// `X86SIM_EAGER_JOBS=com.apple.sharingd`) saving ~150-200 MB RSS on headless/CI boots.
#[rustfmt::skip]
const EAGER: &[&str] = &[
    "com.apple.SpringBoard", "com.apple.backboardd", "com.apple.runningboardd", "com.apple.configd_sim", "com.apple.syslogd",
    "com.apple.UserEventAgent-System", "com.apple.distnoted.xpc.daemon", "com.apple.sleepd", "com.apple.Pineboard",
    "com.apple.Carousel", "com.apple.SurfBoard", "com.apple.vhmdd", "com.apple.wakeboardd", "com.apple.RealityEnvironment",
];

/// Explicit 6-daemon LaunchEvents allowlist used under `X86SIM_BOOT_PROFILE=ci-fast|xctest` (Wave P / E8):
/// strips periodic xpc.activity / notifyd wake triggers from all other MachServices daemons.
const LAUNCH_EVENTS_ALLOWLIST: &[&str] = &[
    "com.apple.SpringBoard",
    "com.apple.backboardd",
    "com.apple.runningboardd",
    "com.apple.configd_sim",
    "com.apple.nsurlsessiond",
    "com.apple.notifyd",
];

/// XPC activities no code registers any more (iOS 27.2): libxpc held a transaction for them and searchd stayed dirty
const STALE_ACTIVITIES: [(&str, &[&str]); 1] = [("com.apple.searchd", &["com.apple.searchd.loadtrial", "com.apple.searchd.defrag", "com.apple.searchd.sendmlfeedback"])];

/// On-demand MachServices daemons whose LaunchEvents (xpc.activity timers / notifyd.matching triggers) otherwise wake
/// background MobileAsset downloads/extractions (STExtractionService: ~90-161% CPU) and unrequested Siri / Wallet /
/// Biome / Photos / Media / Keyboard prewarm storms during active app runs. Keeping their MachServices intact preserves
/// every iOS app capability on demand. X86SIM_EAGER=1, X86SIM_LAUNCH_EVENTS=1, or listing a job in X86SIM_EAGER_JOBS
/// restores Apple's LaunchEvents as shipped.
#[rustfmt::skip]
const QUIET_LAUNCH_EVENTS: &[&str] = &[
    "com.apple.mobileassetd", "com.apple.assetsubscriptiond", "com.apple.TextInput.kbd", "com.apple.fontservicesd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.accessibility.axassetsd", "com.apple.assistantd", "com.apple.corespeechd", "com.apple.assistant_cdmd",
    "com.apple.sirittsd", "com.apple.siriinferenced", "com.apple.siriknowledged", "com.apple.siriactionsd",
    "com.apple.passd", "com.apple.financed", "com.apple.biomed", "com.apple.assetsd", "com.apple.medialibraryd",
    "com.apple.itunescloudd", "com.apple.searchd", "com.apple.corespotlightservice", "com.apple.mediaanalysisd",
    "com.apple.UsageTrackingAgent", "com.apple.WebBookmarks.webbookmarksd", "com.apple.contactsd",
    // Additional background daemons whose LaunchEvents timers/notifyd triggers contend with SpringBoard/mtlvk on 4-vCPU runners:
    "com.apple.homed", "com.apple.rapportd", "com.apple.geod", "com.apple.navd", "com.apple.Maps.mapssyncd",
    "com.apple.cloudd", "com.apple.dmd", "com.apple.ScreenTimeAgent", "com.apple.telephonyutilities.callservicesd",
    "com.apple.managedappdistributiond", "com.apple.locationd", "com.apple.calaccessd",
    "com.apple.nanotimekitcompaniond", "com.apple.mediaremoted", "com.apple.linkd", "com.apple.translationd",
    "com.apple.videosubscriptionsd",
    // Wave P (E8) Boot-DAG pruning: additional non-essential UI daemons whose notifyd/XPC timers fire during boot:
    "com.apple.sharingd", "com.apple.appstored", "com.apple.accountsd", "com.apple.amsaccountsd",
    "com.apple.syncdefaultsd", "com.apple.gamed", "com.apple.gamesaved", "com.apple.akd", "com.apple.shazamd",
    "com.apple.backgroundassets.user", "com.apple.merchantd", "com.apple.sensorkitd", "com.apple.healthd",
    "com.apple.healthappd", "com.apple.finhealthd", "com.apple.remindd", "com.apple.StatusKitAgent",
    "com.apple.devicemanagementclient.managedappsd",
    "com.apple.AuthenticationServicesCore.AuthenticationServicesAgent", "com.apple.devicecheckd",
    "com.apple.quicklook.ThumbnailsAgent", "com.apple.ctkd", "com.apple.wcd", "com.apple.voiced",
    "com.apple.liveactivitiesd", "com.apple.FileProvider", "com.apple.revisiond", "com.apple.mobiletimerd",
    "com.apple.nanoregistryd",
];

/// Wire protocol spoken by a parked daemon's Mach service (P2-14 Breakthrough 2: MIG callers such as
/// `locationd`/`usernotificationsd` must receive valid NDR `mig_reply_error_t`, never XPC dicts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StubProtocol {
    Xpc,
    Mig,
}

/// Parked daemon MachServices that `com.x86sim.simstubd` answers cleanly when `X86SIM_SIMSTUBD=1`
/// (or `X86SIM_BOOT_PROFILE=ci-fast|xctest`). Seam C invariant: `com.apple.storekitd` is NEVER listed
/// here and active `simhw` daemons are always exempted via `simhw_exempt_daemons()`.
const STUBBED_DAEMON_SERVICES: &[(&str, StubProtocol, &[&str])] = &[
    ("com.apple.locationd", StubProtocol::Mig, &["com.apple.locationd.desktop.registration", "com.apple.locationd.registration"]),
    ("com.apple.usernotificationsd", StubProtocol::Mig, &["com.apple.usernotifications.usernotificationservice"]),
    ("com.apple.passd", StubProtocol::Xpc, &["com.apple.passd.usage", "com.apple.passd.library"]),
    ("com.apple.financed", StubProtocol::Xpc, &["com.apple.financed.service"]),
    ("com.apple.managedappdistributiond", StubProtocol::Xpc, &["com.apple.managedappdistributiond.xpc"]),
    ("com.apple.videosubscriptionsd", StubProtocol::Xpc, &["com.apple.VideoSubscriberAccount.videosubscriptionsd"]),
    ("com.apple.sharingd", StubProtocol::Xpc, &["com.apple.sharing.sharesheet"]),
    ("com.apple.WebBookmarks.webbookmarksd", StubProtocol::Xpc, &["com.apple.WebBookmarks.webbookmarksd"]),
    ("com.apple.rapportd", StubProtocol::Xpc, &["com.apple.CompanionLink", "com.apple.rapport.people"]),
    ("com.apple.searchd", StubProtocol::Xpc, &["com.apple.spotlight.SearchAgent", "com.apple.spotlight.IndexAgent"]),
];

/// Seam C: Daemons that `simstubd` must NEVER park or strip under any configuration.
const SIMHW_ALWAYS_EXEMPT_DAEMONS: &[&str] = &[
    "com.apple.storekitd",
    "com.x86sim.simhw.cam",
    "com.x86sim.simhw.ble",
    "com.x86sim.simhw.storekit",
    "com.x86sim.simhw.apns",
    "com.x86sim.simhw.auth",
    "com.x86sim.simhw.motion",
];

/// Seam C: Per-subsystem `simhw` daemon exemptions when virtual hardware is active (`M1` `simhw`).
const SIMHW_SUBSYSTEM_DAEMONS: &[(&[&str], &[&str])] = &[
    (&["X86SIM_SIMSTOREKIT", "X86SIM_SIMHW_STOREKIT"], &["com.apple.storekitd", "com.apple.appstored", "com.apple.accountsd"]),
    (&["X86SIM_SIMCAM", "X86SIM_SIMHW_CAM"], &["com.apple.cameracaptured", "com.apple.cmio.registerassistantservice"]),
    (&["X86SIM_SIMBLE", "X86SIM_SIMHW_BLE"], &["com.apple.bluetoothd", "com.apple.server.bluetooth"]),
    (&["X86SIM_SIMAPNS", "X86SIM_SIMHW_APNS"], &["com.apple.apsd", "com.apple.usernotificationsd"]),
    (&["X86SIM_SIMAUTH", "X86SIM_SIMHW_AUTH"], &["com.apple.CoreAuthentication.daemon", "com.apple.LocalAuthenticationUIService", "com.apple.securityd", "com.apple.trustd"]),
    (&["X86SIM_SIMMOTION", "X86SIM_SIMHW_MOTION"], &["com.apple.locationd"]),
];

fn env_truthy(env: &Env, key: &str) -> bool {
    env.val(key).is_some_and(|v| !matches!(v, "0" | "false" | "off" | "no"))
}

/// True when either `X86SIM_BOOT_PROFILE` or `A64_JOBS` selects the lean `ci-fast` / `xctest`
/// boot profile (HIGH-2: keeps `boot::jobs` and `mksimdevice` Boot-DAG pruning in lockstep).
pub fn is_ci_fast_profile(env: &Env) -> bool {
    matches!(env.val("X86SIM_BOOT_PROFILE"), Some("ci-fast" | "xctest"))
        || matches!(env.val("A64_JOBS"), Some("ci-fast" | "xctest"))
}

/// Computes the set of daemon labels exempted from `simstubd` parking because `simhw` (Seam C),
/// PassKit, or explicit `X86SIM_SIMSTUBD_EXEMPT` / `X86SIM_EAGER_JOBS` requires the real daemon.
pub fn simhw_exempt_daemons(env: &Env, dev: &Path) -> BTreeSet<String> {
    let mut exempt: BTreeSet<String> = SIMHW_ALWAYS_EXEMPT_DAEMONS.iter().map(|s| (*s).to_string()).collect();
    let global_simhw = env_truthy(env, "X86SIM_SIMHW") || dev.join("simhw.json").is_file();
    for (keys, daemons) in SIMHW_SUBSYSTEM_DAEMONS {
        if global_simhw || keys.iter().any(|k| env_truthy(env, k)) {
            exempt.extend(daemons.iter().map(|d| (*d).to_string()));
        }
    }
    if env_truthy(env, "X86SIM_ENABLE_PASSKIT") {
        exempt.insert("com.apple.passd".into());
        exempt.insert("com.apple.financed".into());
    }
    for k in ["X86SIM_SIMSTUBD_EXEMPT", "X86SIM_EAGER_JOBS"] {
        for item in env.list(k, ',') {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                exempt.insert(trimmed.to_string());
            }
        }
    }
    exempt
}

/// Resolved `com.x86sim.simstubd` plan for a single `mksimdevice::make` run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SimStubdPlan {
    pub enabled: bool,
    pub xpc_services: BTreeSet<String>,
    pub mig_services: BTreeSet<String>,
    pub stubbed_daemons: BTreeSet<String>,
}

impl SimStubdPlan {
    pub fn build(env: &Env, dev: &Path) -> Self {
        Self::build_with_binary(env, dev, true)
    }

    /// Resolves the `simstubd` plan only when the compiled guest `simstubd` binary actually exists
    /// (`binary_present == true`). If the binary has not been built for this platform yet, logs a
    /// warning and returns a disabled plan so real daemon MachServices are NEVER stripped without a
    /// live `simstubd` responder (BLOCKER-2).
    pub fn build_with_binary(env: &Env, dev: &Path, binary_present: bool) -> Self {
        let enabled = if let Some(v) = env.val("X86SIM_SIMSTUBD") {
            !matches!(v, "0" | "false" | "off")
        } else {
            is_ci_fast_profile(env)
        };
        if !enabled || env.is("X86SIM_EAGER", "1") {
            return Self::default();
        }
        if !binary_present {
            tracing::warn!(
                "simstubd requested (X86SIM_SIMSTUBD/ci-fast), but prebuilt host/simstubd binary is absent for this platform; keeping real LaunchDaemons intact"
            );
            return Self::default();
        }
        let exempt = simhw_exempt_daemons(env, dev);
        let mut plan = Self { enabled: true, ..Default::default() };
        for (daemon, proto, svcs) in STUBBED_DAEMON_SERVICES {
            if exempt.contains(*daemon) {
                continue;
            }
            let mut claimed_any = false;
            for svc in *svcs {
                if exempt.contains(*svc)
                    || svc.starts_with("com.apple.storekit")
                    || svc.starts_with("com.x86sim.simhw.")
                {
                    continue;
                }
                claimed_any = true;
                match proto {
                    StubProtocol::Xpc => {
                        plan.xpc_services.insert((*svc).to_string());
                    }
                    StubProtocol::Mig => {
                        plan.mig_services.insert((*svc).to_string());
                    }
                }
            }
            if claimed_any {
                plan.stubbed_daemons.insert((*daemon).to_string());
            }
        }
        plan
    }

    pub fn claims_service(&self, svc: &str) -> bool {
        self.xpc_services.contains(svc) || self.mig_services.contains(svc)
    }

    pub fn all_services(&self) -> Vec<String> {
        self.xpc_services.iter().chain(self.mig_services.iter()).cloned().collect()
    }
}

/// Strips MachServices claimed by `simstubd` from a parked LaunchDaemon plist so `launchd_sim`
/// never encounters duplicate MachService claims. If a stubbed daemon has no remaining unstubbed
/// MachServices, removes `RunAtLoad`/`KeepAlive`/`LaunchEvents` and sets `Disabled = true`.
pub fn strip_stubbed_mach_services(job: &str, p: &mut Dictionary, plan: &SimStubdPlan) -> Vec<String> {
    if !plan.enabled || SIMHW_ALWAYS_EXEMPT_DAEMONS.contains(&job) || job.starts_with("com.x86sim.simhw.") {
        return Vec::new();
    }
    let mut stripped = Vec::new();
    let mut mach_now_empty = false;
    if let Some(mach) = p.get_mut("MachServices").and_then(Value::as_dictionary_mut) {
        let to_remove: Vec<String> = mach.keys().filter(|k| plan.claims_service(k)).cloned().collect();
        for k in to_remove {
            mach.remove(&k);
            stripped.push(k);
        }
        mach_now_empty = mach.is_empty();
    }
    if !stripped.is_empty() && mach_now_empty {
        p.remove("MachServices");
    }
    if plan.stubbed_daemons.contains(job) && (mach_now_empty || !p.contains_key("MachServices")) {
        p.remove("RunAtLoad");
        p.remove("KeepAlive");
        p.remove("LaunchEvents");
        p.insert("Disabled".into(), true.into());
    }
    stripped
}

/// Background MobileAsset daemons whose on-demand MachServices startup triggers ~870 MB of unsolicited Apple CDN
/// downloads and arm64-JIT streaming extractions (`STExtractionService`: ~80-174% CPU for 100+ s, halving
/// `simfb_hz` on 2-core/4-SMT hosts even under `SCHED_IDLE`). Omitting them from `LaunchDaemons` matches
/// `A64_JOBS=slim` (zero Mach retry spins; built-in fonts, voices, keyboard, UIKit/SwiftUI/Compose, URLSession,
/// Keychain, CoreAudio, and MultipeerConnectivity all work without them). Set `X86SIM_MOBILEASSET=1`,
/// `X86SIM_EAGER=1`, or list a job in `X86SIM_EAGER_JOBS` to restore them.
const DISABLED_MOBILEASSET: [&str; 2] = ["com.apple.mobileassetd", "com.apple.assetsubscriptiond"];

/// dyld_sim finds the simulator root by this part of its path (every runtime's shape on a Mac)
const SIMRUNTIME_ROOT: &str = "simruntime/Contents/Resources/RuntimeRoot";

/// The environment the options are read from (X86SIM_* variables), in order: also the shape of sim.env
#[derive(Clone, Default)]
pub struct Env(IndexMap<String, String>);

impl Env {
    pub fn process() -> Env {
        Env(std::env::vars().collect())
    }

    pub fn of<'a>(vars: impl IntoIterator<Item = (&'a String, &'a String)>) -> Env {
        Env(vars.into_iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    pub fn set(mut self, k: &str, v: impl AsRef<std::ffi::OsStr>) -> Env {
        self.put(k, v.as_ref().to_string_lossy().into_owned());
        self
    }

    pub fn unset(mut self, k: &str) -> Env {
        self.0.shift_remove(k);
        self
    }

    fn put(&mut self, k: &str, v: String) {
        self.0.insert(k.into(), v);
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(String::as_str)
    }

    /// set and not empty
    fn val(&self, k: &str) -> Option<&str> {
        self.get(k).filter(|v| !v.is_empty())
    }

    fn is(&self, k: &str, v: &str) -> bool {
        self.get(k) == Some(v)
    }

    fn list(&self, k: &str, sep: char) -> Vec<&str> {
        self.get(k).map(|s| s.split(sep).collect()).unwrap_or_default()
    }

    fn dict(&self) -> Dictionary {
        self.0.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect()
    }

    /// X86SIM_RUNTIME and X86SIM_STATE as cli/lib/config.sh settles them (environment > x86sim.env > default)
    fn config(&self) -> Result<(PathBuf, PathBuf)> {
        if let (Some(r), Some(s)) = (self.get("X86SIM_RUNTIME"), self.get("X86SIM_STATE")) {
            return Ok((r.into(), s.into()));
        }
        let cfg = crate::config::load_with(Some(&self.0.clone().into_iter().collect()));
        let (r, st) = cfg.get("X86SIM_RUNTIME").zip(cfg.get("X86SIM_STATE")).context("cli/lib/config.sh gave no X86SIM_RUNTIME")?;
        Ok((r.into(), st.into()))
    }
}

/// Linux path as the simulator sees it
fn dv(p: impl AsRef<Path>) -> String {
    format!("{DV}{}", p.as_ref().display())
}

/// A plist written as XML with its keys sorted at every level (as the devices' tools always wrote them)
pub fn write_xml(path: &Path, v: impl Into<Value>) -> Result<()> {
    let mut v = v.into();
    sort_keys(&mut v);
    let mut b = vec![];
    v.to_writer_xml(&mut b)?;
    b.push(b'\n');
    std::fs::write(path, b).with_context(|| path.display().to_string())
}

pub fn write_binary(path: &Path, v: impl Into<Value>) -> Result<()> {
    let mut v = v.into();
    sort_keys(&mut v);
    v.to_file_binary(path).with_context(|| path.display().to_string())
}

fn sort_keys(v: &mut Value) {
    match v {
        Value::Dictionary(d) => {
            d.sort_keys();
            d.values_mut().for_each(sort_keys);
        }
        Value::Array(a) => a.iter_mut().for_each(sort_keys),
        _ => {}
    }
}

pub fn read_dict(path: &Path) -> Option<Dictionary> {
    Value::from_file(path).ok()?.into_dictionary()
}

fn dict<const N: usize>(kv: [(&str, Value); N]) -> Dictionary {
    kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// A value's truth as the plist's reader takes it (Enabled = 1 or YES)
fn truthy(v: &Value) -> bool {
    match v {
        Value::Boolean(b) => *b,
        Value::Integer(i) => i.as_signed() != Some(0),
        Value::Real(f) => *f != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Dictionary(d) => !d.is_empty(),
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Platform {
    Ios,
    Tvos,
    Watchos,
    Xros,
}

impl Platform {
    /// The runtime's platform, from its SystemVersion.plist ProductName
    pub fn of_runtime(rt: &Path) -> Platform {
        match system_version(rt, "ProductName").as_deref() {
            Some("Apple TVOS") => Platform::Tvos,
            Some("Watch OS") => Platform::Watchos,
            Some("xrOS" | "visionOS") => Platform::Xros,
            _ => Platform::Ios,
        }
    }

    pub fn key(self) -> &'static str {
        ["ios", "tvos", "watchos", "xros"][self as usize]
    }

    /// The name in SIMULATOR_VERSION_INFO, as CoreSimulator writes it
    fn version_name(self) -> &'static str {
        ["iOS", "tvOS", "watchOS", "xrOS"][self as usize]
    }
}

fn system_version(rt: &Path, k: &str) -> Option<String> {
    read_dict(&rt.join("System/Library/CoreServices/SystemVersion.plist"))?.get(k)?.as_string().map(String::from)
}

/// A model's device type (cli/lib/devicetypes-a64.json, from Xcode's device types) with the runtime's version
#[derive(serde::Deserialize)]
struct DevType {
    model: String,
    class: String,
    w: String,
    h: String,
    scale: String,
    pitch: String,
    suffix: String,
    json: String,
    #[serde(default)]
    platform: String,
}

fn device_type(root: &Path, dev: &Path) -> Result<DevType> {
    let model = std::fs::read_to_string(dev.join("model")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "iPhone 17".into());
    let mut types: HashMap<String, DevType> = serde_json::from_slice(&std::fs::read(root.join("cli/lib/devicetypes-a64.json"))?)?;
    let mut dt = types.remove(&model).with_context(|| format!("unknown model {model:?}"))?;
    // fidelity "fast": a 3x model's screen at 2x (the same points in 4/9 of the pixels, as Apple's "at 1080p" types).
    // fidelity "1x": any >1x model's screen at 1x (same logical points, 1/4 of 2x pixels for fast CI / multi-device).
    let fidelity = std::fs::read_to_string(dev.join("fidelity")).ok();
    let fidelity = fidelity.as_deref().map(str::trim);
    let orig_scale = dt.scale.parse::<f64>().ok();
    if fidelity == Some("fast") && orig_scale == Some(3.0) {
        let two_thirds = |s: &str| (s.parse::<i64>().unwrap_or(0) * 2 / 3).to_string();
        (dt.w, dt.h) = (two_thirds(&dt.w), two_thirds(&dt.h));
        dt.scale = "2.000000".into();
        dt.pitch = format!("{:.6}", dt.pitch.parse::<f64>().unwrap_or(0.0) * 2.0 / 3.0);
    } else if fidelity == Some("1x") {
        if let Some(s) = orig_scale.filter(|&s| s > 1.0) {
            let div = |v: &str| ((v.parse::<f64>().unwrap_or(0.0) / s).round() as i64).to_string();
            (dt.w, dt.h) = (div(&dt.w), div(&dt.h));
            dt.scale = "1.000000".into();
            dt.pitch = format!("{:.6}", dt.pitch.parse::<f64>().unwrap_or(0.0) / s);
        }
    }
    Ok(dt)
}

/// launchd's {"#IfFeatureFlagEnabled": flag, "#Then": a, "#Else": b} values (also #IfFeatureFlagDisabled, #IfVariant
/// and the merged form among ordinary keys) resolved with the runtime's FeatureFlags, as the code in the simulator
/// sees them: launchd_sim judged them by the host's (none: off) and rejects #IfFeatureFlagDisabled / #IfVariant
struct Flags<'a> {
    runtime: &'a Path,
    data: &'a Path,
    domains: HashMap<(bool, String), Option<Dictionary>>,
}

const CONDS: [&str; 3] = ["#IfFeatureFlagEnabled", "#IfFeatureFlagDisabled", "#IfVariant"];

impl Flags<'_> {
    /// "Domain/flag": the device's override, else the runtime's Enabled, else on when FeatureComplete
    fn enabled(&mut self, name: &str) -> bool {
        let (dom, flag) = name.split_once('/').unwrap_or((name, ""));
        let (rt, data) = (self.runtime, self.data);
        let mut domain = |device: bool| {
            let dir = if device { data.join("Library/Preferences/FeatureFlags/Domain") } else { rt.join("System/Library/FeatureFlags/Domain") };
            let d = self.domains.entry((device, dom.to_string())).or_insert_with(|| read_dict(&dir.join(format!("{dom}.plist"))));
            d.as_ref()?.get(flag)?.as_dictionary().cloned()
        };
        if let Some(e) = domain(true).and_then(|o| o.get("Enabled").cloned()) {
            return truthy(&e);
        }
        domain(false).is_some_and(|e| e.get("Enabled").map(truthy).unwrap_or_else(|| e.get("DevelopmentPhase").and_then(Value::as_string) == Some("FeatureComplete")))
    }

    fn cond(&mut self, d: &Dictionary) -> bool {
        match (d.get(CONDS[0]).and_then(Value::as_string), d.get(CONDS[1]).and_then(Value::as_string)) {
            (Some(f), _) => self.enabled(f),
            (_, Some(f)) => !self.enabled(f),
            _ => false, // #IfVariant (HasInternalContent, ...): a customer build has none
        }
    }

    fn resolve(&mut self, v: Value) -> Value {
        let conditional = |d: &Dictionary| CONDS.iter().any(|c| d.contains_key(c));
        match v {
            Value::Dictionary(d) if conditional(&d) => {
                let branch = d.get(if self.cond(&d) { "#Then" } else { "#Else" }).cloned().unwrap_or(Value::Boolean(false));
                let rest: Dictionary = d.into_iter().filter(|(k, _)| !k.starts_with('#')).collect();
                if rest.is_empty() {
                    return self.resolve(branch);
                }
                let mut out = self.resolve(Value::Dictionary(rest));
                if let (Some(o), Value::Dictionary(b)) = (out.as_dictionary_mut(), branch) {
                    if let Value::Dictionary(b) = self.resolve(Value::Dictionary(b)) {
                        o.extend(b);
                    }
                }
                out
            }
            Value::Dictionary(d) => Value::Dictionary(
                d.into_iter()
                    .filter_map(|(k, x)| {
                        let cond = x.as_dictionary().is_some_and(conditional);
                        let r = self.resolve(x);
                        // a conditional key whose branch is false ("#Else": false, or no #Else) is left out
                        (!(cond && r == Value::Boolean(false))).then_some((k, r))
                    })
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.into_iter().map(|x| self.resolve(x)).collect()),
            v => v,
        }
    }
}

/// A job argument: a runtime job's label, or `label=program[|arg|...|mach:<service>|env:K=V|load]`, a RunAtLoad job
/// running one of our programs (mach: entries are its MachServices, which make it on demand unless `load`)
enum Job<'a> {
    Runtime(&'a str),
    Ours { label: &'a str, program: &'a str, args: Vec<&'a str>, mach: Vec<&'a str>, env: BTreeMap<&'a str, &'a str>, load: bool },
}

impl<'a> Job<'a> {
    fn parse(s: &'a str) -> Job<'a> {
        let Some((label, spec)) = s.split_once('=') else { return Job::Runtime(s) };
        let mut parts = spec.split('|');
        let program = parts.next().unwrap_or_default();
        let (mut args, mut mach, mut env, mut load) = (vec![], vec![], BTreeMap::new(), false);
        for p in parts {
            if let Some(m) = p.strip_prefix("mach:") {
                mach.push(m);
            } else if let Some(kv) = p.strip_prefix("env:") {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                env.insert(k, v);
            } else if p == "load" {
                load = true;
            } else {
                args.push(p);
            }
        }
        Job::Ours { label, program, args, mach, env, load }
    }
}

/// A launchd job plist of ours
#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
struct LaunchJob {
    label: String,
    program_arguments: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_at_load: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    throttle_interval: Option<u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    mach_services: BTreeMap<String, bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    environment_variables: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standard_out_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standard_error_path: Option<String>,
}

impl LaunchJob {
    fn write(&self, daemons: &Path) -> Result<()> {
        write_xml(&daemons.join(format!("{}.plist", self.label)), plist::to_value(self)?)
    }
}

fn services<S: ToString>(names: impl IntoIterator<Item = S>) -> BTreeMap<String, bool> {
    names.into_iter().map(|n| (n.to_string(), true)).collect()
}

fn strings<const N: usize>(kv: [(&str, &str); N]) -> BTreeMap<String, String> {
    kv.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
}

/// Everything one run needs
struct Ctx<'a> {
    env: &'a Env,
    root: PathBuf,
    dev: PathBuf,
    data: PathBuf,
    /// Guest-visible home/data root (`/Volumes/SystemRoot/<canon_dir>` when canonical bind-mount
    /// is active, else `/Volumes/SystemRoot/<dev>/data`).
    guest_home: String,
    runtime: PathBuf,
    platform: Platform,
    /// "/.." enough times that xpcproxy_sim's RuntimeRoot + program climbs back to /
    climb: String,
}

impl Ctx<'_> {
    /// The build of one of our in-simulator programs for this platform (host/<name>/... -> host/<name>/arm64[-<os>]/...),
    /// if it exists: dyld_sim loads only Mach-Os built for its own platform
    fn host_path(&self, rel: &str) -> Option<PathBuf> {
        let mut it = rel.splitn(3, '/');
        let (a, b, rest) = (it.next()?, it.next()?, it.next()?);
        let arch = if self.platform == Platform::Ios { "arm64".to_string() } else { format!("arm64-{}", self.platform.key()) };
        Some(self.root.join(a).join(b).join(arch).join(rest)).filter(|p| p.exists())
    }

    fn program(&self, p: &Path) -> String {
        format!("{}{}", self.climb, dv(p))
    }

    fn log(&self, label: &str) -> String {
        format!("{}/var/log/{label}.log", self.guest_home)
    }

    /// One of our jobs running `args`, logging to the device's var/log
    fn job(&self, label: &str, args: Vec<String>) -> LaunchJob {
        let log = Some(self.log(label));
        LaunchJob { label: label.into(), program_arguments: args, standard_out_path: log.clone(), standard_error_path: log, ..Default::default() }
    }
}

/// The device's frame ring as the guest sees it: $SIMFB_RING, else the phone's own ring in the run dir
fn frame_ring(env: &Env, dev: &Path) -> String {
    match env.val("SIMFB_RING") {
        Some(r) => r.into(),
        None => dv(crate::rundir::run_dir().join(crate::rundir::ring_name(&dev.file_name().unwrap_or_default().to_string_lossy()))),
    }
}

/// webinspectord's debugger socket (host path) next to the frame ring (the launcher's rwi.rs looks there)
fn rwi_socket(ring: &str, udid: &str) -> PathBuf {
    Path::new(ring.strip_prefix(DV).unwrap_or(ring)).with_file_name(format!("x86sim-rwi-{udid}.sock"))
}

/// Snapshot the host configuration for the boot-time host-configd store.
fn host_network(env: &Env) -> Dictionary {
    network_keys(
        &ip_json(&["-4", "route", "show", "default"]),
        ip_json(&["addr", "show"]),
        &std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default(),
        Value::from(format!("{:.6}", crate::services::now() - 978307200.0)),
        env.val("X86SIM_PRIMARY_INTERFACE"),
        env.val("X86SIM_PRIMARY_ROUTER"),
    )
}

fn store_ipv4(a: &crate::host::HostAddress) -> bool {
    matches!(a.local, std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local()) && a.prefixlen <= 32
}

fn network_keys(
    routes: &[serde_json::Value],
    mut interfaces: Vec<HostInterface>,
    resolv: &str,
    now: Value,
    preferred_primary: Option<&str>,
    primary_router: Option<&str>,
) -> Dictionary {
    use std::net::{IpAddr, Ipv4Addr};

    interfaces.retain(|i| {
        i.has_flag("UP") && !i.has_flag("LOOPBACK") && i.addr_info.iter().any(|a| store_ipv4(a) && a.scope == "global")
    });
    let default_route = routes
        .iter()
        .filter(|r| r["gateway"].is_string() && interfaces.iter().any(|i| Some(i.ifname.as_str()) == r["dev"].as_str()))
        .min_by_key(|r| r["metric"].as_u64().unwrap_or(0));
    // Optional X86SIM_PRIMARY_INTERFACE promotes an active UP IPv4 interface (such as a cross-host
    // WireGuard/gretap Ethernet link `en9`) to primary in SystemConfiguration / nwi_state without
    // altering Linux host routes. Falls back to the lowest-metric default-route interface when
    // unset or absent.
    let primary = preferred_primary
        .filter(|pref| interfaces.iter().any(|i| i.ifname == *pref))
        .or_else(|| default_route.and_then(|r| r["dev"].as_str()));
    let primary_router = primary_router.filter(|gw| gw.parse::<Ipv4Addr>().is_ok_and(|ip| !ip.is_unspecified()));
    interfaces.retain(|i| {
        Some(i.ifname.as_str()) == primary || !["docker", "br-", "veth", "virbr", "cni", "flannel"].into_iter().any(|prefix| i.ifname.starts_with(prefix))
    });
    interfaces.sort_by_key(|i| (Some(i.ifname.as_str()) != primary, i.ifindex));

    let (mut dns, mut search) = (vec![], vec![]);
    for l in resolv.lines() {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("nameserver") => dns.extend(w.next().map(Value::from)),
            Some("search" | "domain") => search.extend(w.map(Value::from)),
            _ => {}
        }
    }
    let mut sdns = dict([("ServerAddresses", dns.into())]);
    if !search.is_empty() {
        sdns.insert("SearchDomains".into(), search.into());
    }
    let mut keys = Dictionary::new();
    let mut order = Vec::new();
    // SCNetworkInterfaceCopyAll waits for InterfaceNamer to reach *QUIET*.
    let mut namer: Dictionary = ["*START*", "*STACK*", "*QUIET*", "*QUIET&NAMED*"].into_iter().map(|k| (k.to_string(), now.clone())).collect();
    for iface in interfaces {
        let ifn = iface.ifname.as_str();
        let is_broadcast_eth = iface.has_flag("BROADCAST") && !iface.has_flag("POINTOPOINT");
        let (mut a4, mut m4, mut a6, mut p6) = (vec![], vec![], vec![], vec![]);
        let mut local_router: Option<String> = None;
        for a in iface.addr_info {
            match a.local {
                IpAddr::V4(ip) if store_ipv4(&a) => {
                    let ip_str = ip.to_string();
                    if local_router.is_none() && a.prefixlen < 32 {
                        local_router = Some(ip_str.clone());
                    }
                    a4.push(Value::from(ip_str));
                    m4.push(Value::from(std::net::Ipv4Addr::from(u32::MAX.checked_shl(32 - a.prefixlen).unwrap_or(0)).to_string()));
                }
                IpAddr::V6(ip) if a.scope == "global" => {
                    a6.push(Value::from(ip.to_string()));
                    p6.push(Value::from(u64::from(a.prefixlen)));
                }
                _ => {}
            }
        }
        let sid = uuid5_url(format!("x86sim-net-{ifn}").as_bytes());
        let (svc, st, i) = (format!("Setup:/Network/Service/{sid}"), format!("State:/Network/Service/{sid}"), format!("State:/Network/Interface/{ifn}"));
        let (eth, ifv) = (Value::from("Ethernet"), Value::from(ifn));
        namer.insert(ifn.into(), now.clone());
        order.push(Value::from(sid.as_str()));
        let mut set = |k: String, v: Dictionary| keys.insert(k, v.into());
        set(svc.clone(), dict([("UserDefinedName", eth.clone())]));
        set(format!("{svc}/Interface"), dict([("DeviceName", ifv.clone()), ("Hardware", eth.clone()), ("Type", eth.clone()), ("UserDefinedName", eth)]));
        set(format!("{svc}/IPv4"), dict([("ConfigMethod", "DHCP".into())]));
        set(format!("{svc}/IPv6"), dict([("ConfigMethod", "Automatic".into())]));
        set(format!("{svc}/DNS"), Dictionary::new());
        let mut state = dict([("Addresses", a4.clone().into()), ("SubnetMasks", m4.clone().into()), ("InterfaceName", ifv.clone())]);
        let iface_gateway = routes
            .iter()
            .filter(|r| r["dev"].as_str() == Some(ifn) && r["gateway"].is_string())
            .min_by_key(|r| r["metric"].as_u64().unwrap_or(0))
            .and_then(|r| r["gateway"].as_str());
        if Some(ifn) == primary {
            let gateway = primary_router
                .map(str::to_string)
                .or_else(|| iface_gateway.map(str::to_string))
                .or(local_router);
            if let Some(gateway) = gateway {
                state.insert("Router".into(), gateway.clone().into());
                set("State:/Network/Global/IPv4".into(), dict([("PrimaryInterface", ifv.clone()), ("PrimaryService", sid.into()), ("Router", gateway.into())]));
            }
            set(format!("{st}/DNS"), sdns.clone());
        } else if let Some(gateway) = iface_gateway {
            state.insert("Router".into(), gateway.into());
        } else if is_broadcast_eth {
            // Apple's configd IPMonitor marks IPv4 services without `Router` ineligible
            // for nwi_state (`kRouteListFlagsHasDefault == 0`), which causes MCSession
            // ICE (`GetLocalInterfaceListWithOptions`) to omit secondary Ethernet links
            // such as gretap overlays. Setting `Router` to the link's own IPv4 address
            // (for non-/32 masks) signals local-only routes while keeping PrimaryInterface
            // on the first-ordered primary service.
            if let Some(router) = local_router {
                state.insert("Router".into(), router.into());
            }
        }
        set(format!("{st}/IPv4"), state);
        set(format!("{i}/Link"), dict([("Active", true.into())]));
        set(format!("{i}/IPv4"), dict([("Addresses", a4.into()), ("SubnetMasks", m4.into())]));
        if !a6.is_empty() {
            set(format!("{st}/IPv6"), dict([("Addresses", a6.clone().into()), ("PrefixLength", p6.clone().into()), ("InterfaceName", ifv)]));
            set(format!("{i}/IPv6"), dict([("Addresses", a6.into()), ("PrefixLength", p6.into())]));
        }
    }
    if !order.is_empty() {
        keys.insert("Setup:/Network/Global/IPv4".into(), dict([("ServiceOrder", order.into())]).into());
    }
    keys.insert("Plugin:InterfaceNamer".into(), namer.into());
    keys
}

/// CoreSimulator's device UDID: a name-based UUID (v5, URL namespace) of the device's resolved path
pub fn udid(dev: &Path) -> String {
    uuid5_url(dev.as_os_str().as_encoded_bytes())
}

/// uuid5(NAMESPACE_URL, name), upper case
pub fn uuid5_url(name: &[u8]) -> String {
    const URL_NS: [u8; 16] = [0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];
    let mut h = sha1_smol::Sha1::new();
    h.update(&URL_NS);
    h.update(name);
    let mut b: [u8; 16] = h.digest().bytes()[..16].try_into().unwrap_or_default();
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let x: String = b.iter().map(|v| format!("{v:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &x[..8], &x[8..12], &x[12..16], &x[16..20], &x[20..])
}

/// A RuntimeRoot that is a plain directory has no ".simruntime/Contents/Resources/RuntimeRoot" in its real path, so
/// dyld_sim strips no root and CFBundle finds no executable for cache-only bundles (accessibility, WebKit: #94). Moves
/// such a directory to where a download puts it and links RuntimeRoot there; paths through RuntimeRoot keep working.
fn runtime_root_shape(runtime: &Path) {
    let real = realpath(runtime);
    if real.to_string_lossy().ends_with(SIMRUNTIME_ROOT) {
        return;
    }
    let rt = real.parent().unwrap_or(Path::new("/")).to_path_buf();
    let bundle = format!("{}.simruntime", rt.file_name().unwrap_or_default().to_string_lossy());
    let rel = Path::new("extracted/Library/Developer/CoreSimulator/Profiles/Runtimes").join(bundle).join("Contents/Resources/RuntimeRoot");
    let dst = rt.join(&rel);
    let warn = |why: &str| eprintln!("  warning: {} {why}: apps will not find the cache's accessibility bundles or WebKit (dyld_sim looks for {SIMRUNTIME_ROOT})", real.display());
    if real.file_name().is_none_or(|n| n != "RuntimeRoot") || dst.symlink_metadata().is_ok() {
        return warn("is not in a .simruntime bundle");
    }
    let moved = std::fs::create_dir_all(dst.parent().unwrap_or(&rt)).and_then(|_| std::fs::rename(&real, &dst)).and_then(|_| std::os::unix::fs::symlink(&rel, &real));
    match moved {
        Ok(()) => eprintln!("  runtime root moved into {} (dyld_sim needs a .simruntime bundle path)", rel.display()),
        Err(e) => warn(&format!("could not be moved into a .simruntime bundle ({e})")),
    }
}

/// Copies what `from` has into `to`, leaving files `to` already has (contents, mode and times, as the runtime has them)
fn copy_missing(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_missing(&src, &dst)?;
        } else if dst.symlink_metadata().is_err() {
            std::fs::copy(&src, &dst)?;
            let md = std::fs::metadata(&src)?;
            if let Ok(times) = md.accessed().and_then(|a| Ok(std::fs::FileTimes::new().set_accessed(a).set_modified(md.modified()?))) {
                use std::os::unix::fs::PermissionsExt;
                let mode = md.permissions().mode();
                let need_w = mode & 0o200 == 0;
                if need_w {
                    let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode | 0o200));
                }
                if let Ok(f) = std::fs::File::options().write(true).open(&dst) {
                    let _ = f.set_times(times);
                }
                if need_w {
                    let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

/// The device's language and region (AppleLanguages + AppleLocale, which CoreSimulator writes into a new device), from
/// the Linux locale: without them the locale was en_001 and region-dependent API failed
fn locale(env: &Env) -> String {
    let loc = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| env.val(k)).unwrap_or("");
    let loc = loc.split(['.', '@']).next().unwrap_or("");
    let ok = loc.split_once('_').is_some_and(|(l, r)| (2..=3).contains(&l.len()) && l.bytes().all(|c| c.is_ascii_lowercase()) && r.len() == 2 && r.bytes().all(|c| c.is_ascii_uppercase()));
    if ok {
        loc.into()
    } else {
        "en_US".into()
    }
}

/// Statically pre-seeds `<data>/var/db/eligibilityd/eligibility.plist` when missing so
/// `com.apple.eligibilityd` never needs to launch at boot under `KeepAlive PathState` while apps
/// never log `load_eligibility_plist: Failed to open` (Wave P / E8 Boot-DAG pruning).
pub(crate) fn seed_eligibility_plist(data: &Path) -> Result<()> {
    let p = data.join("var/db/eligibilityd/eligibility.plist");
    if p.is_file() {
        return Ok(());
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let sim_domain = dict([
        ("os_eligibility_answer_source_t", Value::from(2i64)),
        ("os_eligibility_answer_t", Value::from(4i64)),
    ]);
    let root = dict([("OS_ELIGIBILITY_DOMAIN_SIMULATOR", Value::Dictionary(sim_domain))]);
    write_binary(&p, root)
}

/// The data dir's first-boot contents and per-boot fixes (sample content, Siri's language, the device's locale)
fn prepare_data(c: &Ctx) -> Result<()> {
    let data = &c.data;
    // var/db/com.apple.dt.automationmode: Automation Mode's state (without it UI tests on a watch lost the app)
    for d in ["tmp", "var/run", "var/db", "var/db/eligibilityd", "var/log", "Library/Preferences", "Library/Logs", "Library/Application Support/Simulator", "Library/LaunchDaemons", "var/db/com.apple.dt.automationmode"] {
        std::fs::create_dir_all(data.join(d))?;
    }
    seed_eligibility_plist(data)?;
    std::fs::OpenOptions::new().create(true).append(true).open(data.join("var/run/memory_warning_simulation"))?;
    // the runtime's sample content (photos, contacts) into a new or erased device; the marker keeps deleted ones gone
    let sample = realpath(&c.runtime).join("../SampleContent");
    let marker = data.join("Library/.x86sim-samplecontent");
    if sample.is_dir() && !marker.exists() {
        if !data.join("Media/PhotoData/Photos.sqlite").exists() && !data.join("Library/AddressBook/AddressBook.sqlitedb").exists() {
            copy_missing(&sample, data)?;
        }
        std::fs::File::create(&marker)?;
    }
    // tvOS / watchOS run no photos daemon to make it, and the watch's Photos face threw on the missing folder
    if c.platform != Platform::Ios {
        std::fs::create_dir_all(data.join("Media/PhotoData"))?;
    }
    // Siri's session language (assistantd sets it on a Mac): without it AFPreferences recomputed it in a loop
    let ap = data.join("Library/Preferences/com.apple.assistant.backedup.plist");
    let mut prefs = read_dict(&ap).unwrap_or_default();
    if !prefs.contains_key("Session Language") {
        prefs.insert("Session Language".into(), "en-US".into());
        write_binary(&ap, prefs)?;
    }
    let gp = data.join("Library/Preferences/.GlobalPreferences.plist");
    let prefs = match Value::from_file(&gp) {
        Ok(v) => v.into_dictionary(),
        Err(e) if e.as_io().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Some(Dictionary::new()),
        Err(_) => None, // unreadable: left alone
    };
    if let Some(mut prefs) = prefs.filter(|p| !p.contains_key("AppleLanguages") || !p.contains_key("AppleLocale")) {
        let loc = locale(c.env);
        if !prefs.contains_key("AppleLanguages") {
            prefs.insert("AppleLanguages".into(), Value::Array(vec![loc.replace('_', "-").into()]));
        }
        if !prefs.contains_key("AppleLocale") {
            prefs.insert("AppleLocale".into(), loc.into());
        }
        write_binary(&gp, prefs)?;
    }
    // Inv 148 + Inv 152 (P2-2): seed standard simulator keyboard-assistant off defaults (autocorrect/prediction/
    // spellcheck/smart-punctuation/QuickPath/dictation/onboarding tooltips) in BOTH com.apple.Preferences.plist and
    // com.apple.keyboard.preferences.plist to avoid synchronous kbd/InputUI/SpringBoard XPC storms on every keystroke;
    // opt-out with X86SIM_KEYBOARD_ASSISTANTS=1.
    if !c.env.is("X86SIM_KEYBOARD_ASSISTANTS", "1") {
        const FALSE_KEYS: &[&str] = &[
            "KeyboardAutocorrection",
            "KeyboardPrediction",
            "KeyboardCheckSpelling",
            "KeyboardInlinePrediction",
            "KeyboardShowPredictionBar",
            "KeyboardAssistant",
            "KeyboardCapsLock",
            "KeyboardAutocapitalization",
            "KeyboardPeriodShortcut",
            "KeyboardContinuousPathEnabled",
            "KeyboardAllowPaddle",
            "SmartQuotes",
            "SmartDashes",
            "SmartInsertDelete",
            "HWKeyboardAutocorrection",
            "HWKeyboardPrediction",
            "KeyboardMathExpressionCompletion",
            "KeyboardDictationEnabled",
            "DictationEnabled",
            "KeyboardMultilingualEnabled",
        ];
        const TRUE_KEYS: &[&str] = &[
            "DidShowContinuousPathIntroduction",
            "UIKeyboardDidShowInternationalInfoIntroduction",
            "DidShowGestureKeyboardIntroduction",
        ];
        for domain in ["com.apple.Preferences.plist", "com.apple.keyboard.preferences.plist"] {
            let kp = data.join("Library/Preferences").join(domain);
            let mut prefs = read_dict(&kp).unwrap_or_default();
            let mut changed = false;
            for key in FALSE_KEYS {
                if !prefs.contains_key(*key) {
                    prefs.insert((*key).into(), Value::Boolean(false));
                    changed = true;
                }
            }
            for key in TRUE_KEYS {
                if !prefs.contains_key(*key) {
                    prefs.insert((*key).into(), Value::Boolean(true));
                    changed = true;
                }
            }
            if changed {
                write_binary(&kp, prefs)?;
            }
        }
    }
    Ok(())
}

/// True when `job` is a background MobileAsset daemon disabled by default for this boot.
fn is_disabled_mobileasset(job: &str, env: &Env) -> bool {
    DISABLED_MOBILEASSET.contains(&job)
        && !env.is("X86SIM_MOBILEASSET", "1")
        && !env.is("X86SIM_EAGER", "1")
        && !env.list("X86SIM_EAGER_JOBS", ',').contains(&job)
}

/// Trims eager startup and unsolicited background LaunchEvents from a runtime job's plist so on-demand MachServices
/// daemons stay dormant until an app actually looks them up (and run at low CPU/IO priority if woken on demand).
fn trim_runtime_plist(job: &str, p: &mut Dictionary, env: &Env) {
    if is_disabled_mobileasset(job, env) {
        p.remove("RunAtLoad");
        p.remove("KeepAlive");
        p.remove("LaunchEvents");
        p.insert("Disabled".into(), true.into());
        return;
    }
    // slim by default: jobs with MachServices start at their first lookup, not at boot (~100 MB each), except EAGER
    // (X86SIM_EAGER=1: all as Apple ships them; X86SIM_EAGER_JOBS: more)
    let eager = EAGER.contains(&job) || env.list("X86SIM_EAGER_JOBS", ',').contains(&job);
    if !env.is("X86SIM_EAGER", "1") && !eager && p.get("MachServices").is_some_and(truthy) {
        p.remove("RunAtLoad");
        let ka = p.get("KeepAlive");
        if ka == Some(&Value::Boolean(true)) || ka.and_then(Value::as_dictionary).is_some_and(|d| d.contains_key("SuccessfulExit")) {
            p.remove("KeepAlive");
        }
        let ci_fast_profile = is_ci_fast_profile(env);
        let should_quiet = QUIET_LAUNCH_EVENTS.contains(&job)
            || (ci_fast_profile && !LAUNCH_EVENTS_ALLOWLIST.contains(&job));
        if !env.is("X86SIM_LAUNCH_EVENTS", "1") && should_quiet {
            p.remove("LaunchEvents");
            // kbd is a synchronous foreground typing responder (matches jetsam.rs): strip periodic
            // LaunchEvents, but never starve it at Nice=19 / LowPriorityBackgroundIO.
            if job != "com.apple.TextInput.kbd" {
                p.insert("Nice".into(), Value::from(19i64));
                p.insert("LowPriorityBackgroundIO".into(), true.into());
            }
        }
    }
    // X86SIM_DELAY_SB=1: SpringBoard not at load (the caller kickstarts it after backboardd)
    if job == "com.apple.SpringBoard" && env.is("X86SIM_DELAY_SB", "1") {
        p.remove("RunAtLoad");
    }
    // Fast respawn for app lifecycle daemons: if installcoordinationd or installd exits or is reclaimed
    // during active CI cycles, let launchd_sim respawn it within 1 s instead of Apple's 10 s default (issue #91).
    if matches!(job, "com.apple.installcoordinationd" | "com.apple.mobile.installd") {
        p.insert("ThrottleInterval".into(), Value::from(1i64));
    }
}

fn configure_bridge_plist(p: &mut Dictionary, program: String, frameworks: String, log: String) {
    if let Some(a) = p.get_mut("ProgramArguments").and_then(Value::as_array_mut).and_then(|a| a.first_mut()) {
        *a = program.into();
    }
    if let Some(e) = env_vars(p) {
        e.insert("DYLD_FRAMEWORK_PATH".into(), frameworks.into());
    }
    // Fast respawn after restart_bridge() recovery (issues #89, #91) instead of launchd_sim's 10 s default.
    p.insert("ThrottleInterval".into(), Value::from(1i64));
    p.insert("StandardOutPath".into(), log.clone().into());
    p.insert("StandardErrorPath".into(), log.into());
}

/// A job's EnvironmentVariables, made when it has none
fn env_vars(p: &mut Dictionary) -> Option<&mut Dictionary> {
    if !p.contains_key("EnvironmentVariables") {
        p.insert("EnvironmentVariables".into(), Dictionary::new().into());
    }
    p.get_mut("EnvironmentVariables")?.as_dictionary_mut()
}

/// A runtime job's plist as this device runs it
fn runtime_job(c: &Ctx, flags: &mut Flags, job: &str, angels: &Path, udid: &str, ring: &str, stubd: &SimStubdPlan) -> Result<()> {
    if is_disabled_mobileasset(job, c.env) {
        return Ok(());
    }
    let rt = &c.runtime;
    // the system's jobs, the developer ones (testmanagerd), the paired-watch ones (enabled as CoreSimulator does), angels
    let found = ["System/Library/LaunchDaemons", "Developer/Library/LaunchDaemons", "System/Library/NanoLaunchDaemons", "System/Library/NanoLaunchDaemonsAltAccount"]
        .into_iter()
        .map(|d| rt.join(d).join(format!("{job}.plist")))
        .find(|p| p.exists());
    let (src, dst) = match found {
        Some(p) => (p, c.dev.join("LaunchDaemons")),
        None => (rt.join(format!("System/Library/LaunchAngels/{job}.plist")), angels.to_path_buf()),
    };
    if !src.exists() {
        anyhow::bail!("job {job}: the runtime has no plist for it ({})", rt.display());
    }
    let mut v = Value::from_file(&src).with_context(|| format!("job {job}: {}", src.display()))?;
    if !c.env.list("X86SIM_FF_SKIP", ',').contains(&job) {
        v = flags.resolve(v);
    }
    let p = v.as_dictionary_mut().with_context(|| format!("{}: not a dictionary", src.display()))?;
    if src.to_string_lossy().contains("/NanoLaunchDaemons") {
        p.remove("Disabled");
    }
    // launchd_sim's system domain never leaves bootstrap mode here: system-only jobs go into the user domain
    if p.get("LimitLoadToSessionType").and_then(Value::as_string) == Some("System") {
        p.remove("LimitLoadToSessionType");
    }
    trim_runtime_plist(job, p, c.env);
    strip_stubbed_mach_services(job, p, stubd);
    let mut envs: Vec<(String, String)> = vec![];
    if c.env.is("X86SIM_JOBLOG", "1") {
        p.insert("StandardOutPath".into(), c.log(job).into());
        p.insert("StandardErrorPath".into(), c.log(job).into());
        // os_log DT mode unless X86SIM_NODT lists the job or "all" ("-label": kept); X86SIM_OS_LOG=off: os_log off
        let nodt = c.env.list("X86SIM_NODT", ',');
        if nodt.contains(&format!("-{job}").as_str()) || (!nodt.contains(&job) && !nodt.contains(&"all")) {
            envs.push(("OS_ACTIVITY_DT_MODE".into(), "1".into()));
        } else if !matches!(c.env.get("X86SIM_OS_LOG"), Some("on" | "1" | "all")) {
            envs.push(("OS_ACTIVITY_MODE".into(), "disable".into()));
        }
    }
    // X86SIM_ASSISTANTD=dictation: the old slim assistantd (experiments; it turns features off)
    if job == "com.apple.assistantd" && c.env.is("X86SIM_ASSISTANTD", "dictation") {
        p.remove("LaunchEvents");
        let keep: Vec<&str> = c.env.get("X86SIM_ASSISTANTD_MACH").unwrap_or("com.apple.assistant.dictation").split(',').collect();
        let mach: Dictionary =
            p.get("MachServices").and_then(Value::as_dictionary).into_iter().flat_map(|d| d.keys()).filter(|k| keep.contains(&k.as_str())).map(|k| (k.clone(), Value::Boolean(true))).collect();
        p.insert("MachServices".into(), mach.into());
    }
    for (_, acts) in STALE_ACTIVITIES.iter().filter(|(l, _)| *l == job) {
        if let Some(a) = p.get_mut("LaunchEvents").and_then(Value::as_dictionary_mut).and_then(|d| d.get_mut("com.apple.xpc.activity")).and_then(Value::as_dictionary_mut) {
            acts.iter().for_each(|x| drop(a.remove(x)));
        }
    }
    // webinspectord: no Sockets (Darling truncates launchd_sim's long socket paths); libsimshim binds X86SIM_RWI_SOCKET
    if job == "com.apple.webinspectord" {
        p.remove("Sockets");
        envs.push(("X86SIM_RWI_SOCKET".into(), dv(rwi_socket(ring, udid))));
    }
    // X86SIM_JOBENV="label:K=V;label:K=V": extra environment for runtime jobs (experiments)
    for kv in c.env.list("X86SIM_JOBENV", ';') {
        if let Some((k, v)) = kv.split_once(':').filter(|(l, _)| *l == job).and_then(|(_, e)| e.split_once('=')) {
            envs.push((k.into(), v.into()));
        }
    }
    if !envs.is_empty() {
        if let Some(e) = env_vars(p) {
            e.extend(envs.into_iter().map(|(k, v)| (k, v.into())));
        }
    }
    write_xml(&dst.join(format!("{job}.plist")), v)
}

/// The device's own folder of angels inside its runtime's LaunchAngels: `.x86sim-<device folder>`
pub fn angels_dir(runtime: &Path, dev: &Path) -> PathBuf {
    realpath(&runtime.join("System/Library/LaunchAngels")).join(format!("{ANGELS_PREFIX}{}", realpath(dev).file_name().unwrap_or_default().to_string_lossy()))
}

/// [`angels_dir`]'s name before the device folder
pub const ANGELS_PREFIX: &str = ".x86sim-";

fn ours_keep_alive(label: &str, env: &Env) -> (bool, u32) {
    // com.x86sim.openurl is the device's host-control daemon (ui, launch, terminate, install, spawn): always keep it
    // alive with a 1s respawn throttle so a transient crash/exit never strands callers on a dead queue (issue #89).
    if label == "com.x86sim.openurl" {
        return (true, 1);
    }
    // X86SIM_KEEPALIVE=1: respawn every 10 s (to attach debuggers)
    (env.is("X86SIM_KEEPALIVE", "1"), 10)
}

/// Makes or refreshes `dev` with these jobs; returns its UDID. `dev` must be a device already (crate::sim::is_device:
/// device create, clone, the pool and saved restore make the folder): a boot of a missing one made a skeleton device.
pub fn make(dev: &Path, jobs: &[String], env: &Env) -> Result<String> {
    if !crate::sim::is_device(dev) {
        return Err(crate::sim::no_device(dev));
    }
    let root = crate::aot::repo_root();
    // resolved, as the boot resolves A64_DEVICE: the UDID comes from this path
    let dev = realpath(dev);
    let (runtime, state) = env.config()?;
    runtime_root_shape(&runtime);
    let platform = Platform::of_runtime(&runtime);
    let udid = udid(&dev);
    let data = dev.join("data");
    // Wave P (E8): when single-userns canonical bind-mount is active (`X86SIM_CANONICAL_DATA_DIR`),
    // every cloned simulator sees the exact same internal path (`/Volumes/SystemRoot/<canon_dir>`),
    // eliminating `repath.rs` and `lsd` `.csstore` rebuilds across clones.
    let canonical_active = env.val("X86SIM_CANONICAL_DATA_DIR").is_some_and(|p| p.starts_with('/'));
    let guest_home = env
        .val("X86SIM_CANONICAL_DATA_DIR")
        .filter(|p| p.starts_with('/'))
        .map(dv)
        .unwrap_or_else(|| dv(&data));
    let climb = "/..".repeat(dv(realpath(&runtime)).trim_matches('/').split('/').count());
    let c = Ctx { env, root: root.clone(), dev: dev.clone(), data: data.clone(), guest_home: guest_home.clone(), runtime: runtime.clone(), platform, climb };
    prepare_data(&c)?;

    let daemons = dev.join("LaunchDaemons");
    let _ = std::fs::remove_dir_all(&daemons);
    std::fs::create_dir_all(&daemons)?;
    // angels (UI services such as PosterBoard) in the device's own dir of the runtime's real LaunchAngels: launchd_sim
    // makes a job an angel only under <SimulatorRuntimeRoot>/System/Library/LaunchAngels/ (else Siri's scene asserted)
    let _ = std::fs::remove_dir_all(dev.join("LaunchAngels"));
    let angels = angels_dir(&runtime, &dev);
    let _ = std::fs::remove_dir_all(&angels);
    std::fs::create_dir_all(&angels)?;
    let ring = frame_ring(env, &dev);
    let stubd_bin = c.host_path("host/simstubd/simstubd");
    let stubd = SimStubdPlan::build_with_binary(env, &dev, stubd_bin.is_some());
    let mut flags = Flags { runtime: &runtime, data: &data, domains: HashMap::new() };
    for job in jobs {
        match Job::parse(job) {
            Job::Runtime(label) => runtime_job(&c, &mut flags, label, &angels, &udid, &ring, &stubd)?,
            Job::Ours { label, program, args, mach, env: envs, load } => {
                let (keep, throttle) = ours_keep_alive(label, env);
                LaunchJob {
                    run_at_load: Some(load || mach.is_empty()),
                    keep_alive: Some(keep),
                    throttle_interval: Some(throttle),
                    mach_services: services(mach),
                    environment_variables: envs.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
                    ..c.job(label, std::iter::once(c.program(&std::path::absolute(program)?)).chain(args.iter().map(|a| a.to_string())).collect())
                }
                .write(&daemons)?
            }
        }
    }

    // Wave P (E8): write simstubd service manifest and register com.x86sim.simstubd for parked
    // MachServices stripped above (never claiming storekitd or active simhw services, and only
    // active when the compiled platform `simstubd` binary is present; BLOCKER-2).
    let stubd_manifest = data.join("var/run/simstubd-services.json");
    if let Some(bin) = stubd_bin.filter(|_| stubd.enabled && !stubd.all_services().is_empty()) {
        let json = serde_json::to_vec_pretty(&stubd)?;
        crate::devlife::atomic_write(&stubd_manifest, &json)?;
        let xpc_csv = stubd.xpc_services.iter().cloned().collect::<Vec<_>>().join(",");
        let mig_csv = stubd.mig_services.iter().cloned().collect::<Vec<_>>().join(",");
        let mut senv = strings([
            ("OS_ACTIVITY_MODE", "disable"),
            ("X86SIM_SIMSTUBD_CONFIG", &format!("{}/var/run/simstubd-services.json", c.guest_home)),
        ]);
        if env_truthy(env, "X86SIM_SIMHW") || dev.join("simhw.json").is_file() {
            senv.insert("X86SIM_SIMHW".into(), "1".into());
        }
        if !xpc_csv.is_empty() {
            senv.insert("X86SIM_SIMSTUBD_XPC_SERVICES".into(), xpc_csv);
        }
        if !mig_csv.is_empty() {
            senv.insert("X86SIM_SIMSTUBD_MIG_SERVICES".into(), mig_csv);
        }
        LaunchJob {
            mach_services: services(stubd.all_services()),
            environment_variables: senv,
            keep_alive: Some(false),
            throttle_interval: Some(2),
            ..c.job("com.x86sim.simstubd", vec![c.program(&bin)])
        }
        .write(&daemons)?;
    } else {
        let _ = std::fs::remove_file(&stubd_manifest);
    }

    // Apple's CoreSimulatorBridge (the user's Xcode.xip) as the device's job, as CoreSimulator adds it: simctl's launch,
    // install, openurl talk to its host_support. X86SIM_BRIDGE=0 leaves it out.
    let pdir = crate::applesim::platform_dir(platform.key());
    let bridge = pdir.join("Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist");
    if !env.is("X86SIM_BRIDGE", "0") && bridge.is_file() {
        let mut v = Value::from_file(&bridge)?;
        if let Some(p) = v.as_dictionary_mut() {
            configure_bridge_plist(
                p,
                c.program(&pdir.join("usr/libexec/CoreSimulatorBridge")),
                dv(pdir.join("Library/PrivateFrameworks")),
                c.log("com.apple.CoreSimulator.bridge"),
            );
        }
        write_xml(&daemons.join("com.apple.CoreSimulator.bridge.plist"), v)?;
    }

    // the device type's capabilities (cli/lib/devicetype-<model>.json) as a plist for MobileGestalt
    let dt = device_type(&root, &dev)?;
    let caps_path = dev.join("capabilities.plist");
    let mut caps: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("cli/lib").join(&dt.json))?)?;
    let disp = fit_display(&mut caps, &dt);
    // no always-on display: SimFramebuffer shows every frame as drawn, so the flipbook showed clocks minutes ahead
    if !env.is("X86SIM_ALWAYS_ON", "1") {
        if let Some(v) = caps.pointer_mut("/capabilities/always-on-time") {
            *v = false.into();
        }
    }
    write_xml(&caps_path, plist::to_value(&caps)?)?;

    // the host's configd for configd_sim's SimulatorSupport plugin: a second configd_sim without plugins under its name
    let mut hostcfg = c.job("com.x86sim.host-configd", vec!["/usr/libexec/configd_sim".into(), "-b".into()]);
    hostcfg.mach_services = services(["com.apple.SystemConfiguration.configd"]);
    hostcfg.environment_variables = strings([("SCD_SERVER", "com.apple.SystemConfiguration.configd")]);
    if env.is("X86SIM_JOBLOG", "1") {
        hostcfg.environment_variables.insert("OS_ACTIVITY_DT_MODE".into(), "1".into());
    } else {
        (hostcfg.standard_out_path, hostcfg.standard_error_path) = (None, None);
    }
    hostcfg.write(&daemons)?;

    // the host's network configuration (host_network) into that store, mirrored by SimulatorSupport (X86SIM_NETCONFIG=0: off)
    if let Some(netconfig) = c.host_path("host/netconfig/netconfig").filter(|_| !env.is("X86SIM_NETCONFIG", "0")) {
        let hostnet = data.join("var/run/x86sim-hostnet.plist");
        let _ = write_xml(&hostnet, host_network(env));
        LaunchJob {
            environment_variables: strings([("X86SIM_HOST_STORE", "1"), ("OS_ACTIVITY_MODE", "disable")]),
            run_at_load: Some(true),
            ..c.job("com.x86sim.netconfig", vec![c.program(&netconfig), format!("{}/var/run/x86sim-hostnet.plist", c.guest_home)])
        }
        .write(&daemons)?;
    }

    // the Metal stand-in (host/metalhostd, serving on mtlvk). X86SIM_METAL=1: for the test client mtlprobe;
    // name,name: those processes (plus iconservicesagent, whose CoreUI needs a device); all: every process
    let metal = env.get("X86SIM_METAL").unwrap_or("");
    let metal_all = metal.split(',').any(|m| m == "all");
    if let Some(mhd) = c.host_path("host/metalhostd/metalhostd").filter(|_| !metal.is_empty() && metal != "0") {
        let mut procs: Vec<&str> = if metal == "1" { vec!["mtlprobe"] } else { metal.split(',').filter(|p| !p.is_empty() && *p != "all").collect() };
        if metal != "1" && !metal_all && !procs.contains(&"iconservicesagent") {
            procs.push("iconservicesagent");
        }
        let mut names: Vec<String> = procs.iter().map(|p| format!("com.apple.metal.simulator.{p}")).collect();
        if metal_all {
            names.push("com.apple.metal.simulator".into());
        }
        let mtlvk = env.val("X86SIM_MTLVK_SOCKET").map(String::from).unwrap_or_else(|| state.join("mtlvk.sock").display().to_string());
        let mut menv = strings([("X86SIM_METAL_NAMES", &names.join(",")), ("OS_ACTIVITY_MODE", "disable"), ("X86SIM_MTLVK_SOCKET", &mtlvk)]);
        menv.extend(["X86SIM_VKMTL_LOG", "X86SIM_VKMTL_DUMP", "X86SIM_METAL_PROFILE", "X86SIM_VKMTL_HOL_TIMEOUT_MS"].into_iter().filter_map(|k| Some((k.to_string(), env.val(k)?.to_string()))));
        // RunAtLoad: started on demand under the JIT, CoreAnimation could time out waiting for it
        LaunchJob { mach_services: services(&names), environment_variables: menv, run_at_load: Some(true), keep_alive: Some(true), ..c.job("com.x86sim.metalhostd", vec![c.program(&mhd)]) }
            .write(&daemons)?;
    }

    // cross-process IOSurfaces (host/iosurfaced serves com.apple.IOSurface.Remote); X86SIM_IOSURFACE=0: per process
    let iosurfaced = c.host_path("host/iosurfaced/iosurfaced").filter(|_| !matches!(env.get("X86SIM_IOSURFACE").unwrap_or("1"), "" | "0"));
    if let Some(isd) = &iosurfaced {
        let mut ienv = strings([("OS_ACTIVITY_MODE", "disable")]);
        if !metal.is_empty() && metal != "0" {
            let socket = env.val("X86SIM_MTLVK_SOCKET").map(String::from).unwrap_or_else(|| state.join("mtlvk.sock").display().to_string());
            ienv.insert("X86SIM_MTLVK_SOCKET".into(), socket);
        }
        if env.val("X86SIM_IOSURFACE_LOG").is_some() {
            ienv.insert("X86SIM_IOSURFACE_LOG".into(), "1".into());
        }
        if let Some(v) = env.val("X86SIM_IOSURFACE_LOCK_TIMEOUT_MS") {
            ienv.insert("X86SIM_IOSURFACE_LOCK_TIMEOUT_MS".into(), v.to_string());
        }
        LaunchJob { mach_services: services(["com.apple.IOSurface.Remote"]), environment_variables: ienv, keep_alive: Some(true), ..c.job("com.x86sim.iosurfaced", vec![c.program(isd)]) }
            .write(&daemons)?;
    }

    // X86SIM_BOOTSTRAP_SYSTEM=1: experimental job asking launchd_sim to bootstrap the system domain
    if env.is("X86SIM_BOOTSTRAP_SYSTEM", "1") {
        let args = ["/bin/launchctl", "bootstrap", "system"].map(String::from).into_iter().chain([dv(&daemons)]).collect();
        LaunchJob { run_at_load: Some(true), ..c.job("com.x86sim.bootstrap-system", args) }.write(&daemons)?;
    }

    // CoreSimulator's audio settings and devices (SIMULATOR_AUDIO_SETTINGS_PATH / _DEVICES_PLIST_PATH, values as
    // Apple's 27.2 simulator writes them): the ringer and volume the device had, the UIDs CoreSimulator gives
    let uids = dict([("sim_input_device_uid", "__sim__hostUseSystemDefaultDeviceUID".into()), ("sim_output_device_uid", "BuiltInSpeakerDevice".into())]);
    let audio_devices = data.join("var/run/com.apple.coresimulator.audio.plist");
    let mut ad = uids.clone();
    ad.extend(dict([("useHostDefaultInputDevice", true.into()), ("useHostDefaultOutputDevice", true.into())]));
    write_xml(&audio_devices, ad)?;
    let audio_settings = data.join("var/run/simulatoraudio/audiosettings.plist");
    let mut settings = dict([("sim_ringer_state", 1.into()), ("sim_volume", 60.into())]);
    settings.extend(read_dict(&audio_settings).unwrap_or_default());
    settings.extend(uids);
    std::fs::create_dir_all(audio_settings.parent().unwrap_or(&data))?;
    write_xml(&audio_settings, settings)?;

    let host = |rel: &str| c.host_path(rel).map(dv);
    let rt = dv(realpath(&runtime));
    let home = guest_home;
    let audio_socket = env.val("X86SIM_AUDIO_SOCKET").map(String::from).unwrap_or_else(|| state.join("simaudio.sock").display().to_string());
    // libsimshim (stand-ins for host services), libsimaudio (the audio devices), X86SIM_INSERT (diagnostics)
    let insert: Vec<String> = [host("host/simshim/compat/libsimshim.dylib"), host("host/simaudio/libsimaudio.dylib")]
        .into_iter()
        .flatten()
        .chain(env.list("X86SIM_INSERT", ':').into_iter().filter(|p| !p.is_empty()).map(|p| dv(std::path::absolute(p).unwrap_or_else(|_| p.into()))))
        .collect();
    let mut child = Env::default()
        .set("SIMULATOR_AUDIO_SETTINGS_PATH", format!("{home}/var/run/simulatoraudio/audiosettings.plist"))
        .set("SIMULATOR_AUDIO_DEVICES_PLIST_PATH", format!("{home}/var/run/com.apple.coresimulator.audio.plist"))
        .set("DYLD_INSERT_LIBRARIES", insert.join(":"));
    // simax (accessibility), simnet (network capture/HAR/chaos), and simhw (virtual hardware), dlopened by libsimshim
    for (k, lib) in [
        ("X86SIM_AX_DYLIB", "host/simax/libsimax.dylib"),
        ("X86SIM_NET_DYLIB", "host/simnet/libsimnet.dylib"),
        ("X86SIM_SIMHW_DYLIB", "host/simhw/libsimhw.dylib"),
    ] {
        if let Some(p) = host(lib) {
            child.put(k, p);
        }
    }
    let fw = format!("{rt}/System/Library/Frameworks");
    for (k, v) in [
        ("X86SIM_NET_DIR", &format!("{home}/x86sim-net")),
        ("X86SIM_SIMHW_DIR", &format!("{home}/tmp/x86sim-simhw")),
        ("CFFIXED_USER_HOME", &home),
        ("HOME", &home),
        ("TMPDIR", &format!("{home}/tmp/")),
        ("DYLD_FALLBACK_FRAMEWORK_PATH", &fw),
        ("DYLD_FALLBACK_LIBRARY_PATH", &format!("{rt}/usr/lib")),
    ] {
        child.put(k, v.clone());
    }
    let mut sim = child.clone();
    // When canonical bind-mount is active, point indigohid explicitly at host `<dev>/data/simhid.sock`
    // so host HID/health/instance readers and guest indigohid share the exact same socket path (BLOCKER-1).
    if canonical_active {
        sim.put("SIMHID_SOCKET", dv(data.join("simhid.sock")));
    }
    for (k, v) in [("DYLD_ROOT_PATH", &rt), ("IPHONE_SIMULATOR_ROOT", &rt), ("SIMULATOR_ROOT", &rt), ("IPHONE_SHARED_RESOURCES_DIRECTORY", &home), ("SIMULATOR_SHARED_RESOURCES_DIRECTORY", &home)] {
        sim.put(k, v.clone());
    }
    sim.put("PATH", ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(|p| format!("{rt}{p}")).join(":"));
    sim.put("SIMULATOR_ARCHS", "arm64".into());
    // libarm64jit's log per process, inside the container; the device's translator settings (`x86sim translator`)
    sim.put("X86SIM_A64_LOG", "/private/var/tmp/x86sim-a64".into());
    sim.put("X86SIM_A64_DEVICE_CONF", dev.join("translator.conf").display().to_string());
    // two glibc malloc arenas for libarm64jit's process (one per thread kept tens of MB of freed JIT metadata)
    sim.put("GLIBC_TUNABLES", ["glibc.malloc.arena_max=2:glibc.malloc.trim_threshold=1048576"].into_iter().chain(env.val("A64_GLIBC_TUNABLES_EXTRA")).collect::<Vec<_>>().join(":"));
    sim.put("SIMFB_RING", ring.clone());
    // libarm64jit's debug stub and profiler requests: the host's run dir, where the tools look
    sim.put("X86SIM_A64_DEBUG_DIR", env.val("X86SIM_A64_DEBUG_DIR").map(String::from).unwrap_or_else(|| crate::rundir::run_dir().display().to_string()));
    // launchd jobs only see Bootstrap.Child: the JIT's flags and its scratch dir go through it
    for (k, v) in &env.0 {
        if (k.starts_with("X86SIM_A64_") && k != "X86SIM_A64_EXE" && k != "X86SIM_A64_LOG")
            || [
                "SIMFB_HZ",
                "SIMFB_FILE_WRITE",
                "SIMFB_MAX_INFLIGHT",
                "SIMFB_BEGIN_WAIT_MS",
                "SIMFB_RING_IDLE_MS",
                "SIMFB_WATCHDOG_MS",
                "SIMFB_DEFER_MAX_MS",
                "DARLING_RPC_SPIN",
                "X86SIM_SCRATCH",
                "X86SIM_OSLOG",
                "X86SIM_OSLOG_DIR",
            ]
            .contains(&k.as_str())
        {
            sim.put(k, v.clone());
        }
    }
    let boot_time = std::fs::metadata(&data)?.modified()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (version, build) = system_version(&runtime, "ProductVersion").zip(system_version(&runtime, "ProductBuildVersion")).unwrap_or_else(|| ("27.0".into(), "24A434".into()));
    let name = std::fs::read_to_string(dev.join("name")).map(|n| n.trim().to_string()).ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "x86sim".into());
    for (k, v) in [
        ("SIMULATOR_UDID", udid.clone()),
        ("SIMULATOR_DEVICE_NAME", name),
        ("SIMULATOR_RUNTIME_VERSION", version.clone()),
        ("SIMULATOR_RUNTIME_BUILD_VERSION", build.clone()),
        ("SIMULATOR_MODEL_IDENTIFIER", dt.model.clone()),
        ("SIMULATOR_PRODUCT_CLASS", dt.class.clone()),
        ("SIMULATOR_MAINSCREEN_WIDTH", dt.w.clone()),
        ("SIMULATOR_MAINSCREEN_HEIGHT", dt.h.clone()),
        ("SIMULATOR_MAINSCREEN_SCALE", dt.scale.clone()),
        ("SIMULATOR_MAINSCREEN_PITCH", dt.pitch.clone()),
        ("SIMULATOR_LEGACY_ASSET_SUFFIX", dt.suffix.clone()),
        ("SIMULATOR_CAPABILITIES", dv(&caps_path)),
        ("SIMULATOR_HOST_HOME", home.clone()),
        ("SIMULATOR_LOG_ROOT", format!("{home}/Library/Logs")),
        // libdispatch's memory-pressure source watches this file (without it: registered on fd -1, a crash)
        ("SIMULATOR_MEMORY_WARNINGS", format!("{home}/var/run/memory_warning_simulation")),
        ("SIMULATOR_BOOT_TIME", boot_time.to_string()),
        ("SIMULATOR_VERSION_INFO", format!("x86Sim - Device: x86sim ({udid}) - Runtime: {} {version} ({build})", platform.version_name())),
        // no XPC_SERVICE_NAME: launchd_sim gives each job its own label only when its environment has none
        ("XPC_SIMULATOR_LAUNCHD_NAME", format!("com.apple.CoreSimulator.SimDevice.{udid}")),
        ("LS_ENABLE_BUNDLE_LOCALIZATION_CACHING", "1".into()),
    ] {
        sim.put(k, v);
    }
    if iosurfaced.is_none() {
        sim.put("IOSURFACE_REMOTE_EMULATED", "1".into());
    }
    // metalhostd runs in the simulator: simshim skips sim2host framing for com.apple.metal.simulator*
    if !metal.is_empty() && metal != "0" {
        sim.put("X86SIM_METAL_IN_SIM", "1".into());
    }
    // Wave 23B Rank 1 (opt-in): direct in-process libvkmtl.dylib bypassing metalhostd + MTLSimDriver + Mach IPC.
    if let Some(direct) = env.val("X86SIM_DIRECT_VKMTL").filter(|v| !v.is_empty() && *v != "0") {
        if let Some(dylib) = host("host/metalhostd/libvkmtl.dylib") {
            let socket = env.val("X86SIM_MTLVK_SOCKET").map(String::from).unwrap_or_else(|| state.join("mtlvk.sock").display().to_string());
            sim.put("X86SIM_DIRECT_VKMTL", direct.to_string());
            sim.put("X86SIM_VKMTL_DYLIB", dylib);
            sim.put("X86SIM_MTLVK_SOCKET", socket);
            for k in [
                "X86SIM_VKMTL_LOG",
                "X86SIM_METAL_PROFILE",
                "X86SIM_VKMTL_HOL_TIMEOUT_MS",
                "X86SIM_VKMTL_PRESENT_ON_COMPLETE",
                "X86SIM_VKMTL_PROBE_CAPS",
                "X86SIM_VKMTL_SIM_CAPS",
            ] {
                if let Some(v) = env.val(k) {
                    sim.put(k, v.to_string());
                }
            }
        }
    }
    for k in ["X86SIM_SIMSHIM_XPC_LOG", "X86SIM_SHIMLOG"] {
        if env.val(k).is_some() {
            sim.put(k, "1".into());
        }
    }
    // X86SIM_AUDIO_SOCKET=none: the devices stay, silent (AVPlayer refused every item with audio without an output device)
    if audio_socket != "none" {
        sim.put("X86SIM_AUDIO_SOCKET", dv(&audio_socket));
    }
    if env.val("X86SIM_AUDIO_LOG").is_some() {
        sim.put("X86SIM_AUDIO_LOG", "1".into());
    }
    if let Some(fb) = host("host/simfb/SimFramebuffer.framework/SimFramebuffer") {
        sim.put("SIMULATOR_FRAMEBUFFER_FRAMEWORK", fb);
    }
    // Apple's SimulatorHID (the user's Xcode.xip) for backboardd; a device with two integrated displays (iPhone Duo)
    // gets host/indigohid's hinge bundle, which runs Apple's and adds the hinge. X86SIM_HID=0 leaves it out.
    if let Some(hid) = crate::applesim::simulator_hid(platform.key()).filter(|_| !env.is("X86SIM_HID", "0")) {
        match host("host/indigohid/X86SimHinge.framework").filter(|_| disp > 1) {
            Some(hinge) => {
                sim.put("SIMULATOR_HID_SYSTEM_MANAGER", hinge);
                sim.put("X86SIM_APPLE_SIMHID", dv(&hid));
            }
            None => sim.put("SIMULATOR_HID_SYSTEM_MANAGER", dv(&hid)),
        }
    }

    // HOME, CFFIXED_USER_HOME and TMPDIR only as defaults, as CoreSimulator: an app's own (its container) wins
    let child_env = sim.clone().unset("HOME").unset("CFFIXED_USER_HOME").unset("TMPDIR");
    let mut bootstrap = dict([
        ("AbortOnUnknownIPC", true.into()),
        ("CrashOnSIGTERMTimeout", false.into()),
        ("ExtensionWatchdog", 0.into()),
        ("LogServiceLifecycle", true.into()),
        ("LogToFlatFile", true.into()),
        ("RequireDomainBinding", true.into()),
        ("SIGTERMTimeout", 3.into()),
        ("UseGuardMalloc", false.into()),
        (
            "Bootstrap",
            dict([
                ("BinaryOrderPreference", "arm64".into()),
                ("CheckedAllocationsPosixSpawnFlagsGlobal", false.into()),
                ("Child", child_env.dict().into()),
                ("ChildDefaults", child.dict().into()),
                ("Self", sim.dict().into()),
                ("Paths", Value::Array(vec![dv(&daemons).into(), dv(&angels).into()])),
                // the canonical runtime path, as a Mac's mounted runtime: dyld_sim strips only its realpath
                ("SimulatorRuntimeRoot", rt.clone().into()),
            ])
            .into(),
        ),
    ]);
    // X86SIM_LAUNCHD_LOGIPC=1: launchd_sim logs its IPC and every bootstrap error
    if env.is("X86SIM_LAUNCHD_LOGIPC", "1") {
        bootstrap.extend(dict([("LogIPC", true.into()), ("LogAllBootstrapErrors", true.into())]));
    }
    write_xml(&data.join("var/run/launchd_bootstrap.plist"), bootstrap)?;
    std::fs::write(dev.join("sim.env"), sim.0.iter().map(|(k, v)| format!("{k}={v}\n")).collect::<String>())?;
    // the last boot's leftovers: its orientation (the device boots upright), Web Inspector and simax sockets
    let _ = std::fs::remove_file(data.join("orientation"));
    let rwi = rwi_socket(&ring, &udid);
    let _ = std::fs::remove_file(&rwi);
    let ax = format!("x86sim-ax-{udid}-");
    for e in rwi.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&ax) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(udid)
}

/// Fits the capabilities' main display to the device type's screen (a type sharing a model's capabilities but not its
/// screen, as "Apple TV 4K (at 1080p)"); returns the number of integrated displays
fn fit_display(caps: &mut serde_json::Value, dt: &DevType) -> usize {
    use serde_json::Value as J;
    let num = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    // a whole number as an integer, as the model files write them
    let n = |v: f64| if v.fract() == 0.0 { J::from(v as i64) } else { J::from(v) };
    let (w, h, scale) = (num(&dt.w), num(&dt.h), num(&dt.scale));
    let Some(c) = caps.get_mut("capabilities") else { return 0 };
    let integrated = c.get("displays").and_then(J::as_array).map(|d| d.iter().filter(|x| x["displayType"] == "integrated").count()).unwrap_or(0);
    let Some(d0) = c.get_mut("displays").and_then(|d| d.get_mut(0)) else { return integrated };
    let width = &d0["width"];
    if width.as_f64() == Some(w) && !width.to_string().contains('.') {
        return integrated;
    }
    // the same panel at fewer pixels: tvOS's dpi goes down with them, as in Apple's "at 1080p" profiles
    let ratio = w / width.as_f64().filter(|x| *x != 0.0).unwrap_or(w);
    if dt.platform == "tvos" {
        for k in ["hdpi", "vdpi"] {
            if let Some(v) = d0.get(k).and_then(J::as_f64) {
                d0[k] = n(v * ratio);
            }
        }
    }
    d0["width"] = J::from(w as i64);
    d0["height"] = J::from(h as i64);
    // Vision Pro "at 1080p" also halves the scale
    let new_scale = d0.get("scale").and_then(J::as_f64).filter(|s| *s != scale).map(|_| n(scale));
    if let Some(s) = &new_scale {
        d0["scale"] = s.clone();
    }
    if let Some(sd) = c.get_mut("ScreenDimensionsCapability").and_then(J::as_object_mut) {
        sd.insert("main-screen-width".into(), dt.w.clone().into());
        sd.insert("main-screen-height".into(), dt.h.clone().into());
        if let Some(s) = new_scale {
            sd.insert("main-screen-scale".into(), s);
            sd.insert("main-screen-pitch".into(), J::from(num(&dt.pitch)));
        }
    }
    integrated
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETH_SERVICE: &str = "1D6BA04B-8405-58B7-8751-AC197ECB0A58";

    fn interface(index: u32, name: &str, flags: &[&str], ip: &str, prefix: u32) -> HostInterface {
        serde_json::from_value(serde_json::json!({
            "ifname": name, "ifindex": index, "flags": flags,
            "addr_info": [{"local": ip, "prefixlen": prefix, "scope": "global"}]
        }))
        .unwrap()
    }

    fn store_with(mut others: Vec<HostInterface>, preferred_primary: Option<&str>, primary_router: Option<&str>) -> serde_json::Value {
        others.push(interface(8, "eth0", &["UP"], "10.0.131.250", 24));
        let routes = [serde_json::json!({"dev": "eth0", "gateway": "10.0.131.1"})];
        serde_json::to_value(network_keys(&routes, others, "nameserver 10.0.131.1", "123".into(), preferred_primary, primary_router)).unwrap()
    }

    fn store(others: Vec<HostInterface>) -> serde_json::Value {
        store_with(others, None, None)
    }

    #[test]
    fn primary_service_keeps_its_identity_and_configuration() {
        use serde_json::json;
        let keys = store(vec![]);
        assert_eq!(keys["Setup:/Network/Global/IPv4"]["ServiceOrder"], json!([ETH_SERVICE]));
        let setup = format!("Setup:/Network/Service/{ETH_SERVICE}");
        assert_eq!(keys[&setup], json!({"UserDefinedName": "Ethernet"}));
        assert_eq!(
            keys[format!("{setup}/Interface")],
            json!({"DeviceName": "eth0", "Hardware": "Ethernet", "Type": "Ethernet", "UserDefinedName": "Ethernet"})
        );
        assert_eq!(keys[format!("{setup}/IPv4")], json!({"ConfigMethod": "DHCP"}));
        assert_eq!(keys[format!("{setup}/IPv6")], json!({"ConfigMethod": "Automatic"}));
        assert_eq!(keys[format!("{setup}/DNS")], json!({}));
        let state = format!("State:/Network/Service/{ETH_SERVICE}");
        assert_eq!(
            keys[format!("{state}/IPv4")],
            json!({"InterfaceName": "eth0", "Router": "10.0.131.1", "Addresses": ["10.0.131.250"], "SubnetMasks": ["255.255.255.0"]})
        );
        assert_eq!(keys[format!("{state}/DNS")], json!({"ServerAddresses": ["10.0.131.1"]}));
    }

    #[test]
    fn point_to_point_service_follows_primary() {
        use serde_json::json;
        let keys = store(vec![interface(7, "ui-wg", &["UP", "POINTOPOINT"], "10.204.0.1", 30)]);
        let wg = uuid5_url(b"x86sim-net-ui-wg");
        assert_eq!(keys["Setup:/Network/Global/IPv4"]["ServiceOrder"], json!([ETH_SERVICE, wg]));
        assert_eq!(keys["State:/Network/Global/IPv4"], json!({"PrimaryInterface": "eth0", "PrimaryService": ETH_SERVICE, "Router": "10.0.131.1"}));
        assert_eq!(keys["State:/Network/Interface/ui-wg/IPv4"], json!({"Addresses": ["10.204.0.1"], "SubnetMasks": ["255.255.255.252"]}));
        assert_eq!(keys["State:/Network/Interface/ui-wg/Link"]["Active"], true);
        assert_eq!(keys[format!("Setup:/Network/Service/{wg}/Interface")]["DeviceName"], "ui-wg");
        assert_eq!(keys[format!("Setup:/Network/Service/{wg}/IPv4")]["ConfigMethod"], "DHCP");
        assert_eq!(
            keys[format!("State:/Network/Service/{wg}/IPv4")],
            json!({"InterfaceName": "ui-wg", "Addresses": ["10.204.0.1"], "SubnetMasks": ["255.255.255.252"]})
        );
        assert_eq!(keys["Plugin:InterfaceNamer"]["ui-wg"], "123");
        assert_eq!(keys["Plugin:InterfaceNamer"]["*QUIET*"], "123");
    }

    #[test]
    fn secondary_broadcast_ethernet_gets_local_router_without_becoming_primary() {
        use serde_json::json;
        let keys = store(vec![interface(9, "ui-mc", &["UP", "BROADCAST", "MULTICAST"], "10.204.1.1", 30)]);
        let mc = uuid5_url(b"x86sim-net-ui-mc");
        assert_eq!(keys["Setup:/Network/Global/IPv4"]["ServiceOrder"], json!([ETH_SERVICE, mc]));
        assert_eq!(keys["State:/Network/Global/IPv4"], json!({"PrimaryInterface": "eth0", "PrimaryService": ETH_SERVICE, "Router": "10.0.131.1"}));
        assert_eq!(
            keys[format!("State:/Network/Service/{mc}/IPv4")],
            json!({"InterfaceName": "ui-mc", "Router": "10.204.1.1", "Addresses": ["10.204.1.1"], "SubnetMasks": ["255.255.255.252"]})
        );
    }

    #[test]
    fn primary_interface_override_promotes_overlay_with_dns_and_gateway() {
        use serde_json::json;
        let keys = store_with(
            vec![interface(9, "en9", &["UP", "BROADCAST", "MULTICAST"], "10.204.1.1", 30)],
            Some("en9"),
            Some("10.204.1.2"),
        );
        let en9 = uuid5_url(b"x86sim-net-en9");
        assert_eq!(keys["Setup:/Network/Global/IPv4"]["ServiceOrder"], json!([en9, ETH_SERVICE]));
        assert_eq!(keys["State:/Network/Global/IPv4"], json!({"PrimaryInterface": "en9", "PrimaryService": en9, "Router": "10.204.1.2"}));
        assert_eq!(
            keys[format!("State:/Network/Service/{en9}/IPv4")],
            json!({"InterfaceName": "en9", "Router": "10.204.1.2", "Addresses": ["10.204.1.1"], "SubnetMasks": ["255.255.255.252"]})
        );
        assert_eq!(keys[format!("State:/Network/Service/{en9}/DNS")], json!({"ServerAddresses": ["10.0.131.1"]}));
        assert_eq!(
            keys[format!("State:/Network/Service/{ETH_SERVICE}/IPv4")],
            json!({"InterfaceName": "eth0", "Router": "10.0.131.1", "Addresses": ["10.0.131.250"], "SubnetMasks": ["255.255.255.0"]})
        );
        let fallback = store_with(
            vec![interface(9, "en9", &["UP", "BROADCAST", "MULTICAST"], "10.204.1.1", 30)],
            Some("missing0"),
            Some("10.204.1.2"),
        );
        assert_eq!(fallback["State:/Network/Global/IPv4"]["PrimaryInterface"], "eth0");
    }

    #[test]
    fn secondary_store_omits_container_links_and_link_local_addresses() {
        let mut tunnel = interface(7, "tun0", &["UP"], "10.8.0.1", 24);
        let alias = interface(9, "eth1", &["UP"], "169.254.2.3", 16);
        let mut extras: Vec<_> = ["docker0", "br-demo", "veth123", "virbr0", "cni0", "flannel.1"]
            .iter().enumerate().map(|(n, name)| interface(10 + n as u32, name, &["UP"], "172.16.0.1", 24)).collect();
        tunnel.addr_info.extend(interface(7, "tun0", &["UP"], "169.254.4.5", 16).addr_info);
        extras.extend([alias, tunnel]);
        let keys = store(extras);
        let expected = store(vec![interface(7, "tun0", &["UP"], "10.8.0.1", 24)]);
        assert_eq!(keys["State:/Network/Interface/tun0/IPv4"], serde_json::json!({"Addresses":["10.8.0.1"], "SubnetMasks":["255.255.255.0"]}));
        assert_eq!(keys, expected);
    }

    #[test]
    fn loopback_and_down_interfaces_add_no_keys() {
        assert_eq!(
            store(vec![
                interface(1, "lo", &["UP", "LOOPBACK"], "127.0.0.1", 8),
                interface(4, "private-lo", &["UP", "LOOPBACK"], "10.0.7.1", 32),
                interface(3, "alias", &["UP"], "127.0.0.2", 32),
                interface(5, "eth1", &["BROADCAST"], "192.168.1.2", 24),
            ]),
            store(vec![])
        );
    }

    #[test]
    fn udid_is_uuid5_of_the_path() {
        // uuid.uuid5(uuid.NAMESPACE_URL, "/srv/projects/x86sim/var/device-a64")
        assert_eq!(udid(Path::new("/srv/projects/x86sim/var/device-a64")), "20E9856F-3080-5154-B2D2-C1472F9CBC99");
    }

    #[test]
    fn job_specs() {
        let Job::Ours { label, program, args, mach, env, load } = Job::parse("com.x86sim.a=host/a/a|-v|mach:x.y|env:K=1|env:K=2|load") else { panic!() };
        assert_eq!((label, program, args, mach, env, load), ("com.x86sim.a", "host/a/a", vec!["-v"], vec!["x.y"], BTreeMap::from([("K", "2")]), true));
        assert!(matches!(Job::parse("com.apple.lsd"), Job::Runtime("com.apple.lsd")));
    }

    #[test]
    fn feature_flag_values() {
        let dir = std::env::temp_dir().join(format!("mksim-ff-{}", std::process::id()));
        let dom = dir.join("System/Library/FeatureFlags/Domain");
        std::fs::create_dir_all(&dom).unwrap();
        write_xml(&dom.join("UIKit.plist"), dict([("on", dict([("DevelopmentPhase", "FeatureComplete".into())]).into()), ("off", dict([("Enabled", false.into())]).into())])).unwrap();
        let mut f = Flags { runtime: &dir, data: &dir.join("data"), domains: HashMap::new() };
        let cond = |k: &str, flag: &str, then: Value, els: Option<Value>| {
            let mut d = dict([(k, flag.into()), ("#Then", then)]);
            if let Some(e) = els {
                d.insert("#Else".into(), e);
            }
            Value::from(d)
        };
        let v = dict([
            ("a", cond("#IfFeatureFlagEnabled", "UIKit/on", "yes".into(), Some("no".into()))),
            ("b", cond("#IfFeatureFlagEnabled", "UIKit/off", "yes".into(), None)),
            ("c", cond("#IfFeatureFlagDisabled", "UIKit/off", 1.into(), None)),
            ("d", cond("#IfVariant", "HasInternalContent", 1.into(), Some(2.into()))),
            ("e", dict([("#IfVariant", "x".into()), ("#Then", dict([("t", 1.into())]).into()), ("keep", 3.into())]).into()),
        ]);
        let want = dict([("a", "yes".into()), ("c", 1.into()), ("d", 2.into()), ("e", dict([("keep", 3.into())]).into())]);
        assert_eq!(f.resolve(v.into()), Value::from(want));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locales() {
        let e = |v: &str| Env::default().set("LANG", v);
        assert_eq!(locale(&e("de_DE.UTF-8")), "de_DE");
        assert_eq!(locale(&e("C.UTF-8")), "en_US");
        assert_eq!(locale(&e("sr_RS@latin")), "sr_RS");
        assert_eq!(locale(&Env::default().set("LANG", "fr_FR").set("LC_ALL", "")), "fr_FR");
    }

    fn sample_daemon_plist(with_mach: bool) -> Dictionary {
        let mut p = dict([
            ("RunAtLoad", true.into()),
            ("KeepAlive", true.into()),
            ("LaunchEvents", dict([("com.apple.xpc.activity", dict([("com.apple.bg.sync", dict([("Repeating", true.into())]).into())]).into())]).into()),
        ]);
        if with_mach {
            p.insert("MachServices".into(), dict([("com.apple.service.xpc", true.into())]).into());
        }
        p
    }

    #[test]
    fn quiet_launch_events_stripped_while_preserving_mach_services() {
        let env = Env::default();
        for job in [
            "com.apple.TextInput.kbd",
            "com.apple.assistantd",
            "com.apple.corespeechd",
            "com.apple.passd",
            "com.apple.financed",
            "com.apple.biomed",
            "com.apple.assetsd",
            "com.apple.medialibraryd",
        ] {
            let mut p = sample_daemon_plist(true);
            trim_runtime_plist(job, &mut p, &env);
            assert!(!p.contains_key("Disabled"), "{job}: non-MobileAsset daemon must not be disabled");
            assert!(p.contains_key("MachServices"), "{job}: MachServices must stay intact for on-demand launch");
            assert!(!p.contains_key("RunAtLoad"), "{job}: RunAtLoad should be removed");
            assert!(!p.contains_key("KeepAlive"), "{job}: KeepAlive should be removed");
            assert!(!p.contains_key("LaunchEvents"), "{job}: LaunchEvents should be removed");
            if job == "com.apple.TextInput.kbd" {
                assert!(!p.contains_key("Nice"), "{job}: foreground typing responder must not be starved at Nice=19");
                assert!(!p.contains_key("LowPriorityBackgroundIO"), "{job}: foreground typing responder must not get LowPriorityBackgroundIO");
            } else {
                assert_eq!(p.get("Nice").and_then(Value::as_signed_integer), Some(19), "{job}: Nice should be 19");
                assert_eq!(p.get("LowPriorityBackgroundIO").and_then(Value::as_boolean), Some(true), "{job}: LowPriorityBackgroundIO should be true");
            }
        }
    }

    #[test]
    fn mobileasset_daemons_disabled_by_default_with_opt_in_escapes() {
        let env = Env::default();
        for job in DISABLED_MOBILEASSET {
            assert!(is_disabled_mobileasset(job, &env), "{job} should be disabled by default");
            assert!(!EAGER.contains(&job), "{job} must not appear in EAGER");
            assert!(QUIET_LAUNCH_EVENTS.contains(&job), "{job} should stay in QUIET_LAUNCH_EVENTS when opted in");
            let mut p = sample_daemon_plist(true);
            trim_runtime_plist(job, &mut p, &env);
            assert_eq!(p.get("Disabled").and_then(Value::as_boolean), Some(true), "{job}: Disabled should be true");
            assert!(!p.contains_key("RunAtLoad") && !p.contains_key("KeepAlive") && !p.contains_key("LaunchEvents"));
        }
        for job in ["com.apple.nsurlsessiond", "com.apple.TextInput.kbd", "com.apple.SpringBoard"] {
            assert!(!is_disabled_mobileasset(job, &env), "{job} must not be disabled");
        }

        // X86SIM_MOBILEASSET=1 re-enables MobileAsset daemons on demand (with quiet LaunchEvents + low priority).
        let opt_in = Env::default().set("X86SIM_MOBILEASSET", "1");
        for job in DISABLED_MOBILEASSET {
            assert!(!is_disabled_mobileasset(job, &opt_in), "{job} should be enabled with X86SIM_MOBILEASSET=1");
            let mut p = sample_daemon_plist(true);
            trim_runtime_plist(job, &mut p, &opt_in);
            assert!(!p.contains_key("Disabled"));
            assert!(p.contains_key("MachServices"));
            assert!(!p.contains_key("LaunchEvents"));
            assert_eq!(p.get("Nice").and_then(Value::as_signed_integer), Some(19));
            assert_eq!(p.get("LowPriorityBackgroundIO").and_then(Value::as_boolean), Some(true));
        }

        // Full escape hatches restore Apple's LaunchEvents without Disabled or Nice.
        for escape in [
            Env::default().set("X86SIM_MOBILEASSET", "1").set("X86SIM_LAUNCH_EVENTS", "1"),
            Env::default().set("X86SIM_EAGER", "1"),
            Env::default().set("X86SIM_EAGER_JOBS", "com.apple.mobileassetd"),
        ] {
            assert!(!is_disabled_mobileasset("com.apple.mobileassetd", &escape));
            let mut ma = sample_daemon_plist(true);
            trim_runtime_plist("com.apple.mobileassetd", &mut ma, &escape);
            assert!(!ma.contains_key("Disabled"));
            assert!(ma.contains_key("LaunchEvents") && !ma.contains_key("Nice"));
        }
    }

    #[test]
    fn launch_events_kept_for_eager_overrides_other_daemons_and_non_mach_jobs() {
        // EAGER job keeps RunAtLoad, KeepAlive and LaunchEvents.
        let mut sb = sample_daemon_plist(true);
        trim_runtime_plist("com.apple.SpringBoard", &mut sb, &Env::default());
        assert!(sb.contains_key("RunAtLoad") && sb.contains_key("KeepAlive") && sb.contains_key("LaunchEvents"));
        assert!(!sb.contains_key("Nice"));

        // Core non-quiet MachServices daemon keeps LaunchEvents (e.g. background URLSession callbacks).
        let mut ns = sample_daemon_plist(true);
        trim_runtime_plist("com.apple.nsurlsessiond", &mut ns, &Env::default());
        assert!(!ns.contains_key("RunAtLoad") && !ns.contains_key("KeepAlive"));
        assert!(ns.contains_key("LaunchEvents") && !ns.contains_key("Nice"));

        // Safety invariant: a non-disabled job without MachServices never loses LaunchEvents.
        let mut no_mach = sample_daemon_plist(false);
        trim_runtime_plist("com.apple.biomed", &mut no_mach, &Env::default());
        assert!(no_mach.contains_key("LaunchEvents") && !no_mach.contains_key("Nice"));

        // Escape hatches restore Apple's LaunchEvents.
        for env in [
            Env::default().set("X86SIM_LAUNCH_EVENTS", "1"),
            Env::default().set("X86SIM_EAGER", "1"),
            Env::default().set("X86SIM_EAGER_JOBS", "com.apple.biomed"),
        ] {
            let mut bm = sample_daemon_plist(true);
            trim_runtime_plist("com.apple.biomed", &mut bm, &env);
            assert!(bm.contains_key("LaunchEvents") && !bm.contains_key("Nice"));
        }
    }

    #[test]
    fn quiet_launch_events_disjoint_from_eager_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for job in QUIET_LAUNCH_EVENTS {
            assert!(!EAGER.contains(&job), "{job} appears in both EAGER and QUIET_LAUNCH_EVENTS");
            assert!(seen.insert(job), "duplicate job {job} in QUIET_LAUNCH_EVENTS");
        }
    }

    #[test]
    fn openurl_job_always_has_keep_alive_and_fast_throttle() {
        let def = Env::default();
        assert_eq!(ours_keep_alive("com.x86sim.openurl", &def), (true, 1));
        assert_eq!(ours_keep_alive("com.x86sim.indigohid", &def), (false, 10));
        let dbg = Env::default().set("X86SIM_KEEPALIVE", "1");
        assert_eq!(ours_keep_alive("com.x86sim.openurl", &dbg), (true, 1));
        assert_eq!(ours_keep_alive("com.x86sim.indigohid", &dbg), (true, 10));
    }

    #[test]
    fn app_lifecycle_and_bridge_plists_get_fast_throttle_interval() {
        for env in [Env::default(), Env::default().set("X86SIM_EAGER", "1")] {
            for job in ["com.apple.installcoordinationd", "com.apple.mobile.installd"] {
                let mut p = sample_daemon_plist(true);
                trim_runtime_plist(job, &mut p, &env);
                assert_eq!(p.get("ThrottleInterval").and_then(Value::as_signed_integer), Some(1), "{job}: expected ThrottleInterval=1");
            }
            let mut other = sample_daemon_plist(true);
            trim_runtime_plist("com.apple.nsurlsessiond", &mut other, &env);
            assert!(!other.contains_key("ThrottleInterval"));
        }

        let mut bridge = dict([("ProgramArguments", Value::Array(vec!["/usr/libexec/CoreSimulatorBridge".into()]))]);
        configure_bridge_plist(
            &mut bridge,
            "/opt/CoreSimulatorBridge".into(),
            "/opt/PrivateFrameworks".into(),
            "/tmp/bridge.log".into(),
        );
        assert_eq!(bridge.get("ThrottleInterval").and_then(Value::as_signed_integer), Some(1));
        assert_eq!(
            bridge.get("ProgramArguments").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_string),
            Some("/opt/CoreSimulatorBridge")
        );
        assert_eq!(
            bridge.get("EnvironmentVariables").and_then(Value::as_dictionary).and_then(|e| e.get("DYLD_FRAMEWORK_PATH")).and_then(Value::as_string),
            Some("/opt/PrivateFrameworks")
        );
        assert_eq!(bridge.get("StandardOutPath").and_then(Value::as_string), Some("/tmp/bridge.log"));
        assert_eq!(bridge.get("StandardErrorPath").and_then(Value::as_string), Some("/tmp/bridge.log"));
    }

    #[test]
    fn simstubd_strips_parked_mach_services_and_respects_mig_vs_xpc_and_simhw_exemptions() {
        let dir = std::env::temp_dir().join(format!("mksim-stubd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let env = Env::default().set("X86SIM_SIMSTUBD", "1");
        let plan = SimStubdPlan::build(&env, &dir);
        assert!(plan.enabled);
        // MIG services (locationd / usernotificationsd) vs XPC services (passd / financed / sharingd).
        assert!(plan.mig_services.contains("com.apple.locationd.desktop.registration"));
        assert!(plan.mig_services.contains("com.apple.usernotifications.usernotificationservice"));
        assert!(!plan.xpc_services.contains("com.apple.locationd.desktop.registration"));
        assert!(plan.xpc_services.contains("com.apple.passd.usage"));
        assert!(plan.xpc_services.contains("com.apple.financed.service"));
        // Seam C: com.apple.storekitd is NEVER stubbed or parked.
        assert!(!plan.stubbed_daemons.contains("com.apple.storekitd"));
        assert!(!plan.all_services().iter().any(|s| s.starts_with("com.apple.storekit")));

        // Stripping a parked daemon's plist removes its claimed MachServices and marks it Disabled.
        let mut loc = dict([
            ("RunAtLoad", true.into()),
            ("KeepAlive", true.into()),
            ("LaunchEvents", dict([("com.apple.notifyd.matching", Dictionary::new().into())]).into()),
            ("MachServices", dict([("com.apple.locationd.desktop.registration", true.into()), ("com.apple.locationd.registration", true.into())]).into()),
        ]);
        let stripped = strip_stubbed_mach_services("com.apple.locationd", &mut loc, &plan);
        assert_eq!(stripped.len(), 2);
        assert!(!loc.contains_key("MachServices"));
        assert!(!loc.contains_key("RunAtLoad") && !loc.contains_key("KeepAlive") && !loc.contains_key("LaunchEvents"));
        assert_eq!(loc.get("Disabled").and_then(Value::as_boolean), Some(true));

        // Seam C: when simhw is active (`X86SIM_SIMHW=1` or per-subsystem env or simhw.json),
        // locationd (simmotion), usernotificationsd (simapns), and storekitd (simstorekit) are exempted!
        let env_hw = Env::default().set("X86SIM_SIMSTUBD", "1").set("X86SIM_SIMHW", "1");
        let hw_plan = SimStubdPlan::build(&env_hw, &dir);
        assert!(!hw_plan.stubbed_daemons.contains("com.apple.locationd"));
        assert!(!hw_plan.stubbed_daemons.contains("com.apple.usernotificationsd"));
        assert!(!hw_plan.stubbed_daemons.contains("com.apple.storekitd"));
        assert!(!hw_plan.mig_services.contains("com.apple.locationd.desktop.registration"));

        // PassKit opt-in exempts passd & financed while keeping other parked daemons stubbed.
        let env_pk = Env::default().set("X86SIM_SIMSTUBD", "1").set("X86SIM_ENABLE_PASSKIT", "1");
        let pk_plan = SimStubdPlan::build(&env_pk, &dir);
        assert!(!pk_plan.stubbed_daemons.contains("com.apple.passd"));
        assert!(!pk_plan.stubbed_daemons.contains("com.apple.financed"));
        assert!(pk_plan.stubbed_daemons.contains("com.apple.managedappdistributiond"));

        // Static eligibility.plist seeding is valid binary plist and idempotent.
        seed_eligibility_plist(&dir).unwrap();
        let elig = read_dict(&dir.join("var/db/eligibilityd/eligibility.plist")).unwrap();
        assert!(elig.contains_key("OS_ELIGIBILITY_DOMAIN_SIMULATOR"));
        seed_eligibility_plist(&dir).unwrap();

        // ci-fast boot profile strips LaunchEvents for non-allowlisted daemons while preserving allowlist.
        let ci_env = Env::default().set("X86SIM_BOOT_PROFILE", "ci-fast");
        let mut arbitrary = sample_daemon_plist(true);
        trim_runtime_plist("com.apple.some.extra.daemon", &mut arbitrary, &ci_env);
        assert!(!arbitrary.contains_key("LaunchEvents"));
        let mut ns = sample_daemon_plist(true);
        trim_runtime_plist("com.apple.nsurlsessiond", &mut ns, &ci_env);
        assert!(ns.contains_key("LaunchEvents"));

        // BLOCKER-2 regression: when prebuilt simstubd binary is absent, plan MUST disable itself
        // and leave real daemon plists 100% untouched (zero MACH_PORT_NULL hangs).
        let absent_plan = SimStubdPlan::build_with_binary(&env, &dir, false);
        assert!(!absent_plan.enabled);
        assert!(absent_plan.all_services().is_empty());
        let mut loc_untouched = dict([
            ("RunAtLoad", true.into()),
            ("MachServices", dict([("com.apple.locationd.desktop.registration", true.into())]).into()),
        ]);
        assert!(strip_stubbed_mach_services("com.apple.locationd", &mut loc_untouched, &absent_plan).is_empty());
        assert!(loc_untouched.contains_key("MachServices"));
        assert!(!loc_untouched.contains_key("Disabled"));

        // HIGH-2 regression: A64_JOBS=ci-fast activates both LAUNCH_EVENTS_ALLOWLIST and SimStubdPlan.
        let jobs_ci_env = Env::default().set("A64_JOBS", "ci-fast");
        assert!(is_ci_fast_profile(&jobs_ci_env));
        assert!(SimStubdPlan::build_with_binary(&jobs_ci_env, &dir, true).enabled);
        let mut extra_d = sample_daemon_plist(true);
        trim_runtime_plist("com.apple.some.extra.daemon", &mut extra_d, &jobs_ci_env);
        assert!(!extra_d.contains_key("LaunchEvents"));

        // Seam C: `<device>/simhw.json` alone (written by M1 whenever any simhw subsystem is active)
        // exempts ALL real iOS Simulator Mach services & `com.x86sim.simhw.*` services.
        std::fs::write(dir.join("simhw.json"), b"{\"enabled\":true}\n").unwrap();
        let file_exempt = simhw_exempt_daemons(&env, &dir);
        for svc in [
            "com.apple.storekitd",
            "com.apple.bluetoothd",
            "com.apple.apsd",
            "com.apple.locationd",
            "com.apple.usernotificationsd",
            "com.apple.CoreAuthentication.daemon",
            "com.apple.LocalAuthenticationUIService",
            "com.apple.cameracaptured",
            "com.apple.cmio.registerassistantservice",
            "com.x86sim.simhw.cam",
            "com.x86sim.simhw.ble",
            "com.x86sim.simhw.storekit",
            "com.x86sim.simhw.apns",
            "com.x86sim.simhw.auth",
            "com.x86sim.simhw.motion",
        ] {
            assert!(file_exempt.contains(svc), "simhw.json must exempt {svc}");
        }
        let file_plan = SimStubdPlan::build_with_binary(&env, &dir, true);
        assert!(!file_plan.stubbed_daemons.contains("com.apple.locationd"));
        assert!(!file_plan.stubbed_daemons.contains("com.apple.usernotificationsd"));
        let _ = std::fs::remove_file(dir.join("simhw.json"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
