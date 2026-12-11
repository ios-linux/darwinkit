//! Mach-O edits on the built app:
//! - weaklink: LC_LOAD_DYLIB of named frameworks turned into LC_LOAD_WEAK_DYLIB in every arm64 slice, and every
//!   chained-fixups import bound to them made weak. Swift autolinking adds a strong load for every framework a
//!   package imports; one newer than the deployment target (SwiftUICore, iOS 18, pulled in by Sentry's SwiftUI import)
//!   then aborts dyld at launch on older iOS. Xcode weak-links it; the cross linker cannot be asked to (the
//!   framework's allowed-clients rule), so the binary is patched after the link. A weak load alone is not enough: a
//!   symbol still bound strongly into the missing framework aborts too. Classic bind opcodes, LC_LAZY_LOAD_DYLIB and
//!   malformed fixups are refused before anything is written.
//! - strip: Frameworks/<Name>.framework removed (a Mac build's archive strip), refused when another image still
//!   hard-loads it through @rpath, @loader_path or @executable_path.
//! - the @rpath names an image loads (the build embeds what Runner and its frameworks load).
use crate::macho::{le32, le64, Fat, LoadCommands, CPU_TYPE_ARM64, MH_MAGIC, MH_MAGIC_64};
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const LC_LOAD_DYLIB: u32 = 0xC;
const LC_ID_DYLIB: u32 = 0xD;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001F;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x8000_0023;
const LC_LAZY_LOAD_DYLIB: u32 = 0x20;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;
/// The commands that hold a dylib ordinal (the ones dyld counts as dependent dylibs)
const ORDINAL_DYLIBS: [u32; 4] = [LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB, LC_LOAD_UPWARD_DYLIB];
const HARD_LOADS: [u32; 3] = [LC_LOAD_DYLIB, LC_REEXPORT_DYLIB, LC_LOAD_UPWARD_DYLIB];

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    le32(d, o).context("truncated Mach-O")
}

fn u64_at(d: &[u8], o: usize) -> Result<u64> {
    le64(d, o).context("truncated Mach-O")
}

/// (cputype, offset) of each slice: one at 0 for a thin image, the fat (32- or 64-bit) table's otherwise; empty when
/// the file is no Mach-O
fn slices(d: &[u8]) -> Result<Vec<(u32, usize)>> {
    if let Some(fat) = Fat::parse(d) {
        let n = fat.count.context("truncated Mach-O")?;
        ensure!(d.len() >= 8 + fat.entry * n, "fat header declares {n} arches, file too short for its arch table");
        return Ok(fat.archs().map(|a| (a.cputype, a.offset as usize)).collect());
    }
    match le32(d, 0) {
        Some(MH_MAGIC_64 | MH_MAGIC) => Ok(vec![(u32_at(d, 4)?, 0)]),
        _ => Ok(vec![]),
    }
}

/// (offset, cmd, size) of each load command of the thin image at BASE (none for a slice that is no Mach-O)
fn commands(d: &[u8], base: usize) -> Result<Vec<(usize, u32, usize)>> {
    if !matches!(u32_at(d, base)?, MH_MAGIC_64 | MH_MAGIC) {
        return Ok(vec![]);
    }
    let mut cmds = LoadCommands::new(&d[base..]).context("truncated Mach-O")?;
    let out = cmds.by_ref().map(|c| (base + c.off, c.cmd, c.size)).collect();
    ensure!(cmds.left == 0, "truncated Mach-O");
    Ok(out)
}

/// The path a dylib command names
fn dylib_path(d: &[u8], at: usize) -> Result<String> {
    let s = at + u32_at(d, at + 8)? as usize;
    let b = d.get(s..).context("truncated Mach-O")?;
    let end = b.iter().position(|&c| c == 0).context("unterminated dylib name")?;
    Ok(String::from_utf8_lossy(&b[..end]).into_owned())
}

/// (cmd, path) of each dylib load of every slice
fn loads(d: &[u8]) -> Result<Vec<(u32, String)>> {
    let mut v = vec![];
    for (_, base) in slices(d)? {
        for (at, cmd, _) in commands(d, base)? {
            if ORDINAL_DYLIBS.contains(&cmd) || cmd == LC_ID_DYLIB || cmd == LC_LAZY_LOAD_DYLIB {
                v.push((cmd, dylib_path(d, at)?));
            }
        }
    }
    Ok(v)
}

/// The @rpath/... names a Mach-O file loads or has as its id ("" for a file that is no Mach-O)
pub fn rpath_names(p: &Path) -> Vec<String> {
    let d = std::fs::read(p).unwrap_or_default();
    loads(&d).unwrap_or_default().into_iter().filter_map(|(_, n)| n.strip_prefix("@rpath/").map(String::from)).collect()
}

/// The <X>.framework directory a dylib path points into (its second-to-last part)
fn framework_of(path: &str) -> &str {
    let mut parts = path.rsplitn(3, '/');
    parts.next();
    parts.next().unwrap_or("")
}

/// What weaklink did to one file: the paths whose load became weak, imports made weak per framework name
#[derive(Debug, Default, PartialEq)]
pub struct Weakened {
    pub loads: Vec<String>,
    pub imports: BTreeMap<String, usize>,
}

/// Weak-links FRAMEWORKS (load commands and imports) and makes the imports of WEAK_IMPORTS weak, in place
pub fn weaklink(path: &Path, frameworks: &[String], weak_imports: &[String]) -> Result<Weakened> {
    let mut d = std::fs::read(path)?;
    let fw = |n: &String| format!("{n}.framework");
    let want_load: Vec<String> = frameworks.iter().map(fw).collect();
    let want_import: Vec<String> = frameworks.iter().chain(weak_imports).map(fw).collect();
    let arm64: Vec<usize> = slices(&d)?.into_iter().filter(|&(cpu, base)| cpu == CPU_TYPE_ARM64 || base == 0).map(|(_, b)| b).collect();
    ensure!(!arm64.is_empty(), "no arm64 Mach-O slice found");
    let (mut flips, mut writes, mut w) = (vec![], vec![], Weakened::default());
    for (i, &base) in arm64.iter().enumerate() {
        let end = arm64.get(i + 1).copied().unwrap_or(d.len());
        let (mut dylibs, mut chained, mut classic, mut lazy) = (vec![], None, false, false);
        for (at, cmd, _) in commands(&d, base)? {
            match cmd {
                _ if ORDINAL_DYLIBS.contains(&cmd) => {
                    let name = dylib_path(&d, at)?;
                    if cmd == LC_LOAD_DYLIB && want_load.iter().any(|f| f == framework_of(&name)) {
                        flips.push(at);
                        w.loads.push(name.clone());
                    }
                    dylibs.push(framework_of(&name).to_string());
                }
                // no ordinal slot: dyld does not count it, so the imports' numbering cannot be checked
                LC_LAZY_LOAD_DYLIB => lazy = true,
                LC_DYLD_CHAINED_FIXUPS => chained = Some((u32_at(&d, at + 8)? as usize, u32_at(&d, at + 12)? as usize)),
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY => classic |= [20, 28, 36].iter().map(|o| u32_at(&d, at + o)).collect::<Result<Vec<_>>>()?.iter().any(|&n| n != 0),
                _ => {}
            }
        }
        ensure!(!lazy, "LC_LAZY_LOAD_DYLIB present: this obsolete command is not a dependent dylib for dyld, so its import numbering cannot be verified — refusing to patch");
        let Some((off, size)) = chained else {
            // classic bind opcodes (lld's default for a simulator below iOS 16) are not rewritten: fine where the slice
            // loads none of the frameworks whose imports would turn weak, as then it has no import into one
            let touched = dylibs.iter().any(|n| want_import.iter().any(|f| f == n));
            ensure!(!classic || !touched, "classic dyld bind opcodes are not supported, refusing to leave imports into weak-linked frameworks unchecked");
            continue; // neither fixups nor binds: no imports here
        };
        let (blob, blob_end) = (base + off, base + off + size);
        ensure!(blob_end <= end, "LC_DYLD_CHAINED_FIXUPS blob lies outside the slice");
        let h: Vec<u32> = (0..7).map(|k| u32_at(&d, blob + 4 * k)).collect::<Result<_>>()?;
        let (version, imports_offset, count, format) = (h[0], h[2] as usize, h[4] as usize, h[5]);
        ensure!(version == 0, "unsupported chained fixups version {version}");
        // entry size, ordinal mask, weak bit (mach-o/fixup-chains.h: formats 1 and 2 share a uint32 lib_ordinal:8,
        // weak_import:1; format 3 starts with a uint64 lib_ordinal:16, weak_import:1)
        let (entry, mask, bit, limit) = match format {
            1 => (4, 0xFF, 8, 0xF0),
            2 => (8, 0xFF, 8, 0xF0),
            3 => (16, 0xFFFF, 16, 0xFFF0),
            _ => bail!("unsupported chained fixups imports format {format}"),
        };
        let table = blob + imports_offset;
        ensure!(table + count * entry <= blob_end, "chained fixups imports table lies outside the fixups blob");
        for i in 0..count {
            let at = table + i * entry;
            let word = if format == 3 { u64_at(&d, at)? } else { u32_at(&d, at)? as u64 };
            let ordinal = (word & mask) as usize;
            // already weak; or a special ordinal (self, main executable, flat or weak lookup: 0 and above the limit)
            if word & (1 << bit) != 0 || ordinal == 0 || ordinal > limit {
                continue;
            }
            ensure!(ordinal <= dylibs.len(), "chained fixups import {i}: dylib ordinal {ordinal} is outside the slice's dylib list of {}", dylibs.len());
            let f = &dylibs[ordinal - 1];
            if want_import.contains(f) {
                writes.push((at, word | 1 << bit, format == 3));
                *w.imports.entry(f.trim_end_matches(".framework").to_string()).or_default() += 1;
            }
        }
    }
    // every slice parsed cleanly: only now touch the file
    for at in &flips {
        d[*at..at + 4].copy_from_slice(&LC_LOAD_WEAK_DYLIB.to_le_bytes());
    }
    for (at, v, wide) in &writes {
        if *wide {
            d[*at..at + 8].copy_from_slice(&v.to_le_bytes());
        } else {
            d[*at..at + 4].copy_from_slice(&(*v as u32).to_le_bytes());
        }
    }
    if !flips.is_empty() || !writes.is_empty() {
        std::fs::write(path, d)?;
    }
    Ok(w)
}

/// weaklink's report lines, as the build prints them
pub fn weaklink_lines(path: &Path, frameworks: &[String], weak_imports: &[String], w: &Weakened) -> Vec<String> {
    let p = path.display();
    let mut out: Vec<String> = w.loads.iter().map(|n| format!("weaklink: {p}: {} LOAD -> WEAK", n.rsplit('/').next().unwrap_or(n))).collect();
    let mut named: Vec<&String> = vec![];
    for f in frameworks.iter().chain(weak_imports) {
        if !named.contains(&f) {
            named.push(f);
        }
    }
    for f in &named {
        if let Some(n) = w.imports.get(f.as_str()) {
            out.push(format!("weaklink: {p}: {f}: {n} strong import{} -> weak", if *n == 1 { "" } else { "s" }));
        }
    }
    if out.is_empty() {
        out.push(format!("weaklink: {p}: nothing to rewrite ({})", named.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
    }
    out
}

fn bundle_dir(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "app" || e == "appex")
}

/// Every path under ROOT (links not followed), sorted
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in crate::dev::project::entries(&d) {
            if e.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                stack.push(e.clone());
            }
            out.push(e);
        }
    }
    out.sort();
    out
}

/// The images outside REMOVING that hard-load NAME.framework: @rpath from the app's Frameworks, @loader_path from the
/// image's dir, @executable_path from its bundle (an app framework: from every app and extension bundle)
fn hard_users(app: &Path, name: &str, removing: &[PathBuf]) -> Result<Vec<PathBuf>> {
    use crate::devlife::realpath;
    let fws = app.join("Frameworks");
    let target = realpath(&fws.join(format!("{name}.framework")));
    let all = walk(app);
    let bundles: Vec<PathBuf> = std::iter::once(app.to_path_buf()).chain(all.iter().filter(|p| p.is_dir() && bundle_dir(p)).cloned()).collect();
    let mut users = vec![];
    for path in all.iter().filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()) && !removing.iter().any(|r| p.starts_with(r))) {
        let parent = path.parent().unwrap();
        let exe_dirs = if path.starts_with(&fws) { bundles.clone() } else { vec![path.ancestors().skip(1).find(|p| bundle_dir(p)).unwrap_or(app).to_path_buf()] };
        let d = std::fs::read(path)?;
        for (cmd, lib) in loads(&d).with_context(|| path.display().to_string())? {
            let Some((prefix, rel)) = lib.split_once('/') else { continue };
            let roots = match prefix {
                "@rpath" => vec![fws.clone()],
                "@loader_path" => vec![parent.to_path_buf()],
                "@executable_path" => exe_dirs.clone(),
                _ => continue,
            };
            if HARD_LOADS.contains(&cmd) && roots.iter().map(|r| realpath(&r.join(rel))).any(|p| p.starts_with(&target) && p != target) {
                users.push(path.strip_prefix(app)?.to_path_buf());
                break;
            }
        }
    }
    Ok(users)
}

/// Removes Frameworks/<NAME>.framework for each name; report lines. Stops (removing nothing) when one is still
/// hard-loaded by the rest of the app.
pub fn strip_frameworks(app: &Path, names: &[String]) -> Result<Vec<String>> {
    for n in names {
        ensure!(!n.is_empty() && !n.starts_with('.') && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)), "strip-frameworks: '{n}' is not a framework name");
    }
    let dir = |n: &String| app.join("Frameworks").join(format!("{n}.framework"));
    let (present, absent): (Vec<&String>, Vec<&String>) = names.iter().partition(|n| dir(n).is_dir());
    let removing: Vec<PathBuf> = present.iter().map(|n| dir(n)).collect();
    for n in &present {
        let users = hard_users(app, n, &removing)?;
        ensure!(
            users.is_empty(),
            "strip-frameworks: {n}.framework is loaded by {}; removing it would stop the app at launch",
            users.iter().map(|u| u.display().to_string()).collect::<Vec<_>>().join(", ")
        );
    }
    let mut out: Vec<String> = absent.iter().map(|n| format!("{n}.framework is not in the app; skipped")).collect();
    let mut freed = 0;
    for p in &removing {
        freed += walk(p).iter().filter_map(|f| f.symlink_metadata().ok().filter(|m| m.is_file())).map(|m| m.len()).sum::<u64>();
        crate::dev::ship::remove_tree(p)?;
    }
    if !present.is_empty() {
        out.push(format!("removed {} ({} KiB)", present.iter().map(|n| format!("{n}.framework")).collect::<Vec<_>>().join(", "), freed / 1024));
    }
    Ok(out)
}
