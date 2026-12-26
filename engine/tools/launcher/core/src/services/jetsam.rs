//! Jetsam stand-in (`x86sim ctl jetsam`, the boot; X86SIM_JETSAM=0 off). The simulator has no memorystatus and
//! every process here carries 100-500 MB, so this reclaims what a device's jetsam would once it has been idle a while
//! (X86SIM_JETSAM_<KNOB> seconds, [`KNOBS`]):
//! - an extension suspended EXT s; WebKit's helpers go with their host app;
//! - a background app after APP s, the KEEP most recent after LAST s, on a positive background signal re-checked with
//!   a fresh openurl answer right before the kill. Never an app touched in the last INPUT s, any app while a UI test's
//!   runner lives, an app under LLDB, or an audio-mode app that streams. Going to the background touches the
//!   memory-warning file;
//! - UI services (Spotlight, DockFolderViewService) showing nothing, after UISVC s;
//! - idle-exit daemons (tracked, clean, CPU-idle) after IDLE s, HOT ones after IDLE_HOT s while an app is in front or
//!   the phone was touched lately; DEMAND daemons and .xpc services likewise; DIRTY_OK ones even dirty after DIRTY_IDLE s.
//!
//! Each quick relaunch after a kill doubles the grace (up to MAX s); a daemon back within INSTANT s twice is kept.
//! Inputs, from Darling's libsystem_kernel: private/var/run/x86sim-suspended/<pid> and x86sim-jetsam/<pid> ("<band>
//! <dirty flags: 1 tracked, 2 idle exit, 4 dirty> <user data> <darwin bg> <role>"). The policy runs over a [`World`]:
//! the phone ([`Live`]) or a recorded scenario (`--simulate`, tests/cli/jetsam-guards.py).
use super::{now, realpath};
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::info;

const POLL: f64 = 2.0;
const IDLE_POLL_STEPS: usize = 20; // 4.0s when idle on home screen (20 x 200ms)
const ACTIVE_POLL_STEPS: usize = 10; // 2.0s during boot warmup or active foreground app
const CGROUP_VERIFY_SECS: f64 = 30.0;
const FRONT_EVERY: f64 = 10.0;
/// RBSTaskStateRunningSuspended
const RB_SUSPENDED: i64 = 3;
/// CPU s a process may use per CPU_WIN and still count as idle
const CPU_IDLE: f64 = 0.2;
const CPU_WIN: f64 = 10.0;
const RELAUNCH: f64 = 60.0;
/// a launching app has no scene yet: the scene signal counts once the process is this old
const SCENE_SETTLE: f64 = 20.0;
const VIEW: &str = "/Volumes/SystemRoot";

/// daemons every app launch / install / uninstall / the home screen talks to
const HOT: &str = "containermanagerd,containermanagerd_system,installcoordinationd,installd,lsd,trustd,securityd,\
iconservicesagent,fontservicesd,pkd,appprotectiond,tccd,systemstatusd,usernotificationsd,sleepd,diagnosticd,\
mobilegestalt,UserEventAgent,nsurlsessiond,cloudd";
/// on-demand daemons only a feature in use needs (RAM 5: not mobileassetd, whose relaunch wakes ~8 Siri daemons)
const DEMAND: &str = "passd,assistant_cdmd,ContextService,STExtractionService,localspeechrecognition,com.apple.datamigrator,\
com.apple.MobileAsset.DownloadService.Builtin,siriactionsd,assetsubscriptiond,AppIntentsLiveEntityService";
/// kept although idle-exit-able: relaunched at once by a client (RAM 7, RAM 9), or losing state on a kill (axassetsd's
/// voice database), or slowing every Settings open (assistantd, Launch 1)
const RESIDENT: &str = "UserFontManager,fontservicesd,nsurlsessiond,axassetsd,assistantd";
/// reclaimed even while dirty (an XPC transaction nobody ends; RAM 4, RAM 10)
const DIRTY_OK: &str = "siriactionsd,corespeechd";
/// background asset-extraction and Siri/media housekeeping daemons whose Linux threads are demoted to nice 19 +
/// SCHED_IDLE so explicit on-demand work still completes on idle cores without starving foreground apps or mtlvk
#[rustfmt::skip]
const BACKGROUND_CPU: &[&str] = &[
    "STExtractionService", "STExtractionService.privileged", "STExtractionSer",
    "StreamingUnzipService", "StreamingUnzipService.privileged", "StreamingUnzipS",
    "com.apple.StreamingUnzipService", "com.apple.StreamingUnzipService.privileged", "com.apple.Strea",
    "com.apple.MobileAsset.DownloadService.Builtin", "mobileassetd",
    "assetsubscriptiond", "assetsubscripti", "localspeechrecognition", "assistant_cdmd", "siriknowledged",
    "siriactionsd", "siriinferenced", "sirittsd", "corespeechd", "biomed", "passd", "financed",
    "medialibraryd", "itunescloudd",
    // Keep `kbd` (foreground synchronous XPC typing responder), `diagnosticd` (blocks os_log senders
    // when stalled), and `assetsd` (foreground PHPicker asset-export XPC responder) at normal
    // SCHED_OTHER priority to avoid CFS SCHED_IDLE priority inversion.
    "mediaremoted", "iconservicesagent", "cloudd", "provjobd", "managedappdistr", "managedappdistributiond",
    "nanotimekitcomp", "nanotimekitcompaniond",
    "homed", "geod", "navd", "mapssyncd", "rapportd", "dmd", "ScreenTimeAgent", "searchd",
    "corespotlightservice", "corespotlightse", "sharingd", "locationd",
    "linkd", "callservicesd", "translationd",
];
/// pure streaming-decompression XPC helpers (per-PID private XPC services owned by mobileassetd, never serving app
/// MachServices) plus background telemetry/provisioning daemons (`biomed`, `provjobd*`, `managedappdistr*`) that can
/// spike CPU during foreground app runs: paused via SIGSTOP while a foreground app runs and resumed via SIGCONT once
/// idle, because SCHED_IDLE alone still lets their worker threads steal sibling SMT threads, single-threaded
/// darlingserver slots, and L1/L2/L3 cache on 2-core/4-thread hosts
#[rustfmt::skip]
const EXTRACTION_HELPERS: &[&str] = &[
    "STExtractionService", "STExtractionService.privileged", "STExtractionSer",
    "StreamingUnzipService", "StreamingUnzipService.privileged", "StreamingUnzipS",
    "com.apple.StreamingUnzipService", "com.apple.StreamingUnzipService.privileged", "com.apple.Strea",
    "biomed", "provjobd", "managedappdistr", "managedappdistributiond",
    "nanotimekitcomp", "nanotimekitcompaniond",
];
/// Apple Pay / Wallet / FinanceKit daemons paused during foreground app runs in fast CI mode by default, but kept
/// awake (under `BACKGROUND_CPU` SCHED_IDLE) when `--passkit` / `X86SIM_ENABLE_PASSKIT=1` / `X86SIM_KEEP_DAEMONS` is
/// set, or automatically when the foreground `.app` declares PassKit/Apple Pay/FinanceKit entitlements
const PASSKIT_DAEMONS: &[&str] = &["passd", "financed"];
const PASSKIT_ENTITLEMENTS: &[&str] = &[
    "com.apple.developer.in-app-payments",
    "com.apple.developer.pass-type-identifiers",
    "com.apple.developer.financekit",
];
/// interactive foreground/compositor/typing/XCTest daemons (plus container spawners `launchd_sim`,
/// `xpcproxy_sim`, and `simhost` so child processes never inherit irreversible `nice +10` on unprivileged
/// Linux runners, darwinkit#110, darwinkit#115) that must stay at SCHED_OTHER nice 0 alongside darlingserver & mtlvk
#[rustfmt::skip]
const INTERACTIVE_CRITICAL: &[&str] = &[
    "launchd_sim", "xpcproxy", "xpcproxy_sim", "mldr", "simhost",
    "backboardd", "SpringBoard", "InputUI", "kbd", "iosurfaced", "metalhostd",
    "indigohid", "openurl", "CoreSimulatorBridge", "assetsd", "diagnosticd", "MTLCompilerService", "PosterBoard", "runningboardd",
    "testmanagerd", "ideagent", "automationmode-writer", "xctest",
];
/// system apps and UI angels: never reclaimed, never "the app in front" (Platforms 1/2, RAM 14: visionOS shell apps,
/// watch / TV home, the iPad widget renderer)
#[rustfmt::skip]
const NEVER: &[&str] = &[
    "SpringBoard.app/", "PosterBoard.app/", "InputUI.app/", "Campo.app/", "Carousel.app/", "ClockFace.app/",
    "PineBoard.app/", "HeadBoard.app/", "TVSystemUIService.app/", "WidgetRenderer_Default.app/", "SurfBoard.app/",
    "RealityEnvironment.app/", "RealityLauncher.app/", "RealityChrome.app/", "RealityHUD.app/", "RealityKeyboard.app/",
    "RealityNotifications.app/", "RealityCoverSheet.app/", "RealityControlCenter.app/", "RealityBreakthrough.app/",
    "RealityWidgets.app/",
];
/// the wallpaper's poster extension: SpringBoard needs it at every wake and unlock
const NEVER_EXT: &[&str] = &["MercuryPosterExtension.appex/"];
/// UI services reclaimed like background apps once they show nothing (RAM 4, RAM 15)
const UISVC: &[&str] = &["Spotlight.app/", "DockFolderViewService.app/"];

#[derive(Clone, Debug)]
pub struct Proc {
    pub lpid: i64,
    pub exe: String,
    pub start: f64,
    pub cpu: f64,
}

/// Darling pid -> process, in /proc's order
pub type Procs = Vec<(i64, Proc)>;
/// pid -> (mtime, numbers) of a marks directory's files
pub type Marks = HashMap<i64, (f64, Vec<i64>)>;

/// openurl's answer (host/openurl frontmost()): SpringBoard's frontmost id, the display layout, per pid (visible,
/// task state, visible scenes) and the RunningBoard state dumps asked for
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Front {
    pub front: Option<String>,
    pub layout: Option<HashSet<String>>,
    #[serde(default)]
    pub pids: HashMap<i64, (i64, i64, i64)>,
    #[serde(default)]
    pub dumps: HashMap<i64, Vec<String>>,
}

/// What the policy sees and does
pub trait World {
    fn now(&mut self) -> f64;
    fn procs(&mut self) -> Procs;
    /// the suspended (false) or jetsam (true) marks
    fn marks(&mut self, jetsam: bool) -> Marks;
    fn ask_front(&mut self, pids: &[i64]);
    /// openurl's last answer (None: none, or stale)
    fn front_state(&mut self) -> Option<Front>;
    /// a fresh answer right before a kill (None: none in time)
    fn wait_front(&mut self, pids: &[i64], dumps: &[(i64, String)]) -> Option<Front>;
    /// a Linux process's start (epoch s), 0 if gone
    fn start_of(&mut self, lpid: i64) -> f64;
    fn kill(&mut self, lpid: i64) -> bool;
    /// lowers every Linux thread of a background extraction/housekeeping daemon to nice 19 / SCHED_IDLE
    fn deprioritize(&mut self, _lpid: i64) {}
    /// lowers every Linux thread of a secondary non-interactive daemon to SCHED_OTHER at `nice` (never SCHED_IDLE)
    fn deprioritize_nice(&mut self, _lpid: i64, _nice: i32) {}
    /// lowers every Linux thread of a background `.app/` to reversible SCHED_IDLE (without irreversible setpriority)
    fn set_sched_idle(&mut self, _lpid: i64) {}
    /// restores every Linux thread of an app returning to foreground back to SCHED_OTHER
    fn restore_sched_other(&mut self, _lpid: i64) {}
    /// stops all threads of a private background extraction helper (SIGSTOP) while a foreground app runs
    fn pause(&mut self, _lpid: i64) -> bool {
        false
    }
    /// resumes a previously paused background extraction helper (SIGCONT) once no foreground app runs
    fn resume(&mut self, _lpid: i64) -> bool {
        false
    }
    /// host RAM `(available_mb, total_mb)` from `/proc/meminfo` (`None` in synthetic test worlds)
    fn mem_info_mb(&mut self) -> Option<(u64, u64)> {
        None
    }
}

/// Parses Linux `/proc/meminfo` into `(available_mb, total_mb)`.
fn parse_meminfo_mb(text: &str) -> Option<(u64, u64)> {
    let mut avail_kb: Option<u64> = None;
    let mut total_kb: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        }
        if avail_kb.is_some() && total_kb.is_some() {
            break;
        }
    }
    Some((avail_kb? / 1024, total_kb? / 1024))
}

/// X86SIM_JETSAM_<knob> and its default
#[rustfmt::skip]
const KNOBS: [(&str, f64); 15] = [
    ("EXT", 10.0), ("APP", 30.0), ("LAST", 90.0), ("KEEP", 1.0), ("IDLE", 30.0), ("IDLE_HOT", 600.0), ("MAX", 1800.0),
    ("DIRTY_IDLE", 300.0), ("INPUT", 60.0), ("WARN_EVERY", 10.0), ("UISVC", 60.0), ("INSTANT", 5.0),
    ("SCENE_SETTLE", SCENE_SETTLE), ("WARN_AVAIL_MB", 1536.0), ("HEADROOM_MB", 3072.0),
];

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// X86SIM_JETSAM_<k> is not 0
fn on(k: &str) -> bool {
    env(&format!("X86SIM_JETSAM_{k}")).as_deref() != Some("0")
}

fn set_of(k: &str, d: &str) -> HashSet<String> {
    env(&format!("X86SIM_JETSAM_{k}")).as_deref().unwrap_or(d).split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    knobs: HashMap<&'static str, f64>,
    prefix: String,
    /// the suspended and jetsam marks
    dir: PathBuf,
    jdir: PathBuf,
    /// the device's data dir
    data: PathBuf,
    daemons: bool,
    xpc_idle: bool,
    warn: bool,
    webkit_with_app: bool,
    bg_cpu: bool,
    bg_pause: bool,
    /// When true (`--passkit` / `X86SIM_ENABLE_PASSKIT=1`), keep `passd` and `financed` awake (SCHED_IDLE instead of SIGSTOP)
    enable_passkit: bool,
    /// Comma-separated daemon names from `X86SIM_KEEP_DAEMONS` that must never be SIGSTOP-paused
    keep_daemons: HashSet<String>,
    /// SCHED_OTHER nice level (1..=19; 0 disables) applied to secondary non-interactive daemons while a foreground app runs
    soft_nice: i32,
    hot: HashSet<String>,
    demand: HashSet<String>,
    resident: HashSet<String>,
    dirty_ok: HashSet<String>,
    udid: Option<String>,
    /// sim.env's X86SIM_A64_DEBUG_DIR (None: this user's run dir)
    dbg_dir: Option<String>,
    /// simaudio marks each process with an output stream open
    audio_out: PathBuf,
    /// parked executables (X86SIM_A64_SLIM_PARK) hold next to no memory
    parked: Vec<String>,
}

impl Config {
    /// From the boot's environment and config.sh (X86SIM_DPREFIX, X86SIM_SCRATCH)
    pub fn from_env() -> anyhow::Result<Config> {
        let cfg = crate::config::load();
        let prefix = cfg.get("X86SIM_DPREFIX").cloned().ok_or_else(|| anyhow::anyhow!("X86SIM_DPREFIX is not set"))?;
        let mut knobs = HashMap::new();
        for (k, d) in KNOBS {
            let v = env(&format!("X86SIM_JETSAM_{k}"));
            knobs.insert(k, v.as_deref().map_or(Ok(d), |v| v.trim().parse()).map_err(|_| anyhow::anyhow!("X86SIM_JETSAM_{k}={v:?}: not a number"))?);
        }
        let mut resident = set_of("RESIDENT", RESIDENT);
        if env("X86SIM_JETSAM_RESIDENT").is_none() {
            // asked for again at once after every kill: gamecontrollerd, the watch face's chronod and healthd, visionOS
            // pointeruid
            let rt = env("X86SIM_RUNTIME").unwrap_or_default();
            resident.insert("gamecontrollerd".into());
            resident.extend(["chronod", "healthd"].into_iter().filter(|_| rt.contains("/watchos-")).map(String::from));
            resident.extend(rt.contains("/xros-").then(|| "pointeruid".to_string()));
        }
        let device = PathBuf::from(env("X86SIM_DEVICE").unwrap_or_default());
        let simenv = |k: &str| crate::simctl::Dev::new(&device).sim_env(k).filter(|v| !v.is_empty());
        let park = env("X86SIM_A64_SLIM_PARK")
            .or_else(|| std::fs::read_to_string(Path::new(&prefix).join("private/var/run/a64-slim-park")).ok())
            .or_else(|| std::fs::read_to_string(Path::new(cfg.get("X86SIM_SCRATCH")?).join("a64-slim-park")).ok())
            .unwrap_or_default();
        let soft_nice = env("X86SIM_JETSAM_SOFT_NICE")
            .as_deref()
            .map_or(Ok(10), |v| v.trim().parse::<i32>())
            .map_err(|_| anyhow::anyhow!("X86SIM_JETSAM_SOFT_NICE: not an integer"))?
            .clamp(0, 19);
        Ok(Config {
            knobs,
            dir: Path::new(&prefix).join("private/var/run/x86sim-suspended"),
            jdir: Path::new(&prefix).join("private/var/run/x86sim-jetsam"),
            prefix,
            data: device.join("data"),
            daemons: on("DAEMONS"),
            xpc_idle: on("XPC"),
            warn: on("WARN"),
            webkit_with_app: on("WEBKIT"),
            bg_cpu: on("BG_CPU"),
            bg_pause: on("BG_PAUSE"),
            enable_passkit: env("X86SIM_ENABLE_PASSKIT")
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
            keep_daemons: env("X86SIM_KEEP_DAEMONS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            soft_nice,
            hot: set_of("HOT", HOT),
            demand: set_of("DEMAND", DEMAND),
            resident,
            dirty_ok: set_of("DIRTY", DIRTY_OK),
            udid: simenv("SIMULATOR_UDID"),
            dbg_dir: simenv("X86SIM_A64_DEBUG_DIR"),
            audio_out: PathBuf::from(env("X86SIM_STATE").unwrap_or_default()).join("simaudio-out"),
            parked: park.trim().split(',').filter(|k| !k.is_empty()).map(str::to_string).collect(),
        })
    }

    fn k(&self, k: &str) -> f64 {
        self.knobs[k]
    }

    fn front(&self) -> PathBuf {
        self.data.join("tmp/x86sim-frontmost")
    }

    /// True when `exe` should be SIGSTOP-paused while a foreground app is active.
    pub fn should_pause_daemon(&self, exe: &str, keep_passkit: bool) -> bool {
        let name = name_of(exe);
        if self.keep_daemons.contains(name) {
            return false;
        }
        if is_extraction_helper(exe) {
            return true;
        }
        is_passkit_daemon(exe) && !keep_passkit
    }
}

fn mtime(p: &Path) -> Option<f64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.mtime() as f64 + m.mtime_nsec() as f64 / 1e9)
}

/// A marks directory: pid -> (mtime, the numbers in the file when `fields`)
pub fn read_marks(d: &Path, fields: bool) -> Marks {
    let mark = |e: std::fs::DirEntry| {
        let pid = e.file_name().to_string_lossy().parse::<i64>().ok()?;
        let mt = mtime(&e.path())?;
        let nums = if fields { std::fs::read_to_string(e.path()).ok()?.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()? } else { vec![] };
        Some((pid, (mt, nums)))
    };
    std::fs::read_dir(d).into_iter().flatten().flatten().filter_map(mark).collect()
}

/// openurl's answer file: the frontmost id on line 1, then "pid <pid> <visible> <task> [<scenes>]", "layout <n> <ids>"
/// and "dump <pid> ..." lines (a dump's continuation lines belong to it)
pub fn parse_front(text: &str) -> Front {
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("").trim();
    let mut out = Front { front: (!first.is_empty() && first != "?").then(|| first.to_string()), ..Default::default() };
    let mut dump: Option<i64> = None;
    for l in lines {
        let f: Vec<&str> = l.split_whitespace().collect();
        match f.first() {
            Some(&"dump") if f.len() > 2 => dump = Some(f[1].parse().unwrap_or(-1)),
            Some(&"pid") | Some(&"layout") => dump = None,
            _ => {}
        }
        if let Some(k) = dump {
            out.dumps.entry(k).or_default().push(l.trim().to_string());
            continue;
        }
        let n = |i: usize| f.get(i).and_then(|x| x.parse::<i64>().ok());
        match f.first() {
            Some(&"layout") if n(1).is_some_and(|v| v >= 0) => out.layout = Some(f[2..].iter().map(|s| s.to_string()).collect()),
            Some(&"pid") => {
                let scenes = if f.len() > 4 { n(4) } else { Some(-1) };
                if let (Some(p), Some(v), Some(t), Some(s)) = (n(1), n(2), n(3), scenes) {
                    out.pids.insert(p, (v, t, s));
                }
            }
            _ => {}
        }
    }
    out
}

fn front_stamp(path: &Path) -> Option<(u64, f64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    let mt = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    Some((m.ino(), mt))
}

/// openurl's last answer, None when missing or stale. When `prev_stamp` is `Some`, accepts any fresh file whose
/// `(ino, mtime)` changed since before the request (immune to Linux `CLOCK_REALTIME` vs `CLOCK_REALTIME_COARSE`
/// 4–10 ms skew when openurl replies in 1–3 ms via atomic rename).
pub fn front_state_after(path: &Path, prev_stamp: Option<(u64, f64)>, newer_than: f64) -> Option<Front> {
    let stamp @ (_, mt) = front_stamp(path)?;
    if now() - mt > 3.0 * FRONT_EVERY {
        return None;
    }
    let fresh = match prev_stamp {
        Some(prev) => stamp != prev,
        None => mt >= newer_than,
    };
    if !fresh {
        return None;
    }
    let text = std::fs::read(path).ok()?;
    Some(parse_front(&String::from_utf8_lossy(&text)))
}

/// openurl's last answer, None when missing, older than 3 × FRONT_EVERY or than `newer_than`
pub fn front_state(path: &Path, newer_than: f64) -> Option<Front> {
    front_state_after(path, None, newer_than)
}

fn stat_fields(s: &str) -> Option<Vec<&str>> {
    Some(s.rsplit_once(')')?.1.split_whitespace().collect())
}

/// Extracts the guest executable path from Linux `/proc/<pid>/cmdline` bytes (unwrapping `.../arm64host <exe>`).
fn cmdline_exe(cmd: &[u8]) -> String {
    let mut parts = cmd.split(|&b| b == 0);
    let a0 = String::from_utf8_lossy(parts.next().unwrap_or_default());
    if a0.ends_with("/arm64host") {
        if let Some(a1) = parts.next().filter(|s| !s.is_empty()) {
            return String::from_utf8_lossy(a1).into_owned();
        }
    }
    a0.into_owned()
}

fn proc_pids() -> Vec<String> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|p| p.parse::<u32>().is_ok()).collect()
}

const SCHED_KIND_DEPRIORITIZE: u8 = 1;
const SCHED_KIND_SOFT_NICE: u8 = 2;
const SCHED_KIND_BG_IDLE: u8 = 3;
const SCHED_REFRESH_SECS: f64 = 30.0;

/// The phone: /proc, the container's marks, openurl's answers, SIGKILL
pub struct Live {
    cfg: Config,
    boot: f64,
    clk: f64,
    self_ns: Option<String>,
    ns: Option<String>,
    ns_server: Option<(String, String)>,
    ns_t: f64,
    /// Linux pid -> (start_ticks, num_threads) captured on the latest `procs()` sweep.
    proc_meta: HashMap<i32, (u64, i64)>,
    /// Linux pid -> (start_ticks, comm, darling_pid, exe) cached to skip `/proc/<p>/status` and
    /// `/proc/<p>/cmdline` reads on unchanged container processes across 2s sweeps.
    proc_id_cache: HashMap<i32, (u64, String, i64, String)>,
    /// Linux pid -> (sched_kind, nice, start_ticks, num_threads, applied_at) to avoid rescanning
    /// `/proc/<pid>/task` on every 2s sweep when thread count & identity are unchanged.
    sched_applied: HashMap<i32, (u8, i32, u64, i64, f64)>,
    /// #324: cached scope cgroup `cgroup.procs` path for fast sweeps between 30s full `/proc` checks.
    cgroup_procs: Option<PathBuf>,
    cgroup_checked_t: f64,
    cgroup_covers: bool,
}

impl Live {
    pub fn new(cfg: Config, _start: f64) -> Live {
        let up: f64 = std::fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split_whitespace().next()?.parse().ok()).unwrap_or(0.0);
        // SAFETY: sysconf has no preconditions
        let clk = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let self_ns = std::fs::read_link("/proc/self/ns/pid").ok().map(|p| p.to_string_lossy().into_owned());
        Live {
            cfg,
            boot: now() - up,
            clk,
            self_ns,
            ns: None,
            ns_server: None,
            ns_t: 0.0,
            proc_meta: HashMap::new(),
            proc_id_cache: HashMap::new(),
            sched_applied: HashMap::new(),
            cgroup_procs: None,
            cgroup_checked_t: 0.0,
            cgroup_covers: false,
        }
    }

    fn ns_server_alive(&self) -> bool {
        let Some((pid, start_ticks)) = self.ns_server.as_ref() else {
            return false;
        };
        let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        stat_fields(&st).is_some_and(|f| {
            f.first().is_some_and(|&s| s != "Z" && s != "X")
                && f.get(19).copied() == Some(start_ticks.as_str())
        })
    }

    fn should_apply_sched(&mut self, pid: i32, kind: u8, nice: i32, now_t: f64) -> bool {
        let Some(&(cur_start, cur_threads)) = self.proc_meta.get(&pid) else {
            return true;
        };
        let Some(entry) = self.sched_applied.get_mut(&pid) else {
            return true;
        };
        let (prev_kind, prev_nice, prev_start, prev_threads, prev_t) = *entry;
        if prev_kind == kind
            && prev_nice == nice
            && prev_start == cur_start
            && cur_threads <= prev_threads
            && now_t - prev_t < SCHED_REFRESH_SECS
        {
            if cur_threads < prev_threads {
                entry.3 = cur_threads;
            }
            return false;
        }
        true
    }

    fn record_sched_applied(&mut self, pid: i32, kind: u8, nice: i32, now_t: f64) {
        if let Some(&(cur_start, cur_threads)) = self.proc_meta.get(&pid) {
            self.sched_applied.insert(pid, (kind, nice, cur_start, cur_threads, now_t));
        }
    }

    /// The pid namespace of this prefix's container (most of its darlingserver's children are in it: several phones'
    /// Darling pids overlap). Kept as long as the cached container namespace is distinct from host and its
    /// darlingserver remains alive (avoiding periodic full `/proc` scans every 60s).
    fn container_ns(&mut self) -> Option<String> {
        let cached_valid = self.ns.as_deref().is_some_and(|ns| self.self_ns.as_deref().is_some_and(|s| s != ns))
            && self.ns_server_alive();
        if !cached_valid {
            let t = now();
            if let Some((ns, spid, sstart)) = self.container_ns_scan() {
                self.cgroup_procs = std::fs::read_to_string(format!("/proc/{spid}/cgroup"))
                    .ok()
                    .and_then(|c| c.lines().find_map(|l| l.strip_prefix("0::").map(|p| PathBuf::from(format!("/sys/fs/cgroup{p}/cgroup.procs")))))
                    .filter(|p| p.is_file());
                self.cgroup_covers = false;
                self.cgroup_checked_t = 0.0;
                self.ns = Some(ns);
                self.ns_server = Some((spid, sstart));
            } else {
                self.ns = None;
                self.ns_server = None;
                self.cgroup_procs = None;
                self.cgroup_covers = false;
            }
            self.ns_t = t;
        }
        self.ns.clone()
    }

    /// openurl's request: the Darling pids to report and the (pid, bundle id) whose RunningBoard state to dump
    fn ask(&self, pids: &[i64], dumps: &[(i64, String)]) {
        let mut body: String = pids.iter().map(|p| format!("{p}\n")).collect();
        body.extend(dumps.iter().map(|(p, b)| format!("dump {p} {b}\n")));
        let (req, tmp) = (self.cfg.data.join("tmp/x86sim-frontmost.req"), self.cfg.data.join("tmp/x86sim-frontmost.req.new"));
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, req);
        }
    }

    fn container_ns_scan(&self) -> Option<(String, String, String)> {
        let prefix = realpath(&self.cfg.prefix);
        let mut servers: Vec<(String, String)> = Vec::new();
        let mut kids: HashMap<String, Vec<String>> = HashMap::new();
        for p in proc_pids() {
            let Ok(st) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { continue };
            let Some(fields) = stat_fields(&st) else { continue };
            let Some(ppid) = fields.get(1).map(|s| s.to_string()) else { continue };
            kids.entry(ppid).or_default().push(p.clone());
            if std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c.trim() == "darlingserver") {
                let cmd = std::fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
                if cmd.split(|&b| b == 0).nth(1).is_some_and(|a| realpath(&String::from_utf8_lossy(a)) == prefix) {
                    let sstart = fields.get(19).copied().unwrap_or_default().to_string();
                    servers.push((p, sstart));
                }
            }
        }
        let mut count: IndexMap<String, (usize, String, String)> = IndexMap::new();
        for (spid, sstart) in &servers {
            for k in kids.get(spid).into_iter().flatten() {
                if let Ok(ns) = std::fs::read_link(format!("/proc/{k}/ns/pid")) {
                    let entry = count
                        .entry(ns.to_string_lossy().into_owned())
                        .or_insert_with(|| (0, spid.clone(), sstart.clone()));
                    entry.0 += 1;
                }
            }
        }
        // the first of the largest (max_by_key keeps the last)
        count.into_iter().rev().max_by_key(|c| c.1.0).map(|(ns, (_, spid, sstart))| (ns, spid, sstart))
    }
}

impl World for Live {
    fn now(&mut self) -> f64 {
        now()
    }

    fn procs(&mut self) -> Procs {
        let mut out: IndexMap<i64, Proc> = IndexMap::new();
        self.proc_meta.clear();
        // Fail closed when the container pid namespace is not yet resolved so jetsam can never
        // scan, SIGSTOP, or SIGKILL processes belonging to unrelated host containers/phones.
        let Some(want) = self.container_ns() else {
            self.proc_id_cache.clear();
            self.sched_applied.clear();
            return Vec::new();
        };
        // #324: between 30s full `/proc` sweeps, read only the phone's `cgroup.procs` once verified
        // to cover every process in this container pid namespace (eliminating 500+ `/proc/*/ns/pid`
        // syscalls per sweep on multi-phone / busy hosts).
        let t_now = now();
        let cg_set: Option<HashSet<String>> = self
            .cgroup_procs
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
            .filter(|s: &HashSet<String>| !s.is_empty());
        let use_cgroup_fast = self.cgroup_covers && cg_set.is_some() && t_now - self.cgroup_checked_t < CGROUP_VERIFY_SECS;
        let pids: Vec<String> = if use_cgroup_fast {
            cg_set.as_ref().unwrap().iter().cloned().collect()
        } else {
            proc_pids()
        };
        let mut all_in_cgroup = cg_set.is_some();
        for p in pids {
            if !std::fs::read_link(format!("/proc/{p}/ns/pid")).is_ok_and(|ns| ns.to_string_lossy() == want.as_str()) {
                continue;
            }
            if !use_cgroup_fast && all_in_cgroup && !cg_set.as_ref().is_some_and(|s| s.contains(&p)) {
                all_in_cgroup = false;
            }
            let Ok(st_raw) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { continue };
            let comm = st_raw
                .find('(')
                .and_then(|l| st_raw.rfind(')').filter(|&r| r > l).map(|r| &st_raw[l + 1..r]))
                .unwrap_or("");
            let Some(st) = stat_fields(&st_raw).filter(|f| f.len() > 19) else { continue };
            // a zombie is not a process to reclaim (its empty cmdline once had "" killed every 2 s)
            if st[0] == "Z" || st[0] == "X" {
                continue;
            }
            let n = |s: &str| s.parse::<i64>().ok();
            let (Some(t0), Some(ut), Some(stt), Some(lpid)) = (n(st[19]), n(st[11]), n(st[12]), n(&p)) else { continue };
            let pid_i32 = i32::try_from(lpid).ok();
            let (dpid, exe) = if let Some((c_dpid, c_exe)) = pid_i32
                .and_then(|pid| self.proc_id_cache.get(&pid))
                .filter(|(c_t0, c_comm, _, _)| *c_t0 == t0 as u64 && c_comm == comm)
                .map(|(_, _, d, e)| (*d, e.clone()))
            {
                (c_dpid, c_exe)
            } else {
                let Ok(status) = std::fs::read_to_string(format!("/proc/{p}/status")) else { continue };
                let ns: Vec<&str> = status.lines().find_map(|l| l.strip_prefix("NSpid:")).map(|l| l.split_whitespace().collect()).unwrap_or_default();
                if ns.len() < 2 {
                    continue;
                }
                let Some(dpid) = n(ns[ns.len() - 1]) else { continue };
                let Ok(cmd) = std::fs::read(format!("/proc/{p}/cmdline")) else { continue };
                let exe = cmdline_exe(&cmd);
                let transient = exe.is_empty() || exe.ends_with("/xpcproxy") || exe.ends_with("/xpcproxy_sim") || exe.ends_with("/mldr");
                if let Some(pid) = pid_i32 {
                    if !transient {
                        self.proc_id_cache.insert(pid, (t0 as u64, comm.to_string(), dpid, exe.clone()));
                    } else {
                        self.proc_id_cache.remove(&pid);
                    }
                }
                (dpid, exe)
            };
            if let (Some(pid), Some(threads)) = (pid_i32, n(st[17])) {
                self.proc_meta.insert(pid, (t0 as u64, threads));
            }
            out.insert(dpid, Proc { lpid, exe, start: self.boot + t0 as f64 / self.clk, cpu: (ut + stt) as f64 / self.clk });
        }
        if !use_cgroup_fast {
            self.cgroup_covers = all_in_cgroup && !out.is_empty();
            self.cgroup_checked_t = t_now;
        }
        self.proc_id_cache.retain(|pid, _| self.proc_meta.contains_key(pid));
        self.sched_applied.retain(|pid, _| self.proc_meta.contains_key(pid));
        out.into_iter().collect()
    }

    fn marks(&mut self, jetsam: bool) -> Marks {
        read_marks(if jetsam { &self.cfg.jdir } else { &self.cfg.dir }, jetsam)
    }

    fn ask_front(&mut self, pids: &[i64]) {
        self.ask(pids, &[]);
    }

    fn front_state(&mut self) -> Option<Front> {
        front_state(&self.cfg.front(), 0.0)
    }

    fn wait_front(&mut self, pids: &[i64], dumps: &[(i64, String)]) -> Option<Front> {
        let fpath = self.cfg.front();
        let prev_stamp = front_stamp(&fpath);
        let t = now();
        self.ask(pids, dumps);
        while now() < t + 4.0 {
            if let Some(fs) = front_state_after(&fpath, prev_stamp, t - 0.05) {
                return Some(fs);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn start_of(&mut self, lpid: i64) -> f64 {
        let st = std::fs::read_to_string(format!("/proc/{lpid}/stat")).unwrap_or_default();
        stat_fields(&st).and_then(|f| f.get(19)?.parse::<i64>().ok()).map_or(0.0, |t| self.boot + t as f64 / self.clk)
    }

    fn kill(&mut self, lpid: i64) -> bool {
        // SAFETY: kill(2) has no memory preconditions
        i32::try_from(lpid).is_ok_and(|p| p > 0 && unsafe { libc::kill(p, libc::SIGKILL) } == 0)
    }

    fn deprioritize(&mut self, lpid: i64) {
        let Ok(pid) = i32::try_from(lpid) else { return };
        if pid <= 0 {
            return;
        }
        let now_t = now();
        if !self.should_apply_sched(pid, SCHED_KIND_DEPRIORITIZE, 19, now_t) {
            return;
        }
        // Apply to every thread in /proc/<pid>/task so multi-threaded extractors (STExtractionService) yield all workers.
        let mut tids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
            .filter(|&t| t > 0)
            .collect();
        if tids.is_empty() {
            tids.push(pid);
        }
        // SAFETY: sched_param is a plain C POD struct with sched_priority = 0 for SCHED_IDLE.
        let param: libc::sched_param = unsafe { std::mem::zeroed() };
        for tid in tids {
            // SAFETY: lowering thread priority / policy to SCHED_IDLE needs no privileges on Linux.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 19);
                libc::sched_setscheduler(tid, libc::SCHED_IDLE, &param);
            }
        }
        self.record_sched_applied(pid, SCHED_KIND_DEPRIORITIZE, 19, now_t);
    }

    fn deprioritize_nice(&mut self, lpid: i64, nice: i32) {
        let Ok(pid) = i32::try_from(lpid) else { return };
        if pid <= 0 || nice <= 0 {
            return;
        }
        let nice = nice.clamp(1, 19);
        let now_t = now();
        if !self.should_apply_sched(pid, SCHED_KIND_SOFT_NICE, nice, now_t) {
            return;
        }
        let mut tids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
            .filter(|&t| t > 0)
            .collect();
        if tids.is_empty() {
            tids.push(pid);
        }
        for tid in tids {
            // SAFETY: raising nice (0 -> +nice) within SCHED_OTHER requires no privileges on Linux.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice);
            }
        }
        self.record_sched_applied(pid, SCHED_KIND_SOFT_NICE, nice, now_t);
    }

    fn set_sched_idle(&mut self, lpid: i64) {
        let Ok(pid) = i32::try_from(lpid) else { return };
        if pid <= 0 {
            return;
        }
        let now_t = now();
        if !self.should_apply_sched(pid, SCHED_KIND_BG_IDLE, 0, now_t) {
            return;
        }
        let mut tids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
            .filter(|&t| t > 0)
            .collect();
        if tids.is_empty() {
            tids.push(pid);
        }
        // SAFETY: sched_param is a plain C POD struct with sched_priority = 0 for SCHED_IDLE.
        let param: libc::sched_param = unsafe { std::mem::zeroed() };
        for tid in tids {
            // SAFETY: switching SCHED_OTHER -> SCHED_IDLE requires no privileges on Linux and is reversible.
            unsafe {
                libc::sched_setscheduler(tid, libc::SCHED_IDLE, &param);
            }
        }
        self.record_sched_applied(pid, SCHED_KIND_BG_IDLE, 0, now_t);
    }

    fn restore_sched_other(&mut self, lpid: i64) {
        let Ok(pid) = i32::try_from(lpid) else { return };
        if pid <= 0 {
            return;
        }
        self.sched_applied.remove(&pid);
        let mut tids: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
            .filter(|&t| t > 0)
            .collect();
        if tids.is_empty() {
            tids.push(pid);
        }
        // SAFETY: sched_param is a plain C POD struct with sched_priority = 0 for SCHED_OTHER.
        let param: libc::sched_param = unsafe { std::mem::zeroed() };
        for tid in tids {
            // SAFETY: switching SCHED_IDLE -> SCHED_OTHER requires no privileges on Linux.
            unsafe {
                libc::sched_setscheduler(tid, libc::SCHED_OTHER, &param);
            }
        }
    }

    fn pause(&mut self, lpid: i64) -> bool {
        // SAFETY: kill(2) has no memory preconditions
        i32::try_from(lpid).is_ok_and(|p| p > 0 && unsafe { libc::kill(p, libc::SIGSTOP) } == 0)
    }

    fn resume(&mut self, lpid: i64) -> bool {
        // SAFETY: kill(2) has no memory preconditions
        i32::try_from(lpid).is_ok_and(|p| p > 0 && unsafe { libc::kill(p, libc::SIGCONT) } == 0)
    }

    fn mem_info_mb(&mut self) -> Option<(u64, u64)> {
        let txt = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_meminfo_mb(&txt)
    }
}

#[derive(Default, Debug)]
struct Seen {
    cpu: Vec<(f64, f64)>,
    bg: Option<f64>,
    why: String,
    uisvc: bool,
    fg_seen: f64,
    clean: Option<f64>,
}

type Key = (i64, u64);

/// The policy and what it remembers between sweeps
#[derive(Default)]
pub struct Jetsam {
    cfg: Config,
    start: f64,
    warned: f64,
    front_asked: f64,
    plists: HashMap<String, Option<plist::Dictionary>>,
    runner: HashMap<String, bool>,
    passkit_apps: HashMap<String, bool>,
    /// executable -> quick relaunches (each doubles its grace)
    kills: HashMap<String, i32>,
    killed_at: HashMap<String, f64>,
    instant: HashMap<String, i32>,
    seen: HashMap<Key, Seen>,
    deprioritized: HashSet<Key>,
    soft_deprioritized: HashSet<Key>,
    bg_app_idle: HashSet<Key>,
    paused: HashSet<Key>,
    /// Timestamp when a foreground app was last seen active (keeps HOT daemons warm in headless CI and provides
    /// an IDLE cooldown after terminate before non-HOT idle-exit daemons can be reclaimed; issue #91).
    last_fg_at: Option<f64>,
    /// True after a sweep with an active foreground app, paused daemon, warmup, or kills (drives 2s vs 4s poll).
    last_active: bool,
}

struct Row {
    dpid: i64,
    lpid: i64,
    exe: String,
    start: f64,
    key: Key,
    sm: Option<(f64, Vec<i64>)>,
    jm: Option<(f64, Vec<i64>)>,
    idle: bool,
}

fn has_any(exe: &str, keys: &[&str]) -> bool {
    keys.iter().any(|k| exe.contains(k))
}

pub fn name_of(exe: &str) -> &str {
    exe.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// True when `exe` is a background asset-extraction or Siri/media housekeeping daemon to run at nice 19 / SCHED_IDLE.
pub fn is_background_cpu(exe: &str) -> bool {
    let name = name_of(exe);
    BACKGROUND_CPU.contains(&name)
        || name.starts_with("com.apple.siri.")
        || name.starts_with("provjobd")
        || name.starts_with("managedappdistr")
        || name.starts_with("nanotimekitcomp")
}

/// True when `exe` is a private streaming-decompression XPC helper or background daemon safe to SIGSTOP while a foreground app runs.
pub fn is_extraction_helper(exe: &str) -> bool {
    let name = name_of(exe);
    EXTRACTION_HELPERS.contains(&name)
        || name.starts_with("provjobd")
        || name.starts_with("managedappdistr")
        || name.starts_with("nanotimekitcomp")
}

/// True when `exe` is an Apple Pay / Wallet / FinanceKit daemon (`passd`, `financed`).
pub fn is_passkit_daemon(exe: &str) -> bool {
    PASSKIT_DAEMONS.contains(&name_of(exe))
}

/// True when `bytes` contain any PassKit / Apple Pay / FinanceKit entitlement key.
fn contains_passkit_entitlement(bytes: &[u8]) -> bool {
    PASSKIT_ENTITLEMENTS
        .iter()
        .any(|key| memchr::memmem::find(bytes, key.as_bytes()).is_some())
}

/// Reads a bounded slice at `offset` from an open file without `mmap` (immune to `SIGBUS` if truncated).
fn read_file_range(file: &mut std::fs::File, offset: u64, len: usize, max_len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    if len == 0 || len > max_len {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    let mut read = 0usize;
    while read < len {
        let n = file.read(&mut buf[read..]).ok()?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);
    (!buf.is_empty()).then_some(buf)
}

/// Scans a 64-bit Mach-O slice at `slice_off` (bounded to `slice_len`) in `file` for PassKit entitlements
/// without mapping the whole binary into memory.
fn macho_file_has_passkit_entitlements(file: &mut std::fs::File, slice_off: u64, slice_len: u64, allow_fat: bool) -> bool {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const FAT_MAGIC: u32 = 0xcafe_babe;
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_CODE_SIGNATURE: u32 = 0x1d;
    const MAX_CMDS: usize = 4 * 1024 * 1024;
    const MAX_BLOB: usize = 2 * 1024 * 1024;

    let Some(hdr) = read_file_range(file, slice_off, 32.min(slice_len as usize), 32) else { return false };
    if hdr.len() < 8 {
        return false;
    }
    let rd32be = |b: &[u8], off: usize| -> Option<u32> { Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?)) };
    let rd32le = |b: &[u8], off: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?)) };

    if allow_fat && slice_off == 0 && rd32be(&hdr, 0) == Some(FAT_MAGIC) {
        let nfat = rd32be(&hdr, 4).unwrap_or(0).min(16) as usize;
        let min_slice_off = 8u64 + (nfat as u64) * 20;
        if let Some(fat) = read_file_range(file, 8, nfat * 20, 16 * 20) {
            for i in 0..nfat {
                let e = i * 20;
                if let (Some(off), Some(sz)) = (rd32be(&fat, e + 8), rd32be(&fat, e + 12)) {
                    if (off as u64) >= min_slice_off
                        && (off as u64).saturating_add(sz as u64) <= slice_len
                        && macho_file_has_passkit_entitlements(file, off as u64, sz as u64, false)
                    {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    if hdr.len() < 32 || rd32le(&hdr, 0) != Some(MH_MAGIC_64) {
        return false;
    }
    let (Some(ncmds), Some(sizeofcmds)) = (rd32le(&hdr, 16), rd32le(&hdr, 20)) else { return false };
    let cmds_len = (sizeofcmds as usize).min(slice_len.saturating_sub(32) as usize).min(MAX_CMDS);
    let Some(cmds) = read_file_range(file, slice_off + 32, cmds_len, MAX_CMDS) else { return false };
    let mut off = 0usize;
    for _ in 0..ncmds {
        let (Some(cmd), Some(cmdsize)) = (rd32le(&cmds, off), rd32le(&cmds, off + 4)) else { break };
        let cs = cmdsize as usize;
        if cs < 8 || off.saturating_add(cs) > cmds.len() {
            break;
        }
        match cmd {
            LC_SEGMENT_64 => {
                if let Some(nsects) = rd32le(&cmds, off + 64) {
                    for s in 0..nsects as usize {
                        let so = off + 72 + s * 80;
                        if so + 80 > off + cs {
                            break;
                        }
                        if cmds[so..so + 16].starts_with(b"__entitlements\0") {
                            let size = u64::from_le_bytes(cmds[so + 40..so + 48].try_into().unwrap_or([0; 8])) as usize;
                            let foff = rd32le(&cmds, so + 48).unwrap_or(0) as u64;
                            if let Some(blob) = read_file_range(file, slice_off.saturating_add(foff), size, MAX_BLOB) {
                                if contains_passkit_entitlement(&blob) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            LC_CODE_SIGNATURE => {
                if let (Some(dataoff), Some(datasize)) = (rd32le(&cmds, off + 8), rd32le(&cmds, off + 12)) {
                    if let Some(sig) = read_file_range(file, slice_off.saturating_add(dataoff as u64), datasize as usize, MAX_BLOB) {
                        if rd32be(&sig, 0) == Some(0xfade_0cc0) {
                            let count = rd32be(&sig, 8).unwrap_or(0) as usize;
                            for i in 0..count.min(sig.len() / 8) {
                                let e = 12 + i * 8;
                                let Some(slot) = rd32be(&sig, e) else { break };
                                if slot != 5 && slot != 7 {
                                    continue;
                                }
                                let Some(bo) = rd32be(&sig, e + 4).map(|v| v as usize) else { continue };
                                let magic = rd32be(&sig, bo);
                                if magic != Some(0xfade_7171) && magic != Some(0xfade_7172) {
                                    continue;
                                }
                                let Some(blen) = rd32be(&sig, bo + 4).map(|v| v as usize) else { continue };
                                if let Some(body) = sig.get(bo.saturating_add(8)..bo.saturating_add(blen)) {
                                    if contains_passkit_entitlement(body) {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        off += cs;
    }
    false
}

/// Inspects a foreground `.app` executable (and any bundle `.xcent` / `.entitlements` plist beside it) for
/// PassKit / Apple Pay / FinanceKit entitlements.
pub fn app_has_passkit_entitlements(exe_path: &Path) -> bool {
    if let Ok(mut file) = std::fs::File::open(exe_path) {
        if let Ok(md) = file.metadata() {
            if macho_file_has_passkit_entitlements(&mut file, 0, md.len(), true) {
                return true;
            }
        }
    }
    if let Some(bundle_dir) = exe_path.parent() {
        for name in ["archived-expanded-entitlements.xcent", "embedded.mobileprovision"] {
            if let Ok(bytes) = std::fs::read(bundle_dir.join(name)) {
                if contains_passkit_entitlement(&bytes) {
                    return true;
                }
            }
        }
    }
    false
}

/// True when `exe` is a host CLI/test binary staged into a temporary `.app` bundle by `x86sim spawn`
/// (`<data>/tmp/x86sim-spawn-<rand>.app/<exe>`, darwinkit#65 / #71). Such binaries have no FrontBoard
/// scene and must never be reclaimed or `SCHED_IDLE`-demoted by Jetsam.
fn is_spawn_staged_app(exe: &str) -> bool {
    exe.contains("/tmp/x86sim-spawn-")
}

/// True when `exe` is a secondary non-interactive daemon safe to run at SCHED_OTHER nice +N while a foreground app runs.
pub fn is_soft_background_cpu(exe: &str) -> bool {
    !exe.is_empty()
        && !exe.contains(".app/")
        && !exe.contains(".appex/")
        && !is_spawn_staged_app(exe)
        && !is_background_cpu(exe)
        && !is_extraction_helper(exe)
        && !INTERACTIVE_CRITICAL.contains(&name_of(exe))
}

fn host_path(p: &str) -> &str {
    p.strip_prefix(VIEW).filter(|r| r.starts_with('/')).unwrap_or(p)
}

impl Jetsam {
    pub fn new(cfg: Config, start: f64) -> Jetsam {
        Jetsam { cfg, start, last_active: true, ..Default::default() }
    }

    /// An XCTest runner (issue #48): its bundle carries an .xctest plug-in, or it is <Target>-Runner / XCTRunner
    fn test_runner(&mut self, exe: &str) -> bool {
        *self.runner.entry(exe.to_string()).or_insert_with(|| {
            let app = exe.find(".app/").map_or("", |i| &exe[..i + 4]);
            let plug = std::fs::read_dir(Path::new(host_path(app)).join("PlugIns")).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".xctest"));
            plug || app.ends_with("-Runner.app") || app.ends_with("/XCTRunner.app")
        })
    }

    /// LLDB is attached (issue #60): its gdbstub socket, newer than the process (Darling pids are reused)
    fn debugged(&mut self, dpid: i64, start: f64) -> bool {
        let Some(udid) = &self.cfg.udid else { return false };
        let dir = self.cfg.dbg_dir.get_or_insert_with(|| crate::rundir::run_dir().to_string_lossy().into_owned());
        mtime(&Path::new(dir).join(format!("x86sim-dbg-{udid}-{dpid}.sock"))).is_some_and(|mt| mt + 1.0 >= start)
    }

    fn info(&mut self, exe: &str) -> Option<&plist::Dictionary> {
        let dir = Path::new(host_path(exe)).parent().map(Path::to_path_buf);
        self.plists.entry(exe.to_string()).or_insert_with(|| plist::Value::from_file(dir?.join("Info.plist")).ok()?.into_dictionary()).as_ref()
    }

    fn bundle_id(&mut self, exe: &str) -> Option<String> {
        self.info(exe)?.get("CFBundleIdentifier")?.as_string().map(str::to_string)
    }

    /// True when the `.app` executable at `exe` declares PassKit / Apple Pay / FinanceKit entitlements (cached per exe).
    fn uses_passkit(&mut self, exe: &str) -> bool {
        *self.passkit_apps.entry(exe.to_string()).or_insert_with(|| app_has_passkit_entitlements(Path::new(host_path(exe))))
    }

    /// (background, foreground) evidence for an app: positive signals only; foreground wins. `sm` / `jm`: its marks.
    fn app_view(&mut self, r: &Row, sm: bool, jm: Option<&(f64, Vec<i64>)>, fs: Option<&Front>, start: f64, now: f64) -> (Vec<String>, Vec<String>) {
        let field = |i: usize| jm.and_then(|j| j.1.get(i).copied()).unwrap_or(-1);
        let (bg, role) = (field(3), field(4));
        let (mut back, mut fore) = (vec![], vec![]);
        back.extend(sm.then(|| "suspended".to_string()));
        back.extend((bg == 1).then(|| "darwin bg".to_string()));
        back.extend((role == 3 || role == 6).then(|| format!("role {role}")));
        if let Some(fs) = fs {
            let bid = self.bundle_id(&r.exe);
            let (vis, task, scenes) = fs.pids.get(&r.dpid).copied().unwrap_or((-1, -1, -1));
            // FrontBoard's per-scene visibility tells an app left at the home screen from one on screen
            match (scenes, vis) {
                (s, _) if s > 0 => fore.push("scene visible".into()),
                (0, 1) if now - start > self.cfg.k("SCENE_SETTLE") => back.push("no visible scene".into()),
                (0, 1) => fore.push("launching".into()),
                (_, 1) => fore.push("visible".into()),
                (_, 0) => back.push("not visible".into()),
                _ => {}
            }
            back.extend((task == RB_SUSPENDED).then(|| "rb suspended".to_string()));
            if let (Some(layout), Some(b)) = (&fs.layout, &bid) {
                if layout.contains(b) { &mut fore } else { &mut back }.push("layout".into());
            }
            if let (Some(front), Some(b)) = (&fs.front, &bid) {
                if front == b { &mut fore } else { &mut back }.push(format!("frontmost {front}"));
            }
        }
        if self.debugged(r.dpid, start) {
            fore.push("debugger".into());
        }
        // an audio-mode app streaming output (issue #60)
        let audio = self.info(&r.exe).and_then(|d| d.get("UIBackgroundModes")?.as_array()).is_some_and(|a| a.iter().any(|m| m.as_string() == Some("audio")));
        if audio && self.cfg.audio_out.join(r.lpid.to_string()).exists() {
            fore.push("playing audio".into());
        }
        (back, fore)
    }

    /// True when host RAM is genuinely under pressure (`MemAvailable < WARN_AVAIL_MB` or `< 20%` of `MemTotal`).
    /// Returns `true` when `mem_info` is `None` (synthetic test worlds without `/proc/meminfo`).
    fn under_memory_pressure(&self, mem_info: Option<(u64, u64)>) -> bool {
        let Some((avail_mb, total_mb)) = mem_info else {
            return true;
        };
        let warn_mb = self.cfg.k("WARN_AVAIL_MB").max(0.0) as u64;
        avail_mb < warn_mb || (total_mb > 0 && avail_mb.saturating_mul(5) < total_mb)
    }

    /// Grace multiplier when host RAM has plenty of headroom (`>= HEADROOM_MB` available) AND is
    /// not under memory pressure, preventing unnecessary background app & daemon churn on roomy hosts
    /// while never extending grace on large-RAM hosts whose available fraction dropped below 20%.
    fn headroom_scale(&self, mem_info: Option<(u64, u64)>) -> f64 {
        if self.under_memory_pressure(mem_info) {
            return 1.0;
        }
        match mem_info {
            Some((avail_mb, _)) if avail_mb >= self.cfg.k("HEADROOM_MB").max(0.0) as u64 => 2.0,
            _ => 1.0,
        }
    }

    /// The simulator's memory-pressure event: touched when an app goes to the background under genuine
    /// memory pressure (`MemAvailable < WARN_AVAIL_MB` or `< 20%` of `MemTotal`), at most every `WARN_EVERY` s.
    fn memory_warning(&mut self, mem_info: Option<(u64, u64)>, now: f64) {
        if !self.cfg.warn || now - self.warned < self.cfg.k("WARN_EVERY") {
            return;
        }
        if !self.under_memory_pressure(mem_info) {
            return;
        }
        self.warned = now;
        let Ok(c) = std::ffi::CString::new(self.cfg.data.join("var/run/memory_warning_simulation").into_os_string().into_encoded_bytes()) else { return };
        // SAFETY: a valid path; NULL times means now
        if unsafe { libc::utimes(c.as_ptr(), std::ptr::null()) } == 0 {
            info!("memory warning");
        }
    }

    fn grace(&self, exe: &str, base: f64) -> f64 {
        self.cfg.k("MAX").min(base * 2f64.powi(self.kills.get(exe).copied().unwrap_or(0)))
    }

    /// Records a CPU sample; true when the process used under CPU_IDLE s over the last CPU_WIN s
    fn cpu_idle(&mut self, key: Key, now: f64, cpu: f64) -> bool {
        let h = &mut self.seen.entry(key).or_default().cpu;
        h.push((now, cpu));
        while h.len() > 2 && h[1].0 <= now - CPU_WIN {
            h.remove(0);
        }
        h[0].0 <= now - CPU_WIN + POLL && cpu - h[0].1 < CPU_IDLE
    }

    /// CPU samples only (--status samples CPU_WIN first)
    pub fn sample(&mut self, w: &mut dyn World) {
        for (dpid, p) in w.procs() {
            let t = w.now();
            self.cpu_idle((dpid, p.start.to_bits()), t, p.cpu);
        }
    }

    /// Relaunched soon after its kill: something needs it, its grace doubles
    fn came_back(&mut self, procs: &Procs) {
        for (_, p) in procs {
            let Some(&k) = self.killed_at.get(&p.exe) else { continue };
            if p.start >= k + RELAUNCH {
                self.killed_at.remove(&p.exe);
            }
            if !(k < p.start && p.start < k + RELAUNCH) {
                continue;
            }
            self.killed_at.remove(&p.exe);
            let n = *self.kills.entry(p.exe.clone()).and_modify(|n| *n += 1).or_insert(1);
            let name = name_of(&p.exe);
            if p.start < k + self.cfg.k("INSTANT") && !p.exe.contains(".app/") && !p.exe.contains(".appex/") {
                let i = *self.instant.entry(p.exe.clone()).and_modify(|n| *n += 1).or_insert(1);
                if i >= 2 && self.cfg.resident.insert(name.to_string()) {
                    info!("{name} is in use (back at once twice): kept from now on");
                }
            }
            info!("{name} came back {:.0} s after its kill; grace now x{}", p.start - k, 1u64 << n.min(63));
        }
    }

    /// One sweep: reclaims what is due (status: prints what would be and when). Returns the Linux pids killed.
    pub fn sweep(&mut self, w: &mut dyn World, verbose: bool, status: bool) -> Vec<i64> {
        let now = w.now();
        let (susp, js, procs) = (w.marks(false), w.marks(true), w.procs());
        self.came_back(&procs);
        let live: HashSet<Key> = procs.iter().map(|(d, p)| (*d, p.start.to_bits())).collect();
        self.seen.retain(|k, _| live.contains(k));
        self.deprioritized.retain(|k| live.contains(k));
        self.soft_deprioritized.retain(|k| live.contains(k));
        self.bg_app_idle.retain(|k| live.contains(k));
        self.paused.retain(|k| live.contains(k));
        if self.plists.len() > 256 {
            self.plists.clear();
        }
        if self.runner.len() > 256 {
            self.runner.clear();
        }
        if self.passkit_apps.len() > 256 {
            self.passkit_apps.clear();
        }
        let mut rows = vec![];
        for (dpid, p) in procs {
            let key = (dpid, p.start.to_bits());
            // (a mark older than the process is a reused pid's)
            let mark = |m: &Marks| m.get(&dpid).filter(|m| m.0 + 1.0 >= p.start).cloned();
            let (sm, jm, idle) = (mark(&susp), mark(&js), self.cpu_idle(key, now, p.cpu));
            // #409: match against full executable path so entries like "Spotlight.app" match cleanly.
            if !self.cfg.parked.iter().any(|k| p.exe.contains(k.as_str())) {
                rows.push(Row { dpid, lpid: p.lpid, exe: p.exe, start: p.start, key, sm, jm, idle });
            }
        }
        // Issue #71: exempt all `x86sim spawn` staged host binaries (both `.app` bundles under
        // `/tmp/x86sim-spawn-*`, `X86SIM_SPAWN_NO_BUNDLE=1` flat files, and `com.darwinkit.spawn.*`
        // bundles) from app reclamation, daemon idle-exit, SIGSTOP pausing, and CPU deprioritization.
        let mut spawn_keys: HashSet<Key> = HashSet::new();
        for r in &rows {
            if is_spawn_staged_app(&r.exe)
                || (r.exe.contains(".app/") && self.bundle_id(&r.exe).is_some_and(|b| b.starts_with("com.darwinkit.spawn.")))
            {
                spawn_keys.insert(r.key);
            }
        }
        let mut app_rows: Vec<usize> = (0..rows.len())
            .filter(|&i| {
                let r = &rows[i];
                r.exe.contains(".app/")
                    && !r.exe.contains(".appex/")
                    && !has_any(&r.exe, NEVER)
                    && !spawn_keys.contains(&r.key)
            })
            .collect();
        // issue #60: no app is reclaimed while a UI test's runner lives (Apple's simulator has no jetsam in a test)
        let runners: Vec<usize> = app_rows.iter().copied().filter(|&i| self.test_runner(&rows[i].exe)).collect();
        app_rows.retain(|i| !runners.contains(i));
        let testing = !runners.is_empty();
        let mut fg_app = testing;
        let mut fg_passkit = false;
        if testing {
            for &i in &app_rows {
                self.seen.entry(rows[i].key).or_default().bg = None;
                if self.uses_passkit(&rows[i].exe) {
                    fg_passkit = true;
                }
            }
        }
        let judged: &[usize] = if testing { &[] } else { &app_rows };
        if !judged.is_empty() && now - self.front_asked > FRONT_EVERY {
            self.front_asked = now;
            w.ask_front(&judged.iter().map(|&i| rows[i].dpid).collect::<Vec<_>>());
        }
        let fs = w.front_state();
        let inp = mtime(&self.cfg.data.join("tmp/x86sim-input")).unwrap_or(0.0);
        // (not a UI service, background since, row)
        let mut apps: Vec<(bool, f64, usize)> = vec![];
        let mem_info = w.mem_info_mb();
        let headroom = self.headroom_scale(mem_info);
        for &i in judged {
            let r = &rows[i];
            let (back, fore) = self.app_view(r, r.sm.is_some(), r.jm.as_ref(), fs.as_ref(), r.start, now);
            let uisvc = has_any(&r.exe, UISVC);
            if back.is_empty() || !fore.is_empty() {
                let st = self.seen.entry(r.key).or_default();
                (st.bg, st.fg_seen) = (None, now);
                if !uisvc {
                    fg_app = true;
                    if self.uses_passkit(&r.exe) {
                        fg_passkit = true;
                    }
                }
                continue;
            }
            if self.seen.get(&r.key).is_none_or(|s| s.bg.is_none()) {
                self.memory_warning(mem_info, now);
            }
            let st = self.seen.entry(r.key).or_default();
            let since = *st.bg.get_or_insert(r.sm.as_ref().map_or(now, |m| m.0));
            st.why = back.join(", ");
            st.uisvc |= uisvc;
            apps.push((!st.uisvc, since, i));
        }
        // most recently backgrounded first; UI services last (stable, as seen)
        apps.sort_by(|a, b| (b.0, b.1).partial_cmp(&(a.0, a.1)).unwrap_or(std::cmp::Ordering::Equal));
        let mut due: Vec<(usize, String)> = vec![];
        for (n, &(_, since, i)) in apps.iter().enumerate() {
            let r = &rows[i];
            let Some(st) = self.seen.get(&r.key) else { continue };
            let knob = match (st.uisvc, (n as f64) < self.cfg.k("KEEP")) {
                (true, _) => "UISVC",
                (_, true) => "LAST",
                _ => "APP",
            };
            let base = self.cfg.k(knob) * if st.uisvc { 1.0 } else { headroom };
            let g = self.grace(&r.exe, base);
            // touched or typed while this app was in front: kept INPUT s
            let used = inp != 0.0 && now - inp < self.cfg.k("INPUT") && st.fg_seen >= inp - 2.0 * POLL;
            if now - since > g && !used {
                due.push((i, format!("app in the background {:.0} s ({})", now - since, st.why)));
            } else if status {
                println!("  app    {:<40} {:5.0} s of {g:.0} ({}){}", name_of(&r.exe), now - since, st.why, if used { ", in use" } else { "" });
            }
        }
        let mut killed: Vec<(i64, i64, String, String)> = vec![];
        if !due.is_empty() && !status {
            // right before the kill: RunningBoard's and SpringBoard's view again, fresh; anything in front now is kept
            let pids: Vec<i64> = due.iter().map(|d| rows[d.0].dpid).collect();
            let dumps: Vec<(i64, String)> = due.iter().filter_map(|d| Some((rows[d.0].dpid, self.bundle_id(&rows[d.0].exe)?))).collect();
            self.front_asked = w.now();
            let fresh = w.wait_front(&pids, &dumps);
            let (susp2, js2) = (w.marks(false), w.marks(true));
            for (i, why) in due {
                let r = &rows[i];
                let s0 = w.start_of(r.lpid);
                let sm2 = susp2.get(&r.dpid).is_some_and(|m| m.0 + 1.0 >= s0);
                let (back, fore) = self.app_view(r, sm2, js2.get(&r.dpid).filter(|m| m.0 + 1.0 >= s0), fresh.as_ref(), s0, w.now());
                // without a fresh answer only the Linux-side signals count (issue #60)
                if fresh.is_none() && fore.is_empty() && back.is_empty() {
                    continue;
                }
                if !fore.is_empty() || back.is_empty() {
                    let what = if fore.is_empty() { "no background signal any more".into() } else { format!("foreground ({})", fore.join(", ")) };
                    info!("kept {} (pid {}): {what}", name_of(&r.exe), r.dpid);
                    self.seen.entry(r.key).or_default().bg = None;
                    continue;
                }
                // killed on RunningBoard's view alone: its full state, for the log
                if !(sm2 || back.iter().any(|b| b == "darwin bg" || b.starts_with("role"))) {
                    let d = fresh.as_ref().and_then(|f| f.dumps.get(&r.dpid)).map(|v| v.join(" ")).unwrap_or_default();
                    let flat: String = d.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(4000).collect();
                    info!("{} (pid {}) state: {}", name_of(&r.exe), r.dpid, if flat.is_empty() { "-" } else { &flat });
                }
                killed.push((r.lpid, r.dpid, r.exe.clone(), why));
            }
        }
        if fg_app {
            self.last_fg_at = Some(now);
        }
        // HOT's long grace is for app opens and post-terminate lifecycle (uninstall/reinstall in headless CI
        // where HID input files are never touched): keep warm for IDLE_HOT after the last foreground app, and
        // give all idle-exit daemons an IDLE cooldown after fg_app drops to false so terminate never triggers
        // an immediate SIGKILL wave (issue #91).
        let last_activity = self.last_fg_at.map_or(inp.max(self.start), |t| inp.max(self.start).max(t));
        let warm = now - last_activity < self.cfg.k("IDLE_HOT");
        let fg_cooldown = !fg_app && self.last_fg_at.is_some_and(|t| now - t < self.cfg.k("IDLE"));
        // Inv 174 (J5): while a foreground app owns the display, demote confirmed non-frontmost
        // background `.app/` processes to reversible SCHED_IDLE (restoring SCHED_OTHER immediately
        // if the app returns to foreground or no foreground app is active).
        let bg_app_keys: HashSet<Key> = apps.iter().map(|&(_, _, i)| rows[i].key).collect();
        let host_apps = app_rows.iter().any(|&i| !has_any(&rows[i].exe, UISVC));
        let keep_passkit = self.cfg.enable_passkit || fg_passkit;
        let mut daemon_due: Vec<(usize, f64, bool, String)> = vec![];
        for (row_idx, r) in rows.iter().enumerate() {
            if spawn_keys.contains(&r.key) {
                continue;
            }
            if self.cfg.bg_cpu && !status && !testing {
                if fg_app
                    && bg_app_keys.contains(&r.key)
                    && !INTERACTIVE_CRITICAL.contains(&name_of(&r.exe))
                {
                    if self.bg_app_idle.insert(r.key) || !r.idle {
                        w.set_sched_idle(r.lpid);
                    }
                } else if self.bg_app_idle.remove(&r.key) {
                    w.restore_sched_other(r.lpid);
                }
            }
            if self.cfg.bg_pause && !status {
                let pause_now = fg_app && self.cfg.should_pause_daemon(&r.exe, keep_passkit);
                if pause_now {
                    if !self.paused.contains(&r.key) && w.pause(r.lpid) {
                        self.paused.insert(r.key);
                        info!("paused {} (pid {}, foreground app active)", name_of(&r.exe), r.dpid);
                    }
                    continue;
                }
                if self.paused.remove(&r.key) && w.resume(r.lpid) {
                    let why = if !fg_app { "no foreground app" } else { "PassKit/keep-daemon active" };
                    info!("resumed {} (pid {}, {why})", name_of(&r.exe), r.dpid);
                }
            }
            if self.cfg.bg_cpu && !status && is_background_cpu(&r.exe) && (self.deprioritized.insert(r.key) || !r.idle) {
                w.deprioritize(r.lpid);
            } else if self.cfg.soft_nice > 0
                && fg_app
                && !status
                && is_soft_background_cpu(&r.exe)
                && (self.soft_deprioritized.insert(r.key) || !r.idle)
            {
                w.deprioritize_nice(r.lpid, self.cfg.soft_nice);
            }
            if r.exe.contains(".appex/") {
                if (self.cfg.webkit_with_app && r.exe.contains("com.apple.WebKit.") && host_apps) || has_any(&r.exe, NEVER_EXT) {
                    continue;
                }
                if let Some(sm) = r.sm.as_ref().filter(|sm| now - sm.0 > self.grace(&r.exe, self.cfg.k("EXT"))) {
                    if !self.debugged(r.dpid, r.start) {
                        killed.push((r.lpid, r.dpid, r.exe.clone(), format!("extension suspended {:.0} s", now - sm.0)));
                    }
                }
                continue;
            }
            let Some(jm) = r.jm.as_ref().filter(|j| j.1.len() >= 2) else { continue };
            let (dirty, name) = (jm.1[1], name_of(&r.exe));
            let idle_exit = dirty & 2 != 0 || self.cfg.demand.contains(name) || (self.cfg.xpc_idle && r.exe.contains(".xpc/"));
            if r.exe.contains(".app/") || !self.cfg.daemons || self.cfg.resident.contains(name) || dirty & 1 == 0 || !idle_exit {
                continue;
            }
            let st = self.seen.entry(r.key).or_default();
            let dirty_ok = self.cfg.dirty_ok.contains(name);
            if !r.idle || (dirty & 4 != 0 && !dirty_ok) {
                st.clean = None;
                continue;
            }
            // clean since its last dirty flip and since it was seen idle
            let since = jm.0.max(*st.clean.get_or_insert(now));
            let base = match (dirty & 4 != 0, fg_app || fg_cooldown || (self.cfg.hot.contains(name) && warm)) {
                (true, _) => self.cfg.k("DIRTY_IDLE").max(if fg_app || fg_cooldown { self.cfg.k("IDLE_HOT") } else { 0.0 }),
                (false, true) => self.cfg.k("IDLE_HOT"),
                (false, false) => self.cfg.k("IDLE"),
            };
            let g = self.grace(&r.exe, base);
            if now - since > g {
                daemon_due.push((row_idx, jm.0, dirty_ok, format!("daemon {} and idle {:.0} s", if dirty & 4 != 0 { "dirty" } else { "clean" }, now - since)));
            } else if status {
                println!("  daemon {name:<40} {:5.0} s of {g:.0}", now - since);
            }
        }
        if status {
            println!("  foreground app: {fg_app}{}", if testing { " (a UI test runs: no app is reclaimed)" } else { "" });
            return vec![];
        }
        if !daemon_due.is_empty() {
            // Re-check jetsam dirty marks & PID identity right before killing idle-exit daemons to close the
            // TOCTOU window where an uninstall/install RPC woke a daemon mid-sweep (issue #91).
            let js_fresh = w.marks(true);
            for (i, orig_mtime, dirty_ok, why) in daemon_due {
                let r = &rows[i];
                let s0 = w.start_of(r.lpid);
                if s0 > 0.0 && (s0 - r.start).abs() > 1.0 {
                    continue;
                }
                let Some(fresh_jm) = js_fresh.get(&r.dpid).filter(|m| m.0 + 1.0 >= r.start) else {
                    continue;
                };
                let mtime_advanced = fresh_jm.0 > orig_mtime;
                let flipped_dirty = !dirty_ok && fresh_jm.1.get(1).is_some_and(|&d| d & 4 != 0);
                if mtime_advanced || flipped_dirty {
                    if let Some(st) = self.seen.get_mut(&r.key) {
                        st.clean = None;
                    }
                    info!("kept {} (pid {}): jetsam mark updated mid-sweep", name_of(&r.exe), r.dpid);
                    continue;
                }
                killed.push((r.lpid, r.dpid, r.exe.clone(), why));
            }
        }
        let mut done = vec![];
        for (lpid, dpid, exe, why) in &killed {
            if w.kill(*lpid) {
                self.killed_at.insert(exe.clone(), w.now());
                info!("killed {} (pid {dpid}, {why})", name_of(exe));
                done.push(*lpid);
            }
        }
        self.last_active = fg_app || !warm || !self.paused.is_empty() || !killed.is_empty();
        if verbose {
            println!("{} suspended, {} tracked, {} killed", susp.len(), js.len(), killed.len());
        }
        done
    }
    /// Resumes any daemons currently SIGSTOP-paused by this jetsam instance (used on graceful shutdown).
    pub fn resume_all_paused(&mut self, w: &mut dyn World) {
        if self.paused.is_empty() {
            return;
        }
        let procs = w.procs();
        for (dpid, p) in procs {
            let key = (dpid, p.start.to_bits());
            if self.paused.remove(&key) {
                let _ = w.resume(p.lpid);
            }
        }
        self.paused.clear();
    }
}

static JETSAM_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn jetsam_sig_handler(_: libc::c_int) {
    JETSAM_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `x86sim ctl jetsam [--once] [-v] [--status]`
pub fn run(once: bool, verbose: bool, status: bool) -> anyhow::Result<()> {
    if env("X86SIM_JETSAM").as_deref() == Some("0") {
        return Ok(());
    }
    let mut cfg = Config::from_env()?;
    if once {
        cfg.bg_pause = false;
    }
    let start = now();
    let mut w = Live::new(cfg.clone(), start);
    let mut j = Jetsam::new(cfg, start);
    if status {
        while now() < start + CPU_WIN + POLL {
            j.sample(&mut w);
            std::thread::sleep(Duration::from_secs_f64(POLL));
        }
        j.sweep(&mut w, false, true);
        return Ok(());
    }
    JETSAM_STOP.store(false, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: async-signal-safe atomic store handler installed for graceful SIGSTOP cleanup on exit.
    unsafe {
        libc::signal(libc::SIGTERM, jetsam_sig_handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, jetsam_sig_handler as *const () as libc::sighandler_t);
    }
    loop {
        j.sweep(&mut w, verbose, false);
        if once || JETSAM_STOP.load(std::sync::atomic::Ordering::Relaxed) {
            j.resume_all_paused(&mut w);
            return Ok(());
        }
        let steps = if j.last_active { ACTIVE_POLL_STEPS } else { IDLE_POLL_STEPS };
        for _ in 0..steps {
            if JETSAM_STOP.load(std::sync::atomic::Ordering::Relaxed) {
                j.resume_all_paused(&mut w);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ---- a recorded scenario (tests, the old-vs-new oracle) ----

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `--simulate FILE`: {"start": T, "sweeps": [Sweep]}; the rest (Info.plists, debug sockets, simaudio's marks, the
/// input mark) is read for real. Prints the log, then "sweep N killed: [lpids]" after each sweep.
#[derive(Deserialize)]
struct Scenario {
    start: Option<f64>,
    sweeps: Vec<Sweep>,
}

#[derive(Deserialize, Clone)]
struct Sweep {
    now: f64,
    /// [dpid, lpid, exe, start, cpu]
    procs: Vec<(i64, i64, String, f64, f64)>,
    /// [pid, mtime] (absent: the real directory)
    susp: Option<Vec<(i64, f64)>>,
    /// [pid, mtime, fields]
    jetsam: Option<Vec<(i64, f64, Vec<i64>)>>,
    #[serde(default)]
    front: Option<Front>,
    /// absent: as front
    #[serde(default, deserialize_with = "present")]
    fresh: Option<Option<Front>>,
    #[serde(default)]
    start_of: HashMap<String, f64>,
    #[serde(default)]
    status: bool,
    #[serde(default)]
    verbose: bool,
}

struct Simulated {
    cfg: Config,
    s: Sweep,
    killed: Vec<i64>,
}

impl World for Simulated {
    fn now(&mut self) -> f64 {
        self.s.now
    }

    fn procs(&mut self) -> Procs {
        self.s.procs.iter().map(|p| (p.0, Proc { lpid: p.1, exe: p.2.clone(), start: p.3, cpu: p.4 })).collect()
    }

    fn marks(&mut self, jetsam: bool) -> Marks {
        match (jetsam, &self.s.susp, &self.s.jetsam) {
            (false, Some(m), _) => m.iter().map(|m| (m.0, (m.1, Vec::new()))).collect(),
            (true, _, Some(m)) => m.iter().map(|m| (m.0, (m.1, m.2.clone()))).collect(),
            _ => read_marks(if jetsam { &self.cfg.jdir } else { &self.cfg.dir }, jetsam),
        }
    }

    fn ask_front(&mut self, _: &[i64]) {}

    fn front_state(&mut self) -> Option<Front> {
        self.s.front.clone()
    }

    fn wait_front(&mut self, _: &[i64], _: &[(i64, String)]) -> Option<Front> {
        self.s.fresh.clone().unwrap_or_else(|| self.s.front.clone())
    }

    fn start_of(&mut self, lpid: i64) -> f64 {
        self.s.start_of.get(&lpid.to_string()).copied().or_else(|| self.s.procs.iter().find(|p| p.1 == lpid).map(|p| p.3)).unwrap_or(0.0)
    }

    fn kill(&mut self, lpid: i64) -> bool {
        self.killed.push(lpid);
        true
    }
}

pub fn simulate(path: &Path) -> anyhow::Result<()> {
    let sc: Scenario = serde_json::from_slice(&std::fs::read(path)?)?;
    let cfg = Config::from_env()?;
    let mut j = Jetsam::new(cfg.clone(), sc.start.unwrap_or_else(now));
    for (n, s) in sc.sweeps.into_iter().enumerate() {
        let (verbose, status) = (s.verbose, s.status);
        let mut w = Simulated { cfg: cfg.clone(), s, killed: Vec::new() };
        j.sweep(&mut w, verbose, status);
        println!("sweep {n} killed: [{}]", w.killed.iter().map(i64::to_string).collect::<Vec<_>>().join(", "));
    }
    Ok(())
}

/// `--front`: openurl's last answer for this device, parsed (JSON; null when none or stale)
pub fn front_json() -> anyhow::Result<String> {
    Ok(serde_json::to_string(&front_state(&Config::from_env()?.front(), 0.0))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_answer_parsed() {
        let f = parse_front("com.apple.Maps\npid 7 1 4 0\ndump 7 state <RBS| task:running\n  endowments: x>\ndump 7 bks 8 (null)\npid 8 0 3\nlayout 2 a b\nlayout -1 c\npid x 1 2 3\n");
        assert_eq!(f.front.as_deref(), Some("com.apple.Maps"));
        assert_eq!(f.pids.get(&7), Some(&(1, 4, 0)));
        assert_eq!(f.pids.get(&8), Some(&(0, 3, -1)));
        assert_eq!(f.dumps[&7].len(), 3);
        assert_eq!(f.dumps[&7][1], "endowments: x>");
        assert_eq!(f.layout, Some(["a", "b"].iter().map(|s| s.to_string()).collect()));
        assert_eq!(parse_front("?\n").front, None);
    }

    #[test]
    fn names() {
        assert_eq!(name_of("/Volumes/SystemRoot/x/Foo.app/Foo"), "Foo");
        assert_eq!(name_of("/usr/libexec/trustd/"), "trustd");
        assert_eq!(host_path("/Volumes/SystemRoot/a/b"), "/a/b");
    }

    #[test]
    fn background_cpu_classifier_matches_extraction_and_siri_only() {
        for exe in [
            "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService",
            "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.privileged.xpc/STExtractionService.privileged",
            "STExtractionSer",
            "/System/Library/PrivateFrameworks/StreamingZip.framework/XPCServices/com.apple.StreamingUnzipService.xpc/com.apple.StreamingUnzipService",
            "/System/Library/PrivateFrameworks/StreamingZip.framework/XPCServices/com.apple.StreamingUnzipService.xpc/StreamingUnzipService",
            "StreamingUnzipS",
            "/System/Library/PrivateFrameworks/MobileAssetDaemon.framework/XPCServices/com.apple.MobileAsset.DownloadService.Builtin.xpc/com.apple.MobileAsset.DownloadService.Builtin",
            "/usr/libexec/mobileassetd",
            "/usr/libexec/assetsubscriptiond",
            "assetsubscripti",
            "/System/Library/PrivateFrameworks/EmbeddedAcousticRecognition.framework/XPCServices/com.apple.siri.embeddedspeech.xpc/com.apple.siri.embeddedspeech",
            "/usr/libexec/localspeechrecognition",
            "/usr/libexec/biomed",
            "/usr/libexec/passd",
            "/usr/libexec/financed",
        ] {
            assert!(is_background_cpu(exe), "expected background cpu match for {exe}");
        }
        for exe in [
            "/var/containers/Bundle/Application/X/Qualification.app/Qualification",
            "/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            "/usr/libexec/backboardd",
            "/System/Library/CoreServices/InputUI.app/InputUI",
            "/usr/libexec/assistantd",
            "/usr/libexec/nsurlsessiond",
            "/Volumes/SystemRoot/host/iosurfaced/arm64/iosurfaced",
            "/Volumes/SystemRoot/host/metalhostd/arm64/metalhostd",
        ] {
            assert!(!is_background_cpu(exe), "foreground/core process must not be deprioritized: {exe}");
        }
    }

    #[test]
    fn extraction_helper_classifier_matches_only_private_extractors() {
        for exe in [
            "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService",
            "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.privileged.xpc/STExtractionService.privileged",
            "STExtractionSer",
            "/System/Library/PrivateFrameworks/StreamingZip.framework/XPCServices/com.apple.StreamingUnzipService.xpc/StreamingUnzipService",
            "/System/Library/PrivateFrameworks/StreamingZip.framework/XPCServices/com.apple.StreamingUnzipService.xpc/com.apple.StreamingUnzipService",
            "/System/Library/PrivateFrameworks/StreamingZip.framework/XPCServices/com.apple.StreamingUnzipService.privileged.xpc/com.apple.StreamingUnzipService.privileged",
        ] {
            assert!(is_extraction_helper(exe), "expected extraction helper match for {exe}");
        }
        for exe in [
            "/usr/libexec/mobileassetd",
            "/usr/libexec/assetsubscriptiond",
            "/usr/libexec/nsurlsessiond",
            "/usr/libexec/assistantd",
            "/System/Library/TextInput/kbd",
            "/var/containers/Bundle/Application/X/Qualification.app/Qualification",
            "/System/Library/CoreServices/SpringBoard.app/SpringBoard",
            "/usr/libexec/backboardd",
        ] {
            assert!(!is_extraction_helper(exe), "MachServices daemon or app must never be SIGSTOP-paused: {exe}");
        }
    }

    #[test]
    fn cmdline_exe_unwraps_arm64host_and_keeps_direct_argv0() {
        assert_eq!(
            cmdline_exe(b"/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService\0--flag\0"),
            "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService"
        );
        assert_eq!(
            cmdline_exe(b"/opt/x86sim/darling/usr/libexec/darling/arm64host\0/Volumes/SystemRoot/rt/STExtractionService.xpc/STExtractionService\0"),
            "/Volumes/SystemRoot/rt/STExtractionService.xpc/STExtractionService"
        );
        assert_eq!(cmdline_exe(b""), "");
    }

    struct MockWorld {
        now: f64,
        procs: Procs,
        deprioritized: Vec<i64>,
        soft_deprioritized: Vec<(i64, i32)>,
        paused: Vec<i64>,
        resumed: Vec<i64>,
    }

    impl World for MockWorld {
        fn now(&mut self) -> f64 {
            self.now
        }
        fn procs(&mut self) -> Procs {
            self.procs.clone()
        }
        fn marks(&mut self, _jetsam: bool) -> Marks {
            HashMap::new()
        }
        fn ask_front(&mut self, _pids: &[i64]) {}
        fn front_state(&mut self) -> Option<Front> {
            None
        }
        fn wait_front(&mut self, _pids: &[i64], _dumps: &[(i64, String)]) -> Option<Front> {
            None
        }
        fn start_of(&mut self, _lpid: i64) -> f64 {
            0.0
        }
        fn kill(&mut self, _lpid: i64) -> bool {
            false
        }
        fn deprioritize(&mut self, lpid: i64) {
            self.deprioritized.push(lpid);
        }
        fn deprioritize_nice(&mut self, lpid: i64, nice: i32) {
            self.soft_deprioritized.push((lpid, nice));
        }
        fn pause(&mut self, lpid: i64) -> bool {
            self.paused.push(lpid);
            true
        }
        fn resume(&mut self, lpid: i64) -> bool {
            self.resumed.push(lpid);
            true
        }
    }

    #[test]
    fn sweep_deprioritizes_active_extraction_and_reapplies_until_idle() {
        let cfg = Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, ..Default::default() };
        let mut j = Jetsam::new(cfg, 100.0);
        let ext = "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService".to_string();
        let app = "/var/containers/Bundle/Application/X/Qualification.app/Qualification".to_string();
        let mut w = MockWorld {
            now: 100.0,
            procs: vec![
                (10, Proc { lpid: 11077, exe: ext.clone(), start: 90.0, cpu: 1.0 }),
                (11, Proc { lpid: 12309, exe: app.clone(), start: 95.0, cpu: 5.0 }),
            ],
            deprioritized: vec![],
            soft_deprioritized: vec![],
            paused: vec![],
            resumed: vec![],
        };
        // First sweep: STExtractionService deprioritized; Qualification untouched.
        j.sweep(&mut w, false, false);
        assert_eq!(w.deprioritized, vec![11077]);

        // While actively burning CPU (+4.0s CPU over 4s), re-applied to catch newly spawned worker threads.
        w.now = 104.0;
        w.procs[0].1.cpu = 5.0;
        j.sweep(&mut w, false, false);
        assert_eq!(w.deprioritized, vec![11077, 11077]);

        // Once CPU-idle over CPU_WIN (10s), no further deprioritize syscalls.
        w.now = 115.0;
        w.procs[0].1.cpu = 5.0;
        j.sweep(&mut w, false, false);
        assert_eq!(w.deprioritized, vec![11077, 11077]);

        // Dry-run status mode and bg_cpu=false never deprioritize.
        let mut j_off = Jetsam::new(Config { knobs: KNOBS.into_iter().collect(), bg_cpu: false, ..Default::default() }, 100.0);
        w.deprioritized.clear();
        w.now = 120.0;
        w.procs[0].1.cpu = 10.0;
        j_off.sweep(&mut w, false, false);
        assert!(w.deprioritized.is_empty());
        let mut j_st = Jetsam::new(Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, ..Default::default() }, 100.0);
        j_st.sweep(&mut w, false, true);
        assert!(w.deprioritized.is_empty());
    }

    #[test]
    fn sweep_pauses_extraction_during_foreground_app_and_resumes_when_idle() {
        let cfg = Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, bg_pause: true, ..Default::default() };
        let mut j = Jetsam::new(cfg, 100.0);
        let ext = "/System/Library/PrivateFrameworks/StreamingExtractor.framework/XPCServices/STExtractionService.xpc/STExtractionService".to_string();
        let ma = "/usr/libexec/mobileassetd".to_string();
        let app = "/var/containers/Bundle/Application/X/Qualification.app/Qualification".to_string();
        let mut w = MockWorld {
            now: 100.0,
            procs: vec![
                (10, Proc { lpid: 11077, exe: ext, start: 90.0, cpu: 1.0 }),
                (11, Proc { lpid: 11050, exe: ma, start: 85.0, cpu: 0.5 }),
                (12, Proc { lpid: 12309, exe: app.clone(), start: 95.0, cpu: 5.0 }),
            ],
            deprioritized: vec![],
            soft_deprioritized: vec![],
            paused: vec![],
            resumed: vec![],
        };
        // Foreground app active: STExtractionService paused once; mobileassetd deprioritized but never paused.
        j.sweep(&mut w, false, false);
        assert_eq!(w.paused, vec![11077]);
        assert!(w.resumed.is_empty());
        assert_eq!(w.deprioritized, vec![11050]);

        // Subsequent sweep while app stays foreground: no duplicate SIGSTOP.
        w.now = 102.0;
        j.sweep(&mut w, false, false);
        assert_eq!(w.paused, vec![11077]);
        assert!(w.resumed.is_empty());

        // Foreground app exits: STExtractionService resumed via SIGCONT and demoted to SCHED_IDLE.
        w.now = 104.0;
        w.procs.retain(|(dpid, _)| *dpid != 12);
        j.sweep(&mut w, false, false);
        assert_eq!(w.resumed, vec![11077]);
        assert!(w.deprioritized.contains(&11077));

        // Dry-run status mode never pauses or resumes.
        w.paused.clear();
        w.resumed.clear();
        w.procs.push((12, Proc { lpid: 12309, exe: app, start: 105.0, cpu: 1.0 }));
        w.now = 106.0;
        j.sweep(&mut w, false, true);
        assert!(w.paused.is_empty() && w.resumed.is_empty());
    }

    #[test]
    fn scene_settle_knob_and_housekeeping_daemons_protect_dense_launches() {
        let mut knobs: HashMap<&'static str, f64> = KNOBS.into_iter().collect();
        knobs.insert("SCENE_SETTLE", 60.0);
        let cfg = Config { knobs, bg_cpu: true, bg_pause: true, ..Default::default() };
        let mut j = Jetsam::new(cfg, 100.0);

        // Launching app with (scenes=0, vis=1) at 35s age stays foreground when SCENE_SETTLE=60s,
        // then becomes "no visible scene" once age exceeds 60s.
        let mut front = Front::default();
        front.pids.insert(42, (1, 0, 0));
        let row = Row {
            dpid: 42,
            lpid: 4200,
            exe: "/var/containers/Bundle/Application/X/Qualification.app/Qualification".into(),
            start: 100.0,
            key: (42, 1000),
            sm: None,
            jm: None,
            idle: false,
        };
        let (back_35, fore_35) = j.app_view(&row, false, None, Some(&front), 100.0, 135.0);
        assert!(back_35.is_empty(), "expected launching protection at 35s, got {back_35:?}");
        assert!(fore_35.iter().any(|s| s == "launching"));

        let (back_65, _) = j.app_view(&row, false, None, Some(&front), 100.0, 165.0);
        assert!(back_65.iter().any(|s| s == "no visible scene"));

        // diagnosticd and kbd stay at normal SCHED_OTHER priority (never SCHED_IDLE or SIGSTOP-paused)
        // because kbd is a synchronous foreground typing responder and stalled diagnosticd blocks os_log senders.
        assert!(!is_background_cpu("/usr/libexec/diagnosticd"));
        assert!(!is_background_cpu("/System/Library/TextInput/kbd"));
        assert!(!is_extraction_helper("/usr/libexec/diagnosticd"));
        assert!(!is_extraction_helper("/System/Library/TextInput/kbd"));
        // Pure background housekeeping daemons still get SCHED_IDLE without SIGSTOP.
        assert!(is_background_cpu("/System/Library/PrivateFrameworks/MediaRemote.framework/Support/mediaremoted"));
        assert!(!is_extraction_helper("/System/Library/PrivateFrameworks/MediaRemote.framework/Support/mediaremoted"));
        for exe in [
            "/usr/libexec/provjobd2204170",
            "/usr/libexec/managedappdistr",
            "/usr/libexec/managedappdistributiond",
        ] {
            assert!(is_background_cpu(exe), "expected background cpu match for {exe}");
            assert!(is_extraction_helper(exe), "expected unconditional SIGSTOP pause match for {exe}");
        }
        let default_cfg = Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, bg_pause: true, ..Default::default() };
        let passkit_cfg = Config { enable_passkit: true, ..default_cfg.clone() };
        let keep_cfg = Config {
            keep_daemons: ["passd", "financed"].into_iter().map(String::from).collect(),
            ..default_cfg.clone()
        };
        for exe in [
            "/System/Library/PrivateFrameworks/PassKitCore.framework/passd",
            "/System/Library/PrivateFrameworks/FinanceDaemon.framework/financed",
        ] {
            assert!(is_background_cpu(exe), "expected background cpu match for {exe}");
            assert!(is_passkit_daemon(exe), "expected passkit daemon match for {exe}");
            assert!(!is_extraction_helper(exe), "passd/financed must be configurable, not hardcoded in EXTRACTION_HELPERS: {exe}");
            assert!(default_cfg.should_pause_daemon(exe, false), "default fast CI mode pauses {exe}");
            assert!(!default_cfg.should_pause_daemon(exe, true), "auto-detected PassKit app keeps {exe} awake");
            assert!(!passkit_cfg.should_pause_daemon(exe, passkit_cfg.enable_passkit), "--passkit keeps {exe} awake");
            assert!(!keep_cfg.should_pause_daemon(exe, false), "X86SIM_KEEP_DAEMONS keeps {exe} awake");
        }
        assert!(passkit_cfg.should_pause_daemon("/usr/libexec/provjobd2204170", true));
        assert!(keep_cfg.should_pause_daemon("/usr/libexec/managedappdistr", false));
    }

    #[test]
    fn passkit_entitlement_autodetect_unpauses_passd_and_financed() {
        let tmp = std::env::temp_dir().join(format!("x86sim-passkit-test-{}", std::process::id()));
        let app_dir = tmp.join("WalletDemo.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let exe_path = app_dir.join("WalletDemo");
        std::fs::write(&exe_path, b"not-a-macho").unwrap();
        assert!(!app_has_passkit_entitlements(&exe_path));

        let xcent = app_dir.join("archived-expanded-entitlements.xcent");
        std::fs::write(&xcent, b"<plist><dict><key>com.apple.developer.in-app-payments</key><array/></dict></plist>").unwrap();
        assert!(app_has_passkit_entitlements(&exe_path));

        // Simulate switching from a normal foreground app (passd/financed paused) to the PassKit-entitled app (resumed!).
        let mut w = MockWorld {
            now: 20.0,
            procs: vec![
                (10, Proc { lpid: 1010, exe: "/var/containers/Bundle/Application/A/Plain.app/Plain".into(), start: 1.0, cpu: 2.0 }),
                (20, Proc { lpid: 1020, exe: "/System/Library/PrivateFrameworks/PassKitCore.framework/passd".into(), start: 1.0, cpu: 1.0 }),
                (21, Proc { lpid: 1021, exe: "/System/Library/PrivateFrameworks/FinanceDaemon.framework/financed".into(), start: 1.0, cpu: 1.0 }),
                (22, Proc { lpid: 1022, exe: "/usr/libexec/provjobd2204170".into(), start: 1.0, cpu: 1.0 }),
            ],
            deprioritized: vec![],
            soft_deprioritized: vec![],
            paused: vec![],
            resumed: vec![],
        };
        let cfg = Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, bg_pause: true, ..Default::default() };
        let mut j = Jetsam::new(cfg, 0.0);
        j.sweep(&mut w, false, false);
        assert_eq!(w.paused, vec![1020, 1021, 1022]);
        assert!(w.resumed.is_empty());

        // Foreground app is now WalletDemo.app with PassKit entitlement -> passd & financed resume (and stay SCHED_IDLE), provjobd stays paused.
        w.now = 22.0;
        w.procs[0] = (11, Proc { lpid: 1011, exe: exe_path.to_string_lossy().into_owned(), start: 21.0, cpu: 0.5 });
        j.sweep(&mut w, false, false);
        assert_eq!(w.resumed, vec![1020, 1021]);
        assert!(w.deprioritized.contains(&1020));
        assert!(w.deprioritized.contains(&1021));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sweep_soft_deprioritizes_secondary_daemons_only_during_foreground_app() {
        assert!(!is_soft_background_cpu("/usr/libexec/backboardd"));
        assert!(!is_soft_background_cpu("/System/Library/TextInput/kbd"));
        assert!(!is_soft_background_cpu("/usr/libexec/diagnosticd"));
    assert!(is_extraction_helper("/usr/libexec/nanotimekitcompaniond"));
    assert!(is_extraction_helper("nanotimekitcomp"));
    assert!(is_background_cpu("nanotimekitcomp"));
        assert!(!is_soft_background_cpu("/usr/libexec/runningboardd"));
        assert!(!is_soft_background_cpu("/usr/libexec/CoreSimulatorBridge"));
        assert!(!is_soft_background_cpu("/var/containers/Bundle/Application/X/Qualification.app/Qualification"));
        assert!(is_soft_background_cpu("/usr/libexec/logd"));
        assert!(is_soft_background_cpu("/usr/libexec/cfprefsd"));
        assert!(is_soft_background_cpu("/usr/libexec/accountsd"));

        let cfg = Config { knobs: KNOBS.into_iter().collect(), bg_cpu: true, bg_pause: true, soft_nice: 4, ..Default::default() };
        let mut j = Jetsam::new(cfg, 100.0);
        let mut w = MockWorld {
            now: 100.0,
            procs: vec![
                (10, Proc { lpid: 2001, exe: "/usr/libexec/logd".into(), start: 90.0, cpu: 1.0 }),
                (11, Proc { lpid: 2002, exe: "/usr/libexec/backboardd".into(), start: 90.0, cpu: 2.0 }),
            ],
            deprioritized: vec![],
            soft_deprioritized: vec![],
            paused: vec![],
            resumed: vec![],
        };
        // Cold boot / idle home (no foreground user app): zero soft deprioritization.
        j.sweep(&mut w, false, false);
        assert!(w.soft_deprioritized.is_empty());

        // Foreground app launches: secondary daemon logd gets SCHED_OTHER nice +4; backboardd & app stay nice 0.
        w.now = 102.0;
        w.procs.push((12, Proc {
            lpid: 2003,
            exe: "/var/containers/Bundle/Application/X/Qualification.app/Qualification".into(),
            start: 101.0,
            cpu: 1.0,
        }));
        j.sweep(&mut w, false, false);
        assert_eq!(w.soft_deprioritized, vec![(2001, 4)]);
    }

    #[test]
    fn meminfo_pressure_and_headroom_gating() {
        let sample = "MemTotal:        8082304 kB\nMemFree:          526336 kB\nMemAvailable:    4505600 kB\n";
        assert_eq!(parse_meminfo_mb(sample), Some((4400, 7892)));

        let cfg = Config { knobs: KNOBS.into_iter().collect(), warn: true, ..Default::default() };
        let j = Jetsam::new(cfg, 0.0);
        // 4.4 GB free out of 7.9 GB: NOT under memory pressure, and gets 2x background grace headroom.
        assert!(!j.under_memory_pressure(Some((4400, 7892))));
        assert_eq!(j.headroom_scale(Some((4400, 7892))), 2.0);
        // 1.2 GB free (< 1536 MB): under pressure, 1x grace.
        assert!(j.under_memory_pressure(Some((1200, 7892))));
        assert_eq!(j.headroom_scale(Some((1200, 7892))), 1.0);
        // 2.0 GB free out of 16 GB (< 20%): under pressure, 1x grace.
        assert!(j.under_memory_pressure(Some((2000, 16384))));
        assert_eq!(j.headroom_scale(Some((2000, 16384))), 1.0);
        // 4.0 GB free out of 32 GB (>= HEADROOM_MB but < 20%): under pressure, must NOT scale grace to 2x.
        assert!(j.under_memory_pressure(Some((4096, 32768))));
        assert_eq!(j.headroom_scale(Some((4096, 32768))), 1.0);
        // None (synthetic test worlds): preserves legacy pressure behavior.
        assert!(j.under_memory_pressure(None));
        assert_eq!(j.headroom_scale(None), 1.0);
    }

    #[test]
    fn live_sched_cache_skips_unchanged_and_invalidates_on_thread_or_pid_change() {
        let mut live = Live::new(Config::default(), 0.0);
        // Without proc_meta entry: never skips.
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 100.0));

        // Populate proc_meta (start_ticks=12345, num_threads=4) and record application.
        live.proc_meta.insert(4242, (12345, 4));
        live.record_sched_applied(4242, SCHED_KIND_DEPRIORITIZE, 19, 100.0);
        // Same kind/nice/start/threads within 30s -> skip /proc/<pid>/task scan.
        assert!(!live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 110.0));
        // Fewer threads (thread exited) -> still skip, and lowers watermark to 3.
        live.proc_meta.insert(4242, (12345, 3));
        assert!(!live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 112.0));
        // Thread count rebounds 3 -> 4 (new thread spawned after exit) -> reapply immediately.
        live.proc_meta.insert(4242, (12345, 4));
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 113.0));
        // Re-record at 4 threads, then spawn 5th -> reapply immediately.
        live.record_sched_applied(4242, SCHED_KIND_DEPRIORITIZE, 19, 113.0);
        live.proc_meta.insert(4242, (12345, 5));
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 114.0));
        // Reset threads back to 4, then check PID reuse (different start_ticks) -> reapply.
        live.proc_meta.insert(4242, (99999, 4));
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 116.0));
        // Original start_ticks, after 30s refresh window -> reapply.
        live.proc_meta.insert(4242, (12345, 4));
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 19, 143.5));
        // Different nice level or policy kind -> reapply immediately.
        assert!(live.should_apply_sched(4242, SCHED_KIND_SOFT_NICE, 10, 105.0));
        assert!(live.should_apply_sched(4242, SCHED_KIND_DEPRIORITIZE, 10, 105.0));
    }

    #[test]
    fn spawn_staged_app_is_never_reclaimed_or_demoted() {
        struct SpawnWorld {
            now: f64,
            procs: Procs,
            front: Front,
            jmarks: Marks,
            idled: Vec<i64>,
            deprioritized: Vec<i64>,
            soft_deprioritized: Vec<(i64, i32)>,
            paused: Vec<i64>,
        }
        impl World for SpawnWorld {
            fn now(&mut self) -> f64 { self.now }
            fn procs(&mut self) -> Procs { self.procs.clone() }
            fn marks(&mut self, jetsam: bool) -> Marks {
                if jetsam { self.jmarks.clone() } else { Marks::new() }
            }
            fn ask_front(&mut self, _: &[i64]) {}
            fn front_state(&mut self) -> Option<Front> { Some(self.front.clone()) }
            fn wait_front(&mut self, _: &[i64], _: &[(i64, String)]) -> Option<Front> { Some(self.front.clone()) }
            fn start_of(&mut self, _: i64) -> f64 { 0.0 }
            fn kill(&mut self, _: i64) -> bool { true }
            fn set_sched_idle(&mut self, lpid: i64) { self.idled.push(lpid); }
            fn restore_sched_other(&mut self, _: i64) {}
            fn deprioritize(&mut self, lpid: i64) { self.deprioritized.push(lpid); }
            fn deprioritize_nice(&mut self, lpid: i64, nice: i32) { self.soft_deprioritized.push((lpid, nice)); }
            fn pause(&mut self, lpid: i64) -> bool { self.paused.push(lpid); true }
        }
        // Create a real temp bundle outside `/tmp/x86sim-spawn-` to exercise the `com.darwinkit.spawn.*` plist fallback.
        let tmp_dir = std::env::temp_dir().join(format!("x86sim-jetsam-spawn-test-{}", std::process::id()));
        let custom_bundle = tmp_dir.join("CustomSpawn.app");
        std::fs::create_dir_all(&custom_bundle).unwrap();
        let plist_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.darwinkit.spawn.demo.1234</string></dict></plist>";
        std::fs::write(custom_bundle.join("Info.plist"), plist_xml).unwrap();
        let custom_exe = format!("{VIEW}{}/demo", custom_bundle.display());

        let flat_exe = "/Volumes/SystemRoot/tmp/dev/data/tmp/x86sim-spawn-f00ba7-test.kexe";
        assert!(!is_soft_background_cpu(flat_exe));

        let cfg = Config {
            knobs: KNOBS.into_iter().collect(),
            bg_cpu: true,
            bg_pause: true,
            soft_nice: 10,
            daemons: true,
            ..Default::default()
        };
        let mut j = Jetsam::new(cfg, 0.0);
        let mut w = SpawnWorld {
            now: 100.0,
            procs: vec![
                // 1) Bundled `x86sim spawn` test.kexe
                (101, Proc {
                    lpid: 5101,
                    exe: "/Volumes/SystemRoot/tmp/dev/data/tmp/x86sim-spawn-a1b2c3.app/test.kexe".into(),
                    start: 10.0,
                    cpu: 42.0,
                }),
                // 2) Flat `X86SIM_SPAWN_NO_BUNDLE=1` binary with idle-exit jetsam mark
                (103, Proc {
                    lpid: 5103,
                    exe: flat_exe.into(),
                    start: 10.0,
                    cpu: 1.0,
                }),
                // 3) Staged binary whose basename collides with PASSKIT_DAEMONS/BACKGROUND_CPU (`passd`)
                (104, Proc {
                    lpid: 5104,
                    exe: "/Volumes/SystemRoot/tmp/dev/data/tmp/x86sim-spawn-d4e5f6.app/passd".into(),
                    start: 10.0,
                    cpu: 1.0,
                }),
                // 4) Custom path bundle matched by `CFBundleIdentifier = com.darwinkit.spawn.*`
                (105, Proc {
                    lpid: 5105,
                    exe: custom_exe,
                    start: 10.0,
                    cpu: 1.0,
                }),
                // Foreground UIKit app (enables fg_app so bg_pause, soft_nice, and bg_app_idle all arm)
                (102, Proc {
                    lpid: 5102,
                    exe: "/var/containers/Bundle/Application/X/Foreground.app/Foreground".into(),
                    start: 20.0,
                    cpu: 5.0,
                }),
            ],
            front: Front {
                front: Some("com.apple.springboard".into()),
                layout: Some(["com.apple.springboard".to_string()].into_iter().collect()),
                pids: [(101, (0, 4, 0)), (102, (1, 4, 1)), (104, (0, 4, 0)), (105, (0, 4, 0))].into_iter().collect(),
                dumps: HashMap::new(),
            },
            jmarks: [(103, (15.0, vec![0, 3]))].into_iter().collect(),
            idled: vec![],
            deprioritized: vec![],
            soft_deprioritized: vec![],
            paused: vec![],
        };
        let exempt_lpids = [5101i64, 5103, 5104, 5105];
        for t in [100.0, 200.0, 400.0, 700.0] {
            w.now = t;
            let killed = j.sweep(&mut w, false, false);
            for pid in exempt_lpids {
                assert!(!killed.contains(&pid), "spawned pid {pid} killed at t={t}: {killed:?}");
                assert!(!w.idled.contains(&pid), "spawned pid {pid} SCHED_IDLE-demoted at t={t}");
                assert!(!w.deprioritized.contains(&pid), "spawned pid {pid} deprioritized at t={t}");
                assert!(!w.soft_deprioritized.iter().any(|&(p, _)| p == pid), "spawned pid {pid} soft-niced at t={t}");
                assert!(!w.paused.contains(&pid), "spawned pid {pid} SIGSTOP-paused at t={t}");
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn front_state_after_detects_atomic_rename_within_same_coarse_tick() {
        let dir = std::env::temp_dir().join(format!("x86sim-jetsam-front-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("x86sim-frontmost");
        std::fs::write(&out, "com.apple.springboard\npid 10 0 4 0\n").unwrap();
        let before = front_stamp(&out).expect("stamp before");
        // Unchanged file must be rejected even if its mtime is recent.
        assert!(front_state_after(&out, Some(before), 0.0).is_none());
        // Atomic rename of a fresh inode is immediately detected even if coarse mtime is unchanged or behind CLOCK_REALTIME.
        let tmp = dir.join("x86sim-frontmost.new");
        std::fs::write(&tmp, "com.example.app\npid 10 1 4 1\n").unwrap();
        std::fs::rename(&tmp, &out).unwrap();
        let got = front_state_after(&out, Some(before), f64::MAX).expect("inode change accepted");
        assert_eq!(got.front.as_deref(), Some("com.example.app"));
        assert_eq!(got.pids.get(&10), Some(&(1, 4, 1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_daemons_and_post_terminate_cooldown_prevent_install_daemon_kill_wave() {
        struct DaemonWorld {
            now: f64,
            procs: Procs,
            jmarks: Marks,
            front: Front,
            killed: Vec<i64>,
        }
        impl World for DaemonWorld {
            fn now(&mut self) -> f64 { self.now }
            fn procs(&mut self) -> Procs { self.procs.clone() }
            fn marks(&mut self, jetsam: bool) -> Marks {
                if jetsam { self.jmarks.clone() } else { Marks::new() }
            }
            fn ask_front(&mut self, _: &[i64]) {}
            fn front_state(&mut self) -> Option<Front> { Some(self.front.clone()) }
            fn wait_front(&mut self, _: &[i64], _: &[(i64, String)]) -> Option<Front> { Some(self.front.clone()) }
            fn start_of(&mut self, lpid: i64) -> f64 {
                self.procs.iter().find(|(_, p)| p.lpid == lpid).map_or(0.0, |(_, p)| p.start)
            }
            fn kill(&mut self, lpid: i64) -> bool {
                self.killed.push(lpid);
                true
            }
        }

        let hot: HashSet<String> = HOT.split(',').map(String::from).collect();
        for want in ["installcoordinationd", "installd", "lsd", "containermanagerd"] {
            assert!(hot.contains(want), "HOT must include {want}");
        }
        let cfg = Config {
            knobs: KNOBS.into_iter().collect(),
            daemons: true,
            hot,
            ..Default::default()
        };
        let mut j = Jetsam::new(cfg, 0.0);
        let mut w = DaemonWorld {
            now: 500.0,
            procs: vec![
                (10, Proc { lpid: 2010, exe: "/var/containers/Bundle/Application/A/Parlor.app/Parlor".into(), start: 5.0, cpu: 20.0 }),
                (20, Proc { lpid: 2020, exe: "/System/Library/PrivateFrameworks/InstallCoordination.framework/Support/installcoordinationd".into(), start: 10.0, cpu: 1.0 }),
                (21, Proc { lpid: 2021, exe: "/usr/libexec/installd".into(), start: 10.0, cpu: 1.0 }),
                (22, Proc { lpid: 2022, exe: "/usr/libexec/containermanagerd".into(), start: 10.0, cpu: 1.0 }),
                (23, Proc { lpid: 2023, exe: "/usr/libexec/random_idle_daemon".into(), start: 10.0, cpu: 1.0 }),
            ],
            // dirty=3 (tracked | idle_exit, clean) since t=15.0
            jmarks: [
                (20, (15.0, vec![0, 3])),
                (21, (15.0, vec![0, 3])),
                (22, (15.0, vec![0, 3])),
                (23, (15.0, vec![0, 3])),
            ]
            .into_iter()
            .collect(),
            front: Front {
                front: Some("me.parlor.ios.debug".into()),
                layout: None,
                pids: [(10, (1, 4, 1))].into_iter().collect(),
                dumps: HashMap::new(),
            },
            killed: vec![],
        };

        // Prime CPU-idle window while foreground app runs (past 600s uptime with zero HID input).
        assert!(j.sweep(&mut w, false, false).is_empty());
        w.now = 515.0;
        assert!(j.sweep(&mut w, false, false).is_empty());
        w.now = 800.0;
        assert!(j.sweep(&mut w, false, false).is_empty());

        // Foreground app terminates (x86sim terminate): immediate 2s sweep must NOT kill install daemons OR non-HOT daemons.
        w.procs.retain(|(dpid, _)| *dpid != 10);
        w.front.pids.clear();
        w.now = 802.0;
        assert!(j.sweep(&mut w, false, false).is_empty(), "post-terminate cooldown must prevent immediate kill wave: {:?}", w.killed);

        // After IDLE (30s) cooldown expires, non-HOT random_idle_daemon is reclaimed, while HOT install/container daemons stay warm.
        w.now = 835.0;
        let killed_at_835 = j.sweep(&mut w, false, false);
        assert_eq!(killed_at_835, vec![2023], "only non-HOT daemon should be reclaimed after IDLE cooldown");
        w.procs.retain(|(dpid, _)| *dpid != 23);

        // Once IDLE_HOT (600s) elapses after last foreground app activity, HOT daemons are reclaimed on truly idle devices.
        w.now = 1450.0;
        let killed_at_1450 = j.sweep(&mut w, false, false);
        assert_eq!(killed_at_1450, vec![2020, 2021, 2022]);
    }

    #[test]
    fn daemon_toctou_recheck_aborts_kill_when_mark_flips_dirty_or_pid_reused() {
        struct RaceWorld {
            now: f64,
            procs: Procs,
            initial_marks: Marks,
            fresh_marks: Marks,
            start_override: HashMap<i64, f64>,
            mark_calls: usize,
        }
        impl World for RaceWorld {
            fn now(&mut self) -> f64 { self.now }
            fn procs(&mut self) -> Procs { self.procs.clone() }
            fn marks(&mut self, jetsam: bool) -> Marks {
                if !jetsam {
                    return Marks::new();
                }
                self.mark_calls += 1;
                if self.mark_calls % 2 == 1 {
                    self.initial_marks.clone()
                } else {
                    self.fresh_marks.clone()
                }
            }
            fn ask_front(&mut self, _: &[i64]) {}
            fn front_state(&mut self) -> Option<Front> { None }
            fn wait_front(&mut self, _: &[i64], _: &[(i64, String)]) -> Option<Front> { None }
            fn start_of(&mut self, lpid: i64) -> f64 {
                self.start_override
                    .get(&lpid)
                    .copied()
                    .or_else(|| self.procs.iter().find(|(_, p)| p.lpid == lpid).map(|(_, p)| p.start))
                    .unwrap_or(0.0)
            }
            fn kill(&mut self, _: i64) -> bool { true }
        }

        let cfg = Config {
            knobs: KNOBS.into_iter().collect(),
            daemons: true,
            ..Default::default()
        };
        let mut j = Jetsam::new(cfg, 0.0);
        let mut w = RaceWorld {
            now: 100.0,
            procs: vec![
                (30, Proc { lpid: 3030, exe: "/usr/libexec/installd".into(), start: 10.0, cpu: 1.0 }),
                (31, Proc { lpid: 3031, exe: "/usr/libexec/otherd".into(), start: 10.0, cpu: 1.0 }),
                (32, Proc { lpid: 3032, exe: "/usr/libexec/staled".into(), start: 10.0, cpu: 1.0 }),
            ],
            initial_marks: [
                (30, (20.0, vec![0, 3])),
                (31, (20.0, vec![0, 3])),
                (32, (20.0, vec![0, 3])),
            ]
            .into_iter()
            .collect(),
            fresh_marks: [
                // dpid 30 flipped dirty (bit 4 set) mid-sweep
                (30, (160.0, vec![0, 7])),
                // dpid 31 unchanged, but lpid 3031 reused by a newer process (start_override below)
                (31, (20.0, vec![0, 3])),
                // dpid 32 genuinely still clean & idle -> killed
                (32, (20.0, vec![0, 3])),
            ]
            .into_iter()
            .collect(),
            start_override: [(3031, 159.0)].into_iter().collect(),
            mark_calls: 0,
        };
        // Prime CPU-idle sample at t=100, then mark clean at t=115, then cross IDLE=30s at t=160.
        assert!(j.sweep(&mut w, false, false).is_empty());
        w.mark_calls = 0;
        w.now = 115.0;
        assert!(j.sweep(&mut w, false, false).is_empty());
        w.mark_calls = 0;
        w.now = 160.0;
        let killed = j.sweep(&mut w, false, false);
        assert_eq!(killed, vec![3032], "only genuinely idle unchanged daemon 3032 should be killed: {killed:?}");
    }

    #[test]
    fn xctest_daemons_stay_at_nice_zero_during_ui_test_sessions() {
        for exe in [
            "",
            "/usr/sbin/launchd_sim",
            "/usr/libexec/xpcproxy",
            "/usr/libexec/xpcproxy_sim",
            "/usr/libexec/mldr",
            "/opt/x86sim/bin/simhost",
            "/usr/libexec/testmanagerd",
            "/Volumes/SystemRoot/mnt/x86sim/data/app/host/ideagent/arm64/ideagent",
            "/usr/libexec/automationmode-writer",
            "/Developer/usr/bin/xctest",
        ] {
            assert!(
                !is_soft_background_cpu(exe),
                "Critical simulator/XCTest process {exe} must not be classified as soft-background CPU (darwinkit#110, darwinkit#115)"
            );
        }
        assert!(is_soft_background_cpu("/usr/libexec/some_other_daemon"));

        struct NiceWorld {
            now: f64,
            procs: Procs,
            niced: Vec<(i64, i32)>,
        }
        impl World for NiceWorld {
            fn now(&mut self) -> f64 { self.now }
            fn procs(&mut self) -> Procs { self.procs.clone() }
            fn marks(&mut self, _: bool) -> Marks { Marks::new() }
            fn ask_front(&mut self, _: &[i64]) {}
            fn front_state(&mut self) -> Option<Front> { None }
            fn wait_front(&mut self, _: &[i64], _: &[(i64, String)]) -> Option<Front> { None }
            fn start_of(&mut self, _: i64) -> f64 { 0.0 }
            fn kill(&mut self, _: i64) -> bool { true }
            fn deprioritize_nice(&mut self, lpid: i64, nice: i32) {
                self.niced.push((lpid, nice));
            }
        }

        let cfg = Config {
            knobs: KNOBS.into_iter().collect(),
            daemons: true,
            soft_nice: 10,
            ..Default::default()
        };
        let mut j = Jetsam::new(cfg, 0.0);
        let mut w = NiceWorld {
            now: 10.0,
            procs: vec![
                (1, Proc { lpid: 5001, exe: "/Volumes/SystemRoot/sbin/launchd_sim".into(), start: 0.0, cpu: 2.0 }),
                (2, Proc { lpid: 5002, exe: "/usr/libexec/xpcproxy_sim".into(), start: 1.0, cpu: 0.1 }),
                (3, Proc { lpid: 5003, exe: "/opt/x86sim/simhost".into(), start: 0.0, cpu: 0.2 }),
                (100, Proc { lpid: 5100, exe: "/data/Containers/Bundle/Application/X/iosAppUITests-Runner.app/iosAppUITests-Runner".into(), start: 5.0, cpu: 1.0 }),
                (101, Proc { lpid: 5101, exe: "/usr/libexec/testmanagerd".into(), start: 1.0, cpu: 0.5 }),
                (102, Proc { lpid: 5102, exe: "/Volumes/SystemRoot/opt/ideagent".into(), start: 4.0, cpu: 0.2 }),
                (103, Proc { lpid: 5103, exe: "/usr/libexec/automationmode-writer".into(), start: 2.0, cpu: 0.1 }),
                (104, Proc { lpid: 5104, exe: "/usr/libexec/unrelatedd".into(), start: 1.0, cpu: 0.1 }),
            ],
            niced: vec![],
        };
        let _ = j.sweep(&mut w, false, false);
        assert_eq!(
            w.niced,
            vec![(5104, 10)],
            "only unrelated soft-background daemons should be deprioritized; launchd_sim/xpcproxy_sim/simhost/testmanagerd/ideagent/automationmode-writer must remain nice 0"
        );
    }
}
