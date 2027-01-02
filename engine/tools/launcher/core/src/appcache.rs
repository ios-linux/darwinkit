//! AOT cache 1: the AOT cache manages itself. Nothing here needs a user command; it runs from the normal flows:
//!
//! - app install / uninstall (`x86sim install|uninstall` -> `x86sim aot app install|prune`): a transaction under the
//!   cache dir's lock. crate::placement edits a *staged* copy of the placement table (stale app rows pruned, the new app
//!   in the first free gap, least recently used apps evicted when the window is full; system rows never move), the
//!   app's chunks are built against it, the image for the staged table is assembled, and only then is the table
//!   committed (a rename). Until that moment every phone keeps the last good table and the image named for it; if
//!   the build fails nothing is committed. A chunk that fails twice is left out of an image that is otherwise
//!   complete (aot::build_locked), so a failed app chunk never takes the system tier's image with it.
//! - every finished `x86sim aot update` / `build`, and each boot (`x86sim aot maintain`, from the boot once the
//!   phone is idle): `collect` below, and at boot first a heal: if the image the current table names is missing it
//!   is assembled from the chunks that are up to date (seconds), instead of every process translating live.
//!
//! `collect` bounds what the cache dir keeps:
//! - images (and their .map / .idx / .prelude) of keys no table names any more;
//! - manifest records and chunk files of apps no longer placed, chunk files no record references (rebuilt, evicted
//!   or dropped chunks: 16 GB of 18 GB in aot/chunks on 2026-11-14), aot/evicted, leftover staging / work dirs;
//! - per-process caches of old keys: every placement change (each app install) is a new key, and the old key's
//!   `<key>.<exe>.bin` (translated code, up to 100+ MB each, never loaded again) and `.live` files stayed forever
//!   (20 GB of .bin, 1.5 GB of .live). Their block descriptors are training (hot.rs reads every key's files), so they
//!   are folded into one descriptor-only archive per program (`<uuid>-archive.<exe>.bin` / `.live`, read by hot.rs
//!   like any training file, never loaded by libarm64jit) and then deleted: the hot set stays the same, minus blocks
//!   at addresses no placed system file has any more (old app slots, which a new app may now occupy);
//! - files of other dyld caches (a replaced runtime), stale temp files, and (thorough mode) whole cache dirs of
//!   runtimes that are gone, unused by any phone and untouched for 30 days.
use crate::aot::{self, BuildOpts, Config, Lock, Paths, Progress, STUB_BASE};
use crate::discover;
use crate::key;
use crate::placement::{Job, LO as WINDOW_LO};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// files of a superseded key younger than this stay (processes started under it may still be writing them)
const GRACE: Duration = Duration::from_secs(15 * 60);
const TMP_AGE: Duration = Duration::from_secs(3600);
const STALE_DIR_AGE: Duration = Duration::from_secs(30 * 86400);
const PC_MASK: u64 = (1 << 56) - 1;
pub const ARCHIVE: &str = "archive";

fn progress_printer() -> impl FnMut(&Progress) {
    let mut last: Option<std::time::Instant> = None;
    let mut last_state = String::new();
    move |pr: &Progress| {
        if last.is_none_or(|t| t.elapsed().as_secs() >= 5) || pr.state != last_state {
            last = Some(std::time::Instant::now());
            last_state = pr.state.clone();
            println!("[{}] {} {}/{} chunks ({} skipped)", pr.state, pr.message, pr.chunks_done, pr.chunks_total, pr.chunks_skipped);
        }
    }
}

fn image_for(cfg: &Config, placement: &Path) -> Result<String> {
    let uuid = crate::dyldcache::Cache::open(&cfg.runtime_root).context("opening the dyld cache")?.uuid_hex();
    Ok(key::image_name(&uuid, key::build_id(placement)))
}

/// Build the `BuildOpts::only` chunk-name filters for `app_install`: includes every exact placement key
/// (`app/<macho_uuid_hex>/<rel>` or legacy `Containers/...`) for loadable Mach-Os in `apps`, plus the legacy
/// container UUID / filename fallback so `aot::build_locked` always compiles the installed app's chunks.
fn app_install_only_filters(apps: &[PathBuf]) -> Vec<String> {
    let mut only = crate::placement::app_install_keys(apps);
    let mut seen: HashSet<String> = only.iter().cloned().collect();
    for a in apps {
        let rp = std::fs::canonicalize(a).unwrap_or_else(|_| a.clone());
        let fallback = if rp.to_string_lossy().contains("/Containers/") && rp.is_dir() {
            rp.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            rp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        };
        if !fallback.is_empty() && seen.insert(fallback.clone()) {
            only.push(fallback);
        }
    }
    only
}

/// Install: place `apps` (an installed .app dir each, or a single Mach-O) and build their chunks, committed together.
pub fn app_install(p: &Paths, cfg: &Config, apps: &[PathBuf], workers: usize) -> Result<String> {
    // the app's chunks only (its Mach-O UUID placement keys + legacy container UUID fallback);
    // library feedback stays with the boot-time / explicit update
    let only = app_install_only_filters(apps);
    transact(p, cfg, Job::Install(apps), only, workers)
}

/// Uninstall: drop the rows of apps that exist on no phone (`data`: the uninstalling phone's data dir).
pub fn app_prune(p: &Paths, cfg: &Config, data: Option<&Path>, workers: usize) -> Result<String> {
    transact(p, cfg, Job::Prune(data), vec![], workers)
}

fn transact(p: &Paths, cfg: &Config, job: Job, only: Vec<String>, workers: usize) -> Result<String> {
    let _lock = Lock::acquire(&aot::jc_lock_path(p), "the AOT cache")?;
    p.ensure_table()?;
    let stage = p.aot.join("stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;
    let staged = stage.join("placement.txt");
    if p.placement().exists() {
        std::fs::copy(p.placement(), &staged)?;
    }
    // its lines go to the install log (stdout's last line is the result)
    let placed = crate::placement::place_apps(&stage, &p.jc, job, &mut |l| eprintln!("{l}"));
    let same = std::fs::read(&staged).ok() == std::fs::read(p.placement()).ok();
    if matches!(placed, Ok(false)) || (placed.is_ok() && same) {
        let _ = std::fs::remove_dir_all(&stage);
        let _ = collect(p, cfg, false);
        return Ok("placement unchanged".into());
    }
    if let Err(e) = placed {
        let _ = std::fs::remove_dir_all(&stage);
        bail!("placing the apps failed ({e}); placement and image unchanged");
    }
    let sp = Paths::staged(&p.jc, &stage);
    let name = image_for(cfg, &staged)?;
    let opts = BuildOpts { workers, only: Some(only), ..Default::default() };
    let r = aot::build_locked(&sp, cfg, &opts, &mut progress_printer());
    let ok = matches!(&r, Ok(r) if r.state == "done") && p.jc.join(&name).exists();
    if !ok {
        let why = match r {
            Ok(r) => format!("{}: {}", r.state, r.message),
            Err(e) => format!("{e:#}"),
        };
        let _ = std::fs::remove_dir_all(&stage);
        bail!("no image for the new placement ({why}); placement and image unchanged: the app runs live");
    }
    // the apps whose rows changed (installed again, replaced, pruned): their old builds' files go now
    let old_rows: HashSet<String> = discover::read_placement(&p.placement()).into_iter().map(|x| format!("{:x} {}", x.addr, x.key)).collect();
    let new_rows: HashSet<String> = discover::read_placement(&staged).into_iter().map(|x| format!("{:x} {}", x.addr, x.key)).collect();
    let changed: HashSet<String> = old_rows
        .symmetric_difference(&new_rows)
        .filter(|r| r.contains(" Containers/") || r.contains(" app/"))
        .filter_map(|r| r.rsplit('/').next().map(String::from))
        .collect();
    // commit: from here on every process that starts finds the new table and the image named for it
    std::fs::rename(&staged, p.placement()).context("committing the placement table")?;
    aot::drop_other_images(p, &name);
    let _ = std::fs::remove_dir_all(&stage);
    let r = r.unwrap();
    match collect_with(p, cfg, false, &changed) {
        Ok(c) => eprintln!("x86sim-aot: {c}"),
        Err(e) => eprintln!("x86sim-aot: cache cleanup: {e:#}"),
    }
    Ok(r.message)
}

/// Boot-time upkeep (the boot, once the phone is idle): skipped while another build / install holds the cache.
pub fn maintain(p: &Paths, cfg: &Config) -> Result<String> {
    let Some(_lock) = Lock::try_acquire(&aot::jc_lock_path(p))? else {
        return Ok("busy: another build or install holds the cache".into());
    };
    let mut out = vec![];
    if p.placement().exists() {
        let name = image_for(cfg, &p.placement())?;
        if !p.jc.join(&name).exists() {
            eprintln!("x86sim-aot: no image {name} for the current placement: assembling it from the chunks that are up to date");
            let opts = BuildOpts { workers: 1, assemble_only: true, ..Default::default() };
            match aot::build_locked(p, cfg, &opts, &mut progress_printer()) {
                Ok(r) => out.push(format!("heal: {}: {}", r.state, r.message)),
                Err(e) => out.push(format!("heal failed: {e:#}")),
            }
        }
    }
    // an image that leaves each process under FULL_LIVE_ROOM_MB for its own code (an update before 2026-11-28 placed
    // slots up to the slab end; busy apps then live on the overflow region): the chunks past the limit come out and the
    // image is reassembled (seconds, no full build). Nothing to do once it fits, so this runs at most once per image.
    if p.placement().exists() {
        let img = p.jc.join(image_for(cfg, &p.placement())?);
        if let Some(mb) = aot::image_code_bytes(&img).map(|b| b >> 20).filter(|&mb| aot::process_room_mb(mb) < aot::FULL_LIVE_ROOM_MB) {
            let gone = aot::evict_past_room(p)?;
            if gone.is_empty() {
                out.push(format!("room: image {mb} MB leaves {} MB per process, no chunk lies past the limit (x86sim aot build --full trims it)", aot::process_room_mb(mb)));
            } else {
                let opts = BuildOpts { workers: 1, assemble_only: true, ..Default::default() };
                let r = aot::build_locked(p, cfg, &opts, &mut progress_printer());
                let now = aot::image_code_bytes(&img).map(|b| b >> 20).unwrap_or(0);
                out.push(match r {
                    Ok(r) => format!(
                        "room: image {mb} MB left {} MB per process: {} chunk(s) placed past the {} MB limit left out ({}); reassembled: {}: image {now} MB, {} MB per process",
                        aot::process_room_mb(mb),
                        gone.len(),
                        aot::SLAB_MB - aot::FULL_LIVE_ROOM_MB,
                        gone.iter().map(|n| n.rsplit('/').next().unwrap_or(n)).collect::<Vec<_>>().join(", "),
                        r.state,
                        aot::process_room_mb(now)
                    ),
                    Err(e) => format!("room: reassembling without {} chunk(s) failed: {e:#}", gone.len()),
                });
            }
        }
    }
    // this phone's app chunks that a failed install left out (or an app placed without an image): built now, into
    // the image of the current placement (its key does not change)
    if cfg.device.is_some() && p.placement().exists() {
        let plan = aot::plan(p, cfg)?;
        let st = plan.status(p);
        let apps: Vec<String> = st.chunks.iter().filter(|c| c.kind == crate::discover::Kind::App && !matches!(c.state.as_str(), "up-to-date" | "failed")).map(|c| c.name.clone()).collect();
        if !apps.is_empty() {
            let opts = BuildOpts { workers: 1, only: Some(apps.clone()), ..Default::default() };
            match aot::build_locked(p, cfg, &opts, &mut progress_printer()) {
                Ok(r) => out.push(format!("app chunks ({}): {}: {}", apps.len(), r.state, r.message)),
                Err(e) => out.push(format!("app chunks: {e:#}")),
            }
        }
    }
    let g = collect(p, cfg, true)?;
    out.push(g.to_string());
    Ok(out.join("\n"))
}

#[derive(Default, Debug)]
pub struct Collected {
    pub freed: u64,
    pub files: usize,
    pub folded: usize,
    pub records: usize,
    pub dirs: Vec<String>,
    pub kept: u64,
}

impl std::fmt::Display for Collected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cache cleanup: freed {:.1} GB ({} files, {} folded into training archives, {} manifest records){}; cache dir now {:.1} GB",
            self.freed as f64 / 1e9,
            self.files,
            self.folded,
            self.records,
            if self.dirs.is_empty() { String::new() } else { format!(", removed {}", self.dirs.join(", ")) },
            self.kept as f64 / 1e9
        )
    }
}

fn disk(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.blocks() * 512
}

fn older(m: &std::fs::Metadata, age: Duration) -> bool {
    m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|d| d > age)
}

fn rm(path: &Path, c: &mut Collected) {
    if let Ok(m) = std::fs::symlink_metadata(path) {
        let size = if m.is_dir() { dir_size(path).max(disk(&m)) } else { disk(&m) };
        let r = if m.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        if r.is_ok() {
            c.freed += size;
            c.files += 1;
        }
    }
}

fn dir_size(p: &Path) -> u64 {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                n += if m.is_dir() { dir_size(&e.path()) } else { disk(&m) };
            }
        }
    }
    n
}

/// `<32 hex uuid>-<key>.<rest>` -> (uuid, key, rest)
fn split_name(n: &str) -> Option<(&str, &str, &str)> {
    if n.len() < 35 || n.as_bytes()[32] != b'-' || !n[..32].bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = &n[33..];
    let dot = rest.find('.')?;
    Some((&n[..32], &rest[..dot], &rest[dot + 1..]))
}

/// The cache dir's cleanup (see the module doc). The caller holds the cache dir's lock. `thorough`: also fold old
/// keys' training into the archives and remove other runtimes' stale cache dirs (boot upkeep, finished updates).
pub fn collect(p: &Paths, cfg: &Config, thorough: bool) -> Result<Collected> {
    collect_with(p, cfg, thorough, &HashSet::new())
}

/// `now`: programs (executable names) whose old-key per-process files go right away, without the grace period: an
/// app that was just installed again (its previous build's .bin / .live describe code at its old slot)
pub fn collect_with(p: &Paths, cfg: &Config, thorough: bool, now: &HashSet<String>) -> Result<Collected> {
    let mut c = Collected::default();
    let size0 = dir_size(&p.jc);
    let table = p.jc.join("placement.txt");
    let uuid = crate::dyldcache::Cache::open(&cfg.runtime_root).context("opening the dyld cache")?.uuid_hex();
    let build = key::build_id(&table);
    let cur_key = format!("{build:016x}");
    let cur_image = key::image_name(&uuid, build);
    let placements = discover::read_placement(&table);
    let placed: HashSet<&str> = placements.iter().map(|pl| pl.key.as_str()).collect();

    // aot/: leftovers of interrupted runs (nothing else uses them while the lock is held)
    for d in ["stage", "work", "evicted"] {
        rm(&p.aot.join(d), &mut c);
    }
    // manifest: apps no longer placed (uninstalled, replaced, evicted from the table): their records and chunk files
    let mut man = p.load_manifest();
    let before = man.chunks.len();
    let gone: Vec<String> = man.chunks.keys().filter(|n| discover::is_app_key(n) && !placed.contains(n.as_str())).cloned().collect();
    for n in &gone {
        if let Some(f) = man.chunks.remove(n).and_then(|r| r.file) {
            rm(&p.chunks().join(f), &mut c);
        }
    }
    if man.chunks.len() != before {
        c.records += before - man.chunks.len();
        aot::write_json(&p.manifest(), &man)?;
    }
    // chunk files no record references
    let referenced: HashSet<String> = man.chunks.values().filter_map(|r| r.file.clone()).collect();
    if let Ok(rd) = std::fs::read_dir(p.chunks()) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if referenced.contains(&n) {
                continue;
            }
            if n.contains(".tmp.") && !e.metadata().is_ok_and(|m| older(&m, TMP_AGE)) {
                continue;
            }
            rm(&e.path(), &mut c);
        }
    }
    // images of other keys: only once the current one exists (it is the one every process looks for)
    if p.jc.join(&cur_image).exists() {
        let before = c.freed;
        let sizes: u64 = std::fs::read_dir(&p.jc)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                !n.starts_with(&cur_image) && !n.contains(".tmp.") && split_name(&n).is_some() && (n.ends_with(".aot") || n.contains(".aot."))
            })
            .filter_map(|e| e.metadata().ok().map(|m| disk(&m)))
            .sum();
        aot::drop_other_images(p, &cur_image);
        c.freed = before + sizes;
    }
    // the cache dir's own files
    let mut fold: BTreeMap<(String, String), Vec<PathBuf>> = BTreeMap::new(); // (exe, ext) -> old keys' files
    let mut keys_left: HashSet<String> = HashSet::new();
    let mut stubs: Vec<(PathBuf, String, std::fs::Metadata)> = vec![];
    for e in std::fs::read_dir(&p.jc)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Ok(m) = e.metadata() else { continue };
        if !m.is_file() {
            continue;
        }
        if n == "placement.txt.pre-install" || n == "placement.txt.pre-uninstall" {
            rm(&e.path(), &mut c); // the backups of the install / uninstall scripts before the staged table
            continue;
        }
        if n.contains(".tmp.") {
            if older(&m, TMP_AGE) {
                rm(&e.path(), &mut c);
            }
            continue;
        }
        let Some((u, k, rest)) = split_name(&n) else { continue };
        if u != uuid {
            // another dyld cache (a replaced runtime): nothing of it is read again
            if older(&m, GRACE) {
                rm(&e.path(), &mut c);
            }
            continue;
        }
        if k == cur_key || k == ARCHIVE {
            continue;
        }
        if rest == "stubs" {
            stubs.push((e.path(), k.to_string(), m));
            continue;
        }
        let ext = rest.rsplit('.').next().unwrap_or("");
        let exe = rest[..rest.len().saturating_sub(ext.len() + 1)].to_string();
        let fold_now = now.contains(&exe);
        if !(ext == "bin" || ext == "live") || !(fold_now || thorough && older(&m, GRACE)) {
            keys_left.insert(k.to_string());
            continue;
        }
        fold.entry((exe, ext.to_string())).or_default().push(e.path());
    }
    if !fold.is_empty() {
        // the placed system files' slots by start, each with the furthest end up to it: a pc is in one of them when the
        // furthest end of those starting at or below it lies above it
        let mut sys: Vec<(u64, u64)> = placements.iter().filter(|pl| !discover::is_app_key(&pl.key)).map(|pl| (pl.addr, pl.addr + pl.slot)).collect();
        sys.sort_unstable();
        let mut end = 0;
        for r in &mut sys {
            end = end.max(r.1);
            r.1 = end;
        }
        let keep = |d: u64| {
            let pc = d & PC_MASK;
            let i = sys.partition_point(|r| r.0 <= pc);
            !(WINDOW_LO..STUB_BASE).contains(&pc) || (i > 0 && pc < sys[i - 1].1)
        };
        for ((exe, ext), files) in &fold {
            let arch = p.jc.join(format!("{uuid}-{ARCHIVE}.{exe}.{ext}"));
            let mut newest = std::fs::metadata(&arch).and_then(|m| m.modified()).ok();
            if ext == "live" {
                // Preserve darwinkit#33 v2 `.live` format (h[48..56] = 2, per-entry `flags` at offset +8)
                // across `aot maintain` so AOT-cached blocks (flags == 0) never leak into live-only sets.
                let mut any_v2 = false;
                let mut merged: BTreeMap<u64, u32> = BTreeMap::new();
                if let Some((is_v2, entries)) = crate::hot::read_descs_with_flags(&arch) {
                    any_v2 |= is_v2;
                    for (d, fl) in entries {
                        if keep(d) {
                            *merged.entry(d).or_insert(0) |= fl;
                        }
                    }
                }
                for f in files {
                    let Some((is_v2, entries)) = crate::hot::read_descs_with_flags(f) else { continue };
                    any_v2 |= is_v2;
                    for (d, fl) in entries {
                        if keep(d) {
                            *merged.entry(d).or_insert(0) |= fl;
                        }
                    }
                    let t = std::fs::metadata(f).and_then(|m| m.modified()).ok();
                    newest = newest.max(t);
                }
                if any_v2 {
                    let entries: Vec<(u64, u32)> = merged.into_iter().collect();
                    write_archive_v2(&arch, &uuid, &entries, newest)?;
                } else {
                    let descs: Vec<u64> = merged.into_keys().collect();
                    write_archive(&arch, &uuid, &descs, newest)?;
                }
            } else {
                let mut descs: Vec<u64> = crate::hot::read_descs(&arch).unwrap_or_default();
                for f in files {
                    let Some(v) = crate::hot::read_descs(f) else { continue };
                    descs.extend(v);
                    let t = std::fs::metadata(f).and_then(|m| m.modified()).ok();
                    newest = newest.max(t);
                }
                descs.retain(|&d| keep(d));
                descs.sort_unstable();
                descs.dedup();
                write_archive(&arch, &uuid, &descs, newest)?;
            }
            for f in files {
                rm(f, &mut c);
                c.folded += 1;
            }
        }
    }
    for (path, k, m) in stubs {
        if !keys_left.contains(&k) && older(&m, GRACE) {
            rm(&path, &mut c);
        }
    }
    let freed_before_stale = c.freed;
    if thorough {
        stale_dirs(p, &mut c);
    }
    let stale_freed = c.freed.saturating_sub(freed_before_stale);
    c.kept = dir_size(&p.jc);
    // what the directory shrank by (the per-file sums count shared extents and the new archives twice),
    // plus any sibling stale cache directories deleted outside `p.jc`
    c.freed = size0.saturating_sub(c.kept).saturating_add(stale_freed);
    Ok(c)
}

/// A descriptor-only training file in the layout hot::read_descs reads (A64JC06 header: uuid at 8, count at 40;
/// 24-byte entries from 160, the descriptor first). Build 0: libarm64jit never takes it for one of its caches.
fn write_archive(path: &Path, uuid: &str, descs: &[u64], mtime: Option<SystemTime>) -> Result<()> {
    let entries: Vec<(u64, u32)> = descs.iter().map(|&d| (d, 0)).collect();
    write_archive_raw(path, uuid, 0, &entries, mtime)
}

/// A v2 `.live` descriptor archive preserving per-entry `flags` (`h[48..56] = 2`, `rec[8..12] = flags`, darwinkit#33).
fn write_archive_v2(path: &Path, uuid: &str, entries: &[(u64, u32)], mtime: Option<SystemTime>) -> Result<()> {
    write_archive_raw(path, uuid, 2, entries, mtime)
}

fn write_archive_raw(path: &Path, uuid: &str, version: u64, entries: &[(u64, u32)], mtime: Option<SystemTime>) -> Result<()> {
    let mut b = vec![0u8; 160 + entries.len() * 24];
    b[..8].copy_from_slice(b"A64JC06\0");
    for i in 0..16 {
        b[8 + i] = u8::from_str_radix(&uuid[2 * i..2 * i + 2], 16).unwrap_or(0);
    }
    b[40..48].copy_from_slice(&(entries.len() as u64).to_le_bytes());
    b[48..56].copy_from_slice(&version.to_le_bytes());
    for (i, &(d, flags)) in entries.iter().enumerate() {
        b[160 + i * 24..168 + i * 24].copy_from_slice(&d.to_le_bytes());
        b[168 + i * 24..172 + i * 24].copy_from_slice(&flags.to_le_bytes());
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, &b)?;
    // as old as what it holds: "each program's newest .live" (export-training) stays the current session's
    if let Some(t) = mtime {
        let _ = std::fs::File::options().write(true).open(&tmp).and_then(|f| f.set_modified(t));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Cache dirs (`jc-<build>`, `jitcache` = 24A434) next to this one whose runtime is gone from runtimes/, that no
/// phone's sim.env names, and that nothing touched for 30 days.
fn stale_dirs(p: &Paths, c: &mut Collected) {
    let Some(parent) = p.jc.parent() else { return };
    let root = aot::repo_root();
    let runtimes: Vec<String> = std::fs::read_dir(root.join("runtimes")).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let envs: String = std::fs::read_dir(root.join("var")).into_iter().flatten().flatten().filter_map(|e| std::fs::read_to_string(e.path().join("sim.env")).ok()).collect::<Vec<_>>().join("\n");
    let Ok(rd) = std::fs::read_dir(parent) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let build = if n == "jitcache" {
            "24A434".to_string()
        } else if let Some(b) = n.strip_prefix("jc-") {
            b.to_string()
        } else {
            continue;
        };
        // a runtime build ("24B8117"); experiment dirs (jc-plat-<env>) are not runtimes' caches
        if build.is_empty() || !build.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let d = e.path();
        if d == p.jc || !d.join("placement.txt").exists() && !d.join("aot").is_dir() {
            continue;
        }
        if runtimes.iter().any(|r| r.split('-').any(|f| f == build)) || envs.contains(&d.to_string_lossy().into_owned()) {
            continue;
        }
        let newest = [d.clone(), d.join("aot")].iter().filter_map(|x| std::fs::read_dir(x).ok()).flatten().flatten().filter_map(|e| e.metadata().ok()?.modified().ok()).max();
        if newest.and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > STALE_DIR_AGE) {
            // Never delete a sibling cache dir while another process holds its lock.
            let sibling_lock = aot::jc_lock_path(&Paths::new(&d));
            let Ok(Some(_guard)) = Lock::try_acquire(&sibling_lock) else { continue };
            let before = c.freed;
            rm(&d, c);
            if c.freed > before {
                c.dirs.push(n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_into_uuid_key_rest() {
        let u = "c54ad6fa9ff23edb9c8a53a82682d342";
        assert_eq!(split_name(&format!("{u}-d4940e8e00060040.sdkcov.live")), Some((u, "d4940e8e00060040", "sdkcov.live")));
        assert_eq!(split_name(&format!("{u}-archive.com.apple.WebKit.WebContent.bin")), Some((u, "archive", "com.apple.WebKit.WebContent.bin")));
        assert_eq!(split_name("placement.txt"), None);
        assert_eq!(split_name("mrc.113"), None);
    }

    #[test]
    fn archives_read_back_as_training() {
        let d = std::env::temp_dir().join(format!("x86sim-appcache-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("c54ad6fa9ff23edb9c8a53a82682d342-archive.sdkcov.live");
        write_archive(&f, "c54ad6fa9ff23edb9c8a53a82682d342", &[1, 5, 9], None).unwrap();
        assert_eq!(crate::hot::read_descs(&f), Some(vec![1, 5, 9]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v2_live_archive_preserves_live_flag_filtering() {
        let d = std::env::temp_dir().join(format!("x86sim-appcache-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("c54ad6fa9ff23edb9c8a53a82682d342-archive.Qualification.live");
        // Mix of AOT-cached entries (flags=0) and live-translated entries (flags=1).
        write_archive_v2(&f, "c54ad6fa9ff23edb9c8a53a82682d342", &[(10, 0), (20, 1), (30, 0), (40, 1)], None).unwrap();
        // Full descriptor read sees all executed entries.
        assert_eq!(crate::hot::read_descs(&f), Some(vec![10, 20, 30, 40]));
        // Live-only read (darwinkit#33) keeps strictly flags & 1 != 0.
        assert_eq!(crate::hot::read_live_descs(&f), Some(vec![20, 40]));
        // Flag-preserving reader sees v2 header and exact per-entry flags.
        assert_eq!(crate::hot::read_descs_with_flags(&f), Some((true, vec![(10, 0), (20, 1), (30, 0), (40, 1)])));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn app_install_only_filters_matches_macho_uuid_keys() {
        let mut b = vec![0u8; 4096];
        let w32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        // Minimal arm64 MH_EXECUTE with LC_SEGMENT_64 (__TEXT + __text) and LC_UUID.
        w32(&mut b, 0, 0xfeedfacf); // MH_MAGIC_64
        w32(&mut b, 4, 0x0100_000c); // CPU_TYPE_ARM64
        w32(&mut b, 12, crate::macho::MH_EXECUTE);
        w32(&mut b, 16, 2); // ncmds = 2
        w32(&mut b, 20, 72 + 80 + 24); // sizeofcmds
        let c = 32;
        w32(&mut b, c, 0x19); // LC_SEGMENT_64
        w32(&mut b, c + 4, 72 + 80);
        b[c + 8..c + 14].copy_from_slice(b"__TEXT");
        w64(&mut b, c + 24, 0); // vmaddr
        w64(&mut b, c + 32, 0x1000); // vmsize
        w64(&mut b, c + 48, 0x1000); // filesize
        w32(&mut b, c + 64, 1); // nsects
        let s = c + 72;
        b[s..s + 6].copy_from_slice(b"__text");
        b[s + 16..s + 22].copy_from_slice(b"__TEXT");
        w64(&mut b, s + 32, 0x800); // addr
        w64(&mut b, s + 40, 0x100); // size
        w32(&mut b, s + 48, 0x800); // offset
        w32(&mut b, s + 64, 0x8000_0400); // S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS
        let uuid: [u8; 16] = [0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x03, 0x04, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let uoff = 32 + 72 + 80;
        w32(&mut b, uoff, 0x1b); // LC_UUID
        w32(&mut b, uoff + 4, 24);
        b[uoff + 8..uoff + 24].copy_from_slice(&uuid);

        let d = std::env::temp_dir().join(format!("x86sim-appcache-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let app_dir = d.join("data/Containers/Bundle/Application/DEV-CONTAINER-UUID/Qualification.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(app_dir.join("Qualification"), &b).unwrap();

        let only = app_install_only_filters(std::slice::from_ref(&app_dir));
        let expected_key = "app/aabbccdd010203041020304050607080/Qualification.app/Qualification";
        assert!(only.iter().any(|n| expected_key.contains(n.as_str())), "only={only:?} did not match {expected_key}");
        assert!(only.iter().any(|n| n == expected_key), "expected exact key in only={only:?}");
        assert!(only.iter().any(|n| n == "DEV-CONTAINER-UUID"), "expected legacy container fallback in only={only:?}");
        // Must not accidentally match unrelated system or other-app chunks.
        let other_chunk = "System/Library/Frameworks/UIKit.framework/UIKit";
        assert!(!only.iter().any(|n| other_chunk.contains(n.as_str())));

        let _ = std::fs::remove_dir_all(&d);
    }
}
