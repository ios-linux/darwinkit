//! The training hot set: block descriptors recorded by training boots (`<uuid>-<build>.<exe>.bin` files, any build),
//! with the number of profiles each block appears in (hotter = more processes ran it). Cached in `<aot>/hot.bin`,
//! rebuilt when the set of training files changes. Speed 31: also `<uuid>-<build>.<exe>.live` (descriptors only: what a
//! process on the image translated itself, libarm64jit X86SIM_A64_AOT_LIVE=1).
use anyhow::Result;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct Hot {
    /// (descriptor, rank) sorted by descriptor; rank: see `rank` (higher = more worth a place in the shared image)
    pub blocks: Vec<(u64, u32)>,
    pub files: usize,
    /// blocks.len() at load (plan() frees `blocks` / `live` once the chunks hold their parts)
    pub total: usize,
    /// Speed 31: descriptors from `.live` files (sorted): blocks processes on the image had to translate themselves.
    pub live: Vec<u64>,
    /// Speed 33: distinct sampled PCs (.cnt files) that weighed into the counts
    pub sampled: usize,
}

/// RAM 2 (JIT): a block's rank packs, from high to low bits: the number of distinct executables that ran it (bits
/// 24-31: a .bin and a .live of the same program count once, so repeated boots no longer inflate it), a flag for
/// blocks some process on the image translated itself (bit 23, .live) and sampled execution hits (bits 0-22,
/// X86SIM_A64_COUNT). Sharing decides first: a block in the image is one clean page-cache copy for every process
/// that runs it, a block left out is translated (time) and kept (private code + JIT metadata) by each of them.
/// Before, the flag was worth more than any sharing (LIVE_RANK = 1 << 20 added per block) and a full build that did
/// not fit left out whole libraries by summed rank per byte: the 2026-11-03 image had Foundation, libobjc,
/// libdispatch, CFNetwork and libsqlite3 out (every daemon translated them live) and UIKitCore, WebCore, VectorKit in.
pub const LIVE_RANK: u32 = 1 << 23;
const SAMPLE_MAX: u32 = LIVE_RANK - 1;
pub const fn rank(exes: u32, live: bool, samples: u32) -> u32 {
    (if exes > 255 { 255 } else { exes }) << 24 | if live { LIVE_RANK } else { 0 } | if samples > SAMPLE_MAX { SAMPLE_MAX } else { samples }
}
pub const fn is_live(r: u32) -> bool {
    r & LIVE_RANK != 0
}
pub const fn exes(r: u32) -> u32 {
    r >> 24
}

const PC_MASK: u64 = (1 << 56) - 1;

/// The files `<uuid>*<ext>` of `dirs`, in directory order
fn files<'a>(dirs: &'a [PathBuf], uuid: &'a str, ext: &'a str) -> impl Iterator<Item = std::fs::DirEntry> + 'a {
    dirs.iter().filter_map(|d| std::fs::read_dir(d).ok()).flatten().flatten().filter(move |e| {
        let n = e.file_name();
        let n = n.to_string_lossy();
        n.starts_with(uuid) && n.ends_with(ext)
    })
}

fn training_files(dirs: &[PathBuf], uuid: &str, until: Option<u64>) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut v: Vec<PathBuf> = files(dirs, uuid, ".bin").filter(|e| !until.is_some_and(|u| e.metadata().is_ok_and(|m| m.mtime() as u64 > u))).map(|e| e.path()).collect();
    v.sort();
    v
}

pub fn read_descs(p: &Path) -> Option<Vec<u64>> {
    read_descs_filtered(p, false)
}

/// Reads descriptors from a `.live` file using v2 filtering (`flags & 1 != 0`, darwinkit#33).
pub fn read_live_descs(p: &Path) -> Option<Vec<u64>> {
    read_descs_filtered(p, true)
}

/// Reads `(is_v2_live, Vec<(desc, flags)>)` from a `.bin`, `.aotc`, or `.live` file so `appcache`
/// can fold v2 `.live` files into archives without losing per-entry `flags` (darwinkit#33).
pub fn read_descs_with_flags(p: &Path) -> Option<(bool, Vec<(u64, u32)>)> {
    let mut f = std::fs::File::open(p).ok()?;
    let file_len = f.metadata().ok()?.len();
    let mut h = [0u8; 168];
    f.read_exact(&mut h[..160]).ok()?;
    let n = u64::from_le_bytes(h[40..48].try_into().unwrap()) as usize;
    if n > 1 << 26 {
        return None;
    }
    let start = match &h[..8] {
        b"A64JC06\0" => {
            if file_len == 160 + (n as u64) * 24 {
                160
            } else {
                168
            }
        }
        b"A64JC05\0" => 152,
        b"A64CK01\0" => 176,
        _ => return None,
    };
    let is_v2 = &h[..8] == b"A64JC06\0"
        && start == 160
        && u64::from_le_bytes(h[48..56].try_into().unwrap()) == 2;
    f.seek(SeekFrom::Start(start)).ok()?;
    const CHUNK_ENTRIES: usize = 10_922;
    let mut raw = vec![0u8; CHUNK_ENTRIES.min(n) * 24];
    let mut out = Vec::with_capacity(n);
    let mut rem = n;
    while rem > 0 {
        let take = rem.min(CHUNK_ENTRIES);
        let buf = &mut raw[..take * 24];
        f.read_exact(buf).ok()?;
        for rec in buf.chunks_exact(24) {
            let desc = u64::from_le_bytes(rec[0..8].try_into().unwrap());
            let flags = if is_v2 { u32::from_le_bytes(rec[8..12].try_into().unwrap()) } else { 1 };
            out.push((desc, flags));
        }
        rem -= take;
    }
    Some((is_v2, out))
}

/// Reads descriptors from a `.bin`, `.aotc`, or `.live` file; when `live_only` is true, v2 `.live`
/// files (`A64JC06`, `h[48] == 2`) keep only entries translated live (`flags & 1 != 0`), ignoring
/// already-cached AOT image hits (`flags == 0`, darwinkit#33).
fn read_descs_filtered(p: &Path, live_only: bool) -> Option<Vec<u64>> {
    let mut f = std::fs::File::open(p).ok()?;
    let file_len = f.metadata().ok()?.len();
    let mut h = [0u8; 168];
    f.read_exact(&mut h[..160]).ok()?;
    let n = u64::from_le_bytes(h[40..48].try_into().unwrap()) as usize;
    if n > 1 << 26 {
        return None;
    }
    let start = match &h[..8] {
        b"A64JC06\0" => {
            // Descriptor-only `.live` / `archive.*.bin` files written by jitcache.cpp use a 160-byte header
            // (`file_len == 160 + n * 24`), whereas full PersistHeader `.aot`/`.bin` images use 168 bytes (NB=10).
            if file_len == 160 + (n as u64) * 24 {
                160
            } else {
                168
            }
        }
        b"A64JC05\0" => 152,
        b"A64CK01\0" => 176, // chunk: 168-byte PersistHeader (NB=10) + u64 code_off
        _ => return None,
    };
    let v2_live = live_only
        && &h[..8] == b"A64JC06\0"
        && start == 160
        && u64::from_le_bytes(h[48..56].try_into().unwrap()) == 2;
    f.seek(SeekFrom::Start(start)).ok()?;
    // Stream in 256 KiB chunks (10,922 entries) instead of allocating a temporary `n * 24` buffer
    // (which peaked at ~1.6 GB on large training files).
    const CHUNK_ENTRIES: usize = 10_922;
    let mut raw = vec![0u8; CHUNK_ENTRIES.min(n) * 24];
    let mut out = Vec::with_capacity(if v2_live { n / 2 } else { n });
    let mut rem = n;
    while rem > 0 {
        let take = rem.min(CHUNK_ENTRIES);
        let buf = &mut raw[..take * 24];
        f.read_exact(buf).ok()?;
        for rec in buf.chunks_exact(24) {
            if v2_live {
                let flags = u32::from_le_bytes(rec[8..12].try_into().unwrap());
                if flags & 1 == 0 {
                    continue;
                }
            }
            out.push(u64::from_le_bytes(rec[0..8].try_into().unwrap()));
        }
        rem -= take;
    }
    Some(out)
}

fn signature(files: &[PathBuf]) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut h = crate::key::Fnv64::new();
    for f in files {
        h.str(&f.to_string_lossy());
        if let Ok(m) = std::fs::metadata(f) {
            h.u64(m.len());
            h.u64(m.mtime() as u64);
        }
    }
    h.finish()
}

fn live_descs(dirs: &[PathBuf], uuid: &str) -> Vec<u64> {
    let mut v = Vec::new();
    let mut kept = 0usize;
    for e in files(dirs, uuid, ".live") {
        v.extend(read_descs_filtered(&e.path(), true).unwrap_or_default());
        // RAM 14: every placement key leaves its own .live per program (716 files, 1.1 GB on an iPhone
        // runtime): fold duplicates as they come instead of holding every file's descriptors at once
        if v.len() > (1 << 22) && v.len() > 2 * kept {
            v.sort_unstable();
            v.dedup();
            kept = v.len();
        }
    }
    v.sort_unstable();
    v.dedup();
    v.shrink_to_fit();
    v
}

/// Speed 33: sampled execution counts (libarm64jit X86SIM_A64_COUNT=1: `<uuid>-<build>.<exe>.cnt`, "A64CNT1\0",
/// u64 n, n x {u64 pc, u32 hits, u32 0}), summed by guest PC over every file.
fn sample_counts(dirs: &[PathBuf], uuid: &str) -> HashMap<u64, u64> {
    let mut m: HashMap<u64, u64> = HashMap::new();
    for e in files(dirs, uuid, ".cnt") {
        let Ok(b) = std::fs::read(e.path()) else { continue };
        if b.len() < 16 || &b[..8] != b"A64CNT1\0" {
            continue;
        }
        for r in b[16..].as_chunks::<16>().0 {
            let pc = u64::from_le_bytes(r[..8].try_into().unwrap());
            *m.entry(pc).or_default() += u32::from_le_bytes(r[8..12].try_into().unwrap()) as u64;
        }
    }
    m
}

/// Weight of one sampled hit (in rank's sample bits).
pub const SAMPLE_W: u32 = 1 << 10;

/// `<uuid>-<build>.<exe>.<ext>` -> exe (the key part has no dot)
fn exe_of(name: &str) -> Option<&str> {
    let i = name.find('.')?;
    let j = name.rfind('.')?;
    (j > i).then(|| &name[i + 1..j])
}

/// RAM 14: a program that runs at idle on every boot (aot/resident.txt, written by the boot's upkeep) counts as this many
/// programs. Its private live translations cost RAM all the time (code + block metadata in every boot: SpringBoard ~40 MB),
/// where a block a few test apps ran costs only while they run; with one vote each, an iPad's SpringBoard-only code lost
/// the slab to blocks three sdkcov apps shared.
pub const RESIDENT_WEIGHT: u32 = 4;

/// The programs listed in `<aot>/resident.txt` (one executable name per line).
pub fn resident(aot: &Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(aot.join("resident.txt")).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// Descriptor -> number of executables that ran it, over .bin / .live files (each executable counted once; a resident
/// one RESIDENT_WEIGHT times).
fn merge_counts(files: &[PathBuf], resident: &std::collections::HashSet<String>) -> HashMap<u64, u32> {
    // one program's profiles at a time (its files read, its blocks deduplicated and counted, then dropped): holding
    // every program's descriptors at once before counting took ~1 GB more at the boot-time `status` check
    let mut per_exe: HashMap<String, Vec<&PathBuf>> = HashMap::new();
    for f in files {
        let n = f.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        per_exe.entry(exe_of(&n).unwrap_or("?").to_string()).or_default().push(f);
    }
    let mut m: HashMap<u64, u32> = HashMap::new();
    for (exe, fs) in per_exe {
        let w = if resident.contains(&exe) { RESIDENT_WEIGHT } else { 1 };
        let mut v: Vec<u64> = vec![];
        for f in fs {
            if let Some(d) = read_descs(f) {
                v.extend(d);
            }
        }
        v.sort_unstable();
        v.dedup();
        for d in v {
            *m.entry(d).or_default() += w;
        }
    }
    m
}

// Shipped training (cli/libexec/arm64/training-<build>.x86t): the blocks programs ran on the machines that made the
// release, so a new install's first image already holds what apps run instead of learning it one launch at a time
// (Settings, with its own profile held out of this machine's 68: 72% of what it ran was in the image; with the
// shipped profiles, 97%). "X86TRN01", the dyld cache UUID (32 hex chars), u64 count, then per block: varint descriptor
// delta, varint number of programs that ran it. Addresses only: no code or content.
const TRN_MAGIC: &[u8; 8] = b"X86TRN01";

fn varint(out: &mut Vec<u8>, mut x: u64) {
    loop {
        let b = (x & 0x7f) as u8;
        x >>= 7;
        if x == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// Writes the shipped training file from the profiles (.bin, .live) in `dirs`; returns the number of blocks.
/// Only .live files: each is what one program ran in its last sessions. Old .bin files include whole-slab dumps (every
/// image block a process had registered), which made the set 6.7M blocks: past the budget, whole libraries went lazy
/// (Settings 94% covered against 97% from .live alone).
/// `merge`: earlier training files folded in (a block keeps the higher of the two program counts), so blocks
/// programs ran on other machines or in older sessions stay in.
pub fn write_shipped(dirs: &[PathBuf], uuid: &str, out: &Path, merge: &[PathBuf]) -> Result<usize> {
    // each program's newest .live in each dir: a cache dir keeps one per translator build it ran under, and the old
    // ones describe sessions long gone (all 22 builds of the dev cache: 6.3M blocks, against 3.6M for the current
    // ones). Several dirs (machines, installs) each add their newest: merge_counts unions a program's blocks, counted once.
    let mtime = |f: &PathBuf| std::fs::metadata(f).and_then(|m| m.modified()).ok();
    let mut files: Vec<PathBuf> = vec![];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else { continue };
        // Platforms 1: a dir with no .live at all (a runtime that has no AOT image yet, so no process ran on one: tvOS /
        // watchOS's first training) gives each program's newest training .bin instead (a dir that has .live files
        // keeps leaving its .bins out: they describe sessions under older translator builds)
        let (mut newest, mut newest_bin): (HashMap<String, PathBuf>, HashMap<String, PathBuf>) = Default::default();
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let m = if n.ends_with(".live") {
                &mut newest
            } else if n.ends_with(".bin") {
                &mut newest_bin
            } else {
                continue;
            };
            if n.starts_with(uuid) {
                let (f, exe) = (e.path(), exe_of(&n).unwrap_or("?").to_string());
                if m.get(&exe).is_none_or(|g| mtime(&f) > mtime(g)) {
                    m.insert(exe, f);
                }
            }
        }
        if newest.is_empty() {
            newest = newest_bin;
        }
        files.extend(newest.into_values());
    }
    let mut m = merge_counts(&files, &Default::default());
    for f in merge {
        let old = read_shipped(f, uuid);
        anyhow::ensure!(!old.is_empty(), "{}: no training for dyld cache {uuid}", f.display());
        for (d, c) in old {
            let e = m.entry(d).or_default();
            *e = (*e).max(c);
        }
    }
    let mut v: Vec<(u64, u32)> = m.into_iter().collect();
    v.sort_unstable();
    let mut b = Vec::with_capacity(48 + v.len() * 3);
    b.extend_from_slice(TRN_MAGIC);
    b.extend_from_slice(uuid.as_bytes());
    b.extend_from_slice(&(v.len() as u64).to_le_bytes());
    let mut prev = 0u64;
    for &(d, c) in &v {
        varint(&mut b, d - prev);
        varint(&mut b, c as u64);
        prev = d;
    }
    std::fs::write(out, b)?;
    Ok(v.len())
}

/// The shipped training file's blocks (empty when missing or for another dyld cache).
pub fn read_shipped(p: &Path, uuid: &str) -> Vec<(u64, u32)> {
    let Ok(b) = std::fs::read(p) else { return vec![] };
    if b.len() < 48 || &b[..8] != TRN_MAGIC || &b[8..40] != uuid.as_bytes() {
        return vec![];
    }
    let n = u64::from_le_bytes(b[40..48].try_into().unwrap()) as usize;
    let cap = n.min(b.len().saturating_sub(48) / 2);
    let mut v = Vec::with_capacity(cap);
    let (mut i, mut prev) = (48usize, 0u64);
    let rd = |i: &mut usize| -> Option<u64> {
        let mut x = 0u64;
        for sh in (0..64).step_by(7) {
            let c = *b.get(*i)?;
            *i += 1;
            x |= ((c & 0x7f) as u64) << sh;
            if c & 0x80 == 0 {
                return Some(x);
            }
        }
        None
    };
    while v.len() < n {
        let (Some(dd), Some(c)) = (rd(&mut i), rd(&mut i)) else { break };
        prev += dd;
        v.push((prev, c as u32));
    }
    v
}

/// `shipped`: the release's training file (see read_shipped), counted like the local profiles.
pub fn load(dirs: &[PathBuf], uuid: &str, cache_file: &Path, until: Option<u64>, shipped: Option<&Path>) -> Result<Hot> {
    let bins = training_files(dirs, uuid, until);
    let mut lives: Vec<PathBuf> = files(dirs, uuid, ".live").map(|e| e.path()).collect();
    lives.sort();
    let mut all = bins.clone();
    all.extend(lives);
    // "R2J1": the rank format (a hot.bin of the old per-file counts is never reused)
    let mut sig_files = all.clone();
    sig_files.extend(shipped.map(Path::to_path_buf));
    let res_file = cache_file.with_file_name("resident.txt");
    sig_files.push(res_file.clone());
    let res = cache_file.parent().map(resident).unwrap_or_default();
    let sig = signature(&sig_files) ^ 0x5232_4a31_0000_0001;
    // RAM 14: streamed (the whole 160 MB file and the vector built from it were both resident at once)
    let cached = (|| -> Option<Vec<(u64, u32)>> {
        let mut f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(cache_file).ok()?);
        let mut h = [0u8; 16];
        f.read_exact(&mut h).ok()?;
        if u64::from_le_bytes(h[..8].try_into().unwrap()) != sig {
            return None;
        }
        let n = u64::from_le_bytes(h[8..16].try_into().unwrap()) as usize;
        let expected_len = (n as u64).checked_mul(12).and_then(|v| v.checked_add(16))?;
        if std::fs::metadata(cache_file).ok()?.len() != expected_len {
            return None;
        }
        let mut v = Vec::with_capacity(n);
        let mut r = [0u8; 12];
        for _ in 0..n {
            f.read_exact(&mut r).ok()?;
            v.push((u64::from_le_bytes(r[..8].try_into().unwrap()), u32::from_le_bytes(r[8..].try_into().unwrap())));
        }
        Some(v)
    })();
    let live = live_descs(dirs, uuid);
    let cnt = sample_counts(dirs, uuid);
    let blocks = match cached {
        Some(b) => b,
        None => {
            // descriptors per executable (its .bin files and its .live), then one count per executable
            let mut m = merge_counts(&all, &res);
            if let Some(sp) = shipped {
                for (d, c) in read_shipped(sp, uuid) {
                    *m.entry(d).or_default() += c;
                }
            }
            let mut blocks: Vec<(u64, u32)> = m.into_iter().collect();
            blocks.sort_unstable();
            if let Some(p) = cache_file.parent() {
                std::fs::create_dir_all(p)?;
            }
            // Stream directly via BufWriter + atomic rename so large hot-block caches do not duplicate
            // the entire blocks vector in RAM.
            let tmp = cache_file.with_extension(format!("tmp.{}", std::process::id()));
            {
                use std::io::Write;
                let mut w = std::io::BufWriter::with_capacity(256 * 1024, std::fs::File::create(&tmp)?);
                w.write_all(&sig.to_le_bytes())?;
                w.write_all(&(blocks.len() as u64).to_le_bytes())?;
                for (d, c) in &blocks {
                    w.write_all(&d.to_le_bytes())?;
                    w.write_all(&c.to_le_bytes())?;
                }
                w.flush()?;
            }
            std::fs::rename(&tmp, cache_file)?;
            blocks
        }
    };
    let blocks: Vec<(u64, u32)> = blocks
        .into_iter()
        .map(|(d, n)| {
            let s = cnt.get(&(d & PC_MASK)).map(|&h| h.min((SAMPLE_MAX / SAMPLE_W) as u64) as u32 * SAMPLE_W).unwrap_or(0);
            (d, rank(n, live.binary_search(&d).is_ok(), s))
        })
        .collect();
    Ok(Hot { total: blocks.len(), blocks, files: bins.len(), sampled: cnt.len(), live })
}

impl Hot {
    /// Hot descriptors whose PC is in the ranges, hottest first (then by PC).
    pub fn in_ranges(&self, ranges: &[(u64, u64)]) -> Vec<(u64, u32)> {
        // descriptors sort by PC first only when the FPCR bits are zero (the usual case); scan with the PC mask
        let mut v = Vec::new();
        for &(lo, hi) in ranges {
            let i = self.blocks.partition_point(|&(d, _)| d < lo);
            for &(d, c) in &self.blocks[i..] {
                if d >= hi {
                    break;
                }
                v.push((d, c));
            }
        }
        // blocks with FPCR bits set (rare): match by PC
        for &(d, c) in self.blocks.iter().rev() {
            if d <= PC_MASK {
                break;
            }
            let pc = d & PC_MASK;
            if ranges.iter().any(|&(lo, hi)| pc >= lo && pc < hi) {
                v.push((d, c));
            }
        }
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_descs_live_only_filters_v2_flags() {
        let p = std::env::temp_dir().join(format!("dk-hot-live-v2-{}.live", std::process::id()));
        let mut buf = vec![0u8; 160 + 2 * 24];
        buf[..8].copy_from_slice(b"A64JC06\0");
        buf[40..48].copy_from_slice(&2u64.to_le_bytes());
        buf[48] = 2; // v2 .live
        // Entry 0: image hit (flags = 0)
        buf[160..168].copy_from_slice(&0x1000u64.to_le_bytes());
        buf[168..172].copy_from_slice(&0u32.to_le_bytes());
        // Entry 1: live-translated miss (flags = 1)
        buf[184..192].copy_from_slice(&0x2000u64.to_le_bytes());
        buf[192..196].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&p, &buf).unwrap();
        assert_eq!(read_descs(&p).unwrap(), vec![0x1000, 0x2000]);
        assert_eq!(read_descs_filtered(&p, true).unwrap(), vec![0x2000]);
        let _ = std::fs::remove_file(&p);

        // Full 168-byte PersistHeader image whose prelude_size low byte happens to be 2 must read at offset 168.
        let p_img = std::env::temp_dir().join(format!("dk-hot-full-168-{}.bin", std::process::id()));
        let mut img = vec![0u8; 168 + 24 + 64];
        img[..8].copy_from_slice(b"A64JC06\0");
        img[40..48].copy_from_slice(&1u64.to_le_bytes());
        img[48..56].copy_from_slice(&0x1002u64.to_le_bytes()); // prelude_size low byte == 2
        img[168..176].copy_from_slice(&0x3000u64.to_le_bytes());
        std::fs::write(&p_img, &img).unwrap();
        assert_eq!(read_descs(&p_img).unwrap(), vec![0x3000]);
        assert_eq!(read_descs_filtered(&p_img, true).unwrap(), vec![0x3000]);
        let _ = std::fs::remove_file(&p_img);
    }
}
