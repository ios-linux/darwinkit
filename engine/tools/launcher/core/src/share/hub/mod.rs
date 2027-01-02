//! The hub: everything the web page manages on this machine beyond driving a device (it replaces the desktop
//! launcher's pages): adding, renaming, removing, cloning and erasing devices and their boot settings; iOS versions
//! (Apple's catalogue, downloads, deleting); pre-translation; hub settings, disk use and self-update; the setup steps;
//! the Develop toolchain; the pools; the Apple Account sign-in.
//!
//! Access: the server's owner only (the main control token, or the user's own local browser, see server.rs). The Apple
//! Account needs the local browser or the owner on their own tailnet (`account_browser`: `tailscale serve`, never Funnel
//! or cloudflared); installing Darling needs the local browser itself (`local_browser`). A share link, Funnel or
//! cloudflared never gets to type an Apple ID into this machine or start a root install, whatever its token.
//!
//! Background work (downloads, pre-translate runs, the sign-in, setup and toolchain jobs) runs in the server, so it
//! goes on when the page is closed; the page polls `GET /api/hub/...` for its state. The automatic upkeep (pre-translate
//! updates, the restart of a stalled first boot, the update check) runs while the hub is in use: a page of it asked for
//! something in the last 10 minutes.
pub mod account;
pub mod aot;

use super::now_s;
use super::server::{Grant, Req, Server};
use crate::{host, instance, sim};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An answer: (HTTP code, JSON body)
pub type Answer = (u16, Value);

fn ok(v: Value) -> Answer {
    (200, v)
}

fn err(code: u16, e: impl std::fmt::Display) -> Answer {
    (code, json!({"error": e.to_string()}))
}

/// The self-update's state (AppImage only)
#[derive(Clone, Default)]
enum Upd {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(crate::update::Release),
    Downloading(crate::update::Release),
    Ready(crate::update::Release, PathBuf),
    Failed(String),
}

#[derive(Default)]
struct Sizes {
    measuring: bool,
    map: HashMap<PathBuf, u64>,
}

#[derive(Default)]
struct Darling {
    installing: bool,
    line: String,
    result: Option<Result<(), String>>,
}

/// Messages for the page's toasts: the last number given, and the newest 50
type Msgs = Mutex<(u64, VecDeque<(u64, String)>)>;

#[derive(Default)]
pub struct Hub {
    /// made on first use (a server that only shares devices never plans a pre-translate run)
    aot_cell: std::sync::OnceLock<Mutex<aot::Aot>>,
    account: Mutex<account::Account>,
    upd: Arc<Mutex<Upd>>,
    upd_done: Arc<AtomicU64>,
    upd_checked: Mutex<Option<Instant>>,
    sizes: Arc<Mutex<Sizes>>,
    catalogue: Arc<Mutex<(Option<Vec<host::Catalogue>>, bool)>>,
    darling: Arc<Mutex<Darling>>,
    checks: Arc<Mutex<(Option<Vec<crate::setup::Check>>, bool)>>,
    pools_busy: Arc<Mutex<HashSet<String>>>,
    /// messages for the page's toasts, numbered
    msgs: Arc<Msgs>,
    /// unix seconds of the last request of a hub page
    seen: AtomicU64,
    first_boot_retried: Mutex<HashSet<String>>,
    was_running: Mutex<HashSet<String>>,
    /// a download asked for from the page, until its process shows (or 20 s)
    fetch_started: Mutex<HashMap<String, Instant>>,
}

impl Hub {
    fn aot(&self) -> std::sync::MutexGuard<'_, aot::Aot> {
        self.aot_cell.get_or_init(|| Mutex::new(aot::Aot::new())).lock().unwrap()
    }

    pub fn say(&self, m: impl Into<String>) {
        say(&self.msgs, m.into());
    }

    fn in_use(&self) -> bool {
        now_s().saturating_sub(self.seen.load(Ordering::Relaxed)) < 600
    }

    /// The upkeep, every second (hub/mod.rs doc): pre-translate, the first-boot restart, the update check
    pub fn tick(&self, srv: &Server) {
        // a device started from the hub is held by it (crate::queue): its lease runs on while its screen is watched
        {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let now = now_s();
            if now.saturating_sub(LAST.load(Ordering::Relaxed)) >= 30 {
                LAST.store(now, Ordering::Relaxed);
                for (k, _) in crate::share::video::streams().into_iter().filter(|(_, st)| st.viewers > 0) {
                    if let Some(i) = instance::find(&k.phone) {
                        let _ = crate::queue::watched(&i.dir);
                    }
                }
            }
        }
        // the Apple Account with renewal on: asked every 30 min whether the session still works (it is used, and an
        // ended one is signed in again with the kept password: crate::account::renew), page open or not
        {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let now = now_s();
            if now.saturating_sub(LAST.load(Ordering::Relaxed)) >= 1800 {
                LAST.store(now, Ordering::Relaxed);
                if crate::account::renews() {
                    self.account.lock().unwrap().refresh(true);
                }
            }
        }
        let in_use = self.in_use();
        if !in_use && self.aot_cell.get().is_none() {
            return;
        }
        let hub = host::load_hub();
        {
            let mut a = self.aot();
            a.auto_off = !hub.aot_auto;
            // the versions to keep pre-translated: a new or removed one is checked soon
            if in_use {
                let present: Vec<PathBuf> = host::runtimes().into_iter().filter(|r| r.present).map(|r| r.root).collect();
                if present != a.runtimes {
                    if !a.runtimes.is_empty() {
                        a.want_auto(Duration::from_secs(5));
                    }
                    a.runtimes = present;
                }
            }
            a.tick(in_use);
        }
        if !in_use {
            return;
        }
        let sts = srv.devices.statuses();
        let running: HashSet<String> = sts.iter().filter(|s| s.phase != instance::Phase::Off).map(|s| s.id.clone()).collect();
        {
            let mut was = self.was_running.lock().unwrap();
            if was.iter().any(|id| !running.contains(id)) {
                // its .live feedback is written at exit
                self.aot().want_auto(Duration::from_secs(5));
            }
            *was = running;
        }
        // a new phone's first boot can stall on iOS's app database (known; the second boot works): restart it once
        // (the boot watchdog, crate::bootwatch, keeps the same record and may have done it already)
        for s in sts.iter().filter(|s| instance::first_boot_stalled(s)) {
            if !self.first_boot_retried.lock().unwrap().insert(s.id.clone()) {
                continue;
            }
            let Some(inst) = instance::find(&s.id) else { continue };
            if crate::bootwatch::restarted_recently(&inst.dir) {
                continue;
            }
            crate::bootwatch::note_restart(&inst.dir, "first boot idle before its home screen (hub)");
            if crate::sim::restart(&inst.dir).is_ok() {
                self.say(format!("{}: first start stalled, restarting it once", inst.name));
            }
        }
        // self-update: at start and every 6 hours
        if hub.check_updates && crate::update::running_appimage().is_some() {
            let due = self.upd_checked.lock().unwrap().is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600));
            if due {
                self.update_check(&hub.channel);
            }
        }
    }

    fn update_check(&self, channel: &str) {
        if matches!(*self.upd.lock().unwrap(), Upd::Checking | Upd::Downloading(_) | Upd::Ready(..)) {
            return;
        }
        *self.upd_checked.lock().unwrap() = Some(Instant::now());
        *self.upd.lock().unwrap() = Upd::Checking;
        let (ph, channel) = (self.upd.clone(), channel.to_string());
        std::thread::spawn(move || {
            let r = match crate::update::check(&channel) {
                Ok(Some(rel)) => Upd::Available(rel),
                Ok(None) => Upd::UpToDate,
                Err(e) => Upd::Failed(format!("Couldn't check for updates: {e:#}")),
            };
            *ph.lock().unwrap() = r;
        });
    }

    fn update_view(&self) -> Value {
        let supported = crate::update::running_appimage().is_some();
        let hub = host::load_hub();
        let (phase, rel, extra) = match self.upd.lock().unwrap().clone() {
            Upd::Idle => ("idle", None, Value::Null),
            Upd::Checking => ("checking", None, Value::Null),
            Upd::UpToDate => ("up-to-date", None, Value::Null),
            Upd::Available(r) => ("available", Some(r), Value::Null),
            Upd::Downloading(r) => {
                let f = if r.asset_size > 0 { self.upd_done.load(Ordering::Relaxed) as f64 / r.asset_size as f64 } else { 0.0 };
                ("downloading", Some(r), json!(f.min(1.0)))
            }
            Upd::Ready(r, _) => ("ready", Some(r), Value::Null),
            Upd::Failed(e) => ("failed", None, json!(e)),
        };
        json!({
            "supported": supported,
            "version": crate::setup::version(),
            "check": hub.check_updates,
            "channel": crate::update::effective_channel(&hub.channel),
            "phase": phase,
            "release": rel.map(|r| json!({"tag": r.tag, "url": r.url, "size": r.asset_size, "prerelease": r.prerelease})),
            "progress": if phase == "downloading" { extra.clone() } else { Value::Null },
            "error": if phase == "failed" { extra } else { Value::Null },
        })
    }
}

fn say(msgs: &Msgs, m: String) {
    let mut g = msgs.lock().unwrap();
    g.0 += 1;
    let n = g.0;
    g.1.push_back((n, m));
    while g.1.len() > 50 {
        g.1.pop_front();
    }
}

/// The user's own browser on this machine (server.rs local_trusted plus the peer's uid), whatever token it carries
fn local_browser(req: &Req) -> bool {
    super::server::local_trusted(req) && super::server::peer_uid(req.peer, req.local) == Some(unsafe { libc::getuid() })
}

/// Who may use the Apple Account: the local browser, or the owner on their own tailnet (`tailscale serve`; never
/// Funnel, cloudflared or a share link: server.rs tailnet_owner)
fn account_browser(req: &Req) -> bool {
    local_browser(req) || super::server::tailnet_owner(req)
}

/// `cur` with the keys it has that `b` names replaced by `b`'s values (other keys in `b` are ignored)
fn merged<T: serde::Serialize + serde::de::DeserializeOwned>(cur: &T, b: &Value) -> serde_json::Result<T> {
    let mut v = serde_json::to_value(cur)?;
    if let (Some(o), Some(cur)) = (b.as_object(), v.as_object_mut()) {
        for (k, x) in o {
            if cur.contains_key(k) {
                cur.insert(k.clone(), x.clone());
            }
        }
    }
    serde_json::from_value(v)
}

fn body(req: &Req) -> Value {
    serde_json::from_slice(&req.body).unwrap_or(Value::Null)
}

fn inst_or_404(id: &str) -> Result<instance::Instance, Answer> {
    instance::find(id).ok_or_else(|| err(404, "no such device"))
}

/// The hub's endpoints: `/api/hub/...` and the device administration under `/api/phones/<id>/...`. None: not ours.
pub fn handle(srv: &Arc<Server>, req: &mut Req, g: &Grant, seg: &[&str]) -> Option<Answer> {
    let owner = g.role == super::Role::Control && g.owner;
    let hub = &srv.hub;
    let m = req.method.clone();
    let a = match (m.as_str(), seg) {
        (_, ["api", "hub", ..]) if !owner => err(403, "the server's owner only"),
        (_, ["api", "hub", rest @ ..]) => {
            hub.seen.store(now_s(), Ordering::Relaxed);
            route(srv, req, rest)
        }
        // device administration (the desktop launcher's rename / remove / clone / erase / Advanced): owner only
        ("POST", ["api", "phones", id, act @ ("rename" | "remove" | "clone" | "erase" | "settings" | "install")]) if owner => {
            hub.seen.store(now_s(), Ordering::Relaxed);
            match inst_or_404(id) {
                Ok(inst) => device_post(srv, &inst, act, req),
                Err(a) => a,
            }
        }
        ("GET", ["api", "phones", id, act @ ("remove" | "settings")]) if owner => match inst_or_404(id) {
            Ok(inst) => device_get(srv, &inst, act),
            Err(a) => a,
        },
        _ => return None,
    };
    Some(a)
}

fn route(srv: &Arc<Server>, req: &mut Req, seg: &[&str]) -> Answer {
    let hub = &srv.hub;
    let method = req.method.clone();
    match (method.as_str(), seg) {
        // the page's frame: what runs, messages since `after`, update and pre-translate in one line each
        ("GET", ["state"]) => {
            let after: u64 = req.query.get("after").and_then(|v| v.parse().ok()).unwrap_or(0);
            let sts = srv.devices.statuses();
            let on: Vec<&instance::Status> = sts.iter().filter(|s| s.phase != instance::Phase::Off).collect();
            let (n, msgs): (u64, Vec<Value>) = {
                let g = hub.msgs.lock().unwrap();
                (g.0, g.1.iter().filter(|(k, _)| *k > after).map(|(k, t)| json!({"n": k, "text": t})).collect())
            };
            let a = hub.aot();
            let p = a.view(false);
            // (x86sim_hubapi::HubState)
            ok(json!({
                "schema": 1,
                "running": on.len(), "memory_mb": instance::total_mb(&on), "n": n, "messages": msgs,
                "aot": {"building": p["building"], "progress": p["progress"]},
                "update": hub.update_view(),
                "setup_needed": crate::setup::needed(),
                "hub": host::load_hub(),
                "local": local_browser(req),
                "account": account_browser(req),
                "pools": !crate::pool::pools().is_empty(),
            }))
        }
        // ---- hub settings ----
        ("GET", ["settings"]) => {
            let disk = host::disk(&crate::aot::scratch());
            let sizes = hub.sizes.lock().unwrap();
            let mut v: Vec<(&PathBuf, &u64)> = sizes.map.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            let rows: Vec<Value> = v
                .into_iter()
                .map(|(p, b)| {
                    let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let what = if name.starts_with("jc-") || name == "jitcache" {
                        "Translated code"
                    } else if name.starts_with("a64prefix") {
                        "System files"
                    } else {
                        "Device data"
                    };
                    json!({"path": p, "name": name, "what": what, "bytes": b})
                })
                .collect();
            ok(json!({
                "hub": host::load_hub(),
                "gpu_helpers": host::mtlvk_pids().len(),
                "disk": {"free_gb": disk.free_gb, "total_gb": disk.total_gb, "path": crate::aot::scratch()},
                "sizes": rows, "measuring": sizes.measuring,
                "update": hub.update_view(),
            }))
        }
        ("POST", ["settings"]) => {
            let b = body(req);
            let mut h = host::load_hub();
            match merged(&h, &b) {
                Ok(n) => {
                    let channel_changed = n.channel != h.channel;
                    let auto_on = n.aot_auto && !h.aot_auto;
                    h = n;
                    if let Err(e) = host::save_hub(&h) {
                        return err(500, format!("{e:#}"));
                    }
                    let mut a = hub.aot();
                    a.auto_off = !h.aot_auto;
                    if auto_on {
                        a.want_auto(Duration::from_secs(5));
                    }
                    drop(a);
                    if channel_changed && matches!(*hub.upd.lock().unwrap(), Upd::Available(_) | Upd::UpToDate | Upd::Failed(_) | Upd::Idle) {
                        hub.update_check(&h.channel);
                    }
                    ok(json!({"hub": h}))
                }
                Err(e) => err(400, e),
            }
        }
        ("POST", ["measure"]) => {
            let mut s = hub.sizes.lock().unwrap();
            if s.measuring {
                return ok(json!({"measuring": true}));
            }
            s.measuring = true;
            s.map.clear();
            let mut dirs: Vec<PathBuf> = host::runtimes().into_iter().map(|r| r.jc).collect();
            for i in instance::list() {
                dirs.push(i.prefix.clone());
                dirs.push(i.dir.clone());
            }
            let sizes = hub.sizes.clone();
            std::thread::spawn(move || {
                for d in dirs {
                    if !d.exists() {
                        continue;
                    }
                    let n = host::dir_size(&d);
                    sizes.lock().unwrap().map.insert(d, n);
                }
                sizes.lock().unwrap().measuring = false;
            });
            ok(json!({"measuring": true}))
        }
        // ---- self-update ----
        ("POST", ["update", what]) => {
            let ch = host::load_hub().channel;
            match *what {
                "check" => {
                    if !matches!(*hub.upd.lock().unwrap(), Upd::Downloading(_)) {
                        *hub.upd.lock().unwrap() = Upd::Idle;
                    }
                    hub.update_check(&ch);
                    ok(hub.update_view())
                }
                "download" => {
                    let Some(target) = crate::update::running_appimage() else { return err(409, "AppImage only") };
                    let rel = match hub.upd.lock().unwrap().clone() {
                        Upd::Available(r) => r,
                        _ => return err(409, "no update to download"),
                    };
                    *hub.upd.lock().unwrap() = Upd::Downloading(rel.clone());
                    hub.upd_done.store(0, Ordering::Relaxed);
                    let (ph, done) = (hub.upd.clone(), hub.upd_done.clone());
                    std::thread::spawn(move || {
                        let r = match crate::update::install(&rel, &target, done) {
                            Ok(p) => Upd::Ready(rel, p),
                            Err(e) => Upd::Failed(format!("Update failed: {e:#}")),
                        };
                        *ph.lock().unwrap() = r;
                    });
                    ok(hub.update_view())
                }
                // the new AppImage's server takes over (devices keep running); the page reconnects to it
                "restart" => {
                    let path = match hub.upd.lock().unwrap().clone() {
                        Upd::Ready(_, p) => p,
                        _ => return err(409, "no update ready"),
                    };
                    match relaunch_server(srv, &path) {
                        Ok(()) => ok(json!({"restarting": true})),
                        Err(e) => err(500, format!("Couldn't restart: {e:#}")),
                    }
                }
                _ => err(404, "unknown"),
            }
        }
        // ---- iOS / tvOS / watchOS / visionOS versions ----
        ("GET", ["runtimes"]) => ok(runtimes_view(hub, req.query.get("betas").is_some_and(|v| v == "1"))),
        ("POST", ["runtimes", "check"]) => {
            refresh_catalogue(hub, true);
            ok(json!({"checking": true}))
        }
        ("POST", ["runtimes", what @ ("fetch" | "cancel" | "discard")]) => {
            let b = body(req);
            let build = b["build"].as_str().unwrap_or("").to_string();
            if build.is_empty() || !build.chars().all(|c| c.is_ascii_alphanumeric()) {
                return err(400, "build");
            }
            match *what {
                "fetch" => {
                    if host::fetches().iter().any(|f| f.build == build) || hub.fetch_started.lock().unwrap().get(&build).is_some_and(|t| t.elapsed() < Duration::from_secs(20)) {
                        return ok(json!({"fetching": true}));
                    }
                    match host::fetch(&build) {
                        Ok(_) => {
                            hub.fetch_started.lock().unwrap().insert(build.clone(), Instant::now());
                            hub.say(format!("Downloading {}", b["label"].as_str().unwrap_or(&build)));
                            ok(json!({"fetching": true}))
                        }
                        Err(e) => err(500, format!("Couldn't start the download: {e:#}")),
                    }
                }
                "cancel" => {
                    hub.fetch_started.lock().unwrap().remove(&build);
                    for f in host::fetches().into_iter().filter(|f| f.build == build) {
                        host::cancel_fetch(&f);
                    }
                    ok(json!({"cancelled": true}))
                }
                _ => match host::runtimes().into_iter().find(|r| r.build == build) {
                    Some(r) => match host::discard_download(&r) {
                        Ok(()) => ok(json!({"discarded": true})),
                        Err(e) => err(409, format!("Couldn't discard it: {e:#}")),
                    },
                    None => err(404, "no such download"),
                },
            }
        }
        ("GET", ["runtimes", "plan"]) => {
            let build = req.query.get("build").cloned().unwrap_or_default();
            match crate::rtdelete::find(&build) {
                Ok(r) => ok(serde_json::to_value(crate::rtdelete::plan(&r)).unwrap_or_default()),
                Err(e) => err(404, format!("{e:#}")),
            }
        }
        ("POST", ["runtimes", "delete"]) => {
            let b = body(req);
            let (build, all) = (b["build"].as_str().unwrap_or("").to_string(), b["all"].as_bool().unwrap_or(false));
            let r = crate::rtdelete::find(&build).map(|r| crate::rtdelete::plan(&r)).and_then(|p| crate::rtdelete::delete(&p, all).map(|f| (p.label.clone(), f)));
            match r {
                Ok((label, freed)) => {
                    let m = format!("Deleted {label} ({}): {} freed", if all { "everything" } else { "the version only" }, crate::rtdelete::gb(freed));
                    hub.aot().want_auto(Duration::from_secs(5));
                    ok(json!({"message": m}))
                }
                Err(e) => err(409, format!("Couldn't delete it: {e:#}")),
            }
        }
        ("POST", ["runtimes", "stop-devices"]) => {
            let b = body(req);
            let build = b["build"].as_str().unwrap_or("");
            match crate::rtdelete::find(build) {
                Ok(r) => {
                    let p = crate::rtdelete::plan(&r);
                    for d in p.running_devices() {
                        if let Some(i) = instance::find(&d.id) {
                            let _ = sim::stop(&i.dir);
                        }
                    }
                    ok(json!({"stopping": true}))
                }
                Err(e) => err(404, format!("{e:#}")),
            }
        }
        // ---- pre-translate ----
        ("GET", ["aot"]) => ok(hub.aot().view(true)),
        ("POST", ["aot", what]) => {
            let b = body(req);
            let mut a = hub.aot();
            match *what {
                "select" => {
                    let Some(root) = b["root"].as_str().map(PathBuf::from) else { return err(400, "root") };
                    if !host::runtimes().iter().any(|r| r.present && r.root == root) {
                        return err(404, "no such version");
                    }
                    if a.building() {
                        return err(409, "a run is going on");
                    }
                    if Some(&root) != a.runtime_root.as_ref() {
                        a.select(root, b["device"].as_str().map(PathBuf::from));
                    } else if let Some(d) = b["device"].as_str() {
                        a.device = if d.is_empty() { None } else { Some(PathBuf::from(d)) };
                        a.save_cfg();
                        a.refresh();
                    }
                    ok(a.view(true))
                }
                "start" => {
                    if a.building() {
                        return err(409, "a run is going on");
                    }
                    a.start_build(b["full"].as_bool().unwrap_or(false));
                    ok(a.view(false))
                }
                "cancel" => {
                    a.cancel();
                    ok(a.view(false))
                }
                "refresh" => {
                    a.refresh();
                    ok(a.view(false))
                }
                "options" => {
                    if let Some(s) = b["scope"].as_str() {
                        if !["hot", "loaded", "all"].contains(&s) {
                            return err(400, "scope: hot, loaded or all");
                        }
                        a.cfg.scope = s.into();
                    }
                    if let Some(f) = b["follow_features"].as_bool() {
                        a.cfg.follow_features = f;
                    }
                    if let Some(c) = b["cores"].as_u64() {
                        a.cores = (c as usize).clamp(1, a.max_cores);
                    }
                    a.save_cfg();
                    a.refresh();
                    ok(a.view(false))
                }
                _ => err(404, "unknown"),
            }
        }
        // ---- devices: the add dialog ----
        ("GET", ["models"]) => {
            let rts = host::runtimes();
            let cat = hub.catalogue.lock().unwrap().0.clone();
            if cat.is_none() {
                refresh_catalogue(hub, false);
            }
            let cat = cat.unwrap_or_default();
            let fetches = host::fetches();
            let models: Vec<Value> = sim::models()
                .into_iter()
                .map(|(name, id)| {
                    let mp = sim::model_platform(&id);
                    let fits = |r: &host::Runtime| r.platform == mp && (r.restricted_to.is_empty() || r.restricted_to.contains(&id)) && !r.unsupported.contains(&id);
                    let runtimes: Vec<Value> = rts
                        .iter()
                        .filter(|r| r.platform == mp)
                        .map(|r| {
                            let only = if r.restricted_to.is_empty() { String::new() } else { format!(" ({}) · {} only", r.build, r.restricted_to.join(", ")) };
                            json!({"root": r.root, "build": r.build, "label": format!("{}{only}", r.label()), "present": r.present, "fits": fits(r), "preferred": r.restricted_to.contains(&id)})
                        })
                        .collect();
                    let download = if rts.iter().any(|r| r.present && fits(r)) {
                        Value::Null
                    } else {
                        host::build_for_model(mp, &id, &rts, &cat)
                            .map(|(ver, build)| {
                                let pname = sim::platform_name(mp);
                                let what = if build == sim::platform_default_build(mp).1 { format!("{pname} {ver}") } else { format!("{pname} {ver} ({build})") };
                                json!({"build": build, "label": what, "fetch": fetches.iter().find(|f| f.build == build)})
                            })
                            .unwrap_or(Value::Null)
                    };
                    json!({"name": name, "id": id, "platform": mp, "platform_name": sim::platform_name(mp), "runtimes": runtimes, "download": download})
                })
                .collect();
            ok(json!(models))
        }
        ("POST", ["devices"]) => {
            let b = body(req);
            let (model, name, root) = (b["model"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""), b["runtime"].as_str().unwrap_or(""));
            if !sim::models().iter().any(|m| m.0 == model) {
                return err(400, "unknown model");
            }
            let Some(r) = host::runtimes().into_iter().find(|r| r.present && r.root == Path::new(root)) else { return err(400, "pick an installed version") };
            match sim::create_device(model, name.trim(), &r.root) {
                Ok(dir) => {
                    let i = instance::load(&dir);
                    srv.forget_phones();
                    ok(json!({"id": i.id, "name": i.name}))
                }
                Err(e) => err(500, format!("Couldn't add it: {e:#}")),
            }
        }
        // ---- setup ----
        ("GET", ["setup"]) => ok(setup_view(hub)),
        ("POST", ["setup", what]) => {
            let b = body(req);
            match *what {
                "recheck" => {
                    refresh_checks(hub);
                    ok(json!({}))
                }
                "darling" => {
                    if !local_browser(req) {
                        return err(403, "from this machine's own browser only");
                    }
                    let mut d = hub.darling.lock().unwrap();
                    if d.installing {
                        return ok(json!({"installing": true}));
                    }
                    d.installing = true;
                    d.result = None;
                    d.line.clear();
                    let dl = hub.darling.clone();
                    let checks = hub.checks.clone();
                    std::thread::spawn(move || {
                        let say = |s: &str| dl.lock().unwrap().line = s.to_string();
                        let r = crate::setup::install_darling(&say).map_err(|e| format!("{e:#}"));
                        let mut g = dl.lock().unwrap();
                        g.result = Some(r);
                        g.installing = false;
                        drop(g);
                        checks.lock().unwrap().0 = None;
                    });
                    ok(json!({"installing": true}))
                }
                "runtime" => {
                    let p = b["path"].as_str().unwrap_or("").trim();
                    if p.is_empty() {
                        return err(400, "path");
                    }
                    match crate::setup::link_runtime(Path::new(p)) {
                        Ok(n) => {
                            *hub.aot() = aot::Aot::new();
                            ok(json!({"message": format!("Using {n}")}))
                        }
                        Err(e) => err(400, format!("Can't use it: {e:#}")),
                    }
                }
                "desktop" => {
                    let r = if b["on"].as_bool().unwrap_or(false) {
                        match crate::desktop::appimage() {
                            Some(app) => crate::desktop::install(&app).map(|_| ()),
                            None => Err(anyhow::anyhow!("AppImage only")),
                        }
                    } else {
                        crate::desktop::uninstall().map(|_| ())
                    };
                    match r {
                        Ok(()) => ok(json!({})),
                        Err(e) => err(500, format!("{e:#}")),
                    }
                }
                "aot" => {
                    // the setup's pre-translate step: the first present version, its first device
                    let mut a = hub.aot();
                    if !a.building() {
                        if let Some(r) = host::runtimes().into_iter().find(|r| r.present) {
                            if a.runtime_root.as_ref() != Some(&r.root) {
                                a.select(r.root, None);
                            }
                            a.start_build(false);
                        }
                    }
                    ok(json!({}))
                }
                "done" => match crate::setup::mark_done() {
                    Ok(_) => ok(json!({})),
                    Err(e) => err(500, format!("{e:#}")),
                },
                _ => err(404, "unknown"),
            }
        }
        // ---- develop ----
        ("GET", ["develop"]) => {
            let st = crate::dev::status();
            let mut v = serde_json::to_value(&st).unwrap_or_default();
            if req.query.get("log").is_some_and(|l| l == "1") {
                if let Some(j) = &st.job {
                    v["log"] = json!(crate::dev::tail_bytes(&j.log, 64 * 1024));
                }
            }
            let acct = crate::account::load_meta().is_some();
            v["signed_in"] = json!(acct);
            v["xcode_major"] = json!(crate::account::pinned_xcode_major());
            v["swift_version"] = json!(crate::dev::SWIFT_VERSION);
            v["xip"] = json!(crate::dev::load_settings().xip);
            v["sign_in_expired"] = json!(st.job.as_ref().is_some_and(|j| !j.running && j.last.contains(crate::account::SIGN_IN_EXPIRED)));
            v["tools"] = json!(st.pieces.iter().filter(|p| p.id == "lldb" || p.id == "rust" || crate::dev::setup::gen::is_tool(p.id)).map(|p| p.id).collect::<Vec<_>>());
            ok(v)
        }
        ("POST", ["develop", "start"]) => {
            let b = body(req);
            let kind = b["kind"].as_str().unwrap_or("");
            if !crate::dev::setup::job::STEPS.contains(&kind) {
                return err(400, "unknown job");
            }
            let mut args: Vec<String> = vec![];
            if kind == "sdk" {
                let xip = b["xip"].as_str().unwrap_or("").trim();
                if !Path::new(xip).is_file() {
                    return err(400, "no such .xip");
                }
                args = vec!["--xip".into(), xip.into()];
            }
            if kind == "xcode" && b["keep_xip"].as_bool() == Some(false) {
                args.push("--delete-xip".into());
            }
            match crate::dev::start_job(kind, &args) {
                Ok(_) => ok(json!({"started": kind})),
                Err(e) => err(500, format!("Couldn't start: {e:#}")),
            }
        }
        ("POST", ["develop", "cancel"]) => match crate::dev::cancel_job() {
            Ok(()) => ok(json!({})),
            Err(e) => err(409, format!("{e:#}")),
        },
        // ---- pools ----
        ("GET", ["pools"]) => {
            let busy = hub.pools_busy.lock().unwrap().clone();
            let v: Vec<Value> = crate::pool::pools()
                .iter()
                .filter_map(|p| crate::pool::status(p).ok())
                .map(|s| {
                    let mut v = serde_json::to_value(&s).unwrap_or_default();
                    v["busy"] = json!(busy.contains(&s.pool));
                    v
                })
                .collect();
            ok(json!(v))
        }
        ("POST", ["pools", p, what]) => {
            let b = body(req);
            let p = p.to_string();
            if !crate::pool::pools().contains(&p) {
                return err(404, "no such pool");
            }
            if !hub.pools_busy.lock().unwrap().insert(p.clone()) {
                return err(409, "busy");
            }
            let (busy, msgs) = (hub.pools_busy.clone(), hub.msgs.clone());
            let what = what.to_string();
            std::thread::spawn(move || {
                let mut last = String::new();
                let mut log = |l: &str| last = l.to_string();
                let r = match what.as_str() {
                    "up" => {
                        let n = b["n"].as_u64().unwrap_or(1) as usize;
                        let watch = b["watch"].as_bool().unwrap_or(false);
                        crate::pool::up(&p, n, &crate::pool::UpOpts { watch: watch.then(String::new), ..Default::default() }, &mut log).map(|up| format!("Pool {p}: {} running", up.len()))
                    }
                    "down" => crate::pool::down(&p, false, false, &mut log).map(|_| format!("Pool {p} stopped")),
                    "release" => {
                        let id = b["id"].as_str().unwrap_or("").to_string();
                        crate::pool::release(&p, &id, None).map(|m| format!("Released {id} (reset: {m})"))
                    }
                    _ => Err(anyhow::anyhow!("unknown action")),
                };
                say(&msgs, r.unwrap_or_else(|e| format!("Pool {p}: {e:#}")));
                busy.lock().unwrap().remove(&p);
            });
            ok(json!({"busy": true}))
        }
        // ---- Apple Account (this machine's browser, or the owner on their tailnet) ----
        (_, ["account", ..]) if !account_browser(req) => err(403, "from this machine's own browser or your tailnet only"),
        ("GET", ["account"]) => ok(hub.account.lock().unwrap().view()),
        ("POST", ["account", what]) => {
            let mut acc = hub.account.lock().unwrap();
            let r = match *what {
                "check" => {
                    acc.refresh(true);
                    Ok(())
                }
                "login" => {
                    // the password: out of the request body, then the body and the parsed copy wiped
                    let mut b: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    req.body.fill(0);
                    let mut pw = match b.get_mut("password").map(Value::take) {
                        Some(Value::String(s)) => s,
                        _ => String::new(),
                    };
                    let id = b["apple_id"].as_str().unwrap_or("").to_string();
                    let r = acc.login(&id, &mut pw, b["signing"].as_bool().unwrap_or(false), b["signing_only"].as_bool().unwrap_or(false), b["remember"].as_bool());
                    account::wipe(&mut pw);
                    r
                }
                "code" => acc.code(&body(req)),
                "choice" => acc.choose(body(req)["i"].as_u64().unwrap_or(0) as usize),
                "dismiss" => {
                    acc.dismiss();
                    Ok(())
                }
                "logout" => acc.logout(),
                "renew" if body(req)["on"] == false => acc.renew_off(),
                _ => Err("unknown".into()),
            };
            match r {
                Ok(()) => ok(acc.view()),
                Err(e) => err(400, e),
            }
        }
        _ => err(404, "not found"),
    }
}

fn refresh_catalogue(hub: &Hub, refresh: bool) {
    let c = hub.catalogue.clone();
    {
        let mut g = c.lock().unwrap();
        if g.1 {
            return;
        }
        g.1 = true;
        if refresh {
            g.0 = None;
        }
    }
    std::thread::spawn(move || {
        let v = host::catalogue(refresh);
        *c.lock().unwrap() = (Some(v), false);
    });
}

fn refresh_checks(hub: &Hub) {
    let c = hub.checks.clone();
    {
        let mut g = c.lock().unwrap();
        if g.1 {
            return;
        }
        g.1 = true;
    }
    std::thread::spawn(move || {
        let v = crate::setup::checks();
        *c.lock().unwrap() = (Some(v), false);
    });
}

/// The Versions page: what is on this computer, what Apple offers, the downloads going on
fn runtimes_view(hub: &Hub, betas: bool) -> Value {
    let rts = host::runtimes();
    let insts = instance::list();
    let mut fetches: HashMap<String, Value> = host::fetches().iter().map(|f| (f.build.clone(), serde_json::to_value(f).unwrap_or_default())).collect();
    {
        let mut st = hub.fetch_started.lock().unwrap();
        st.retain(|b, t| !fetches.contains_key(b) && t.elapsed() < Duration::from_secs(20));
        for b in st.keys() {
            fetches.insert(b.clone(), json!({"build": b, "phase": "starting"}));
        }
    }
    let (cat, loading) = {
        let g = hub.catalogue.lock().unwrap();
        (g.0.clone(), g.1)
    };
    if cat.is_none() && !loading {
        refresh_catalogue(hub, false);
    }
    let sizes = hub.sizes.lock().unwrap().map.clone();
    let installed: Vec<Value> = rts
        .iter()
        .map(|r| {
            let twin = rts.iter().filter(|o| o.label() == r.label()).count() > 1;
            let n = insts.iter().filter(|i| i.runtime_dir == r.dir).count();
            json!({
                "dir": r.dir, "build": r.build, "platform": r.platform, "version": r.version, "root": r.root,
                "title": if twin { format!("{} ({})", r.label(), r.build) } else { r.label() },
                "scope": host::runtime_scope(r), "devices": n, "present": r.present,
                "partial": host::partial_download(r), "translated": sizes.get(&r.jc),
                "total_gb": cat.as_ref().and_then(|c| c.iter().find(|c| c.build == r.build)).map(|c| c.gb),
                "fetch": fetches.get(&r.build),
            })
        })
        .collect();
    let catalogue = cat.as_ref().map(|all| {
        let need = |b: &str| insts.iter().filter(|i| i.build == b && !i.runtime_present).count();
        let mut v: Vec<&host::Catalogue> = all.iter().filter(|c| !rts.iter().any(|r| r.build == c.build)).collect();
        // newest first; releases before betas of the same version
        v.sort_by(|a, b| host::ver_key(&b.version).cmp(&host::ver_key(&a.version)).then(a.beta.cmp(&b.beta)).then(b.build.cmp(&a.build)));
        let hidden = v.iter().filter(|c| c.beta && need(&c.build) == 0).count();
        let shown: Vec<&host::Catalogue> = v.into_iter().filter(|c| betas || !c.beta || need(&c.build) > 0).collect();
        let items: Vec<Value> = shown
            .iter()
            .map(|c| {
                let mut t = c.title();
                if shown.iter().filter(|o| o.title() == t).count() > 1 {
                    t = format!("{t} ({})", c.build);
                }
                json!({"build": c.build, "version": c.version, "title": t, "gb": c.gb, "beta": c.beta, "platform": c.platform,
                    "scope": host::catalogue_scope(c, all, &rts), "need": need(&c.build), "fetch": fetches.get(&c.build)})
            })
            .collect();
        json!({"items": items, "hidden_betas": if betas { 0 } else { hidden }, "notes": host::catalogue_notes(all), "empty": all.is_empty()})
    });
    json!({"installed": installed, "catalogue": catalogue, "checking": loading})
}

fn setup_view(hub: &Hub) -> Value {
    let (checks, checking) = hub.checks.lock().unwrap().clone();
    if checks.is_none() && !checking {
        refresh_checks(hub);
    }
    let ds = crate::setup::darling_state();
    let ready = ds == crate::setup::DarlingState::Ready;
    let (detail, tip) = match &ds {
        crate::setup::DarlingState::Ready if crate::setup::userns() => ("Ready · No root".to_string(), "Runs in a user namespace of your own"),
        crate::setup::DarlingState::Ready if crate::setup::nonroot() => ("Ready · No root".to_string(), "Each device's prefix is a copy of the system"),
        crate::setup::DarlingState::Ready => (format!("Installed · {}", crate::setup::OPT_DARLING), ""),
        crate::setup::DarlingState::Outdated { .. } => ("Update available".to_string(), ""),
        _ => ("Not installed".to_string(), "Goes to /opt once, setuid root"),
    };
    let d = hub.darling.lock().unwrap();
    let rts = host::runtimes();
    let present: Vec<&host::Runtime> = rts.iter().filter(|r| r.present).collect();
    let fetch = host::fetches().into_iter().find(|f| f.build == crate::setup::DEFAULT_BUILD);
    let partial = rts.iter().find(|r| r.build == crate::setup::DEFAULT_BUILD).and_then(host::partial_download);
    let a = hub.aot();
    let pv = a.view(false);
    let desktop = crate::desktop::appimage().map(|_| {
        let st = crate::desktop::state();
        json!({"state": match st { crate::desktop::State::Installed => "installed", crate::desktop::State::Foreign => "foreign", crate::desktop::State::Absent => "absent" }, "path": crate::desktop::entry_path()})
    });
    json!({
        "checks": checks.map(|c| c.into_iter().filter(|c| c.name != "Darling").collect::<Vec<_>>()),
        "darling": {"ready": ready, "outdated": matches!(ds, crate::setup::DarlingState::Outdated { .. }), "detail": detail, "tip": tip,
            "can_install": crate::setup::appimage().is_some(), "installing": d.installing, "line": d.line,
            "error": d.result.as_ref().and_then(|r| r.as_ref().err())},
        "ios": {"version": crate::setup::DEFAULT_VERSION, "build": crate::setup::DEFAULT_BUILD, "present": present.first().map(|r| &r.build), "fetch": fetch, "partial": partial},
        "aot": {"built": pv["built"], "building": pv["building"], "progress": pv["progress"], "message": pv["message"]},
        "devices": instance::list().len(),
        "desktop": desktop,
    })
}

// ---- device administration ----

fn device_get(srv: &Arc<Server>, inst: &instance::Instance, act: &str) -> Answer {
    match act {
        // what removing it frees (measured now: a few seconds for a big prefix)
        "remove" => {
            let paths = instance::delete_plan(inst);
            let n: u64 = paths.iter().map(|p| if p.is_dir() { host::dir_size(p) } else { p.metadata().map(|m| m.len()).unwrap_or(0) }).sum();
            let st = srv.devices.statuses().into_iter().find(|s| s.id == inst.id);
            ok(json!({"paths": paths, "bytes": n, "default": inst.is_default, "running": st.is_some_and(|s| s.phase != instance::Phase::Off)}))
        }
        // the boot settings (Advanced) and the device's facts
        _ => {
            let s = instance::load_settings(&inst.dir);
            let st = srv.devices.statuses().into_iter().find(|s| s.id == inst.id);
            ok(json!({
                "settings": s,
                "facts": {
                    "Device": inst.dir, "State": st.as_ref().map(|s| s.state_dir.clone()).unwrap_or(inst.state_dir.clone()),
                    "Prefix": st.as_ref().map(|s| s.prefix.clone()).unwrap_or(inst.prefix.clone()), "Frame ring": inst.ring,
                    "Input": inst.sock, "Runtime": inst.runtime_root, "Cache": sim::jc_for(&inst.runtime_root), "UDID": inst.udid, "Model id": inst.model_id,
                },
                "runtime_root": inst.runtime_root, "dir": inst.dir, "default": inst.is_default,
            }))
        }
    }
}

fn device_post(srv: &Arc<Server>, inst: &instance::Instance, act: &str, req: &mut Req) -> Answer {
    let b = body(req);
    let r = match act {
        "rename" => instance::rename(inst, b["name"].as_str().unwrap_or("")).map(|_| json!({"name": b["name"].as_str().unwrap_or("").trim()})),
        "remove" => crate::devdelete::delete(inst, false, false).map(|d| json!({"message": format!("Removed {}", d.phone), "freed": d.freed_bytes, "left": d.left})),
        "clone" => {
            let name = b["name"].as_str().unwrap_or("").trim();
            let mut args = vec!["clone"];
            if !name.is_empty() {
                args.push(name);
            }
            cli(inst, &args).map(|o| json!({"message": format!("Cloned {} as {}", inst.name, if name.is_empty() { o.lines().last().unwrap_or("").to_string() } else { name.to_string() })}))
        }
        "erase" => cli(inst, &["erase"]).map(|_| json!({"message": format!("Erased {}", inst.name)})),
        "settings" => match merged(&instance::load_settings(&inst.dir), &b) {
            Ok(s) => {
                if !["all", "backboardd", "0"].contains(&s.metal.as_str()) || !["std", "full", "slim", "min"].contains(&s.jobs.as_str()) {
                    return err(400, "bad value");
                }
                if !s.mem_max.is_empty() && !s.mem_max.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
                    return err(400, "memory cap: e.g. 6G");
                }
                instance::save_settings(&inst.dir, &s).map(|_| json!({"settings": s}))
            }
            Err(e) => return err(400, e),
        },
        // install an .app / .ipa / .xcarchive: a path on this machine, or the file the page uploaded (server.rs
        // stream_upload put it in the scratch dir behind an RAII TempFileGuard that cleans up on any exit path)
        _ => {
            let p = match req.upload.as_ref() {
                Some(u) => u.path().to_path_buf(),
                None => PathBuf::from(b["path"].as_str().unwrap_or("")),
            };
            if !crate::devapp::accepts(&p) {
                return err(400, "not an .app, .ipa or .xcarchive");
            }
            let r = crate::apps::install(inst, &p).map(|r| {
                json!({"message": format!("Installed {}{} on {}", if r.bundle_id.is_empty() { p.file_name().unwrap_or_default().to_string_lossy().into_owned() } else { r.bundle_id.clone() },
                    r.converted.as_ref().map(|c| format!(" (a device build: {} converted)", c.kind)).unwrap_or_default(), inst.name)})
            });
            // Drop the guard explicitly now that install finished; early returns above also drop req.upload via RAII.
            req.upload = None;
            r
        }
    };
    srv.forget_phones();
    match r {
        Ok(v) => ok(v),
        Err(e) => err(409, format!("{e:#}")),
    }
}

/// `x86sim clone` / `erase` on the device (core devctl.rs): its output, or the last line of its error
fn cli(inst: &instance::Instance, args: &[&str]) -> anyhow::Result<String> {
    super::device::cli(inst, args).map_err(|e| anyhow::anyhow!("{}", e.trim().lines().last().unwrap_or("failed")))
}

/// After a self-update: the new AppImage's server starts once this one has ended (devices keep running; the page
/// reconnects and reloads itself, its build being new)
fn relaunch_server(srv: &Arc<Server>, app: &Path) -> anyhow::Result<()> {
    let mut args = super::args_of(&srv.opts);
    args.retain(|a| a != "run");
    let pid = std::process::id().to_string();
    // a unit of its own under systemd (this server's unit, and whatever it started, ends with it), else its own session
    let mut c = if crate::sim::user_systemd() {
        let mut c = std::process::Command::new("systemd-run");
        c.args(["--user", "--collect", "--quiet"]);
        for k in ["PATH", "HOME", "XDG_RUNTIME_DIR", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Ok(v) = std::env::var(k) {
                c.arg("-E").arg(format!("{k}={v}"));
            }
        }
        c
    } else {
        std::process::Command::new("setsid")
    };
    c.arg("sh")
        .arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; app=$2; shift 2; exec \"$app\" serve --bg \"$@\"")
        .arg("x86sim-relaunch")
        .arg(&pid)
        .arg(app)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    c.spawn()?;
    // this server ends (as a SIGTERM would end it: serve.rs's loop sees STOP)
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }
    Ok(())
}
