//! Deleting an installed OS version (runtimes/<platform>-<version>-<build>-arm64), as Xcode's Platforms settings do,
//! with a choice of how much goes:
//!   - the version only: runtimes/<dir> (RuntimeRoot, the extracted image, the bundle / download / decrypted staging).
//!     The pre-translated code stays, so a download of the same build later starts fast again.
//!   - everything: also what x86Sim made for that version alone: its JIT/AOT cache dir ($SCRATCH/jc-<build>: the AOT
//!     image and chunks, the placement table, the per-process training / .live files, app archives), its files in
//!     caches other versions share (named `<dyld cache uuid>-…`: the default `jitcache` dir, the training dirs an AOT
//!     config lists, other jc-* dirs), and its download log.
//!
//! Shared data is kept: a cache dir another installed version maps to (jc_for) is never removed whole, and files keyed
//! by a dyld cache uuid another installed version has are kept. A running phone's version is never deleted; phones
//! that are off but use the version are listed (they show "Files missing" and offer the download again).
//! Used by `x86sim runtime delete`, the MCP tool runtime_delete and the launcher's Versions page.
use crate::aot::{repo_root, scratch, Paths};
use crate::host::{dir_size, Runtime};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Item {
    pub path: PathBuf,
    pub bytes: u64,
    /// what it is, for the confirmation ("runtime files", "pre-translated code", ...)
    pub what: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// "off" | "starting" | "running" | "stopping"
    pub state: String,
}

/// `x86sim runtime delete --json` (with --dry-run, or without --yes), MCP runtime_delete without confirm: what deleting
/// an installed version frees (nothing is deleted)
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Plan {
    pub schema: crate::json::Schema<1>,
    /// its folder in runtimes/
    pub dir: String,
    pub label: String,
    pub build: String,
    /// "Delete the version only"
    pub runtime: Vec<Item>,
    pub runtime_bytes: u64,
    /// added by "Delete everything"
    pub caches: Vec<Item>,
    pub caches_bytes: u64,
    /// phones on this version
    pub devices: Vec<Device>,
    /// a download of this build is running
    pub downloading: bool,
    /// an AOT run on its cache dir is live (pid)
    pub aot_running: Option<u32>,
    /// what is kept although it looks related, and why
    pub kept: Vec<String>,
    /// why it can't be deleted now (none: it can)
    pub blocker: Option<String>,
}

/// `x86sim runtime delete --yes --json`, MCP runtime_delete confirm=true: what was deleted
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Deleted {
    pub schema: crate::json::Schema<1>,
    /// the folder in runtimes/
    pub dir: String,
    pub label: String,
    /// its pre-translated code went too
    pub all: bool,
    pub freed_bytes: u64,
}

impl Plan {
    pub fn running_devices(&self) -> Vec<&Device> {
        self.devices.iter().filter(|d| d.state != "off").collect()
    }
    /// Why it can't be deleted now (None: it can)
    pub fn blocker(&self) -> Option<String> {
        let run = self.running_devices();
        if !run.is_empty() {
            return Some(format!("{} running on it: stop {} first", names(&run), if run.len() == 1 { "it" } else { "them" }));
        }
        if self.downloading {
            return Some("it is downloading: stop the download first".into());
        }
        if let Some(p) = self.aot_running {
            return Some(format!("its code is being pre-translated (x86sim aot pid {p}): stop that first"));
        }
        None
    }
}

fn names(d: &[&Device]) -> String {
    d.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// The installed version a CLI / MCP argument names: a build ("24K150"), a runtimes/ dir name, or "<platform>
/// <version>" ("tvOS 27.2"); a version shared by two builds (iOS 27.2 24B8117 / 24B91016s) must be named by build.
pub fn find(key: &str) -> Result<Runtime> {
    let k = key.trim();
    let all = crate::host::runtimes();
    if let Some(r) = all.iter().find(|r| r.build.eq_ignore_ascii_case(k) || r.dir == k) {
        return Ok(r.clone());
    }
    let hits: Vec<_> = all.iter().filter(|r| r.label().eq_ignore_ascii_case(k) || r.version == k).collect();
    // a version deleted earlier with "the version only": its pre-translated code is left ($SCRATCH/jc-<build>)
    if hits.is_empty() && !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric()) && scratch().join(format!("jc-{k}")).is_dir() {
        let dir = format!("ios-0-{k}-arm64");
        let root = repo_root().join("runtimes").join(&dir).join("RuntimeRoot");
        return Ok(Runtime {
            jc: crate::sim::jc_for(&root),
            platform: "ios".into(),
            version: String::new(),
            build: k.into(),
            root,
            present: false,
            partial: false,
            restricted_to: vec![],
            unsupported: vec![],
            dir,
        });
    }
    match hits.len() {
        1 => Ok(hits[0].clone()),
        0 => bail!("no installed version {k:?} (installed: {})", all.iter().map(|r| format!("{} ({})", r.label(), r.build)).collect::<Vec<_>>().join(", ")),
        _ => bail!("{k:?} is ambiguous: {}; name the build", hits.iter().map(|r| format!("{} ({})", r.label(), r.build)).collect::<Vec<_>>().join(", ")),
    }
}

/// The dyld cache uuid of a runtime (its files' key in shared caches): from the cache itself, else (files already
/// gone) the most common `<uuid>-` prefix in its own cache dir.
fn cache_uuid(r: &Runtime, jc: &Path) -> Option<String> {
    if let Ok(c) = crate::dyldcache::Cache::open(&r.root) {
        return Some(c.uuid_hex());
    }
    let mut count: std::collections::HashMap<String, usize> = Default::default();
    for e in std::fs::read_dir(jc).into_iter().flatten().flatten() {
        if let Some(u) = uuid_prefix(&e.file_name().to_string_lossy()) {
            *count.entry(u.to_string()).or_default() += 1;
        }
    }
    count.into_iter().max_by_key(|c| c.1).map(|c| c.0)
}

/// "c54ad6fa9ff23edb9c8a53a82682d342-…" -> the uuid
fn uuid_prefix(name: &str) -> Option<&str> {
    let u = name.get(..32)?;
    (name.as_bytes().get(32) == Some(&b'-') && u.bytes().all(|b| b.is_ascii_hexdigit())).then_some(u)
}

/// Cache dirs under scratch: jitcache, jc-* (runtimes' and experiments'), and the training dirs AOT configs list
fn shared_dirs(own_jc: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = vec![];
    for e in std::fs::read_dir(scratch()).into_iter().flatten().flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if (n == "jitcache" || n.starts_with("jc-")) && e.path().is_dir() {
            v.push(e.path());
        }
    }
    v.push(Paths::default_jc());
    let mut training = vec![];
    for jc in &v {
        if let Some(c) = std::fs::read(Paths::new(jc).config()).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
            training.extend(c["training"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(PathBuf::from));
        }
    }
    v.extend(training);
    v.push(PathBuf::from("/tmp/x86sim-a64-img"));
    v.sort();
    v.dedup();
    v.retain(|d| d != own_jc && d.is_dir());
    v
}

/// What deleting `r` would remove, and what stands in the way.
pub fn plan(r: &Runtime) -> Plan {
    let rtdir = repo_root().join("runtimes").join(&r.dir);
    let mut runtime = vec![];
    if rtdir.symlink_metadata().is_ok() {
        runtime.push(Item { bytes: dir_size(&rtdir), path: rtdir.clone(), what: "runtime files (RuntimeRoot, extracted image, staged download)".into() });
    }
    let others: Vec<Runtime> = crate::host::runtimes().into_iter().filter(|o| o.dir != r.dir).collect();
    let jc = crate::sim::jc_for(&r.root);
    let mut kept = vec![];
    let mut caches = vec![];
    let uuid = cache_uuid(r, &jc);
    // files keyed by a uuid that another installed version also has stay (two builds of one cache)
    let uuid_shared = uuid.as_ref().is_some_and(|u| others.iter().any(|o| crate::dyldcache::Cache::open(&o.root).map(|c| c.uuid_hex() == *u).unwrap_or(false)));
    let jc_private = jc.file_name().is_some_and(|n| n.to_string_lossy() == format!("jc-{}", r.build)) && !others.iter().any(|o| crate::sim::jc_for(&o.root) == jc);
    if jc.is_dir() {
        if jc_private {
            caches.push(Item { bytes: dir_size(&jc), path: jc.clone(), what: "pre-translated code (AOT image, JIT cache, placement, training)".into() });
        } else {
            kept.push(format!("{} is shared with other versions: only this version's files in it go", jc.display()));
        }
    }
    let mut shared_files = |dir: &Path, what: &str| {
        let Some(u) = uuid.as_deref() else { return };
        if uuid_shared {
            return;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if uuid_prefix(&n) == Some(u) {
                let p = e.path();
                let bytes = if p.is_dir() { dir_size(&p) } else { e.metadata().map(|m| m.len()).unwrap_or(0) };
                caches.push(Item { path: p, bytes, what: what.into() });
            }
        }
    };
    if jc.is_dir() && !jc_private {
        shared_files(&jc, "this version's files in a shared cache");
    }
    for d in shared_dirs(&jc) {
        shared_files(&d, "this version's files in a shared cache");
    }
    if uuid_shared {
        kept.push(format!("files keyed by dyld cache {} stay: another installed version has the same cache", uuid.as_deref().unwrap_or("?")));
    }
    // the shared jitcache's own AOT image when it was built for this runtime
    if !jc_private && jc.is_dir() {
        let pj = Paths::new(&jc);
        if pj.load_config().runtime_root == r.root && pj.aot.is_dir() {
            caches.push(Item { bytes: dir_size(&pj.aot), path: pj.aot, what: "its AOT image in the shared cache dir".into() });
        }
    }
    let log = crate::host::fetch_log(&r.build);
    if log.exists() {
        caches.push(Item { bytes: std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0), path: log, what: "download log".into() });
    }
    kept.push(format!("cli/libexec/arm64/placement-{0}.txt / training-{0}.x86t ship with x86Sim (part of the repo)", r.build));
    // a cache configured outside the scratch dir (an AOT config's training dir, say) is never removed: listed as kept
    // here rather than failing delete() halfway through
    let (ok, outside): (Vec<Item>, Vec<Item>) = caches.into_iter().partition(|i| removable(&r.dir, &i.path));
    caches = ok;
    for i in outside {
        kept.push(format!("{} stays: outside runtimes/ and the scratch dir", i.path.display()));
    }
    let gone = r.version.is_empty();
    let sums = crate::instance::summaries_unprobed(0);
    let devices = crate::instance::list()
        .into_iter()
        .filter(|i| i.runtime_dir == r.dir || gone && i.build == r.build)
        .map(|i| Device { state: sums.iter().find(|s| s.id == i.id).map(|s| s.state.clone()).unwrap_or_else(|| "off".into()), id: i.id, name: i.name })
        .collect();
    let aot_running = std::fs::read(Paths::new(&jc).progress())
        .ok()
        .and_then(|b| serde_json::from_slice::<crate::aot::Progress>(&b).ok())
        .filter(|p| matches!(p.state.as_str(), "planning" | "building" | "assembling") && p.pid != 0 && Path::new(&format!("/proc/{}", p.pid)).exists())
        .map(|p| p.pid);
    let mut p = Plan {
        dir: r.dir.clone(),
        label: if gone { format!("build {} (already deleted; its leftover data)", r.build) } else { r.label() },
        build: r.build.clone(),
        runtime_bytes: runtime.iter().map(|i| i.bytes).sum(),
        runtime,
        caches_bytes: caches.iter().map(|i| i.bytes).sum(),
        caches,
        devices,
        downloading: crate::host::fetches().iter().any(|f| f.build == r.build),
        aot_running,
        kept,
        ..Default::default()
    };
    p.blocker = p.blocker();
    p
}

/// Only runtimes/<dir> and paths strictly under the canonical scratch dir (or /tmp/x86sim-a64-img)
/// are ever removed. Rejects `..` components and canonicalizes `path.parent()` so symlinked parent
/// directories or traversal segments can never redirect deletion outside the allowed roots.
fn removable(dir: &str, path: &Path) -> bool {
    use std::path::Component;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    let Some(file_name) = path.file_name().filter(|n| !n.is_empty() && *n != "." && *n != "..") else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = parent.canonicalize() else {
        return false;
    };
    // 1. runtimes/<dir> where <dir> is a single normal component
    let dir_single_normal = !dir.is_empty()
        && !dir.contains(['/', '\\', '\0'])
        && dir != "."
        && dir != ".."
        && Path::new(dir).components().count() == 1;
    if dir_single_normal {
        if let Ok(canon_rtroot) = repo_root().join("runtimes").canonicalize() {
            if canon_parent == canon_rtroot && file_name.to_string_lossy() == dir {
                return true;
            }
        }
    }
    // 2. strictly below canonical scratch() (never scratch() itself because file_name is a single normal child)
    if let Ok(canon_scratch) = scratch().canonicalize() {
        if canon_parent.starts_with(&canon_scratch) {
            return true;
        }
    }
    // 3. strictly below canonical /tmp/x86sim-a64-img
    if let Ok(canon_tmp_img) = Path::new("/tmp/x86sim-a64-img").canonicalize() {
        if canon_parent.starts_with(&canon_tmp_img) {
            return true;
        }
    }
    false
}

/// Removes what the plan lists (`all`: the caches too). Returns the bytes freed. Paths are checked again, all of them
/// before anything is removed (removable()).
pub fn delete(p: &Plan, all: bool) -> Result<u64> {
    if let Some(b) = p.blocker() {
        bail!("can't delete {}: {b}", p.label);
    }
    let mut freed = 0;
    let mut items: Vec<&Item> = p.runtime.iter().collect();
    if all {
        items.extend(p.caches.iter());
    }
    if let Some(it) = items.iter().find(|it| !removable(&p.dir, &it.path)) {
        bail!("refusing to remove {} (outside runtimes/ and the scratch dir): nothing deleted", it.path.display());
    }
    for it in items {
        let path = &it.path;
        let Ok(md) = path.symlink_metadata() else { continue };
        let r = if md.file_type().is_dir() && !md.file_type().is_symlink() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        r.with_context(|| format!("removing {}", path.display()))?;
        freed += it.bytes;
    }
    Ok(freed)
}

/// Stops the phones running on the plan's version (each by its own stop), then waits up to `secs` for them to be off.
pub fn stop_devices(p: &Plan, secs: u64) -> Result<()> {
    for d in p.running_devices() {
        let Some(i) = crate::instance::find(&d.id) else { continue };
        crate::sim::stop(&i.dir).with_context(|| format!("stopping {}", d.name))?;
    }
    let t0 = std::time::Instant::now();
    while t0.elapsed().as_secs() < secs {
        let sums = crate::instance::summaries_unprobed(0);
        if p.devices.iter().all(|d| sums.iter().find(|s| s.id == d.id).is_none_or(|s| s.state == "off")) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    bail!("the devices did not stop within {secs} s")
}

pub fn gb(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.1} GB", b as f64 / 1e9)
    } else {
        format!("{:.0} MB", b as f64 / 1e6)
    }
}

/// The plan as text (CLI)
pub fn describe(p: &Plan) -> String {
    let mut s = if p.runtime.is_empty() { format!("{}\n", p.label) } else { format!("{} (build {}, runtimes/{})\n", p.label, p.build, p.dir) };
    s += &format!("  delete the version only: {}\n", gb(p.runtime_bytes));
    for i in &p.runtime {
        s += &format!("    {:>9}  {}  ({})\n", gb(i.bytes), i.path.display(), i.what);
    }
    s += &format!("  delete everything (--all): {} more\n", gb(p.caches_bytes));
    for i in &p.caches {
        s += &format!("    {:>9}  {}  ({})\n", gb(i.bytes), i.path.display(), i.what);
    }
    for k in &p.kept {
        s += &format!("  kept: {k}\n");
    }
    if !p.devices.is_empty() {
        s += &format!("  devices on it: {} (they can't start until it is downloaded again)\n", p.devices.iter().map(|d| format!("{} [{}]", d.name, d.state)).collect::<Vec<_>>().join(", "));
    }
    if let Some(b) = p.blocker() {
        s += &format!("  blocked: {b}\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_goes_when_one_path_is_outside() {
        let d = scratch().join(format!("rtdelete-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let inside = d.join("a");
        std::fs::write(&inside, b"x").unwrap();
        let item = |p: &Path| Item { path: p.to_path_buf(), bytes: 1, what: String::new() };
        let mut p = Plan { dir: "x".into(), label: "x".into(), build: "x".into(), caches: vec![item(&inside), item(Path::new("/etc/hostname"))], caches_bytes: 2, ..Default::default() };
        assert!(delete(&p, true).is_err());
        assert!(inside.exists(), "the item inside stayed: the check came before any removal");
        // a running phone blocks it (aot.rs re-plans after its y/N prompt so a phone started meanwhile is seen)
        p.caches.pop();
        p.devices.push(Device { id: "device-a64-x".into(), name: "x".into(), state: "starting".into() });
        assert!(delete(&p, true).is_err());
        assert!(inside.exists());
        p.devices.clear();
        assert_eq!(delete(&p, true).unwrap(), 1);
        assert!(!inside.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn uuid_prefixes() {
        assert_eq!(uuid_prefix("c54ad6fa9ff23edb9c8a53a82682d342-0000000000060040.stubs"), Some("c54ad6fa9ff23edb9c8a53a82682d342"));
        assert_eq!(uuid_prefix("placement.txt"), None);
        assert_eq!(uuid_prefix("c54ad6fa9ff23edb9c8a53a82682d34z-x"), None);
    }

    #[test]
    fn removable_blocks_parent_dir_traversal_and_symlink_parent_escape() {
        let sc = scratch();
        std::fs::create_dir_all(&sc).unwrap();
        let d = sc.join(format!("rtdelete-sec10-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();

        let outside = std::env::temp_dir().join(format!("rtdelete-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("keep.txt");
        std::fs::write(&victim, b"keep").unwrap();

        // 1. `<scratch>/../outside` and `<scratch>/sub/..` must be refused.
        assert!(!removable("x", &sc.join("../outside")));
        assert!(!removable("x", &d.join("..")));
        assert!(!removable("x", &d.join("../../etc/hostname")));
        assert!(!removable("../escape", &repo_root().join("runtimes").join("../escape")));

        // 2. Symlinked parent inside scratch pointing outside scratch must be refused.
        let esc_link = d.join("esc");
        std::os::unix::fs::symlink(&outside, &esc_link).unwrap();
        let through_link = esc_link.join("keep.txt");
        assert!(!removable("x", &through_link), "symlinked parent escaping scratch must be rejected");

        let plan = Plan {
            dir: "x".into(),
            label: "x".into(),
            build: "x".into(),
            caches: vec![Item { path: through_link, bytes: 4, what: "escape".into() }],
            caches_bytes: 4,
            ..Default::default()
        };
        assert!(delete(&plan, true).is_err());
        assert!(victim.is_file(), "external victim must not be deleted");

        // 3. Normal file strictly inside scratch is allowed.
        let legit = d.join("ok.bin");
        std::fs::write(&legit, b"ok").unwrap();
        assert!(removable("x", &legit));

        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
