//! Watch / iPhone pairs (simctl pair): var/device_pairs.json, `{"pairs": {UUID: {"companion": phone UDID, "gizmo":
//! watch UDID, "active": bool, "together": bool}}}`, written only here.
//!
//! A device pairs at boot: the boot (crate::boot) takes [`boot_pair`] and writes the pairing it runs with to
//! `<device>/pair-boot`; a running device whose file differs from what it would get now has a change pending, which
//! [`apply`] restarts it for. An unpair leaves `<device>/pair-cleanup` (the next boot drops the NanoRegistry pairing).
//! Together (default on): starting or stopping either device of the phone's active pair does the other too.
use crate::aot::repo_root;
use crate::instance::{self, Instance};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Pair {
    /// the pair's UUID
    pub id: String,
    /// the iPhone's UDID (Apple's "companion")
    pub phone: String,
    /// the watch's UDID (Apple's "gizmo")
    pub watch: String,
    /// the phone's active pair (one per phone)
    pub active: bool,
    /// start and stop the two devices together
    pub together: bool,
}

impl Pair {
    /// the other device of the pair, if `udid` is one of its two
    pub fn peer_of(&self, udid: &str) -> Option<&str> {
        if self.phone == udid {
            Some(&self.watch)
        } else if self.watch == udid {
            Some(&self.phone)
        } else {
            None
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct Raw {
    companion: String,
    gizmo: String,
    #[serde(default)]
    active: bool,
    #[serde(default = "yes")]
    together: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    #[serde(default)]
    pairs: BTreeMap<String, Raw>,
}

pub fn store_path() -> PathBuf {
    repo_root().join("var/device_pairs.json")
}

/// The pairs in a store file's text, sorted by UUID (as boot_pair walks them)
pub fn parse(text: &str) -> Vec<Pair> {
    let st: Store = serde_json::from_str(text).unwrap_or_default();
    st.pairs.into_iter().map(|(id, r)| Pair { id, phone: r.companion, watch: r.gizmo, active: r.active, together: r.together }).collect()
}

/// The pairs in the store now (not cached: list)
pub fn read() -> Vec<Pair> {
    parse(&std::fs::read_to_string(store_path()).unwrap_or_default())
}

/// The store file's modification time and size
type Stamp = (Option<std::time::SystemTime>, u64);

/// Every pair. Re-read only when the file changes (the launcher asks every frame).
pub fn list() -> Vec<Pair> {
    static CACHE: Mutex<Option<(Stamp, Vec<Pair>)>> = Mutex::new(None);
    let meta = std::fs::metadata(store_path()).ok();
    let stamp = (meta.as_ref().and_then(|m| m.modified().ok()), meta.as_ref().map_or(0, |m| m.len()));
    let mut c = CACHE.lock().unwrap();
    if let Some((_, v)) = c.as_ref().filter(|(s, _)| *s == stamp) {
        return v.clone();
    }
    let v = read();
    *c = Some((stamp, v.clone()));
    v
}

/// The pair a device boots with (crate::boot): a phone's active pair (else its first), a watch's one pair
pub fn boot_pair<'a>(pairs: &'a [Pair], udid: &str) -> Option<&'a Pair> {
    let mut best: Option<&Pair> = None;
    for p in pairs.iter().filter(|p| p.peer_of(udid).is_some()) {
        if best.is_none_or(|b| p.active && !b.active) {
            best = Some(p);
        }
    }
    best
}

/// The device's partner in its phone's active pair: what is shown, started and stopped with it
pub fn active_pair<'a>(pairs: &'a [Pair], udid: &str) -> Option<&'a Pair> {
    if udid.is_empty() {
        return None;
    }
    boot_pair(pairs, udid).filter(|p| p.active)
}

/// "<peer> <active>" as the boot writes it to <device>/pair-boot for the pairing it would boot with now
pub fn expected_boot(pairs: &[Pair], udid: &str) -> String {
    match boot_pair(pairs, udid) {
        Some(p) => format!("{} {}", p.peer_of(udid).unwrap_or(""), p.active as u8),
        None => " 0".into(),
    }
}

/// The pairing a device's last boot ran with (" 0": none, also a device booted before pair-boot was written)
pub fn booted_with(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("pair-boot")).map(|s| s.trim_end_matches('\n').to_string()).unwrap_or_else(|_| " 0".into())
}

/// A pair / unpair / pair_activate since this running device booted: it applies at a restart
pub fn pending(pairs: &[Pair], inst: &Instance, running: bool) -> bool {
    running && matches!(inst.platform.as_str(), "ios" | "watchos") && !inst.udid.is_empty() && booted_with(&inst.dir) != expected_boot(pairs, &inst.udid)
}

/// Where a paired device's pairsimhost listens: short, as a Unix socket path must be (104 bytes inside Darling,
/// /Volumes/SystemRoot prefixed). /run/user/<uid> first, whatever the booting process's XDG_RUNTIME_DIR: both devices
/// of a pair must name the same directory
pub fn sock_dir() -> PathBuf {
    // SAFETY: plain libc call
    let run = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    if run.is_dir() {
        return run.join("x86sim-pair");
    }
    PathBuf::from(std::env::var("XDG_RUNTIME_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/tmp".into())).join("x86sim-pair")
}

/// The device's pairsimhost answers (it is booted with a pairing)
pub fn listening(udid: &str) -> bool {
    std::os::unix::net::UnixStream::connect(sock_dir().join(format!("{udid}.sock"))).is_ok()
}

/// Both devices' pairsimhosts answer (simctl's "connected")
pub fn connected(p: &Pair) -> bool {
    listening(&p.watch) && listening(&p.phone)
}

/// A pair by its UUID (any case) or the first 8+ characters of it
pub fn find(key: &str) -> Option<Pair> {
    let k = key.trim().to_uppercase();
    let all = list();
    all.iter().find(|p| p.id.to_uppercase() == k).or_else(|| all.iter().find(|p| k.len() >= 8 && p.id.to_uppercase().starts_with(&k))).cloned()
}

/// A pair named by its UUID (or 8+ leading characters), or by a device of it: a watch's pair, a phone's active one (else
/// its first)
pub fn resolve(key: &str) -> Result<Pair> {
    if let Some(p) = find(key) {
        return Ok(p);
    }
    let inst = instance::find(key).with_context(|| format!("no pair or device {key:?} (sim_pairs)"))?;
    boot_pair(&list(), &inst.udid).cloned().with_context(|| format!("{} is in no pair", inst.name))
}

/// A device by its UDID, name, folder (device-a64-NAME or NAME) or path
pub fn find_device(key: &str) -> Result<Instance> {
    instance::pick(key).with_context(|| format!("no device {key} (x86sim device list)"))
}

fn save(pairs: &[Pair]) -> Result<()> {
    let st = Store { pairs: pairs.iter().map(|p| (p.id.clone(), Raw { companion: p.phone.clone(), gizmo: p.watch.clone(), active: p.active, together: p.together })).collect() };
    let p = store_path();
    let tmp = p.with_extension("json.new");
    std::fs::create_dir_all(repo_root().join("var"))?;
    std::fs::write(&tmp, serde_json::to_string_pretty(&st)?).and_then(|_| std::fs::rename(&tmp, &p)).with_context(|| format!("writing {}", p.display()))
}

/// Changes the store: `f` gets the pairs and the index of the one named `id` (a UUID, any case)
fn edit<T>(id: &str, f: impl FnOnce(&mut Vec<Pair>, usize) -> T) -> Result<T> {
    let mut v = read();
    let i = v.iter().position(|p| p.id.eq_ignore_ascii_case(id)).with_context(|| format!("no pair {id} (x86sim list pairs)"))?;
    let r = f(&mut v, i);
    save(&v)?;
    Ok(r)
}

/// Pairs a watch with an iPhone; the pair becomes the phone's active one. The new pair's UUID.
pub fn pair(w: &Instance, p: &Instance) -> Result<String> {
    anyhow::ensure!(w.platform == "watchos", "{} is not an Apple Watch", w.name);
    anyhow::ensure!(p.platform == "ios" && p.model_id.starts_with("iPhone"), "{} is not an iPhone (a watch pairs with an iPhone)", p.name);
    let mut v = read();
    if let Some(o) = v.iter().find(|o| o.watch == w.udid) {
        anyhow::bail!("{} is already paired (pair {}); unpair it first", w.name, o.id);
    }
    v.iter_mut().filter(|o| o.phone == p.udid).for_each(|o| o.active = false);
    let id = crate::rwi::uuid();
    v.push(Pair { id: id.clone(), phone: p.udid.clone(), watch: w.udid.clone(), active: true, together: true });
    save(&v)?;
    Ok(id)
}

/// Removes a pair; both devices drop the NanoRegistry pairing at their next boot (pair-cleanup)
pub fn unpair(id: &str) -> Result<()> {
    let gone = edit(id, |v, i| v.remove(i))?;
    for i in instance::list().iter().filter(|i| i.udid == gone.phone || i.udid == gone.watch) {
        let _ = std::fs::File::create(i.dir.join("pair-cleanup"));
    }
    Ok(())
}

/// Makes a pair its phone's active one (the phone's other pairs inactive)
pub fn activate(id: &str) -> Result<()> {
    edit(id, |v, i| {
        let (phone, id) = (v[i].phone.clone(), v[i].id.clone());
        v.iter_mut().filter(|o| o.phone == phone).for_each(|o| o.active = o.id == id);
    })
}

/// Start and stop the pair's two devices together, or not
pub fn set_together(id: &str, on: bool) -> Result<()> {
    edit(id, |v, i| v[i].together = on)
}

/// The devices whose pairing changed while they run, of those with these UDIDs (all devices when empty)
pub fn pending_devices(udids: &[&str]) -> Vec<Instance> {
    let pairs = list();
    let owned: Vec<Instance> = instance::list().into_iter().filter(|i| udids.is_empty() || udids.contains(&i.udid.as_str())).collect();
    let sts = instance::Monitor::default().poll(&owned);
    owned
        .into_iter()
        .filter(|i| {
            let on = sts.iter().find(|s| s.id == i.id).is_some_and(|s| s.phase != instance::Phase::Off);
            pending(&pairs, i, on)
        })
        .collect()
}

/// Restarts the running devices (of those UDIDs) whose pairing changed since their boot, one after the other: the
/// change then applies (pairsimhost and the device's NanoRegistry / IDS pairing are set at boot). Their names.
pub fn apply(udids: &[&str]) -> Result<Vec<String>> {
    let mut done = vec![];
    for i in pending_devices(udids) {
        crate::sim::restart(&i.dir).with_context(|| format!("restarting {}", i.name))?;
        done.push(i.name);
    }
    Ok(done)
}

/// The device started and stopped with this one (its phone's active pair, set to go together), if any
pub fn together_partner(inst: &Instance) -> Option<Instance> {
    let pairs = list();
    let p = active_pair(&pairs, &inst.udid).filter(|p| p.together)?;
    let peer = p.peer_of(&inst.udid)?.to_string();
    instance::list().into_iter().find(|i| i.udid == peer && i.id != inst.id)
}

/// A watch (or iPhone) is one that can pair
pub fn can_pair(inst: &Instance) -> bool {
    inst.platform == "watchos" || (inst.platform == "ios" && inst.model_id.starts_with("iPhone"))
}

/// iPhones (any can take another pair), pool templates left out
pub fn phones(all: &[Instance]) -> Vec<&Instance> {
    all.iter().filter(|i| i.platform == "ios" && i.model_id.starts_with("iPhone") && !i.udid.is_empty() && !crate::pool::is_template(&i.id)).collect()
}

/// The watchOS runtime that goes with an iPhone's iOS (the same version, as Xcode's: iOS 27.2 with watchOS 27.2), else
/// the newest installed
pub fn watch_runtime_for(phone: &Instance) -> Result<PathBuf> {
    let ver = phone.ios.rsplit(' ').next().unwrap_or("").to_string();
    let rts: Vec<(String, PathBuf)> = crate::sim::runtimes().into_iter().filter(|r| r.0.starts_with("watchOS ")).collect();
    rts.iter()
        .find(|r| r.0.starts_with(&format!("watchOS {ver} ")) || r.0 == format!("watchOS {ver}"))
        .or(rts.last())
        .map(|r| r.1.clone())
        .context("no watchOS runtime is installed (x86sim runtime fetch watchos)")
}

/// The watch model for a new watch on a runtime: the newest model it takes, the larger case
pub fn watch_model_for(runtime_root: &Path) -> Result<String> {
    let names: Vec<&str> = crate::sim::model_list().iter().filter(|m| crate::sim::model_platform(&m.1) == "watchos" && crate::sim::runtime_allows(runtime_root, &m.1)).map(|m| m.0.as_str()).collect();
    Ok(pick_watch_model(&names).context("the watchOS runtime takes no watch model")?.to_string())
}

/// Of watch model names newest first: the newest Series, its larger case ("Apple Watch Series 12 (46mm)" over its 42mm)
fn pick_watch_model<'a>(names: &[&'a str]) -> Option<&'a str> {
    let first = names.iter().find(|n| n.contains("Series")).or(names.first())?;
    let family = first.split(" (").next().unwrap_or(first);
    let mm = |n: &str| n.rsplit('(').next().and_then(|t| t.trim_end_matches(')').trim_end_matches("mm").parse::<u32>().ok()).unwrap_or(0);
    names.iter().filter(|n| n.split(" (").next() == Some(family)).max_by_key(|n| mm(n)).copied()
}

/// A name for a new watch of a phone: "<phone>-watch" (then -watch-2, ...), free among the devices
pub fn new_watch_name(phone: &Instance, all: &[Instance]) -> String {
    let base: String = phone.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect();
    let base = format!("{}-watch", base.trim_matches('-'));
    let taken = |n: &str| all.iter().any(|i| i.name.eq_ignore_ascii_case(n) || i.id == format!("device-a64-{n}"));
    if !taken(&base) {
        return base;
    }
    (2..).map(|k| format!("{base}-{k}")).find(|n| !taken(n)).unwrap_or(base)
}

/// Makes a new watch to go with an iPhone (matching runtime, newest model) and pairs them: the watch and the pair UUID
pub fn create_watch_for(phone: &Instance, name: Option<&str>) -> Result<(Instance, String)> {
    anyhow::ensure!(phone.platform == "ios" && phone.model_id.starts_with("iPhone"), "{} is not an iPhone", phone.name);
    let rt = watch_runtime_for(phone)?;
    let model = watch_model_for(&rt)?;
    let all = instance::list();
    let name = name.map(str::to_string).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| new_watch_name(phone, &all));
    let dir = crate::sim::create_device(&model, &name, &rt)?;
    let w = instance::load(&dir);
    let id = pair(&w, phone)?;
    Ok((w, id))
}

/// One device of a pair, as tools show it
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Side {
    pub udid: String,
    /// its folder (device-a64-NAME), None when the device is gone
    pub id: Option<String>,
    pub name: String,
}

/// `x86sim list pairs --json`, MCP sim_pairs: the watch / phone pairs
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Pairs {
    pub schema: crate::json::Schema<1>,
    pub pairs: Vec<Info>,
}

impl Pairs {
    pub fn now() -> Pairs {
        Pairs { pairs: info(), ..Default::default() }
    }
}

/// A pair, plus the devices a restart is pending on
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Info {
    /// the pair's UUID
    pub pair: String,
    pub active: bool,
    pub together: bool,
    pub connected: bool,
    pub watch: Side,
    pub phone: Side,
    /// running devices of the pair whose pairing changed since they booted (it applies at their restart)
    pub restart_pending: Vec<String>,
}

pub fn info() -> Vec<Info> {
    let pairs = list();
    let all = instance::list();
    let sts = instance::Monitor::default().poll(&all);
    let side = |u: &str| {
        let i = all.iter().find(|i| i.udid == u);
        Side { udid: u.into(), id: i.map(|i| i.id.clone()), name: i.map(|i| i.name.clone()).unwrap_or_else(|| "(deleted)".into()) }
    };
    let on = |i: &Instance| sts.iter().find(|s| s.id == i.id).is_some_and(|s| s.phase != instance::Phase::Off);
    pairs
        .iter()
        .map(|p| Info {
            pair: p.id.clone(),
            active: p.active,
            together: p.together,
            connected: connected(p),
            watch: side(&p.watch),
            phone: side(&p.phone),
            restart_pending: all.iter().filter(|i| (i.udid == p.watch || i.udid == p.phone) && pending(&pairs, i, on(i))).map(|i| i.name.clone()).collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: &str = r#"{"pairs": {
        "B-PAIR": {"companion": "PHONE", "gizmo": "W2", "active": true},
        "A-PAIR": {"companion": "PHONE", "gizmo": "W1", "active": false, "together": false},
        "C-PAIR": {"companion": "P2", "gizmo": "W3", "active": false}}}"#;

    #[test]
    fn reads_pairs_py_store() {
        let p = parse(STORE);
        assert_eq!(p.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["A-PAIR", "B-PAIR", "C-PAIR"]);
        assert!(!p[0].together && p[1].together, "together defaults to on");
        assert_eq!(p[1].peer_of("PHONE"), Some("W2"));
        assert_eq!(p[1].peer_of("W2"), Some("PHONE"));
        assert_eq!(p[1].peer_of("W1"), None);
        assert!(parse("").is_empty() && parse("{}").is_empty());
    }

    #[test]
    fn boot_pairing_as_pairs_py() {
        let p = parse(STORE);
        // a phone with several pairs boots with its active one; a watch with its own (inactive or not)
        assert_eq!(boot_pair(&p, "PHONE").map(|p| p.id.as_str()), Some("B-PAIR"));
        assert_eq!(expected_boot(&p, "PHONE"), "W2 1");
        assert_eq!(expected_boot(&p, "W1"), "PHONE 0");
        assert_eq!(expected_boot(&p, "W3"), "P2 0");
        assert_eq!(expected_boot(&p, "NONE"), " 0");
        // shown / started together: the active pair only
        assert_eq!(active_pair(&p, "W1"), None);
        assert_eq!(active_pair(&p, "W2").map(|p| p.id.as_str()), Some("B-PAIR"));
        assert_eq!(active_pair(&p, "P2"), None);
        assert_eq!(active_pair(&p, ""), None);
    }

    #[test]
    fn pending_compares_the_boot_file() {
        let d = std::env::temp_dir().join(format!("x86sim-pairs-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut inst = instance::load(&d);
        inst.platform = "ios".into();
        inst.udid = "PHONE".into();
        let p = parse(STORE);
        // no pair-boot: booted with no pairing
        assert!(pending(&p, &inst, true));
        std::fs::write(d.join("pair-boot"), "W2 1\n").unwrap();
        assert!(!pending(&p, &inst, true));
        assert!(!pending(&p, &inst, false), "an off device has nothing pending");
        std::fs::write(d.join("pair-boot"), "W1 0\n").unwrap();
        assert!(pending(&p, &inst, true));
        inst.udid = "LONE".into();
        std::fs::write(d.join("pair-boot"), " 0\n").unwrap();
        assert!(!pending(&p, &inst, true));
        inst.platform = "tvos".into();
        std::fs::write(d.join("pair-boot"), "X 1\n").unwrap();
        assert!(!pending(&p, &inst, true), "a TV never pairs");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn watch_model_is_the_newest_series_larger_case() {
        let l = ["Apple Watch Series 12 (42mm)", "Apple Watch Series 12 (46mm)", "Apple Watch Ultra 3 (49mm)", "Apple Watch Series 11 (46mm)"];
        assert_eq!(pick_watch_model(&l), Some("Apple Watch Series 12 (46mm)"));
        assert_eq!(pick_watch_model(&["Apple Watch Ultra 3 (49mm)"]), Some("Apple Watch Ultra 3 (49mm)"));
        assert_eq!(pick_watch_model(&[]), None);
    }

    #[test]
    fn watch_names() {
        let d = std::env::temp_dir();
        let mut a = instance::load(&d);
        a.name = "My Phone".into();
        let mut b = a.clone();
        b.name = "my-phone-watch".into();
        assert_eq!(new_watch_name(&a, &[]), "my-phone-watch");
        assert_eq!(new_watch_name(&a, &[b]), "my-phone-watch-2");
    }
}
