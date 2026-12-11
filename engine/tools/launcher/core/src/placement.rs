//! Fixed addresses for the Mach-Os outside the dyld cache (`<jitcache>/placement.txt`, read by libarm64jit): each
//! listed file loads at its slot, so its translations persist by address like the cache's. Two writers:
//! - `build`: the shipped table (cli/libexec/arm64/placement-<build>.txt), packed in key order from the files that
//!   running phones map;
//! - `place_apps`: an installed app's files get slots without moving any other row (a moved system row would change
//!   every system chunk's key). App slots are a bounded pool: stale rows go, freed gaps are reused (app area first,
//!   above the shipped table's end), each slot has 1/8 headroom for a rebuild, and when nothing fits the least
//!   recently used apps are evicted (they run live until installed again).
//!
//! Any change of the table is a new JIT cache key (the AOT image must be built for it: crate::appcache).
use crate::discover::{find_app_file, is_app_key, macho_uuid_hex, parse_app_uuid_key, read_arm64_header, read_placement, Placement};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The window libarm64jit places files in; its top 1 MB holds the libsystem stub dylibs (a64.h kStubBase)
pub const LO: u64 = 0x2_AC00_0000;
pub const HI: u64 = 0x2_FFF0_0000;
const GUARD: u64 = 0x10000;
const ALIGN: u64 = 0x10000;

fn align(v: u64) -> u64 {
    (v + ALIGN - 1) & !(ALIGN - 1)
}

fn page16(v: u64) -> u64 {
    (v + 0x3FFF) & !0x3FFF
}

/// An app slot: 1/8 headroom so a slightly larger rebuild keeps it
fn app_slot(vs: u64) -> u64 {
    align(vs + vs / 8)
}

fn is_app(key: &str) -> bool {
    is_app_key(key)
}

/// The span dyld reserves for the file's arm64 slice; `loadable`: None also for a file dyld runs no code from (a
/// .dSYM's DWARF companion has the image's segments but no code)
pub fn vm_span(path: &Path, loadable: bool) -> Option<u64> {
    let h = read_arm64_header(path)?;
    if loadable && !h.is_loadable() {
        return None;
    }
    h.vm_span()
}

/// A file's key in the table: its path in the runtime root, or from Containers/ on
pub fn key_of(path: &str) -> Option<&str> {
    if let Some(i) = path.find("/RuntimeRoot/") {
        return Some(&path[i + "/RuntimeRoot/".len()..]);
    }
    path.find("/Containers/").map(|i| &path[i + 1..])
}

/// Deduplicates app-bundle keys across devices by Mach-O `LC_UUID`: maps
/// `Containers/Bundle/Application/<DEV_UUID>/<rel>` -> `app/<macho_uuid_hex>/<rel>` when the binary
/// carries an `LC_UUID`, falling back to `raw_key` otherwise.
pub fn app_key_for(path: &Path, raw_key: &str) -> String {
    if let Some(rest) = raw_key.strip_prefix("Containers/Bundle/Application/") {
        if let Some((_container_uuid, rel)) = rest.split_once('/') {
            if !rel.is_empty() {
                if let Some(uuid) = macho_uuid_hex(path) {
                    return format!("app/{uuid}/{rel}");
                }
            }
        }
    }
    raw_key.to_string()
}

/// Returns the deduplicated placement keys (`app/<macho_uuid_hex>/<rel>` or legacy `Containers/...`) for every
/// loadable Mach-O under `apps` so `appcache::app_install` passes exact chunk filters to `aot::build_locked`.
pub fn app_install_keys(apps: &[PathBuf]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    for a in apps {
        let mut files = vec![];
        walk(&crate::devlife::realpath(a), &mut files);
        for p in files {
            if p.is_symlink() || !p.is_file() {
                continue;
            }
            let ps = p.to_string_lossy();
            let (Some(_), Some(raw_k)) = (vm_span(&p, true).filter(|v| *v > 0), key_of(&ps)) else {
                continue;
            };
            let k = app_key_for(&p, raw_k);
            if seen.insert(k.clone()) {
                keys.push(k);
            }
        }
    }
    keys
}

fn line(r: &Placement) -> String {
    format!("{:x} {:x} {} {} {}\n", r.addr, r.slot, r.fsize, r.mtime, r.key)
}

fn write_table(path: &Path, rows: &[Placement]) -> std::io::Result<()> {
    let tmp = path.with_extension("txt.new");
    std::fs::write(&tmp, rows.iter().map(line).collect::<String>())?;
    std::fs::rename(&tmp, path)
}

/// The first address >= lo where `size` (and the guard before the next row) fits between the rows
fn fit<'a>(rows: impl Iterator<Item = &'a Placement>, size: u64, lo: u64) -> Option<u64> {
    let mut spans: Vec<(u64, u64)> = rows.map(|r| (r.addr, r.slot)).collect();
    spans.sort_unstable();
    let mut at = align(lo);
    for (a, s) in spans {
        if a + s + GUARD <= at {
            continue;
        }
        if a >= at + size + GUARD {
            return Some(at);
        }
        at = at.max(align(a + s + GUARD));
    }
    (at + size <= HI).then_some(at)
}

/// Every file under `p` (or `p` itself), each directory's files by name before its subdirectories (not followed
/// through symlinks), in directory order
fn walk(p: &Path, out: &mut Vec<PathBuf>) {
    if p.is_file() {
        out.push(p.to_path_buf());
        return;
    }
    let Ok(rd) = std::fs::read_dir(p) else { return };
    let (mut files, mut dirs) = (vec![], vec![]);
    for e in rd.flatten() {
        if e.path().is_dir() {
            dirs.push(e);
        } else {
            files.push(e.path());
        }
    }
    files.sort();
    out.extend(files);
    for d in dirs {
        if !d.file_type().is_ok_and(|t| t.is_symlink()) {
            walk(&d.path(), out);
        }
    }
}

/// What `place_apps` does
#[derive(Clone, Copy)]
pub enum Job<'a> {
    /// give these installed .app dirs (or single Mach-O files) slots
    Install(&'a [PathBuf]),
    /// uninstall: drop the rows of files that exist on no phone (the uninstalling phone's data dir too)
    Prune(Option<&'a Path>),
}

/// Edits `<dir>/placement.txt` for an app install / uninstall; `jc` is the jitcache dir (its build names the shipped
/// table, its training files tell when an app last ran). Each change is told to `say`; Ok(true) when the table changed.
pub fn place_apps(dir: &Path, jc: &Path, job: Job, say: &mut dyn FnMut(String)) -> std::io::Result<bool> {
    let path = dir.join("placement.txt");
    let mut rows = read_placement(&path);
    let root = crate::aot::repo_root();
    let apps: &[PathBuf] = if let Job::Install(a) = job { a } else { &[] };
    // every phone's data dir: the jitcache dir is shared by every device of this runtime
    let mut datas: BTreeSet<PathBuf> = std::fs::read_dir(root.join("var"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("device"))
        .map(|e| e.path().join("data"))
        .collect();
    for a in apps {
        let rp = crate::devlife::realpath(a).to_string_lossy().into_owned();
        if let Some(i) = rp.find("/Containers/") {
            datas.insert(PathBuf::from(&rp[..i]));
        }
    }
    if let Job::Prune(Some(d)) = job {
        datas.insert(crate::devlife::realpath(d));
    }
    let mut changed = false;
    rows.retain(|r| {
        if !is_app(&r.key) {
            return true;
        }
        let files: Vec<PathBuf> = if let Some((uuid_hex, rel)) = parse_app_uuid_key(&r.key) {
            datas.iter().filter_map(|d| find_app_file(d, uuid_hex, rel, r.fsize)).collect()
        } else {
            datas.iter().map(|d| d.join(&r.key)).filter(|p| p.is_file()).collect()
        };
        let why = if files.is_empty() {
            "stale"
        } else if files.iter().all(|p| vm_span(p, true).is_none()) {
            "no-code"
        } else {
            return true;
        };
        say(format!("placeapp: pruned {why} {}", r.key));
        changed = true;
        false
    });
    // the app area: above the shipped table's end
    let jc_name = crate::devlife::realpath(jc).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let shipped = jc_name.strip_prefix("jc-").map(|b| root.join(format!("cli/libexec/arm64/placement-{b}.txt"))).filter(|p| p.exists());
    let area = shipped.map_or(LO, |p| align(read_placement(&p).iter().map(|r| r.addr + r.slot).max().unwrap_or(LO) + GUARD));
    // last use of an app's file: its program's newest training / .live file, or its container's install time
    let mut newest: Option<HashMap<String, f64>> = None;
    let mut last_use = |r: &Placement| -> f64 {
        let newest = newest.get_or_insert_with(|| {
            let mut m: HashMap<String, f64> = HashMap::new();
            for e in std::fs::read_dir(jc).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let (Some(i), Some(j)) = (n.find('.'), n.rfind('.')) else { continue };
                if !(n.ends_with(".live") || n.ends_with(".bin")) || i == 0 || j <= i {
                    continue;
                }
                let t = e.metadata().map(|m| m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).unwrap_or(0.0);
                let v = m.entry(n[i + 1..j].to_string()).or_default();
                *v = v.max(t);
            }
            m
        });
        let exe = r.key.rsplit('/').next().unwrap_or(&r.key);
        let base = newest.get(exe).copied().unwrap_or(0.0);
        if let Some((uuid_hex, rel)) = parse_app_uuid_key(&r.key) {
            datas
                .iter()
                .filter_map(|d| find_app_file(d, uuid_hex, rel, r.fsize))
                .filter_map(|p| std::fs::metadata(&p).ok())
                .map(|m| m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9)
                .fold(base, f64::max)
        } else {
            let container: PathBuf = r.key.split('/').take(4).collect();
            datas
                .iter()
                .filter_map(|d| std::fs::metadata(d.join(&container)).ok())
                .map(|m| m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9)
                .fold(base, f64::max)
        }
    };
    // what this run places (never evicted for each other)
    let mut todo = vec![];
    let mut seen_keys = HashSet::new();
    for a in apps {
        let mut files = vec![];
        walk(&crate::devlife::realpath(a), &mut files);
        for p in files {
            if p.is_symlink() || !p.is_file() {
                continue;
            }
            let ps = p.to_string_lossy();
            let (Some(vs), Some(raw_k)) = (vm_span(&p, true).filter(|v| *v > 0), key_of(&ps)) else { continue };
            let k = app_key_for(&p, raw_k);
            if seen_keys.insert(k.clone()) {
                todo.push((p, vs, k));
            }
        }
    }
    let mine: HashSet<String> = todo.iter().map(|t| t.2.clone()).collect();
    for (p, vs, key) in todo {
        let Ok(st) = std::fs::metadata(&p) else { continue };
        let fsize = st.len();
        let mtime = if key.starts_with("app/") { 0 } else { st.mtime() as u64 };
        if let Some(i) = rows.iter().position(|r| r.key == key) {
            if (rows[i].fsize, rows[i].mtime) == (fsize, mtime) {
                continue;
            }
            if page16(vs) <= rows[i].slot {
                (rows[i].fsize, rows[i].mtime) = (fsize, mtime);
                say(format!("placeapp: {:x} {} KB {key}", rows[i].addr, rows[i].slot >> 10));
                changed = true;
                continue;
            }
            rows.remove(i);
        }
        let slot = if is_app(&key) { app_slot(vs) } else { page16(vs) };
        let place = |rows: &[Placement]| if is_app(&key) { fit(rows.iter(), slot, area) } else { None }.or_else(|| fit(rows.iter(), slot, LO));
        let mut at = place(&rows);
        while at.is_none() && is_app(&key) {
            let mut victims: Vec<(f64, usize)> = rows.iter().enumerate().filter(|(_, r)| is_app(&r.key) && !mine.contains(&r.key)).map(|(i, r)| (last_use(r), i)).collect();
            if victims.is_empty() {
                break;
            }
            victims.sort_by(|a, b| a.0.total_cmp(&b.0));
            // the least recently used app whose slot alone makes room, else the least recently used one
            let v = victims.iter().map(|v| v.1).find(|&i| fit(rows.iter().enumerate().filter(|(j, _)| *j != i).map(|x| x.1), slot, LO).is_some()).unwrap_or(victims[0].1);
            let gone = rows.remove(v);
            say(format!("placeapp: evicted least recently used {} ({} KB)", gone.key, gone.slot >> 10));
            changed = true;
            at = place(&rows);
        }
        let Some(addr) = at else {
            say(format!("placeapp: window full, {key} ({} KB) stays unplaced", slot >> 10));
            continue;
        };
        say(format!("placeapp: {addr:x} {} KB {key}", slot >> 10));
        rows.push(Placement { addr, slot, fsize, mtime, key });
        changed = true;
    }
    if !changed {
        say(format!("placeapp: nothing to {}", if matches!(job, Job::Prune(_)) { "prune" } else { "place" }));
        return Ok(false);
    }
    // rows stay in table order: existing ones keep their lines, new ones at the end
    write_table(&path, &rows)?;
    let app_rows: Vec<&Placement> = rows.iter().filter(|r| is_app(&r.key)).collect();
    say(format!("placeapp: app tier {} files, {} MB", app_rows.len(), app_rows.iter().map(|r| r.slot).sum::<u64>() >> 20));
    Ok(true)
}

/// The file path of a /proc/<pid>/maps line (after its five fields)
fn maps_path(l: &str) -> Option<&str> {
    let mut s = l;
    for _ in 0..5 {
        s = s.trim_start();
        s = &s[s.find(char::is_whitespace)?..];
    }
    Some(s.trim_start()).filter(|p| !p.is_empty())
}

/// The shipped table into `out`: the Mach-Os outside the dyld cache that running processes map (only `runtime`'s, a
/// RuntimeRoot, when given), plus the paths in `list` (a previous table: its keys, relative to that runtime root),
/// packed in key order. Returns (files, bytes of the window used, warnings).
pub fn build(out: &Path, list: Option<&Path>, runtime: Option<&Path>) -> std::io::Result<(usize, u64, Vec<String>)> {
    let mut files = BTreeSet::new();
    for e in std::fs::read_dir("/proc")?.flatten() {
        if !e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(maps) = std::fs::read_to_string(e.path().join("maps")) else { continue };
        files.extend(maps.lines().filter_map(maps_path).filter(|p| (p.contains("/RuntimeRoot/") || p.contains("/Containers/Bundle/")) && !p.contains("dyld_sim_shared_cache")).map(String::from));
    }
    let root = match runtime {
        Some(r) => {
            let want = format!("{}/", crate::devlife::realpath(r).display());
            files.retain(|p| !p.contains("/RuntimeRoot/") || crate::devlife::realpath(Path::new(p)).to_string_lossy().starts_with(&want));
            Some(want)
        }
        None => files.iter().filter_map(|p| p.find("/RuntimeRoot/").map(|i| p[..i + "/RuntimeRoot/".len()].to_string())).next_back(),
    };
    if let Some(l) = list {
        for k in std::fs::read_to_string(l)?.lines().filter_map(|l| l.split_whitespace().last()) {
            files.insert(match &root {
                Some(r) if !k.starts_with('/') => format!("{r}{k}"),
                _ => k.to_string(),
            });
        }
    }
    let mut rows = BTreeMap::new();
    for p in &files {
        let (Some(k), Some(vs)) = (key_of(p), vm_span(Path::new(p), false).filter(|v| *v > 0)) else { continue };
        let Ok(st) = std::fs::metadata(p) else { continue };
        rows.insert(k.to_string(), (vs, st.len(), st.mtime() as u64));
    }
    let (mut a, mut table, mut warn) = (LO, vec![], vec![]);
    for (key, (vs, fsize, mtime)) in rows {
        let slot = page16(vs);
        if a + slot > HI {
            warn.push(format!("mkplacement: window full at {key}"));
            break;
        }
        table.push(Placement { addr: a, slot, fsize, mtime, key });
        a = align(a + slot + GUARD);
    }
    write_table(out, &table)?;
    Ok((table.len(), a - LO, warn))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(addr: u64, slot: u64, key: &str) -> Placement {
        Placement { addr, slot, fsize: 0, mtime: 0, key: key.into() }
    }

    #[test]
    fn fits_in_gaps() {
        let rows = [row(LO, 0x10000, "a"), row(LO + 0x40000, 0x10000, "b")];
        // between a (+ guard) and b (- guard)
        assert_eq!(fit(rows.iter(), 0x10000, LO), Some(LO + 0x20000));
        // too big for the gap: after b
        assert_eq!(fit(rows.iter(), 0x30000, LO), Some(LO + 0x60000));
        assert_eq!(fit(rows.iter(), HI, LO), None);
    }

    #[test]
    fn keys_and_slots() {
        assert_eq!(key_of("/r/runtimes/x/RuntimeRoot/System/Library/F.framework/F"), Some("System/Library/F.framework/F"));
        assert_eq!(key_of("/v/data/Containers/Bundle/Application/U/A.app/A"), Some("Containers/Bundle/Application/U/A.app/A"));
        assert_eq!(key_of("/usr/lib/x"), None);
        assert_eq!(app_slot(0x80000), 0x90000);
        assert_eq!(maps_path("7f00-7f01 r-xp 00000000 08:01 1234    /a/b c.app/b c"), Some("/a/b c.app/b c"));
        assert_eq!(maps_path("7f00-7f01 r-xp 00000000 00:00 0"), None);
    }
}
