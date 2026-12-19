//! Boot prefetch: the boot's hot file pages (the AOT image, the dyld cache) are often evicted between boots and then
//! come back as thousands of small faults. `record` saves which ranges a boot had mapped in (pagemap); the next boot
//! reads them back sequentially (`read`, in first-touch order; the boot's early read leaves out ranges already in the
//! page cache, `warm_early`) or asks the kernel for them (`apply`). A FILE ending in "/" stands for every mapped file
//! under it; files whose size changed since the record are skipped.
use super::realpath;
use crate::instance::Instance;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

/// used runs closer than this are read as one
const GAP: u64 = 64 << 10;

/// One file of the hot file (JSON list)
#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub ranges: Vec<[u64; 2]>,
    /// record-seq: (start, end, seconds into the boot)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timed: Vec<(u64, u64, f64)>,
}

fn page() -> u64 {
    // SAFETY: no preconditions
    (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as u64
}

/// The processes to sample (#392): every one for a standalone record; for a boot (`boot`), its phone's alone
/// (other phones' mappings would prefetch their apps at this phone's next boot).
fn sources(boot: Option<&Instance>) -> Vec<u32> {
    let Some(inst) = boot else {
        return crate::boot::proc::Proc::all().map(|p| p.0).collect();
    };
    let scope_pids = crate::boot::container::darlingserver(&inst.prefix)
        .and_then(|ds| crate::boot::proc::Proc(ds).cgroup())
        .and_then(|cg| {
            let s = std::fs::read_to_string(format!("/sys/fs/cgroup{cg}/cgroup.procs")).ok()?;
            Some(s.lines().filter_map(|l| l.trim().parse::<u32>().ok()).collect::<Vec<_>>())
        });
    match (scope_pids, crate::devlife::launchd_pid(&inst.dir)) {
        (Some(pids), Some(l)) if pids.contains(&l) => pids,
        _ => crate::appstate::phone_pids(inst, &crate::appstate::scan()),
    }
}

/// Each file (in the order first wanted) with one byte per page: 1 = present in a sampled process's mapping of it
pub fn used_pages(paths: &[String]) -> Vec<(String, Vec<u8>)> {
    used_pages_for(paths, None)
}

fn used_pages_for(paths: &[String], boot: Option<&Instance>) -> Vec<(String, Vec<u8>)> {
    let pg = page();
    let mut used: Vec<(String, Vec<u8>)> = vec![];
    // mapped path -> index in `used`
    let mut at: HashMap<String, usize> = HashMap::new();
    for p in paths.iter().filter(|p| !p.ends_with('/')) {
        let i = used.iter().position(|u| &u.0 == p).unwrap_or_else(|| {
            used.push((p.clone(), vec![]));
            used.len() - 1
        });
        at.insert(realpath(p), i);
    }
    let dirs: Vec<String> = paths.iter().filter(|p| p.ends_with('/')).map(|p| realpath(p) + "/").collect();
    let mut buf = Vec::new();
    for pid in sources(boot) {
        let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else { continue };
        let mut pm: Option<Option<File>> = None;
        for l in maps.lines() {
            // address perms offset dev inode path
            let mut f = l.splitn(6, ' ');
            let (Some(range), Some(off), Some(path)) = (f.next(), f.nth(1), f.nth(2)) else { continue };
            let path = path.trim_start();
            // a file replaced while mapped: its pages are not the file's on disk
            if path.is_empty() || path.ends_with(" (deleted)") {
                continue;
            }
            let i = match at.get(path) {
                Some(&i) => i,
                None if dirs.iter().any(|d| path.starts_with(d.as_str())) => {
                    used.push((path.into(), vec![]));
                    *at.entry(path.into()).or_insert(used.len() - 1)
                }
                None => continue,
            };
            let hex = |s: &str| u64::from_str_radix(s, 16).ok();
            let (Some((lo, hi)), Some(off)) = (range.split_once('-').and_then(|(a, b)| Some((hex(a)?, hex(b)?))), hex(off)) else { continue };
            let Some(pmf) = pm.get_or_insert_with(|| File::open(format!("/proc/{pid}/pagemap")).ok()) else { break };
            let len = ((hi - lo) / pg * 8) as usize;
            if buf.len() < len {
                buf.resize(len, 0);
            }
            let slice = &mut buf[..len];
            if pmf.read_exact_at(slice, lo / pg * 8).is_err() {
                continue;
            }
            let (o, mask) = ((off / pg) as usize, &mut used[i].1);
            // bit 63: present
            for (j, _) in slice.as_chunks::<8>().0.iter().enumerate().filter(|(_, c)| c[7] >> 7 == 1) {
                if mask.len() <= o + j {
                    mask.resize(o + j + 1, 0);
                }
                mask[o + j] = 1;
            }
        }
    }
    used
}

/// Byte ranges of the pages set in `mask`, cut at `size`, runs closer than GAP merged
pub fn ranges_of(mask: &[u8], size: u64, pg: u64) -> Vec<[u64; 2]> {
    let mut out: Vec<[u64; 2]> = vec![];
    for (i, _) in mask.iter().enumerate().filter(|(_, m)| **m != 0) {
        let (a, b) = (i as u64 * pg, ((i as u64 + 1) * pg).min(size));
        if a >= b {
            break;
        }
        match out.last_mut() {
            Some(l) if a <= l[1] + GAP => l[1] = b,
            _ => out.push([a, b]),
        }
    }
    out
}

fn ones(m: &[u8]) -> u64 {
    m.iter().filter(|b| **b != 0).count() as u64
}

fn mb(pages: u64) -> u64 {
    (pages * page()) >> 20
}

/// The FILEs that exist (a glob that matched nothing arrives literally) and the directories
fn existing(files: &[String]) -> Vec<String> {
    files.iter().filter(|f| f.ends_with('/') || Path::new(f.as_str()).exists()).cloned().collect()
}

fn write_hot(hot: &str, out: &[Entry]) -> std::io::Result<()> {
    let tmp = format!("{hot}.new");
    std::fs::write(&tmp, serde_json::to_vec(out)?)?;
    std::fs::rename(tmp, hot)
}

pub fn record(hot: &str, files: &[String]) -> std::io::Result<()> {
    record_for(hot, files, None)
}

pub(crate) fn record_for(hot: &str, files: &[String], boot: Option<&Instance>) -> std::io::Result<()> {
    let out: Vec<Entry> = used_pages_for(&existing(files), boot)
        .into_iter()
        .filter_map(|(path, mask)| {
            let size = std::fs::metadata(&path).ok()?.len();
            let ranges = ranges_of(&mask, size, page());
            tracing::debug!("{path}: {} MB used, {} ranges", mb(ones(&mask)), ranges.len());
            Some(Entry { path, size, ranges, timed: vec![] })
        })
        .collect();
    if boot.is_some() && out.iter().all(|e| e.ranges.is_empty()) {
        return Ok(());
    }
    write_hot(hot, &out)
}

/// (step, the pages first present then) of one file
type Steps = Vec<(u64, Vec<u8>)>;

/// Reuse the current mask in place instead of allocating another one per shared cache file and sample.
fn first_touches(seen: &mut Vec<u8>, mask: &mut [u8]) -> bool {
    seen.resize(seen.len().max(mask.len()), 0);
    let mut any = false;
    for (old, m) in seen.iter_mut().zip(mask) {
        *m &= !*old;
        *old |= *m;
        any |= *m != 0;
    }
    any
}

/// As record, sampled every `step` s for `secs` s: each range with the time it was first seen
pub fn record_seq(hot: &str, secs: f64, step: f64, files: &[String]) -> std::io::Result<()> {
    record_seq_for(hot, secs, step, files, None)
}

pub(crate) fn record_seq_for(hot: &str, secs: f64, step: f64, files: &[String], boot: Option<&Instance>) -> std::io::Result<()> {
    let files = existing(files);
    let mut seen: HashMap<String, Vec<u8>> = HashMap::new();
    let mut first: Vec<(String, Steps)> = vec![];
    let t0 = Instant::now();
    loop {
        let t = t0.elapsed().as_secs_f64();
        for (p, mut new) in used_pages_for(&files, boot) {
            if !first_touches(seen.entry(p.clone()).or_default(), &mut new) {
                continue;
            }
            match first.iter_mut().find(|f| f.0 == p) {
                Some(f) => f.1.push(((t / step) as u64, new)),
                None => first.push((p, vec![((t / step) as u64, new)])),
            }
        }
        if t >= secs {
            break;
        }
        std::thread::sleep(Duration::from_secs_f64((step - (t0.elapsed().as_secs_f64() - t)).max(0.0)));
    }
    let out: Vec<Entry> = first
        .into_iter()
        .filter_map(|(path, steps)| {
            let size = std::fs::metadata(&path).ok()?.len();
            let timed: Vec<(u64, u64, f64)> = steps.iter().flat_map(|(k, m)| ranges_of(m, size, page()).into_iter().map(move |r| (r[0], r[1], *k as f64 * step))).collect();
            let mut ranges: Vec<[u64; 2]> = timed.iter().map(|r| [r.0, r.1]).collect();
            ranges.sort();
            Some(Entry { path, size, ranges, timed })
        })
        .collect();
    let total: u64 = out.iter().flat_map(|e| &e.ranges).map(|r| r[1] - r[0]).sum();
    if boot.is_some() && total == 0 {
        return Ok(());
    }
    tracing::info!("{} files, {} MB by {secs:.0} s", out.len(), total >> 20);
    write_hot(hot, &out)
}

/// The entries whose file is still there at the recorded size, opened
fn open_entries(hot: &str) -> Option<Vec<(File, Entry)>> {
    let entries: Vec<Entry> = serde_json::from_slice(&std::fs::read(hot).ok()?).ok()?;
    Some(entries.into_iter().filter_map(|e| Some((File::open(&e.path).ok().filter(|f| f.metadata().is_ok_and(|m| m.len() == e.size))?, e))).collect())
}

/// `read`: the ranges read in first-touch order; the bytes read (None: no readable hot file)
pub fn read_ordered(hot: &str) -> Option<u64> {
    read_ranges(hot, |_, _| None)
}

/// The boot's early read (#407): as `read_ordered`, skipping ranges whose pages are already resident
/// in the page cache via `mincore()`.
pub(crate) fn warm_early(hot: &str) -> Option<u64> {
    read_ranges(hot, resident_pages)
}

fn resident_pages(f: &File, size: u64) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let pg = page();
    if size < 1 << 20 || size.div_ceil(pg) > 1 << 22 {
        return None;
    }
    let m = f.metadata().ok()?;
    // Linux (5.2+) answers mincore for a file the caller may not write with every page resident: only our own files.
    // SAFETY: geteuid has no preconditions.
    if !m.is_file() || m.len() != size || m.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    let mut pages = vec![0u8; size.div_ceil(pg) as usize];
    // SAFETY: never access the file through this PROT_NONE mapping; mincore writes 1 byte per page.
    unsafe {
        let addr = libc::mmap(std::ptr::null_mut(), size as usize, libc::PROT_NONE, libc::MAP_PRIVATE, f.as_raw_fd(), 0);
        if addr == libc::MAP_FAILED {
            return None;
        }
        let ok = libc::mincore(addr, size as usize, pages.as_mut_ptr()) == 0;
        libc::munmap(addr, size as usize);
        ok.then_some(pages)
    }
}

fn read_ranges(hot: &str, resident: impl Fn(&File, u64) -> Option<Vec<u8>>) -> Option<u64> {
    let files = open_entries(hot)?;
    let pg = page();
    let mut work: Vec<(f64, usize, u64, u64)> = vec![];
    for (i, (f, e)) in files.iter().enumerate() {
        let pages = resident(f, e.size);
        let mut add = |a: u64, b: u64, t: f64| {
            let span = (a / pg) as usize..b.div_ceil(pg) as usize;
            if !pages.as_ref().and_then(|p| p.get(span)).is_some_and(|v| v.iter().all(|x| x & 1 != 0)) {
                work.push((t, i, a, b));
            }
        };
        if e.timed.is_empty() {
            for &[a, b] in &e.ranges {
                add(a, b, 0.0);
            }
        } else {
            for &(a, b, t) in &e.timed {
                add(a, b, t);
            }
        }
    }
    if work.is_empty() {
        return Some(0);
    }
    work.sort_by(|x, y| x.0.total_cmp(&y.0).then((x.1, x.2).cmp(&(y.1, y.2))));
    let (mut total, mut buf) = (0u64, vec![0u8; 1 << 20]);
    for (_, i, mut a, b) in work {
        while a < b {
            let n = ((b - a) as usize).min(buf.len());
            match files[i].0.read_at(&mut buf[..n], a) {
                Ok(0) | Err(_) => break,
                Ok(n) => (a, total) = (a + n as u64, total + n as u64),
            }
        }
    }
    Some(total)
}

/// `apply`: WILLNEED on the saved ranges; the bytes asked for (None: no readable hot file)
pub fn apply(hot: &str) -> Option<u64> {
    let mut total = 0;
    for (f, e) in open_entries(hot)? {
        for r in &e.ranges {
            // SAFETY: an open fd; only a hint
            unsafe { libc::posix_fadvise(f.as_raw_fd(), r[0] as i64, (r[1] - r[0]) as i64, libc::POSIX_FADV_WILLNEED) };
            total += r[1] - r[0];
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_touches_handle_unmaps_remaps_and_new_pages() {
        let mut seen = vec![];
        for (mut mask, want) in [
            (vec![1, 0, 1], vec![1, 0, 1]),
            (vec![1], vec![0]),
            (vec![], vec![]),
            (vec![0, 1, 1, 1], vec![0, 1, 0, 1]),
        ] {
            assert_eq!(first_touches(&mut seen, &mut mask), want.contains(&1));
            assert_eq!(mask, want);
        }
        assert_eq!(seen, [1, 1, 1, 1]);
    }

    #[test]
    fn ranges_merge_close_runs() {
        let pg = 4096;
        let mut m = vec![0u8; 64];
        m[..2].fill(1);
        m[5] = 1; // within GAP of the first run: merged
        m[40] = 1; // over 64 KB away: its own range
        assert_eq!(ranges_of(&m, 1 << 30, pg), vec![[0, 6 * pg], [40 * pg, 41 * pg]]);
        // cut at the file's size; a run past it is dropped
        assert_eq!(ranges_of(&m, 41 * pg - 100, pg), vec![[0, 6 * pg], [40 * pg, 41 * pg - 100]]);
        assert_eq!(ranges_of(&m, 2 * pg, pg), vec![[0, 2 * pg]]);
    }

    #[test]
    fn boot_prefetch_skips_only_fully_resident_ranges() {
        let dir = std::env::temp_dir().join(format!("x86sim-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("image");
        let hot = dir.join("hot");
        let hot = hot.to_str().unwrap();
        let pg = page();
        let size = 2 * pg + 1;
        std::fs::write(&path, vec![0; size as usize]).unwrap();
        let mut e = Entry {
            path: path.display().to_string(),
            size,
            ranges: vec![[0, pg], [pg, size]],
            timed: vec![(pg, size, 0.0), (0, pg, 1.0)],
        };
        for _ in 0..2 {
            write_hot(hot, std::slice::from_ref(&e)).unwrap();
            assert_eq!(read_ordered(hot), Some(size));
            assert_eq!(read_ranges(hot, |_, _| Some(vec![1, 1, 1])), Some(0));
            assert_eq!(read_ranges(hot, |_, _| Some(vec![3, 1, 2])), Some(pg + 1));
            assert_eq!(read_ranges(hot, |_, _| Some(vec![1])), Some(pg + 1));
            assert_eq!(read_ranges(hot, |_, _| None), Some(size));
            e.timed.clear();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resident_pages_only_for_own_files_at_their_size() {
        let dir = std::env::temp_dir().join(format!("x86sim-resident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let (big, small) = (dir.join("big"), dir.join("small"));
        let size = (1 << 20) + 1;
        std::fs::write(&big, vec![7u8; size as usize]).unwrap();
        std::fs::write(&small, [7u8; 4096]).unwrap();
        let f = File::open(&big).unwrap();
        let pages = resident_pages(&f, size).unwrap();
        assert_eq!(pages.len() as u64, size.div_ceil(page()));
        assert_eq!(resident_pages(&f, size - 1), None);
        assert_eq!(resident_pages(&File::open(&small).unwrap(), 4096), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
