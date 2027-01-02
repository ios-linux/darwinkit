//! Pre-translate (the AOT image per iOS version) for the web hub's page, and the automatic runs that keep every
//! version's image up to date: at start, 5 s after a device stops (its .live feedback is written at exit), when the
//! installed versions change and every 30 min, each present version is checked in turn and built or updated when it
//! has no image or a stale one. Runs are niced; the new image goes in by a rename, so running devices keep the one they
//! mapped and their next app start gets the new one.
//!
//! The automatic runs happen only while the hub is in use (a page of it polled in the last 10 minutes), as they did
//! while the desktop launcher's window was open: an `x86sim serve` started for a share link or by an agent doesn't
//! start pre-translating on its own.
use crate::{aot, host, sim};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A version checked by the automatic update, and its status (None: couldn't plan it)
type AutoCheck = (PathBuf, Option<aot::Status>);

#[derive(Default)]
struct Planned {
    status: Option<Result<aot::Status, String>>,
    busy: bool,
}

pub struct Aot {
    pub runtime_root: Option<PathBuf>,
    pub device: Option<PathBuf>,
    jc: PathBuf,
    paths: aot::Paths,
    pub cfg: aot::Config,
    planned: Arc<Mutex<Planned>>,
    child: Option<Child>,
    progress: Option<aot::Progress>,
    last_poll: Instant,
    pub cores: usize,
    pub max_cores: usize,
    pub message: String,
    /// pid of the run whose failure `message` reports: a later successful run (ours or another's) clears it
    message_pid: Option<u32>,
    auto_at: Option<Instant>,
    auto_queue: Vec<PathBuf>,
    auto_checking: bool,
    auto_result: Arc<Mutex<Option<AutoCheck>>>,
    /// the user stopped a run: no automatic one until the server restarts or a run is started by hand
    pub auto_paused: bool,
    /// Settings: automatic runs turned off (hub aot_auto = false)
    pub auto_off: bool,
    /// the present versions (what to keep up to date)
    pub runtimes: Vec<PathBuf>,
}

impl Aot {
    pub(super) fn new() -> Aot {
        let rt = host::runtimes().into_iter().find(|r| r.present && r.restricted_to.is_empty()).map(|r| r.root);
        let jc = rt.as_deref().map(sim::jc_for).unwrap_or_else(aot::Paths::default_jc);
        let paths = aot::Paths::new(&jc);
        let cfg = paths.load_config();
        let max_cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        let a = Aot {
            runtime_root: rt,
            device: cfg.device.clone(),
            jc,
            paths,
            cfg,
            planned: Default::default(),
            child: None,
            progress: None,
            last_poll: Instant::now() - Duration::from_secs(60),
            cores: (max_cores / 2).max(1),
            max_cores,
            message: String::new(),
            message_pid: None,
            auto_at: Some(Instant::now() + Duration::from_secs(20)),
            auto_queue: vec![],
            auto_checking: false,
            auto_result: Default::default(),
            auto_paused: false,
            auto_off: !host::load_hub().aot_auto,
            runtimes: vec![],
        };
        if a.runtime_root.is_some() {
            a.refresh();
        }
        a
    }

    pub fn select(&mut self, rt: PathBuf, device: Option<PathBuf>) {
        self.jc = sim::jc_for(&rt);
        self.paths = aot::Paths::new(&self.jc);
        self.cfg = self.paths.load_config();
        self.device = device.or_else(|| device_for(&rt, &self.cfg));
        self.runtime_root = Some(rt);
        self.progress = None;
        self.planned.lock().unwrap().status = None;
        self.refresh();
    }

    fn effective_cfg(&self) -> aot::Config {
        let mut c = self.cfg.clone();
        if let Some(r) = &self.runtime_root {
            c.runtime_root = r.clone();
        }
        c.device = self.device.clone();
        c
    }

    pub fn save_cfg(&self) {
        let _ = self.paths.save_config(&self.effective_cfg());
    }

    /// Plans the selected version again (in the background)
    pub fn refresh(&self) {
        let sh = self.planned.clone();
        {
            let mut g = sh.lock().unwrap();
            if g.busy {
                return;
            }
            g.busy = true;
        }
        let (paths, cfg) = (aot::Paths::new(&self.jc), self.effective_cfg());
        std::thread::spawn(move || {
            let r = aot::plan(&paths, &cfg).map(|p| p.status(&paths)).map_err(|e| format!("{e:#}"));
            let mut g = sh.lock().unwrap();
            g.status = Some(r);
            g.busy = false;
        });
    }

    /// A run of ours, or one started elsewhere (x86sim aot, the MCP server) that is still alive.
    pub fn building(&self) -> bool {
        self.child.is_some() || self.external_run().is_some()
    }

    /// The pid of a live run this server didn't start (from progress.json).
    fn external_run(&self) -> Option<u32> {
        let p = self.progress.as_ref()?;
        (self.child.is_none() && matches!(p.state.as_str(), "planning" | "building" | "assembling") && alive(p.pid) && pid_is_aot(p.pid)).then_some(p.pid)
    }

    /// Check every version again soon (a device stopped, the versions changed).
    pub fn want_auto(&mut self, after: Duration) {
        // X86SIM_NO_AUTO_AOT=1: no pre-translate pass on its own (a hub started for screenshots or tests would
        // otherwise update a shared cache in the background, and get killed half-way when the test ends)
        if self.auto_off || no_auto_env() {
            return;
        }
        self.auto_at = Some(Instant::now() + after);
    }

    fn auto_tick(&mut self, in_use: bool) {
        if self.auto_off || no_auto_env() {
            // a check already under way is dropped too: its result would start a run
            self.auto_queue.clear();
            *self.auto_result.lock().unwrap() = None;
            self.auto_checking = false;
            return;
        }
        if self.auto_paused || self.building() {
            return;
        }
        let done = self.auto_result.lock().unwrap().take();
        if let Some((rt, st)) = done {
            self.auto_checking = false;
            // no image yet, a stale one, or translated parts not yet put together (not while the installed translator
            // can't use any image: the run would only fail, every 30 min; the page says why)
            if st.is_some_and(|s| s.total > 0 && s.translator_mismatch.is_none() && (!s.image_current || s.stale + s.missing > 0)) {
                self.select(rt, None);
                self.start_build(false);
                return;
            }
        }
        if self.auto_checking || !in_use {
            return;
        }
        if self.auto_queue.is_empty() {
            if !self.auto_at.is_some_and(|t| Instant::now() >= t) || self.runtimes.is_empty() {
                return;
            }
            // Darling must be installed: the builder runs its stress test in the runtime
            if crate::setup::darling_state() != crate::setup::DarlingState::Ready {
                self.auto_at = Some(Instant::now() + Duration::from_secs(30));
                return;
            }
            self.auto_at = Some(Instant::now() + Duration::from_secs(30 * 60));
            self.auto_queue = self.runtimes.clone();
        }
        let rt = self.auto_queue.remove(0);
        self.auto_checking = true;
        let slot = self.auto_result.clone();
        std::thread::spawn(move || {
            let paths = aot::Paths::new(&sim::jc_for(&rt));
            let mut cfg = paths.load_config();
            cfg.device = device_for(&rt, &cfg);
            cfg.runtime_root = rt.clone();
            let st = aot::plan(&paths, &cfg).ok().map(|p| p.status(&paths));
            *slot.lock().unwrap() = Some((rt, st));
        });
    }

    /// Called every second or so by the hub's ticker.
    pub fn tick(&mut self, in_use: bool) {
        self.auto_tick(in_use);
        if let Some(c) = &mut self.child {
            if let Ok(Some(code)) = c.try_wait() {
                let pid = c.id();
                self.child = None;
                if !code.success() {
                    // the builder's own words (x86sim-aot: …), not just "failed"
                    let log = std::fs::read_to_string(aot::scratch().join("launcher-aot.log")).unwrap_or_default();
                    let last = log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                    let last = last.strip_prefix("x86sim-aot: ").unwrap_or(last);
                    self.message = if last.is_empty() { format!("The run stopped ({code})") } else { last.to_string() };
                    self.message_pid = Some(pid);
                } else {
                    self.message.clear();
                    self.message_pid = None;
                }
                self.last_poll = Instant::now() - Duration::from_secs(1);
                self.progress = read_progress(&self.paths);
                self.refresh();
            }
        }
        // progress.json: twice a second while a run is live (ours or another's), else every few seconds (a run
        // started from the command line or the MCP server shows up)
        let every = if self.building() { Duration::from_millis(500) } else { Duration::from_secs(4) };
        if self.last_poll.elapsed() > every {
            self.last_poll = Instant::now();
            let was = self.building();
            self.progress = read_progress(&self.paths);
            if let Some(p) = &self.progress {
                if p.state == "done" && !self.message.is_empty() && self.message_pid != Some(p.pid) {
                    self.message.clear();
                    self.message_pid = None;
                }
            }
            // a run elsewhere just ended: the parts' states changed
            if was && !self.building() {
                self.refresh();
            }
        }
    }

    pub fn start_build(&mut self, full: bool) {
        self.save_cfg();
        // Reap any previously running child before replacing it so we never leak a live AOT builder or zombie.
        if let Some(mut old) = self.child.take() {
            if matches!(old.try_wait(), Ok(None)) {
                unsafe { libc::kill(old.id() as i32, libc::SIGTERM) };
                std::thread::spawn(move || {
                    let _ = old.wait();
                });
            }
        }
        // background work: niced, so devices and the desktop stay responsive while it runs
        let mut cmd = Command::new("nice");
        cmd.args(["-n", "10"]).arg(aot::bin()).arg("aot").arg("--jc").arg(&self.jc);
        if let Some(d) = &self.device {
            cmd.arg("--device").arg(d);
        }
        cmd.arg(if full { "build" } else { "update" });
        if full {
            cmd.arg("--full");
        }
        cmd.args(["--workers", &self.cores.to_string()]);
        cmd.stdin(Stdio::null());
        match std::fs::File::create(aot::scratch().join("launcher-aot.log")) {
            Ok(l) => {
                cmd.stdout(l.try_clone().map(Stdio::from).unwrap_or(Stdio::null())).stderr(Stdio::from(l));
            }
            Err(_) => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        match crate::proc_guard::spawn_guarded(&mut cmd) {
            Ok(c) => {
                self.child = Some(c);
                self.message.clear();
                self.auto_paused = false;
            }
            Err(e) => self.message = format!("cannot start x86sim-aot: {e}"),
        }
    }

    /// Stops the run (ours or another's): x86sim aot ends its builders and records what finished (resumable).
    pub fn cancel(&mut self) {
        let pid = self.child.as_ref().map(|c| c.id()).or_else(|| self.external_run());
        self.auto_paused = true;
        self.auto_queue.clear();
        if let Some(pid) = pid {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }

    /// The page's view: versions, the selected one, its devices, status (without the parts), progress, options
    pub fn view(&self, with_parts: bool) -> Value {
        let present: Vec<host::Runtime> = host::runtimes().into_iter().filter(|r| r.present).collect();
        let versions: Vec<Value> = present
            .iter()
            .map(|r| {
                let twin = present.iter().filter(|o| o.label() == r.label()).count() > 1;
                json!({"root": r.root, "label": if twin { format!("{} ({})", r.label(), r.build) } else { r.label() }, "platform": r.platform, "build": r.build})
            })
            .collect();
        let devices: Vec<Value> = crate::instance::list().into_iter().filter(|i| Some(&i.runtime_root) == self.runtime_root.as_ref()).map(|i| json!({"name": i.name, "dir": i.dir})).collect();
        let (status, busy) = {
            let g = self.planned.lock().unwrap();
            (g.status.clone(), g.busy)
        };
        let status = match status {
            Some(Ok(s)) => {
                let mut v = serde_json::to_value(&s).unwrap_or_default();
                v["translated_mb"] = json!(s.chunks.iter().map(|c| c.slot_mb).sum::<f64>().max(0.0));
                if !with_parts {
                    v["chunks"] = Value::Null;
                }
                v
            }
            Some(Err(e)) => json!({"error": e}),
            None => Value::Null,
        };
        json!({
            "versions": versions,
            "root": self.runtime_root,
            "device": self.device,
            "devices": devices,
            "status": status,
            "checking": busy,
            "progress": self.progress,
            "building": self.building(),
            "external": self.external_run(),
            "message": self.message,
            "scope": self.cfg.scope,
            "follow_features": self.cfg.follow_features,
            "cores": self.cores,
            "max_cores": self.max_cores,
            "auto": !self.auto_off,
            "paused": self.auto_paused,
            "built": self.paths.manifest().exists(),
            // the installed translator can't use any image x86sim aot names (key.rs; its symbols, cached by the file's
            // stamp: a reinstall shows without a re-check, and it shows when no version could be planned too)
            "translator_mismatch": crate::key::translator_mismatch(),
        })
    }
}

fn no_auto_env() -> bool {
    std::env::var_os("X86SIM_NO_AUTO_AOT").is_some_and(|v| v == "1")
}

fn read_progress(p: &aot::Paths) -> Option<aot::Progress> {
    std::fs::read(p.progress()).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// The device whose apps and feature choices a version's image follows: the one saved for it, else its first device.
fn device_for(rt: &Path, cfg: &aot::Config) -> Option<PathBuf> {
    cfg.device.clone().filter(|d| sim::device_runtime(d) == rt).or_else(|| sim::devices().into_iter().map(|d| d.1).find(|d| sim::device_runtime(d) == rt))
}

/// The pid is an x86sim aot (a reused pid is not a run)
fn pid_is_aot(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim().starts_with("x86sim-aot"))
}

fn alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{pid}")).exists()
}

impl Drop for Aot {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
