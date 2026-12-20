//! Instances: every var/device-a64* dir is a phone with its own Darling prefix, state dir and frame ring, so several
//! can run side by side. The default phone (var/device-a64) keeps the default dirs (a64prefix, var/run-a64, the
//! default ring: the round scripts keep working); device-a64<sfx> gets a64prefix-<sfx>,
//! run-a64<sfx> and its own ring. A running instance is found by facts, never by patterns: its launchd_sim's
//! command line names the device dir; its tree, darlingserver ancestor and mtlvk make up the instance's processes.
use crate::aot::{repo_root, scratch};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize)]
pub struct Instance {
    /// folder name (device-a64-ios272)
    pub id: String,
    pub dir: PathBuf,
    /// the name given at creation (else the folder)
    pub name: String,
    /// "iPhone 17 Pro"
    pub model: String,
    pub model_id: String,
    /// runtimes/ dir name
    pub runtime_dir: String,
    pub runtime_root: PathBuf,
    /// the runtime's dyld cache is on disk (a 0-byte RuntimeRoot after a data loss is not)
    pub runtime_present: bool,
    /// why the device can't run on its runtime (the runtime's profile refuses its model, sim::device_unavailable), as
    /// CoreSimulator lists such a device "unavailable" and won't boot it; None when it can
    pub unavailable: Option<String>,
    /// "iOS 27.2" (Platforms 1: "tvOS 27.2", "watchOS 27.2")
    pub ios: String,
    /// Platforms 1: "ios", "tvos" or "watchos" (the runtime's, else the model's)
    pub platform: String,
    pub build: String,
    pub screen: (u32, u32),
    pub scale: f32,
    /// the main screen's corner radius as a fraction of its width (`corner_of`)
    pub corner: f32,
    pub ring: PathBuf,
    /// Models 2: a second integrated screen (iPhone Duo's inner one), else None
    pub inner: Option<InnerDisplay>,
    pub sock: PathBuf,
    pub state_dir: PathBuf,
    pub prefix: PathBuf,
    pub log_dir: PathBuf,
    pub is_default: bool,
    pub udid: String,
    /// when the phone's folder was made (unix seconds; 0 if the file system doesn't record it)
    pub created: u64,
}

/// Models 2: the second integrated display of a two-screen model (iPhone Duo: "LCD-1", screenID 3, 2007x2853,
/// nativeRotation 270), as host/simfb publishes it: its own frame ring (<ring>-<id>.ring) and touchscreen (simhid
/// "@<id> touch ..."). SpringBoard shows it when the hinge is open (host/indigohid "hinge"/"fold"/"unfold").
#[derive(Clone, Debug, Serialize)]
pub struct InnerDisplay {
    pub id: u32,
    /// framebuffer size (the panel's native orientation)
    pub size: (u32, u32),
    /// degrees the panel is mounted at (270: its framebuffer is shown turned a quarter clockwise)
    pub rotation: u32,
    pub ring: PathBuf,
}

impl InnerDisplay {
    /// the size as the user sees it (upright)
    pub fn upright(&self) -> (u32, u32) {
        if self.rotation % 180 == 90 {
            (self.size.1, self.size.0)
        } else {
            self.size
        }
    }
}

/// The main screen's corner radius as a fraction of its width, as the device type gives it (DeviceCornerRadius in
/// points of cli/lib/devicetype-<model>.json's first display: an iPad's 18..30 pt are 0.02..0.04 of its width, an
/// iPhone's 47..62 pt 0.12..0.15, a TV's and an iPhone SE's 0); without the file, a guess by platform
pub fn corner_of(model_id: &str, platform: &str) -> f32 {
    let from_json = || -> Option<f32> {
        let txt = std::fs::read_to_string(repo_root().join("cli/lib").join(format!("devicetype-{}.json", model_id.to_lowercase()))).ok()?;
        let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
        let d = &v["capabilities"]["displays"][0];
        let r = d["cornerRadiusUL"].as_f64().or_else(|| v["capabilities"]["DeviceCornerRadius"].as_f64())?;
        let (w, h, k) = (d["width"].as_f64()?, d["height"].as_f64()?, d["scale"].as_f64().unwrap_or(1.0));
        // the width as drawn upright: a TV's or a Vision Pro's landscape panel is its own width
        let w = if platform == "tvos" || platform == "xros" { w.max(h) } else { w.min(h) };
        (w > 0.0).then(|| (r * k / w) as f32)
    };
    from_json().unwrap_or(match platform {
        "tvos" | "xros" => 0.0,
        "watchos" => 0.22,
        _ => 0.12,
    })
}

/// The second "integrated" display of the model's device type (cli/lib/devicetype-<model>.json), if any
pub fn inner_display(model_id: &str, ring: &Path) -> Option<InnerDisplay> {
    let txt = std::fs::read_to_string(repo_root().join("cli/lib").join(format!("devicetype-{}.json", model_id.to_lowercase()))).ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let d = v["capabilities"]["displays"].as_array()?.iter().filter(|d| d["displayType"] == "integrated").nth(1)?.clone();
    let id = d["screenID"].as_u64()? as u32;
    let r = ring.to_string_lossy();
    Some(InnerDisplay {
        id,
        size: (d["width"].as_u64()? as u32, d["height"].as_u64()? as u32),
        rotation: d["nativeRotation"].as_u64().unwrap_or(0) as u32,
        ring: PathBuf::from(format!("{}-{id}.ring", r.strip_suffix(".ring").unwrap_or(&r))),
    })
}

impl Instance {
    /// The device dir as the launcher has it and as the kernel resolves it: the boot uses the real path
    /// (`realpath`), which differs where a parent is a symlink (Fedora Atomic / Bazzite: /home -> /var/home), and
    /// the processes, state files and environment carry that form
    pub fn dir_forms(&self) -> Vec<String> {
        let mut v = vec![self.dir.to_string_lossy().into_owned()];
        if let Ok(c) = std::fs::canonicalize(&self.dir) {
            let c = c.to_string_lossy().into_owned();
            if c != v[0] {
                v.push(c);
            }
        }
        v
    }

    /// `s` names this device's dir (either form)
    pub fn is_dir(&self, s: &str) -> bool {
        self.dir_forms().iter().any(|f| f == s)
    }

    /// The hinge angle host/indigohid last set (<device>/data/hinge: degrees, 0 folded .. 180 flat); None for a
    /// one-screen phone or before simhid wrote it (the phone boots folded)
    pub fn hinge(&self) -> Option<f64> {
        self.inner.as_ref()?;
        Some(std::fs::read_to_string(self.dir.join("data/hinge")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0.0))
    }

    /// Whether the inner screen is the one in use: SpringBoard swaps displays at its 85 degree swap boundary
    pub fn inner_active(&self) -> bool {
        self.hinge().is_some_and(|a| a >= 85.0)
    }

    /// Inputs 2: the device orientation host/indigohid last reported (<device>/data/orientation: portrait,
    /// landscapeLeft, ...; written at each "orientation" / "rotate"); None before any
    pub fn orientation(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join("data/orientation")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// Inputs 2: Simulate Memory Warning, as Apple's SimDevice: the simulator's libdispatch watches
    /// $SIMULATOR_MEMORY_WARNINGS (NOTE_ATTRIB) and reports memory pressure to every process
    pub fn memory_warning(&self) -> std::io::Result<()> {
        let f = std::fs::OpenOptions::new().write(true).open(self.dir.join("data/var/run/memory_warning_simulation"))?;
        f.set_modified(std::time::SystemTime::now())
    }
}

fn env_of(dir: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(dir.join("sim.env")).unwrap_or_default().lines().filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect()
}

/// The ring path a phone started from here publishes frames to (unique per phone, in rundir::run_dir()); a booted
/// phone's actual ring is its Instance::ring (sim.env)
pub fn ring_for(id: &str) -> PathBuf {
    crate::rundir::run_dir().join(crate::rundir::ring_name(id))
}

/// A name for a phone made without one: "" -> "Main device", "-probe" -> "Probe", "b" -> "Device B"
fn default_name(sfx: &str) -> String {
    let t = sfx.trim_start_matches('-').replace(['-', '_'], " ");
    let t = t.trim();
    if t.is_empty() {
        return "Main device".into();
    }
    if t.len() <= 2 {
        return format!("Device {}", t.to_uppercase());
    }
    let mut c = t.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The Darling prefix of the phone in folder `id`: a64prefix for the default one (device-a64), a64prefix-<sfx> for
/// device-a64[-]<sfx>
pub fn own_prefix(id: &str) -> PathBuf {
    let sfx = id.strip_prefix("device-a64").unwrap_or("");
    let sep = if sfx.is_empty() || sfx.starts_with('-') { "" } else { "-" };
    scratch().join(format!("a64prefix{sep}{sfx}"))
}

pub fn load(dir: &Path) -> Instance {
    let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let sfx = id.strip_prefix("device-a64").unwrap_or("");
    let is_default = sfx.is_empty();
    let env = env_of(dir);
    let name = std::fs::read_to_string(dir.join("name")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| default_name(sfx));
    let model_id = env.get("SIMULATOR_MODEL_IDENTIFIER").cloned().unwrap_or_default();
    // <device>/model names the device type (x86sim device create): models sharing an identifier (Apple TV 4K and its
    // "at 1080p" variant) are told apart by it
    let model_file = std::fs::read_to_string(dir.join("model")).map(|s| s.trim().to_string()).unwrap_or_default();
    let models = crate::sim::model_list();
    let model = models.iter().find(|m| m.0 == model_file && m.1 == model_id).or_else(|| models.iter().find(|m| m.1 == model_id)).map(|m| m.0.clone()).unwrap_or_else(|| {
        if model_id.is_empty() {
            "iPhone".into()
        } else {
            model_id.clone()
        }
    });
    let runtime_dir = std::fs::read_to_string(dir.join("runtime")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "ios-27.2-24B8117-arm64".into());
    let runtime_root = repo_root().join("runtimes").join(&runtime_dir).join("RuntimeRoot");
    let runtime_present = crate::dyldcache::Cache::cache_dir(&runtime_root).join(crate::dyldcache::CACHE_NAME).exists();
    let (ios, build, platform) = match crate::sim::parse_runtime_dir(&runtime_dir) {
        Some((p, v, b)) => (format!("{} {v}", crate::sim::platform_name(p)), b, p.to_string()),
        None => (runtime_dir.clone(), String::new(), crate::sim::model_platform(&model_id).to_string()),
    };
    let w = env.get("SIMULATOR_MAINSCREEN_WIDTH").and_then(|v| v.parse().ok()).unwrap_or(1206);
    let h = env.get("SIMULATOR_MAINSCREEN_HEIGHT").and_then(|v| v.parse().ok()).unwrap_or(2622);
    let scale = env.get("SIMULATOR_MAINSCREEN_SCALE").and_then(|v| v.parse().ok()).unwrap_or(3.0);
    // the ring the last boot wrote (sim.env), wherever the CLI, the MCP server or this launcher put it (rundir.rs), but
    // only this phone's own: sim.env may hold a ring copied from another phone (passing it on at start kept that phone
    // drawing into the other one's ring)
    let ring = crate::rundir::ring_from_env(&id, &env, ring_for(&id));
    let inner = inner_display(&model_id, &ring);
    let corner = corner_of(&model_id, &platform);
    Instance {
        sock: dir.join("data/simhid.sock"),
        log_dir: dir.join("data/var/log"),
        state_dir: repo_root().join("var").join(format!("run-a64{sfx}")),
        prefix: own_prefix(&id),
        udid: env.get("SIMULATOR_UDID").cloned().unwrap_or_default(),
        id,
        dir: dir.to_path_buf(),
        name,
        model,
        model_id,
        runtime_dir,
        runtime_root,
        runtime_present,
        unavailable: crate::sim::device_unavailable(dir),
        ios,
        build,
        platform,
        screen: (w, h),
        scale,
        corner,
        ring,
        inner,
        is_default,
        created: std::fs::metadata(dir).and_then(|m| m.created()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0),
    }
}

/// Puts phones in a hub sort order ("name" | "newest" | "oldest" | "model": newest model first | "ios": newest iOS
/// first); ties by name.
pub fn sort(v: &mut [Instance], by: &str) {
    let models = crate::sim::model_list();
    let model_rank = |i: &Instance| models.iter().position(|m| m.1 == i.model_id && m.0 == i.model).or_else(|| models.iter().position(|m| m.1 == i.model_id)).unwrap_or(usize::MAX);
    // version numbers, whatever the platform ("tvOS 27.2"); a platform's devices together (iOS, tvOS, watchOS)
    let ios = |i: &Instance| -> (std::cmp::Reverse<usize>, Vec<u32>) {
        let rank = crate::sim::PLATFORMS.iter().position(|p| *p == i.platform).unwrap_or(0);
        (std::cmp::Reverse(rank), i.ios.rsplit(' ').next().unwrap_or("").split('.').map(|n| n.parse().unwrap_or(0)).collect())
    };
    let name = |a: &Instance, b: &Instance| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    v.sort_by(|a, b| {
        match by {
            "newest" => b.created.cmp(&a.created),
            "oldest" => a.created.cmp(&b.created),
            "model" => model_rank(a).cmp(&model_rank(b)),
            "ios" => ios(b).cmp(&ios(a)),
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| name(a, b))
    });
}

pub fn list() -> Vec<Instance> {
    let mut v: Vec<Instance> = crate::sim::devices().into_iter().map(|d| load(&d.1)).collect();
    v.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    v
}

/// A phone by folder (device-a64-qa), name ("QA", any case) or path.
pub fn find(key: &str) -> Option<Instance> {
    let k = key.trim();
    let all = list();
    let p = Path::new(k);
    if p.is_absolute() || k.contains('/') {
        let want = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        return all.into_iter().find(|i| std::fs::canonicalize(&i.dir).unwrap_or_else(|_| i.dir.clone()) == want);
    }
    all.iter()
        .find(|i| i.id == k)
        .or_else(|| all.iter().find(|i| i.name.eq_ignore_ascii_case(k)))
        .or_else(|| all.iter().find(|i| i.id.strip_prefix("device-a64-").is_some_and(|s| s.eq_ignore_ascii_case(k))))
        .cloned()
}

/// A device named on a command line (simctl's <device>): its folder or path, name (any case), the name's suffix
/// (device-a64-<suffix>) or UDID
pub fn pick(key: &str) -> Option<Instance> {
    let p = Path::new(key);
    if !key.is_empty() && p.join("sim.env").is_file() && p.join("data").is_dir() {
        return std::path::absolute(p).ok().map(|d| load(&d));
    }
    find(key).or_else(|| list().into_iter().find(|i| !i.udid.is_empty() && i.udid.eq_ignore_ascii_case(key)))
}

/// `x86sim device list --json`, MCP phones_list / sim_status, `x86sim aot sim status --json`: every device
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Phones {
    pub schema: crate::json::Schema<1>,
    pub phones: Vec<Summary>,
    /// the host limits and their use
    pub limits: Option<crate::limits::Status>,
}

impl Phones {
    /// Every device, its CPU sampled over a second, its SpringBoard probed
    pub fn now() -> Phones {
        Phones { phones: summaries(1000), limits: crate::limits::status_now().ok(), ..Default::default() }
    }
}

/// One device for tools: what the hub shows on a card.
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Summary {
    /// its folder (device-a64-NAME)
    pub id: String,
    pub name: String,
    pub model: String,
    /// its OS version
    pub os: String,
    pub installed: bool,
    /// "off" | "starting" | "running" | "stopping", or "unresponsive": running, but SpringBoard has not answered for
    /// a while (`hung`; sim_restart)
    pub state: String,
    pub home: bool,
    pub memory_mb: f64,
    /// the GPU helper it renders through (not in memory_mb: one helper may serve several phones)
    pub gpu_memory_mb: Option<f64>,
    /// how many running phones share that helper
    pub gpu_shared_by: Option<usize>,
    /// the GPU that helper renders on ("NVIDIA GeForce RTX 5090 · discrete", "CPU (llvmpipe)")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    /// its id ("<uuid>,<vendor>:<device>"), the GPU setting's form
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_id: Option<String>,
    /// how its guest buffers reach the GPU: "Shared", "Shared (udmabuf)", "Copied (why)" (None: not known)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_buffers: Option<String>,
    /// that GPU in a word or two ("RTX 5090", "Radeon", "CPU")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_short: Option<String>,
    pub cpu_pct: f64,
    pub processes: usize,
    pub uptime_ms: Option<u64>,
    pub path: PathBuf,
    /// its SpringBoard answers (crate::liveness): None while not known (booting, or the shell never answered)
    pub responsive: Option<bool>,
    /// running, but SpringBoard has not answered for a while: the phone needs a restart
    pub hung: bool,
    /// why the last check failed (empty when it answered)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hung_reason: String,
    /// why the device can't boot on its runtime (Instance::unavailable)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// at home: its input (health.rs): "ready", or what is wrong ("down: ...", "none: ..."); None: not checked
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// at home: its backboardd runs (Apple's launchd_sim restarts it at once when it dies); None: not checked
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backboardd: Option<bool>,
}

/// Every phone's state; samples CPU over `sample_ms` (0: memory and state only). Probes each phone's SpringBoard
/// (`responsive` / `hung`, up to [`crate::liveness`]'s probe timeout on a busy or stuck phone): callers that only want
/// the list or the state use [`summaries_unprobed`].
pub fn summaries(sample_ms: u64) -> Vec<Summary> {
    summaries_with(sample_ms, true)
}

/// [`summaries`] without the SpringBoard probe (`responsive` None, `hung` false): picking a phone, waiting for a
/// state. With the probe, every MCP call that named no phone waited out the probe timeout on a busy phone.
pub fn summaries_unprobed(sample_ms: u64) -> Vec<Summary> {
    summaries_with(sample_ms, false)
}

fn summaries_with(sample_ms: u64, probe: bool) -> Vec<Summary> {
    // one Monitor for the process: a fresh one forgot which phones had reached home, so a phone with a dark app open
    // (every watchOS app) was reported "starting" again by the MCP server's phones_list
    static MON: std::sync::Mutex<Option<Monitor>> = std::sync::Mutex::new(None);
    let insts = list();
    let mut guard = MON.lock().unwrap_or_else(|e| e.into_inner());
    let m = guard.get_or_insert_with(Monitor::default);
    let mut st = m.poll(&insts);
    if sample_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(sample_ms));
        st = m.poll(&insts);
    }
    // SpringBoard liveness of the phones at their home screen, in parallel (a stuck one costs one probe timeout)
    // and their input (health.rs), probed beside it
    type Probe = (crate::liveness::Liveness, crate::health::InputState);
    let live: Vec<Option<Probe>> = std::thread::scope(|sc| {
        let hs: Vec<_> = insts
            .iter()
            .zip(&st)
            .map(|(i, s)| {
                let boot = s.boot_time.filter(|_| probe && s.phase == Phase::Running && s.home);
                sc.spawn(move || boot.map(|b| (crate::liveness::check(i, b), crate::health::input(i))))
            })
            .collect();
        hs.into_iter().map(|h| h.join().ok().flatten()).collect()
    });
    insts
        .iter()
        .zip(st)
        .zip(live)
        .map(|((i, s), p)| {
            let (l, input) = match p {
                Some((l, inp)) => (Some(l), Some(inp)),
                None => (None, None),
            };
            // past home, a phone without backboardd (Apple's launchd_sim starts it again at once) or whose input is
            // definitely down (no socket, nothing listening, SimulatorHID gone) can't be used: unresponsive
            let settled = s.uptime_s.is_some_and(|u| u > 60.0);
            let bbd = (probe && s.phase == Phase::Running && s.home).then(|| crate::health::has_backboardd(&s.procs));
            let stuck = if !settled {
                None
            } else if bbd == Some(false) {
                Some("backboardd is not running (the screen and input are dead)".to_string())
            } else {
                input
                    .as_ref()
                    .filter(|st| matches!(st, crate::health::InputState::NoHid) || matches!(st, crate::health::InputState::Down(w) if !w.contains("did not answer")))
                    .map(|st| format!("input {}", st.describe()))
            };
            let hung = l.as_ref().is_some_and(|l| l.hung) || stuck.is_some();
            let hung_reason = match (&stuck, l.as_ref()) {
                (Some(w), _) => w.clone(),
                (None, Some(l)) => l.why.clone(),
                (None, None) => String::new(),
            };
            Summary {
                id: i.id.clone(),
                name: i.name.clone(),
                model: i.model.clone(),
                os: i.ios.clone(),
                installed: i.runtime_present,
                // processes running, SpringBoard stuck (liveness): not "running", whatever the processes say
                state: if hung { "unresponsive".into() } else { format!("{:?}", s.phase).to_lowercase() },
                home: s.home,
                memory_mb: (s.pss_mb * 10.0).round() / 10.0,
                gpu_memory_mb: s.gpu.as_ref().map(|g| (g.pss_mb * 10.0).round() / 10.0),
                gpu_shared_by: s.gpu.as_ref().map(|g| g.users),
                gpu_name: s.gpu.as_ref().and_then(|g| g.device.as_ref()).map(|d| d.label()),
                gpu_short: s.gpu.as_ref().and_then(|g| g.device.as_ref()).map(|d| d.compact()),
                gpu_id: s.gpu.as_ref().and_then(|g| g.device.as_ref()).map(|d| if d.kind == "cpu" { "cpu".into() } else { d.id.clone() }),
                gpu_buffers: s.gpu.as_ref().and_then(|g| g.buffers.as_ref()).map(|b| b.summary()),
                cpu_pct: s.cpu_pct.round(),
                processes: s.procs.len(),
                uptime_ms: s.uptime_s.map(|u| (u * 1000.0) as u64),
                path: i.dir.clone(),
                responsive: l.as_ref().and_then(|l| l.responsive),
                hung,
                hung_reason,
                unavailable: i.unavailable.clone(),
                input: input.map(|st| st.describe()),
                backboardd: bbd,
            }
        })
        .collect()
}

/// Per-phone launcher settings (<device>/launcher.json): how it boots.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BootSettings {
    /// X86SIM_METAL: all | backboardd | 0
    pub metal: String,
    /// X86SIM_MEM_MAX (systemd MemoryMax of its scope, e.g. 6G; "" = the host-wide default, limits.rs)
    pub mem_max: String,
    /// X86SIM_CPU_QUOTA (CPUQuota, e.g. 400% = four cores; "" = the host-wide default)
    pub cpu_quota: String,
    /// X86SIM_CPU_WEIGHT (CPUWeight; "" = the host-wide default, 40)
    pub cpu_weight: String,
    /// X86SIM_IO_MAX (disk read/write bytes/s, e.g. 40M; "" = the host-wide default)
    pub io_max: String,
    /// X86SIM_IO_IOPS (disk reads/s; "" = the host-wide default)
    pub io_iops: String,
    /// A64_JOBS: std | full | slim | min
    pub jobs: String,
    /// A64_ENV extra K=V for launchd_sim
    pub extra_env: String,
    /// share one mtlvk between phones when one is up (only phones that want the same GPU share one)
    pub share_mtlvk: bool,
    /// the GPU it renders on (MTLVK_DEVICE_ID): auto | cpu | a GPU's "<deviceUUID>,<vendor>:<device>" (crate::gpu)
    pub gpu: String,
    /// the launcher's screen when drawn smaller than the phone: smooth (averaged) | sharp (every nth pixel) | full
    /// (the whole frame, scaled by the GPU). Applies at once, not at the next start.
    pub scaling: String,
}

impl Default for BootSettings {
    fn default() -> Self {
        BootSettings {
            metal: "all".into(),
            mem_max: String::new(),
            cpu_quota: String::new(),
            cpu_weight: String::new(),
            io_max: String::new(),
            io_iops: String::new(),
            jobs: "std".into(),
            extra_env: String::new(),
            share_mtlvk: true,
            gpu: "auto".into(),
            scaling: "smooth".into(),
        }
    }
}

pub fn settings_path(dir: &Path) -> PathBuf {
    dir.join("launcher.json")
}

pub fn load_settings(dir: &Path) -> BootSettings {
    std::fs::read(settings_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_settings(dir: &Path, s: &BootSettings) -> Result<()> {
    crate::aot::write_json(&settings_path(dir), s)
}

// ---- processes ----

#[derive(Debug, Clone, Default, Serialize)]
pub struct Proc {
    pub pid: u32,
    pub comm: String,
    pub cpu_pct: f64,
    pub pss_mb: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuHelper {
    pub pid: u32,
    pub pss_mb: f64,
    pub cpu_pct: f64,
    /// running phones rendering through it (1: this one only)
    pub users: usize,
    /// the device it serves on (its .gpu record; None for an mtlvk older than the record)
    pub device: Option<crate::gpu::HelperGpu>,
    /// how guest buffers reach the GPU (shared or copied, and why; None for an mtlvk older than the state file)
    pub buffers: Option<crate::gpu::GpuBuffers>,
}

/// Memory of the running phones together: each phone's own processes plus every GPU helper once (a shared helper was
/// added to every phone that used it when summed per phone)
pub fn total_mb(sts: &[&Status]) -> f64 {
    let gpus: HashMap<u32, f64> = sts.iter().filter_map(|s| s.gpu.as_ref()).map(|g| (g.pid, g.pss_mb)).collect();
    sts.iter().map(|s| s.pss_mb).sum::<f64>() + gpus.values().sum::<f64>()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Phase {
    Off,
    Starting,
    Running,
    Stopping,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub id: String,
    pub phase: Phase,
    pub home: bool,
    pub procs: Vec<Proc>,
    pub cpu_pct: f64,
    pub pss_mb: f64,
    /// seconds since launchd_sim started
    pub uptime_s: Option<f64>,
    /// the boot's launchd_sim start (unix seconds): frames older than it are another session's
    pub boot_time: Option<f64>,
    /// the dirs this boot really uses (a phone booted by hand with the default dirs)
    pub state_dir: PathBuf,
    pub prefix: PathBuf,
    /// The GPU helper (mtlvk) this phone renders through, counted apart from the phone: one helper serves every phone
    /// that shares it (BootSettings::share_mtlvk), so its memory is not any one phone's. `pss_mb` / `cpu_pct` above are
    /// the phone's own processes only.
    pub gpu: Option<GpuHelper>,
    pub launchd_pid: Option<u32>,
    /// this phone has never reached its home screen (no <device>/.home-reached): a fresh device's first boot can stall
    /// on LaunchServices; the second boot works
    pub fresh: bool,
}

pub fn home_marker(dir: &Path) -> PathBuf {
    dir.join(".home-reached")
}

/// A fresh phone's first boot that sits idle without reaching home: restart it once.
pub fn first_boot_stalled(st: &Status) -> bool {
    st.fresh && st.phase == Phase::Starting && st.launchd_pid.is_some() && st.uptime_s.is_some_and(|u| u > 150.0) && st.cpu_pct < 30.0
}

fn read(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

struct ProcRow {
    comm: String,
    ppid: u32,
    cmd: String,
    ticks: u64,
    start_ticks: u64,
}

fn scan() -> HashMap<u32, ProcRow> {
    let mut m = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let stat = read(&format!("/proc/{pid}/stat"));
        let Some(rest) = stat.rsplit(')').next() else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        // #634: ignore zombies so an unwaited boot child cannot keep a stopped phone marked "starting"
        if f.first().copied() == Some("Z") {
            continue;
        }
        let ppid = f.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
        let ticks = f.get(11).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let start_ticks = f.get(19).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let comm = stat.split_once('(').and_then(|(_, r)| r.rsplit_once(')')).map(|(c, _)| c.to_string()).unwrap_or_default();
        let cmd = if matches!(comm.as_str(), "launchd_sim" | "darlingserver" | "mtlvk" | crate::boot::COMM) { read(&format!("/proc/{pid}/cmdline")).replace('\0', " ") } else { String::new() };
        m.insert(pid, ProcRow { comm, ppid, cmd, ticks, start_ticks });
    }
    m
}

fn btime() -> f64 {
    read("/proc/stat").lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse().ok()).unwrap_or(0.0)
}

fn pss_mb(pid: u32) -> f64 {
    crate::procs::status_kb(&read(&format!("/proc/{pid}/smaps_rollup")), "Pss:") / 1024.0
}

const PSS_EVERY: std::time::Duration = std::time::Duration::from_secs(12);

/// Samples CPU between calls (keeps the last ticks per pid).
#[derive(Default)]
pub struct Monitor {
    last: HashMap<u32, (u64, std::time::Instant)>,
    /// PSS per pid and when it was read: smaps_rollup walks every mapping (~1-10 ms for a phone process, ~130 ms for
    /// two phones), so it is re-read every PSS_EVERY while CPU is sampled every poll
    pss: HashMap<u32, (f64, std::time::Instant)>,
    home_seen: HashMap<String, u32>,
    pub stopping: HashMap<String, std::time::Instant>,
    pub starting: HashMap<String, std::time::Instant>,
}

impl Monitor {
    /// (CPU %, PSS MB) of `pid`: CPU since the last poll that saw it, PSS cached for PSS_EVERY
    fn sample(&mut self, pid: u32, ticks: u64, now: std::time::Instant, hz: f64) -> (f64, f64) {
        let cpu = match self.last.get(&pid) {
            Some((t0, at)) if ticks >= *t0 => (ticks - t0) as f64 / hz / now.duration_since(*at).as_secs_f64().max(0.05) * 100.0,
            _ => 0.0,
        };
        self.last.insert(pid, (ticks, now));
        let pss = match self.pss.get(&pid) {
            Some((v, at)) if now.duration_since(*at) < PSS_EVERY => *v,
            _ => {
                let v = pss_mb(pid);
                self.pss.insert(pid, (v, now));
                v
            }
        };
        (cpu, pss)
    }

    pub fn poll(&mut self, insts: &[Instance]) -> Vec<Status> {
        let procs = scan();
        let now = std::time::Instant::now();
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let bt = btime();
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (pid, r) in &procs {
            children.entry(r.ppid).or_default().push(*pid);
        }
        let mut out = vec![];
        let mut seen_pids = std::collections::HashSet::new();
        let mut gpu_seen: HashMap<u32, (f64, f64)> = HashMap::new();
        for inst in insts {
            let forms = inst.dir_forms();
            let markers: Vec<String> = forms.iter().map(|d| format!("/Volumes/SystemRoot{d}/data/var/run/launchd_bootstrap.plist")).collect();
            let launchd = procs.iter().find(|(_, r)| r.comm == "launchd_sim" && markers.iter().any(|m| r.cmd.contains(m))).map(|(p, _)| *p);
            let mut pids = vec![];
            let mut prefix = inst.prefix.clone();
            let mut dserver = None;
            if let Some(l) = launchd {
                let mut work = vec![l];
                while let Some(p) = work.pop() {
                    pids.push(p);
                    work.extend(children.get(&p).into_iter().flatten().copied());
                }
                // ancestors up to the darlingserver of this prefix
                let mut p = procs.get(&l).map(|r| r.ppid).unwrap_or(0);
                while p > 1 {
                    let Some(r) = procs.get(&p) else { break };
                    pids.push(p);
                    if r.comm == "darlingserver" {
                        dserver = Some(p);
                        if let Some(pre) = r.cmd.split_whitespace().nth(1) {
                            prefix = PathBuf::from(pre);
                        }
                        break;
                    }
                    p = r.ppid;
                }
            }
            // which state dir this boot uses: the one whose `device` file names this phone
            let mut state_dir = inst.state_dir.clone();
            if !forms.iter().any(|f| read(&format!("{}/device", state_dir.display())).trim() == f) {
                let def = repo_root().join("var/run-a64");
                if forms.iter().any(|f| read(&format!("{}/device", def.display())).trim() == f) {
                    state_dir = def;
                }
            }
            // the GPU helper this boot renders through: the socket its darlingserver was given (its own state dir's, or a
            // shared one from another phone's), not its own state dir's mtlvk.pid, which names no helper while sharing
            // and a stale one after the phone that started it stopped
            let gpu_pid = dserver.and_then(|d| {
                let env = read(&format!("/proc/{d}/environ"));
                let sock = env.split('\0').find_map(|kv| kv.strip_prefix("X86SIM_MTLVK_SOCKET="))?.to_string();
                procs.iter().find(|(_, r)| r.comm == "mtlvk" && r.cmd.split_whitespace().any(|a| a == sock)).map(|(p, _)| (*p, PathBuf::from(&sock)))
            });
            let booting = procs.iter().any(|(pid, r)| {
                r.comm == crate::boot::COMM && {
                    // few boot processes: reading their environ is cheap
                    read(&format!("/proc/{pid}/environ")).split('\0').any(|kv| kv.strip_prefix("A64_DEVICE=").is_some_and(|d| forms.iter().any(|f| f == d)))
                }
            });
            let mut plist = vec![];
            let (mut cpu, mut pss) = (0.0, 0.0);
            for p in &pids {
                if !seen_pids.insert(*p) {
                    continue;
                }
                let Some(r) = procs.get(p) else { continue };
                let (c, m) = self.sample(*p, r.ticks, now, hz);
                cpu += c;
                pss += m;
                // the kernel keeps 15 characters of a name ("TVSystemUIServi"): the full one from the command line
                let comm = if r.comm.len() >= 15 {
                    let cl = read(&format!("/proc/{p}/cmdline"));
                    let a0 = cl.split('\0').next().unwrap_or("");
                    let base = a0.rsplit('/').next().unwrap_or("");
                    if base.starts_with(&r.comm) {
                        base.to_string()
                    } else {
                        r.comm.clone()
                    }
                } else {
                    r.comm.clone()
                };
                plist.push(Proc { pid: *p, comm, cpu_pct: c, pss_mb: m });
            }
            plist.sort_by(|a, b| b.pss_mb.total_cmp(&a.pss_mb));
            // a helper shared by several phones is sampled once a poll
            let gpu = gpu_pid.and_then(|(g, sock)| {
                let r = procs.get(&g)?;
                let (c, m) = *gpu_seen.entry(g).or_insert_with(|| self.sample(g, r.ticks, now, hz));
                seen_pids.insert(g);
                Some(GpuHelper { pid: g, pss_mb: m, cpu_pct: c, users: 0, device: crate::gpu::helper_of_socket(&sock), buffers: crate::gpu::buffers_of_socket(&sock) })
            });
            let boot_time = launchd.and_then(|l| procs.get(&l)).map(|r| bt + r.start_ticks as f64 / hz);
            let uptime_s = boot_time.map(|b| (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) - b).max(0.0));
            let home = match launchd {
                Some(l) if self.home_seen.get(&inst.id) == Some(&l) => true,
                Some(l) => {
                    // a two-screen phone opened past the screen swap draws on its inner screen only (the outer one
                    // goes dark), so a launcher started then would never see a home frame on the outer ring
                    let after = boot_time.unwrap_or(0.0) - 2.0;
                    let tvos = inst.platform == "tvos";
                    let ok = crate::ring::Ring::new(&inst.ring).home_frame(after, tvos) || inst.inner.as_ref().is_some_and(|d| crate::ring::Ring::new(&d.ring).home_frame(after, tvos));
                    if ok {
                        self.home_seen.insert(inst.id.clone(), l);
                        let m = home_marker(&inst.dir);
                        if !m.exists() {
                            let _ = std::fs::write(m, "");
                        }
                    }
                    ok
                }
                None => false,
            };
            let stopping = self.stopping.get(&inst.id).is_some_and(|t| t.elapsed().as_secs() < 60);
            let starting_hint = self.starting.get(&inst.id).is_some_and(|t| t.elapsed().as_secs() < 240);
            let phase = if stopping && (launchd.is_some() || booting) {
                Phase::Stopping
            } else if launchd.is_some() {
                self.stopping.remove(&inst.id);
                self.starting.remove(&inst.id);
                if home {
                    Phase::Running
                } else {
                    Phase::Starting
                }
            } else if booting || starting_hint {
                Phase::Starting
            } else {
                self.stopping.remove(&inst.id);
                Phase::Off
            };
            out.push(Status {
                id: inst.id.clone(),
                phase,
                home,
                procs: plist,
                cpu_pct: cpu,
                pss_mb: pss,
                uptime_s,
                boot_time,
                state_dir,
                prefix,
                gpu,
                launchd_pid: launchd,
                fresh: !home_marker(&inst.dir).exists(),
            });
        }
        // how many running phones each helper serves
        let mut users: HashMap<u32, usize> = HashMap::new();
        for s in &out {
            if let Some(g) = &s.gpu {
                *users.entry(g.pid).or_default() += 1;
            }
        }
        for s in &mut out {
            if let Some(g) = &mut s.gpu {
                g.users = users[&g.pid];
            }
        }
        self.last.retain(|p, _| seen_pids.contains(p));
        self.pss.retain(|p, _| seen_pids.contains(p));
        out
    }
}

// ---- start / stop ----

pub fn boot_log(inst: &Instance) -> PathBuf {
    scratch().join(format!("launcher-boot-{}.log", inst.id))
}

/// A live mtlvk socket to share, on the GPU this phone wants (`gpu`, BootSettings::gpu): this phone's own (a restart
/// keeps it), else a running phone's, else one an off phone left up because others still render through it (its
/// lifetime is its clients', see `stop_gpu_helpers`). Each state dir may hold one mtlvk per GPU it was booted on.
fn shared_mtlvk(inst: &Instance, others: &[Status], gpu: &str) -> Option<PathBuf> {
    let list = crate::gpu::list().ok();
    let live = |st: &Path| -> Option<PathBuf> {
        crate::gpu::helpers_in(st).into_iter().map(|(_, sock)| sock).find(|sock| crate::gpu::serves(crate::gpu::helper_of_socket(sock).as_ref(), gpu, list.as_deref()))
    };
    // the socket as its resolved path: a state dir reached through a worktree's `var` link (or any long root) gave
    // a path past sockaddr_un's 104 bytes, which metalhostd's connect cut short: Metal silently off in that phone
    // (no CoreImage in testmanagerd: XCTest's accessibility audit crashed it). One that still does not fit is not
    // shared (the phone starts its own helper).
    let fits = |sock: PathBuf| -> Option<PathBuf> {
        let sock = std::fs::canonicalize(&sock).unwrap_or(sock);
        (sock.as_os_str().len() < SOCKADDR_PATH_MAX).then_some(sock)
    };
    if let Some(s) = live(&inst.state_dir).and_then(fits) {
        return Some(s);
    }
    let others = || others.iter().filter(|s| s.id != inst.id);
    others().filter(|s| s.phase != Phase::Off).find_map(|s| live(&s.state_dir).and_then(fits)).or_else(|| others().find_map(|s| live(&s.state_dir).and_then(fits)))
}

/// sockaddr_un's sun_path on macOS / Darwin (what metalhostd connects with), with its terminating NUL
const SOCKADDR_PATH_MAX: usize = 104;

/// Boots a phone in its own prefix / state dir / ring. `others`: the current statuses (to share a running mtlvk).
/// A device of a pair set to go together (crate::pairs) also boots its partner when that one is off, sharing this
/// boot's GPU helper.
pub fn start(inst: &Instance, others: &[Status]) -> Result<u32> {
    start_wait(inst, others, 0)
}

/// `start`, waiting up to `wait_s` for room when a host limit (crate::limits) is reached; at a limit it fails with
/// the reason (after the wait)
pub fn start_wait(inst: &Instance, others: &[Status], wait_s: u64) -> Result<u32> {
    start_as(inst, others, wait_s, &crate::queue::Who::me("cli"))
}

/// `start_wait` as `who` in the queue (crate::queue): its group and priority decide its place among those waiting
pub fn start_as(inst: &Instance, others: &[Status], wait_s: u64, who: &crate::queue::Who) -> Result<u32> {
    if !crate::sim::is_device(&inst.dir) {
        return Err(crate::sim::no_device(&inst.dir));
    }
    anyhow::ensure!(inst.runtime_present, "{} is not downloaded", inst.ios);
    if let Some(why) = &inst.unavailable {
        anyhow::bail!("{} is unavailable: {why}", inst.name);
    }
    let partner = crate::pairs::together_partner(inst).filter(|p| {
        let st = Monitor::default().poll(std::slice::from_ref(p));
        st.first().is_none_or(|s| s.phase == Phase::Off) && p.runtime_present && p.unavailable.is_none() && crate::sim::is_device(&p.dir)
    });
    // the host limits: refused here with the reason (each boot checks again and takes its claim over). A pair that
    // goes together gets both slots or none.
    let devs: Vec<&Path> = std::iter::once(inst.dir.as_path()).chain(partner.as_ref().map(|p| p.dir.as_path())).collect();
    crate::limits::gate(&devs, wait_s, who).with_context(|| format!("not starting {}", inst.name))?;
    let pid = start_one(inst, others, None)?;
    if let Some(p) = partner {
        let (a, b) = (load_settings(&inst.dir), load_settings(&p.dir));
        // the same GPU wanted: the partner's boot waits for this one's helper and shares it (crate::boot
        // A64_MTLVK_WAIT), unless this boot itself shares a running one (then the partner finds that one too)
        let wait = (a.gpu == b.gpu && a.share_mtlvk && b.share_mtlvk && a.metal != "0").then(|| inst.state_dir.clone());
        if let Err(e) = start_one(&p, others, wait.as_deref()) {
            tracing::warn!(device = %inst.name, "starting {} with {}: {e:#}", p.name, inst.name);
        }
    }
    Ok(pid)
}

fn start_one(inst: &Instance, others: &[Status], mtlvk_wait: Option<&Path>) -> Result<u32> {
    let s = load_settings(&inst.dir);
    let log = std::fs::File::create(boot_log(inst))?;
    let mut cmd = Command::new(crate::aot::bin());
    cmd.args(["ctl", "boot"])
        .current_dir(repo_root())
        .env("A64_KEEP", "1")
        .env("X86SIM_METAL", &s.metal)
        .env("A64_JOBS", &s.jobs)
        .env("MTLVK_DEVICE_ID", if s.gpu.is_empty() { "auto" } else { &s.gpu })
        .env("SECS", "20")
        .env("A64_DEVICE", &inst.dir)
        .env("A64_STATE", &inst.state_dir)
        .env("A64_DPREFIX", &inst.prefix)
        .env_remove("A64_RUNTIME")
        .env_remove("X86SIM_A64_JITCACHE_DIR")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if !s.extra_env.trim().is_empty() {
        cmd.env("A64_ENV", s.extra_env.trim());
    }
    // the device's own caps; unset ones: the host-wide defaults (x86sim.env / limits.env, the boot's scope)
    for (k, v) in [("X86SIM_MEM_MAX", &s.mem_max), ("X86SIM_CPU_QUOTA", &s.cpu_quota), ("X86SIM_CPU_WEIGHT", &s.cpu_weight), ("X86SIM_IO_MAX", &s.io_max), ("X86SIM_IO_IOPS", &s.io_iops)] {
        if !v.trim().is_empty() && crate::limits::valid_value(v.trim()) {
            cmd.env(k, v.trim());
        }
    }
    if !inst.is_default {
        let ring = ring_for(&inst.id);
        cmd.env("SIMFB_RING", format!("/Volumes/SystemRoot{}", ring.display()));
        cmd.env("SIMFB_RING_LINUX", format!("/dev/shm/{}", ring.file_name().unwrap_or_default().to_string_lossy()));
    }
    if s.share_mtlvk && s.metal != "0" {
        if let Some(sock) = shared_mtlvk(inst, others, &s.gpu) {
            cmd.env("A64_MTLVK_SOCKET", sock);
        } else if let Some(w) = mtlvk_wait {
            cmd.env("A64_MTLVK_WAIT", std::fs::canonicalize(w).unwrap_or_else(|_| w.to_path_buf()));
        }
    }
    // Double-fork + setsid() before returning so a short-lived CLI caller (especially under WSL2
    // PTY teardown) never delivers SIGHUP before detachment completes, and no reaper thread/zombie
    // is left behind (#634).
    let pid = crate::boot::proc::spawn_detached(&mut cmd, true, false).context("starting x86sim ctl boot")?;
    tracing::debug!(device = %inst.name, pid, log = %boot_log(inst).display(), "boot started");
    Ok(pid)
}

/// Stops a phone: its container, then every GPU helper (mtlvk) no running phone uses any more: its own, unless another
/// phone shares it, and the one it shared if it was that one's last client (an mtlvk lives as long as its clients,
/// whichever phone started it); a restart keeps it (`restart`).
/// A device of a pair set to go together (crate::pairs) stops its running partner too, side by side.
pub fn stop(inst: &Instance, st: Option<&Status>) -> Result<()> {
    // stopped for good: its holder's slot goes with it (a holder that stops its own device to start it again, a
    // pool's reset, keeps it)
    let _ = crate::queue::stopped(&inst.dir);
    let partner = crate::pairs::together_partner(inst).and_then(|p| {
        let _ = crate::queue::stopped(&p.dir);
        let s = Monitor::default().poll(std::slice::from_ref(&p)).into_iter().next();
        s.filter(|s| s.phase != Phase::Off).map(|s| (p, s))
    });
    let other = partner.map(|(p, s)| {
        std::thread::spawn(move || {
            let r = stop_container(&p, Some(&s));
            stop_gpu_helper(&s.state_dir);
            r
        })
    });
    let state_dir = st.map(|s| s.state_dir.clone()).unwrap_or_else(|| inst.state_dir.clone());
    let r = stop_container(inst, st);
    // after the partner's stop: its darlingserver, while still up, counts as a user of the helper it shares
    if let Some(t) = other {
        if let Ok(Err(e)) = t.join() {
            tracing::warn!(device = %inst.name, "stopping {}'s paired device: {e:#}", inst.name);
        }
    }
    stop_gpu_helper(&state_dir);
    stop_gpu_helpers();
    r
}

/// Ends the mtlvks of all phones' state dirs that no running container uses, sparing one started in the last 2 min (a
/// boot starts mtlvk before its container, whose darlingserver is what names the socket).
pub fn stop_gpu_helpers() {
    for i in list() {
        for (pid, sock) in crate::gpu::helpers_in(&i.state_dir) {
            if proc_age_s(pid).is_some_and(|a| a >= 120.0) {
                stop_one_gpu_helper(&sock.with_extension("pid"));
            }
        }
    }
}

/// Seconds since a process started (/proc/<pid>/stat field 22, in clock ticks since boot).
fn proc_age_s(pid: u32) -> Option<f64> {
    let stat = read(&format!("/proc/{pid}/stat"));
    let start: f64 = stat.rsplit(')').next()?.split_whitespace().nth(19)?.parse().ok()?;
    let up: f64 = read("/proc/uptime").split_whitespace().next()?.parse().ok()?;
    // SAFETY: plain libc call.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    Some(up - start / hz)
}

/// Stop, then start with the same GPU helper (it stays up across the restart).
pub fn restart(inst: &Instance, st: Option<&Status>, others: &[Status]) -> Result<u32> {
    if !crate::sim::is_device(&inst.dir) {
        return Err(crate::sim::no_device(&inst.dir));
    }
    // its slot under the host limits is claimed before the stop, so no other boot takes it in between
    crate::limits::gate(&[&inst.dir], 0, &crate::queue::Who::me("cli")).with_context(|| format!("not restarting {}", inst.name))?;
    stop_container(inst, st)?;
    start(inst, others)
}

/// Ends the mtlvks a boot started in `state_dir` (one per GPU it was booted on) that no running container uses
/// (`stop_one_gpu_helper`).
pub fn stop_gpu_helper(state_dir: &Path) {
    for pidfile in crate::gpu::pidfiles_in(state_dir) {
        stop_one_gpu_helper(&pidfile);
    }
}

/// Ends the mtlvk of `pidfile` (<state>/mtlvk<key>.pid) if no phone renders through it (crate::boot::mtlvk)
fn stop_one_gpu_helper(pidfile: &Path) {
    crate::boot::mtlvk::stop(&pidfile.with_extension(""), None);
}

/// Stops a phone's container only (the dirs the running boot really uses, from its status).
fn stop_container(inst: &Instance, st: Option<&Status>) -> Result<()> {
    let state_dir = st.map(|s| s.state_dir.clone()).unwrap_or_else(|| inst.state_dir.clone());
    let prefix = st.map(|s| s.prefix.clone()).unwrap_or_else(|| inst.prefix.clone());
    crate::boot::stop(&inst.dir, &state_dir, &prefix, true)
}

/// Log sources of a phone: its job logs, the per-process translator logs of its prefix, the boot's state files.
pub fn log_sources(inst: &Instance, st: Option<&Status>) -> Vec<crate::logs::Src> {
    use crate::logs::Src;
    let (state_dir, prefix) = match st {
        Some(s) => (s.state_dir.clone(), s.prefix.clone()),
        None => (inst.state_dir.clone(), inst.prefix.clone()),
    };
    // one mtlvk log per GPU this state dir's boots started a helper on (mtlvk<key>.log; auto's is mtlvk.log)
    let mut gpu_logs: Vec<PathBuf> = crate::gpu::pidfiles_in(&state_dir).into_iter().map(|p| p.with_extension("log")).filter(|p| p.file_name() != Some(std::ffi::OsStr::new("mtlvk.log"))).collect();
    gpu_logs.insert(0, state_dir.join("mtlvk.log"));
    let mut v = vec![
        Src::Dir("System", inst.log_dir.clone()),
        Src::Dir("Translator", prefix.join("private/var/tmp/x86sim-a64")),
        Src::File("Boot", "start", boot_log(inst)),
        Src::File("Boot", "launchd_sim", state_dir.join("lsim.out")),
        Src::File("Boot", "launchd", state_dir.join("launchd.log")),
        Src::File("Boot", "pre-translate", state_dir.join("aot-status.txt")),
        Src::File("Memory", "jetsam", state_dir.join("jetsam.log")),
    ];
    v.extend(gpu_logs.into_iter().map(|p| Src::File("Graphics", "mtlvk", p)));
    v
}

// ---- rename / delete ----

/// Gives a phone a new display name (<device>/name).
pub fn rename(inst: &Instance, name: &str) -> Result<()> {
    let n = name.trim();
    anyhow::ensure!(!n.is_empty(), "the name is empty");
    anyhow::ensure!(n.chars().count() <= 60, "the name is too long");
    std::fs::write(inst.dir.join("name"), format!("{n}\n"))?;
    Ok(())
}

fn darlingserver_uses(prefix: &Path) -> bool {
    let want = prefix.to_string_lossy();
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| {
        let p = e.path();
        read(&format!("{}/comm", p.display())).trim() == "darlingserver" && read(&format!("{}/cmdline", p.display())).split('\0').nth(1) == Some(want.as_ref())
    })
}

/// What `delete` removes (for the confirmation and the MCP/CLI): the device dir and, when they are this phone's own,
/// its Darling prefix, state dir, frame ring and boot log.
pub fn delete_plan(inst: &Instance) -> Vec<PathBuf> {
    let mut v = vec![inst.dir.clone()];
    let sfx = inst.id.strip_prefix("device-a64").unwrap_or("");
    if inst.is_default || sfx.is_empty() {
        return v;
    }
    if inst.prefix == own_prefix(&inst.id) && inst.prefix.exists() {
        v.push(inst.prefix.clone());
    }
    let own_state = repo_root().join("var").join(format!("run-a64{sfx}"));
    if inst.state_dir == own_state && inst.state_dir.exists() {
        v.push(inst.state_dir.clone());
    }
    for ring in [inst.ring.clone(), ring_for(&inst.id)] {
        if ring.exists() && !v.contains(&ring) {
            v.push(ring);
        }
    }
    let link = PathBuf::from("/dev/shm").join(crate::rundir::ring_name(&inst.id));
    if link.symlink_metadata().is_ok() {
        v.push(link);
    }
    if boot_log(inst).exists() {
        v.push(boot_log(inst));
    }
    v
}

/// Removes a phone that is off. The default phone (its dirs are the scripts' defaults) is never removed, nor a dir a
/// running container uses.
pub fn delete(inst: &Instance, st: Option<&Status>) -> Result<()> {
    anyhow::ensure!(!inst.is_default, "the main device can't be removed");
    anyhow::ensure!(st.is_none_or(|s| s.phase == Phase::Off && s.launchd_pid.is_none()), "stop {} first", inst.name);
    anyhow::ensure!(inst.dir.starts_with(repo_root().join("var")) && inst.id.starts_with("device-a64") && inst.id != "device-a64", "not a device dir: {}", inst.dir.display());
    let plan = delete_plan(inst);
    for p in &plan {
        anyhow::ensure!(!(p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("a64prefix")) && darlingserver_uses(p)), "{} is in use", p.display());
    }
    // the state dir's `device` file must name this phone (another boot may have borrowed it)
    for p in &plan {
        if p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("run-a64")) {
            let dev = read(&format!("{}/device", p.display()));
            anyhow::ensure!(dev.trim().is_empty() || inst.is_dir(dev.trim()), "{} belongs to {}", p.display(), dev.trim());
        }
    }
    for p in &plan {
        let r = if p.symlink_metadata().is_ok_and(|m| m.is_dir()) { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        r.with_context(|| format!("removing {}", p.display()))?;
    }
    // its watch / iPhone pairs go with it (as Xcode drops a deleted simulator's pairs)
    for p in crate::pairs::list().into_iter().filter(|p| !inst.udid.is_empty() && p.peer_of(&inst.udid).is_some()) {
        if let Err(e) = crate::pairs::unpair(&p.id) {
            tracing::warn!(device = %inst.name, "removing {}'s pair {}: {e:#}", inst.name, p.id);
        }
    }
    Ok(())
}

/// Feature or boot settings changed after this boot started (by the hub, the CLI or the MCP server): a restart
/// applies them.
pub fn needs_restart(inst: &Instance, st: Option<&Status>) -> bool {
    let Some(boot) = st.filter(|s| s.phase != Phase::Off).and_then(|s| s.boot_time) else { return false };
    let mtime = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    [crate::features::profile_path(&inst.dir), settings_path(&inst.dir)].into_iter().filter_map(mtime).any(|t| t > boot + 1.0)
}

#[cfg(test)]
mod models2_tests {
    #[test]
    fn duo_inner_display() {
        let d = super::inner_display("iPhone19,4", std::path::Path::new("/run/user/1/x86sim-a64-d-simfb.ring")).expect("Duo has an inner screen");
        assert_eq!((d.id, d.size, d.rotation, d.upright()), (3, (2007, 2853), 270, (2853, 2007)));
        assert_eq!(d.ring, std::path::PathBuf::from("/run/user/1/x86sim-a64-d-simfb-3.ring"));
        assert!(super::inner_display("iPhone18,3", std::path::Path::new("/x.ring")).is_none());
    }

    #[test]
    fn same_path_through_a_symlinked_state_dir() {
        // a worktree's var -> the main var: one socket, two spellings (Load 1: its mtlvk was stopped as unused)
        let t = std::env::temp_dir().join(format!("x86sim-samepath-{}", std::process::id()));
        let real = t.join("main/var/run-a64-p");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(t.join("wt")).unwrap();
        std::os::unix::fs::symlink(t.join("main/var"), t.join("wt/var")).unwrap();
        std::fs::write(real.join("mtlvk.sock"), b"").unwrap();
        let (a, b) = (real.join("mtlvk.sock"), t.join("wt/var/run-a64-p/mtlvk.sock"));
        assert!(crate::boot::proc::same_path(&a, &b));
        assert!(crate::boot::proc::same_path(&real.join("gone.sock"), &t.join("wt/var/run-a64-p/gone.sock"))); // unlinked
        assert!(!crate::boot::proc::same_path(&a, &real.join("mtlvk-cpu.sock")));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
