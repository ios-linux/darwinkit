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

/// (cputype, offset, size) of each slice: one at 0..d.len() for a thin image, the fat (32- or 64-bit) table's
/// otherwise; empty when the file is no Mach-O
fn slices(d: &[u8]) -> Result<Vec<(u32, usize, usize)>> {
    if let Some(fat) = Fat::parse(d) {
        let n = fat.count.context("truncated Mach-O")?;
        let hdr_end = n.checked_mul(fat.entry).and_then(|x| x.checked_add(8)).context("fat header size overflow")?;
        ensure!(d.len() >= hdr_end, "fat header declares {n} arches, file too short for its arch table");
        let mut out = Vec::with_capacity(n);
        for a in fat.archs() {
            let off = usize::try_from(a.offset).context("fat slice offset overflow")?;
            let size = usize::try_from(a.size).context("fat slice size overflow")?;
            let end = off.checked_add(size).context("fat slice range overflow")?;
            ensure!(end <= d.len(), "fat slice {off}..{end} exceeds file length {}", d.len());
            out.push((a.cputype, off, size));
        }
        return Ok(out);
    }
    match le32(d, 0) {
        Some(MH_MAGIC_64 | MH_MAGIC) => Ok(vec![(u32_at(d, 4)?, 0, d.len())]),
        _ => Ok(vec![]),
    }
}

/// (offset, cmd, size) of each load command of the thin image in BASE..END (none for a slice that is no Mach-O)
fn commands(d: &[u8], base: usize, end: usize) -> Result<Vec<(usize, u32, usize)>> {
    let slice = d.get(base..end).context("truncated Mach-O")?;
    if !matches!(u32_at(slice, 0)?, MH_MAGIC_64 | MH_MAGIC) {
        return Ok(vec![]);
    }
    let mut cmds = LoadCommands::new(slice).context("truncated Mach-O")?;
    let mut out = Vec::new();
    for c in cmds.by_ref() {
        ensure!(c.size >= 8, "malformed Mach-O load command size {}", c.size);
        let cmd_end = c.off.checked_add(c.size).context("Mach-O load command overflow")?;
        ensure!(cmd_end <= slice.len(), "truncated Mach-O load command");
        out.push((base + c.off, c.cmd, c.size));
    }
    ensure!(cmds.left == 0, "truncated Mach-O");
    Ok(out)
}

/// The path a dylib command names within `slice_end`
fn dylib_path(d: &[u8], at: usize, slice_end: usize) -> Result<String> {
    let off = u32_at(d, at + 8)? as usize;
    let s = at.checked_add(off).context("dylib name offset overflow")?;
    let b = d.get(s..slice_end).context("truncated Mach-O")?;
    let end = b.iter().position(|&c| c == 0).context("unterminated dylib name")?;
    Ok(String::from_utf8_lossy(&b[..end]).into_owned())
}

/// (cmd, path) of each dylib load of every slice
fn loads(d: &[u8]) -> Result<Vec<(u32, String)>> {
    let mut v = vec![];
    for (_, base, size) in slices(d)? {
        let end = base + size;
        for (at, cmd, _) in commands(d, base, end)? {
            if ORDINAL_DYLIBS.contains(&cmd) || cmd == LC_ID_DYLIB || cmd == LC_LAZY_LOAD_DYLIB {
                v.push((cmd, dylib_path(d, at, end)?));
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
    let arm64: Vec<(usize, usize)> = slices(&d)?.into_iter().filter(|&(cpu, _, _)| cpu == CPU_TYPE_ARM64).map(|(_, b, sz)| (b, b + sz)).collect();
    ensure!(!arm64.is_empty(), "no arm64 Mach-O slice found");
    let (mut flips, mut writes, mut w) = (vec![], vec![], Weakened::default());
    for &(base, end) in &arm64 {
        let (mut dylibs, mut chained, mut classic, mut lazy) = (vec![], None, false, false);
        for (at, cmd, _) in commands(&d, base, end)? {
            match cmd {
                _ if ORDINAL_DYLIBS.contains(&cmd) => {
                    let name = dylib_path(&d, at, end)?;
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
        let blob = base.checked_add(off).context("LC_DYLD_CHAINED_FIXUPS offset overflow")?;
        let blob_end = blob.checked_add(size).context("LC_DYLD_CHAINED_FIXUPS size overflow")?;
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
        let table = blob.checked_add(imports_offset).context("chained fixups imports offset overflow")?;
        let table_bytes = count.checked_mul(entry).context("chained fixups imports table size overflow")?;
        let table_end = table.checked_add(table_bytes).context("chained fixups imports table range overflow")?;
        ensure!(table_end <= blob_end, "chained fixups imports table lies outside the fixups blob");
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

/// Reads just the first 8 bytes of `path` to pre-filter Mach-O binaries without loading large non-Mach-O assets
/// into memory and without misclassifying Java `.class` files (`0xCAFEBABE`, major version >= 45) as fat Mach-Os.
fn looks_like_macho(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut head = [0u8; 8];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    let le_magic = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
        return true;
    }
    let be_magic = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    if be_magic == 0xCAFE_BABE || be_magic == 0xCAFE_BABF {
        let nfat = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        return (1..=32).contains(&nfat);
    }
    false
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
        if !looks_like_macho(path) {
            continue;
        }
        let parent = path.parent().unwrap();
        let exe_dirs = if path.starts_with(&fws) { bundles.clone() } else { vec![path.ancestors().skip(1).find(|p| bundle_dir(p)).unwrap_or(app).to_path_buf()] };
        let d = std::fs::read(path)?;
        let Ok(file_loads) = loads(&d) else { continue };
        for (cmd, lib) in file_loads {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn thin_macho64(cputype: u32, dylib: Option<&str>) -> Vec<u8> {
        let mut cmds = Vec::new();
        let mut ncmds = 0u32;
        if let Some(name) = dylib {
            let mut cmd = vec![0u8; 24];
            cmd[0..4].copy_from_slice(&LC_LOAD_DYLIB.to_le_bytes());
            cmd[8..12].copy_from_slice(&24u32.to_le_bytes());
            cmd.extend_from_slice(name.as_bytes());
            cmd.push(0);
            while cmd.len() % 8 != 0 {
                cmd.push(0);
            }
            let sz = cmd.len() as u32;
            cmd[4..8].copy_from_slice(&sz.to_le_bytes());
            cmds.extend_from_slice(&cmd);
            ncmds = 1;
        }
        let mut out = vec![0u8; 32];
        out[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        out[4..8].copy_from_slice(&cputype.to_le_bytes());
        out[16..20].copy_from_slice(&ncmds.to_le_bytes());
        out[20..24].copy_from_slice(&(cmds.len() as u32).to_le_bytes());
        out.extend_from_slice(&cmds);
        out
    }

    #[test]
    fn weaklink_rejects_thin_x86_64_and_zero_cmdsize_and_handles_out_of_order_fat() {
        let dir = std::env::temp_dir().join(format!("x86sim-macho-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Thin x86_64 must fail with "no arm64 Mach-O slice found".
        let x64_path = dir.join("thin_x64");
        std::fs::write(&x64_path, thin_macho64(0x0100_0007, Some("/System/Library/Frameworks/Foo.framework/Foo"))).unwrap();
        assert!(weaklink(&x64_path, &["Foo".into()], &[]).is_err());

        // Malformed load command with cmdsize == 0 must return Err rather than loop/OOM.
        let mut zero_cmd = vec![0u8; 40];
        zero_cmd[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        zero_cmd[4..8].copy_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        zero_cmd[16..20].copy_from_slice(&1000u32.to_le_bytes());
        zero_cmd[20..24].copy_from_slice(&8u32.to_le_bytes());
        assert!(commands(&zero_cmd, 0, zero_cmd.len()).is_err());

        // Out-of-order fat binary [arm64e @ higher offset, arm64 @ lower offset] must weaken both slices.
        let s1 = thin_macho64(CPU_TYPE_ARM64, Some("/System/Library/Frameworks/Foo.framework/Foo"));
        let s2 = thin_macho64(CPU_TYPE_ARM64, Some("/System/Library/Frameworks/Foo.framework/Foo"));
        let off_low = 64usize;
        let off_high = off_low + s1.len();
        let mut fat = vec![0u8; off_low];
        fat[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        fat[4..8].copy_from_slice(&2u32.to_be_bytes());
        // Entry 0 at higher offset
        fat[8..12].copy_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        fat[12..16].copy_from_slice(&2u32.to_be_bytes());
        fat[16..20].copy_from_slice(&(off_high as u32).to_be_bytes());
        fat[20..24].copy_from_slice(&(s2.len() as u32).to_be_bytes());
        // Entry 1 at lower offset
        fat[28..32].copy_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        fat[36..40].copy_from_slice(&(off_low as u32).to_be_bytes());
        fat[40..44].copy_from_slice(&(s1.len() as u32).to_be_bytes());
        fat.extend_from_slice(&s1);
        fat.extend_from_slice(&s2);
        let fat_path = dir.join("fat_out_of_order");
        std::fs::write(&fat_path, &fat).unwrap();
        let weakened = weaklink(&fat_path, &["Foo".into()], &[]).unwrap();
        assert_eq!(weakened.loads.len(), 2);

        // Java .class file (0xCAFEBABE, major version 65) must be ignored by looks_like_macho / hard_users.
        let java_cls = dir.join("Sample.class");
        std::fs::write(&java_cls, [0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x41, 0x00, 0x10]).unwrap();
        assert!(!looks_like_macho(&java_cls));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
