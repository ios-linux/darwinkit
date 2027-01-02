//! Symbols for what Xcode shows of an issue or a crash: issues' call stacks symbolicated with the test bundle's debug
//! info (llvm-symbolizer, a dSYM from dsymutil when the build kept only a debug map), the location Xcode gives a thrown
//! error, and from the translator's stack dump of a crashed test process the frame Xcode names and its crash report.
use super::model::Frame;
use super::undv;
use crate::macho::AddrSpace;
use regex_lite::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};

/// (file, line, linkage name) of an address
pub type Loc = (String, i64, String);

/// What symbolication needs (llvm's tools; tests give their own)
pub trait Sym {
    /// the frame Xcode shows for each offset into an image with debug info
    fn symbolize(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<Loc>>;
    /// function names of offsets into an image without debug info (its symbol table)
    fn names(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<String>>;
    fn demangle(&self, names: &[String]) -> HashMap<String, String>;
}

/// llvm-symbolizer / swift-demangle, with each image's dSYM made once per run (removed when this goes)
#[derive(Default)]
pub struct Llvm {
    dsyms: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
    tmp: Mutex<Vec<PathBuf>>,
}

impl Drop for Llvm {
    fn drop(&mut self) {
        for d in self.tmp.lock().unwrap().iter() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Llvm {
    /// The image's debug info: its dSYM (beside the bundle or inside it), else one dsymutil makes from the objects the
    /// debug map names (a Debug build keeps them)
    fn dsym_of(&self, binary: &Path) -> Option<PathBuf> {
        if let Some(d) = self.dsyms.lock().unwrap().get(binary) {
            return d.clone();
        }
        let mut b = binary.to_path_buf();
        while b.parent().is_some() && ![".xctest", ".app", ".framework"].iter().any(|s| b.to_string_lossy().ends_with(s)) {
            b = b.parent().unwrap().to_path_buf();
        }
        let mut d = [format!("{}.dSYM", b.display()), format!("{}.dSYM", binary.display())].into_iter().map(PathBuf::from).find(|c| c.is_dir());
        if d.is_none() {
            if let Some(ds) = super::llvm_tool("dsymutil") {
                let tmp = crate::aot::scratch().join(format!("dsym-{}-{}", std::process::id(), crate::simctl::rand_hex(8)));
                let _ = std::fs::create_dir_all(&tmp);
                self.tmp.lock().unwrap().push(tmp.clone());
                let out = tmp.join(format!("{}.dSYM", super::file_name(&b)));
                let ok = crate::devlife::output_within(Command::new(ds).arg(binary).arg("-o").arg(&out), std::time::Duration::from_secs(120)).is_some_and(|o| o.status.success());
                d = ok.then_some(out);
            }
        }
        self.dsyms.lock().unwrap().insert(binary.into(), d.clone());
        d
    }

    fn run(args: &[String]) -> Vec<Value> {
        let Some(tool) = super::llvm_tool("llvm-symbolizer") else { return vec![] };
        let o = crate::devlife::output_within(Command::new(tool).args(args), std::time::Duration::from_secs(60));
        let mut out = vec![];
        for l in o.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default().lines() {
            match serde_json::from_str::<Value>(l) {
                Ok(Value::Array(v)) => out.extend(v),
                Ok(v) => out.push(v),
                Err(_) => {}
            }
        }
        out
    }
}

fn symbolize_args(binary: &Path, base: u64, dsym: Option<&Path>, offsets: &[i64]) -> Vec<String> {
    let mut a = vec![
        "--obj".into(),
        binary.display().to_string(),
        "--default-arch=arm64".into(),
        "--output-style=JSON".into(),
        "--functions=linkage".into(),
    ];
    if let Some(d) = dsym {
        a.extend(["--dsym-hint".into(), d.display().to_string()]);
    }
    a.extend(offsets.iter().map(|o| format!("0x{:x}", base.wrapping_add(*o as u64))));
    a
}

impl Sym for Llvm {
    fn symbolize(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<Loc>> {
        if offsets.is_empty() || super::llvm_tool("llvm-symbolizer").is_none() {
            return vec![None; offsets.len()];
        }
        let base = text_vmaddr(binary);
        let dsym = self.dsym_of(binary);
        let a = symbolize_args(binary, base, dsym.as_deref(), offsets);
        let mut out: Vec<Option<Loc>> = Self::run(&a).iter().take(offsets.len()).map(|e| source_frame(e["Symbol"].as_array().map(Vec::as_slice).unwrap_or(&[]))).collect();
        out.resize(offsets.len(), None);
        out
    }

    fn names(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<String>> {
        if offsets.is_empty() {
            return vec![];
        }
        let base = text_vmaddr(binary);
        let a = symbolize_args(binary, base, None, offsets);
        let mut out: Vec<Option<String>> = Self::run(&a)
            .iter()
            .take(offsets.len())
            .map(|e| {
                let ch = &e["Symbol"][0];
                if ch["FileName"].as_str().is_some_and(|f| !f.is_empty()) {
                    None
                } else {
                    ch["FunctionName"].as_str().filter(|f| !f.is_empty()).map(String::from)
                }
            })
            .collect();
        out.resize(offsets.len(), None);
        out
    }

    fn demangle(&self, names: &[String]) -> HashMap<String, String> {
        super::demangle(names)
    }
}

/// (file, line, function) of a symbolicated address as Xcode shows it: llvm-symbolizer's inlining chain (innermost
/// first), the first entry whose line is in a source file (not a macro's expansion, not compiler-generated code); an
/// address whose only source-file entry has no line keeps it at line 0
pub fn source_frame(chain: &[Value]) -> Option<Loc> {
    let real: Vec<&Value> =
        chain.iter().filter(|e| e["FileName"].as_str().is_some_and(|f| !f.is_empty() && !f.contains("<compiler-generated>") && !super::file_name(f).starts_with("@__swiftmacro_"))).collect();
    let pick = |e: &Value, line: i64| Some((e["FileName"].as_str()?.to_string(), line, e["FunctionName"].as_str().unwrap_or("").to_string()));
    if let Some(e) = real.iter().find(|e| e["Line"].as_i64().unwrap_or(0) != 0) {
        return pick(e, e["Line"].as_i64().unwrap_or(0));
    }
    real.first().and_then(|e| pick(e, 0))
}

/// The arm64 slice's __TEXT address (0x100000000 for an executable): llvm-symbolizer takes addresses
fn text_vmaddr(binary: &Path) -> u64 {
    let Ok(b) = std::fs::read(binary) else { return 0 };
    crate::macho::arm64_slice(&b).and_then(|(o, s)| crate::macho::Header::parse(&b[o..o + s])).map_or(0, |h| h.text_vmaddr())
}

/// (image path on this host, offset, address) of a libsimswt frame ([path, offset(, address)])
fn frame_parts(fr: &Value) -> (Option<String>, i64, Option<i64>) {
    (fr[0].as_str().map(|p| undv(p).to_string()), fr[1].as_i64().unwrap_or(0), fr.get(2).and_then(Value::as_i64))
}

fn in_test_bundle(p: &Option<String>) -> bool {
    p.as_ref().is_some_and(|p| p.contains(".xctest/") && Path::new(p).is_file())
}

fn absolute(f: &str, products: Option<&Path>) -> String {
    match products {
        Some(p) if !f.is_empty() && !f.starts_with('/') => normalize(&p.join(f)),
        _ => f.into(),
    }
}

fn normalize(p: &Path) -> String {
    let mut out: Vec<String> = vec![];
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::RootDir => out.clear(),
            c => out.push(c.as_os_str().to_string_lossy().into_owned()),
        }
    }
    format!("/{}", out.join("/"))
}

/// The main executable of an .app (its Info.plist's CFBundleExecutable, else the bundle's name)
pub fn app_executable(app: &Path) -> PathBuf {
    let exe = super::targets::read_plist(&app.join("Info.plist")).ok().and_then(|d| d.get("CFBundleExecutable")?.as_string().map(String::from));
    app.join(exe.unwrap_or_else(|| app.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()))
}

/// Issues' call stacks as Xcode keeps them: per frame its address (one before it for a return address), and for a
/// frame in the test bundle that symbolicates to a source line its image, function (swift-demangle --simplified), file
/// and line. A frame in the test host's executable (a UI test's XCTRunner: an image Xcode has XCTest symbolicate) with
/// no debug info is named by its symbol alone. One llvm-symbolizer run per image for all the stacks.
pub fn call_stacks(stacks: &[Vec<Value>], products: Option<&Path>, sym: &dyn Sym) -> Vec<Vec<Frame>> {
    let mut apps = vec![];
    for fr in stacks.iter().flatten() {
        let p = frame_parts(fr).0;
        if in_test_bundle(&p) {
            if let Some((a, _)) = p.as_ref().unwrap().rsplit_once("/PlugIns/") {
                apps.push(PathBuf::from(a));
            }
        }
    }
    let hosts: Vec<String> = apps.iter().map(|a| app_executable(a).display().to_string()).collect();
    let mut want: indexmap::IndexMap<String, std::collections::BTreeSet<i64>> = indexmap::IndexMap::new();
    for frames in stacks {
        for (i, fr) in frames.iter().enumerate() {
            let (p, off, _) = frame_parts(fr);
            if in_test_bundle(&p) || p.as_ref().is_some_and(|p| hosts.contains(p) && Path::new(p).is_file()) {
                want.entry(p.unwrap()).or_default().insert(off - (i > 0 && off != 0) as i64);
            }
        }
    }
    let mut syms: HashMap<(String, i64), Option<Loc>> = HashMap::new();
    let mut bare: HashMap<(String, i64), Option<String>> = HashMap::new();
    for (path, offs) in &want {
        let offs: Vec<i64> = offs.iter().copied().collect();
        for (o, s) in offs.iter().zip(sym.symbolize(Path::new(path), &offs)) {
            syms.insert((path.clone(), *o), s);
        }
        if hosts.contains(path) {
            let rest: Vec<i64> = offs.iter().copied().filter(|o| syms[&(path.clone(), *o)].is_none()).collect();
            for (o, n) in rest.iter().zip(sym.names(Path::new(path), &rest)) {
                bare.insert((path.clone(), *o), n);
            }
        }
    }
    let all: Vec<String> = syms.values().flatten().map(|s| s.2.clone()).chain(bare.values().flatten().cloned()).collect();
    let names = sym.demangle(&all);
    stacks
        .iter()
        .map(|frames| {
            frames
                .iter()
                .enumerate()
                .map(|(i, fr)| {
                    let (p, off, addr) = frame_parts(fr);
                    let mut f = Frame { address: addr.map(|a| a - (i > 0 && a != 0) as i64), ..Default::default() };
                    if let Some(p) = p {
                        let k = (p.clone(), off - (i > 0 && off != 0) as i64);
                        if let Some(Some(s)) = syms.get(&k) {
                            f.image = Some(super::file_name(&p));
                            f.symbol = Some(names.get(&s.2).cloned().unwrap_or(s.2.clone()));
                            f.file = Some(absolute(&s.0, products));
                            f.line = Some(s.1);
                        } else if let Some(Some(n)) = bare.get(&k) {
                            f.image = Some(super::file_name(&p));
                            f.symbol = Some(names.get(n).cloned().unwrap_or(n.clone()));
                        }
                    }
                    f
                })
                .collect()
        })
        .collect()
}

/// a stack with a frame symbolicated to a source line
pub fn symbolicated(stack: &[Frame]) -> bool {
    stack.iter().any(|f| f.file.is_some())
}

/// (file, line) of a thrown error's issue, as Xcode reports it: the first frame of its stack in the test bundle that
/// symbolicates to a source line (else the first in a source file, at line 0)
pub fn throw_location(frames: &[Value], products: Option<&Path>, sym: &dyn Sym) -> Option<(String, i64)> {
    let mine: Vec<(String, i64)> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, fr)| {
            let (p, off, _) = frame_parts(fr);
            in_test_bundle(&p).then(|| (p.unwrap(), off - (i > 0 && off != 0) as i64))
        })
        .collect();
    if mine.is_empty() {
        return None;
    }
    let mut by_bin: indexmap::IndexMap<&str, Vec<i64>> = indexmap::IndexMap::new();
    for (bin, off) in &mine {
        let offs = by_bin.entry(bin.as_str()).or_default();
        if !offs.contains(off) {
            offs.push(*off);
        }
    }
    let mut resolved: HashMap<(&str, i64), Option<Loc>> = HashMap::new();
    for (bin, offs) in by_bin {
        for (o, loc) in offs.iter().zip(sym.symbolize(Path::new(bin), &offs)) {
            resolved.insert((bin, *o), loc);
        }
    }
    let mut fallback: Option<(String, i64)> = None;
    for (bin, off) in &mine {
        if let Some(Some(s)) = resolved.get(&(bin.as_str(), *off)) {
            if !s.0.is_empty() {
                if s.1 != 0 {
                    return Some((absolute(&s.0, products), s.1));
                }
                if fallback.is_none() {
                    fallback = Some((absolute(&s.0, products), 0));
                }
            }
        }
    }
    fallback
}

// ---- crashes: the translator's stack dump in the test process's output

static R_DUMP_SIGNAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^arm64host: signal \d+").unwrap());
static R_DUMP_FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^arm64host:\s+#\d+\s+0x[0-9a-f]+\s+(/.+?)\+0x([0-9a-f]+)(?:\s|$)").unwrap());
static R_DUMP_ANY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^arm64host:\s+#-?\d+\s+0x([0-9a-f]+)\s+(?:(/.+?)\+0x([0-9a-f]+)(?:\s|$)|(cache)\s*$)").unwrap());
static R_INSN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(insn ([0-9a-f]{8})\)").unwrap());
static R_PC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" at pc 0x([0-9a-f]+) (?:(/.+?)\+0x([0-9a-f]+)|(cache))").unwrap());

/// The translator's last crash dump: (its "guest exception" / "no guest handler" line, the dump's lines)
fn crash_dump(lines: &[&str]) -> Option<(String, Vec<String>)> {
    let end = lines.iter().rposition(|l| l.contains("guest exception") || l.contains("no guest handler"))?;
    let start = (end.saturating_sub(400)..end).rev().find(|i| R_DUMP_SIGNAL.is_match(lines[*i]));
    let body: Vec<&str> = match start {
        Some(s) if lines[s..end].iter().any(|x| R_DUMP_ANY.is_match(x)) => lines[s..end].to_vec(),
        _ => lines[(end + 1).min(lines.len())..(end + 300).min(lines.len())].to_vec(),
    };
    Some((lines[end].to_string(), body.into_iter().map(String::from).collect()))
}

/// (text vmaddr, sorted (vmaddr, name))
type Syms = (u64, Vec<(u64, String)>);

fn parse_macho_syms(b: &[u8]) -> Syms {
    let (base, size) = crate::macho::arm64_slice(b).unwrap_or((0, b.len()));
    let Some(end) = base.checked_add(size) else { return Default::default() };
    let Some(slice) = b.get(base..end) else { return Default::default() };
    let Some(magic) = crate::macho::le32(slice, 0) else { return Default::default() };
    if magic != crate::macho::MH_MAGIC_64 || slice.len() < 32 {
        return Default::default();
    }
    let Some(ncmds) = crate::macho::le32(slice, 16) else { return Default::default() };
    let mut o = 32usize;
    let (mut text, mut syms) = (0u64, vec![]);
    for _ in 0..ncmds {
        let (Some(c), Some(cs)) = (crate::macho::le32(slice, o), crate::macho::le32(slice, o + 4).map(|v| v as usize)) else { break };
        if cs < 8 {
            break;
        }
        let Some(next_o) = o.checked_add(cs) else { break };
        if next_o > slice.len() {
            break;
        }
        if c == 0x19 && cs >= 32 {
            if let Some(seg) = slice.get(o + 8..o + 24) {
                if seg.split(|x| *x == 0).next() == Some(b"__TEXT") {
                    if let Some(vm) = crate::macho::le64(slice, o + 24) {
                        text = vm;
                    }
                }
            }
        } else if c == 2 && cs >= 24 {
            let so = crate::macho::le32(slice, o + 8).unwrap_or(0) as usize;
            let ns = crate::macho::le32(slice, o + 12).unwrap_or(0) as usize;
            let stro = crate::macho::le32(slice, o + 16).unwrap_or(0) as usize;
            for k in 0..ns {
                let Some(e) = k.checked_mul(16).and_then(|d| so.checked_add(d)) else { break };
                if e.checked_add(16).is_none_or(|x| x > slice.len()) {
                    break;
                }
                let Some(sx) = crate::macho::le32(slice, e).map(|v| v as usize) else { break };
                let (ty, sect) = (slice[e + 4], slice[e + 5]);
                let Some(v) = crate::macho::le64(slice, e + 8) else { break };
                if sect != 0 && ty & 0xe0 == 0 && v != 0 {
                    let Some(a) = stro.checked_add(sx) else { continue };
                    let Some(tail) = slice.get(a..) else { continue };
                    let nul = tail.iter().position(|x| *x == 0).unwrap_or(tail.len());
                    syms.push((v, String::from_utf8_lossy(&tail[..nul]).into_owned()));
                }
            }
        }
        o = next_o;
    }
    syms.sort();
    (text, syms)
}

/// A Mach-O's defined section symbols
fn macho_syms(path: &str) -> Syms {
    static CACHE: LazyLock<Mutex<HashMap<String, Syms>>> = LazyLock::new(Default::default);
    if let Some(r) = CACHE.lock().unwrap().get(path) {
        return r.clone();
    }
    let r = std::fs::read(path).ok().map(|b| parse_macho_syms(&b)).unwrap_or_default();
    CACHE.lock().unwrap().insert(path.into(), r.clone());
    r
}

/// index of the last symbol at or below addr (bisect)
fn below(syms: &[(u64, String)], addr: u64) -> Option<usize> {
    syms.partition_point(|(a, _)| *a <= addr).checked_sub(1)
}

fn plain_symbol(name: &str, sym: &dyn Sym) -> String {
    if name.starts_with("_$s") || name.starts_with("$s") {
        let n = name.trim_start_matches('_').to_string();
        sym.demangle(std::slice::from_ref(&n)).get(&n).cloned().unwrap_or(n)
    } else {
        name.strip_prefix('_').unwrap_or(name).to_string()
    }
}

/// The frame Xcode 27.2 names in a crashed test's failure ("Crash: <process> at <frame>"): the first frame in the
/// process's main executable, else the first outside the runtime, the test bundle and the app (the xctest tool's
/// stripped entry is "static xctest.main()")
pub fn crash_site(log: &Path, main_exe: Option<&str>, sym: &dyn Sym) -> Option<String> {
    let text = super::writer::read_text(log)?;
    let lines: Vec<&str> = text.lines().collect();
    let (_, body) = crash_dump(&lines)?;
    let frames: Vec<(String, u64)> = body.iter().filter_map(|l| R_DUMP_FRAME.captures(l)).map(|m| (m[1].to_string(), u64::from_str_radix(&m[2], 16).unwrap_or(0))).collect();
    let main = main_exe.map(Path::new).filter(|p| p.exists()).map(crate::devlife::realpath);
    let is_main = |p: &str| main_exe.is_some_and(|m| main.as_ref() == Some(&crate::devlife::realpath(Path::new(p))) || p.ends_with(m));
    let root = format!("{}/", crate::aot::repo_root().display());
    let ours = |p: &str| p.starts_with(&root) || p.contains(".xctest/") || p.contains(".app/");
    let pick = frames.iter().find(|f| is_main(&f.0)).or_else(|| frames.iter().find(|f| !ours(&f.0)))?;
    let (text, syms) = macho_syms(&pick.0);
    match below(&syms, text + pick.1) {
        Some(i) => Some(plain_symbol(&syms[i].1, sym)),
        None => (super::file_name(&pick.0) == "xctest").then(|| "static xctest.main()".into()),
    }
}

/// (exports, function starts), both sorted
type CacheSyms = (Vec<(u64, String)>, Vec<u64>);

fn read_uleb(b: &[u8], i: &mut usize) -> u64 {
    let (mut v, mut s) = (0u64, 0u32);
    while let Some(&c) = b.get(*i) {
        *i += 1;
        v |= ((c & 0x7f) as u64) << s;
        s += 7;
        if c < 0x80 || s > 63 {
            break;
        }
    }
    v
}

fn parse_export_trie(mh: u64, b: &[u8]) -> Vec<(u64, String)> {
    let mut ex = vec![];
    if b.is_empty() {
        return ex;
    }
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![(0usize, String::new())];
    while let Some((node, pre)) = stack.pop() {
        if node >= b.len() || !visited.insert(node) {
            continue;
        }
        let mut i = node;
        let ts = read_uleb(b, &mut i) as usize;
        if ts != 0 {
            let mut j = i;
            let fl = read_uleb(b, &mut j);
            if fl & 3 == 0 && fl & 8 == 0 {
                ex.push((mh.wrapping_add(read_uleb(b, &mut j)), pre.clone()));
            }
        }
        let Some(mut k) = i.checked_add(ts) else { continue };
        let Some(&n) = b.get(k) else { continue };
        k += 1;
        for _ in 0..n {
            let Some(tail) = b.get(k..) else { break };
            let Some(nul) = tail.iter().position(|x| *x == 0) else { break };
            let s = String::from_utf8_lossy(&tail[..nul]).into_owned();
            k = k + nul + 1;
            if k >= b.len() {
                break;
            }
            let o = read_uleb(b, &mut k) as usize;
            if o != 0 && o < b.len() && !visited.contains(&o) {
                stack.push((o, format!("{pre}{s}")));
            }
        }
    }
    ex.sort();
    ex
}

/// An image's exports (its export trie) and function starts (LC_FUNCTION_STARTS: ULEB deltas from __TEXT) in the
/// dyld shared cache
fn cache_image_symbols(cache: &crate::dyldcache::Cache, mh: u64) -> CacheSyms {
    let Some(head) = cache.read(mh, 32) else { return Default::default() };
    if head.len() < 32 || crate::macho::le32(head, 0) != Some(crate::macho::MH_MAGIC_64) {
        return Default::default();
    }
    let (Some(ncmds), Some(sz)) = (crate::macho::le32(head, 16), crate::macho::le32(head, 20).map(|v| v as usize)) else {
        return Default::default();
    };
    let Some(cmds) = mh.checked_add(32).and_then(|a| cache.read(a, sz)) else { return Default::default() };
    let (mut off, mut le, mut text, mut fs, mut tr) = (0usize, None, None, None, None);
    for _ in 0..ncmds {
        let (Some(c), Some(cs)) = (crate::macho::le32(cmds, off), crate::macho::le32(cmds, off + 4).map(|v| v as usize)) else {
            break;
        };
        if cs < 8 {
            break;
        }
        let Some(next_off) = off.checked_add(cs) else { break };
        if next_off > cmds.len() {
            break;
        }
        if c == 0x19 && cs >= 48 {
            if let (Some(seg), Some(vm), Some(fo)) = (cmds.get(off + 8..off + 24), crate::macho::le64(cmds, off + 24), crate::macho::le64(cmds, off + 40)) {
                let name = seg.split(|x| *x == 0).next().unwrap_or(b"");
                if name == b"__LINKEDIT" {
                    le = Some(vm.wrapping_sub(fo));
                }
                if name == b"__TEXT" {
                    text = Some(vm);
                }
            }
        } else if c == 0x26 && cs >= 16 {
            if let (Some(doff), Some(dsize)) = (crate::macho::le32(cmds, off + 8), crate::macho::le32(cmds, off + 12)) {
                fs = Some((doff as u64, dsize as usize));
            }
        } else if c == 0x8000_0033 && cs >= 16 {
            if let (Some(doff), Some(dsize)) = (crate::macho::le32(cmds, off + 8), crate::macho::le32(cmds, off + 12)) {
                tr = Some((doff as u64, dsize as usize));
            }
        }
        off = next_off;
    }
    let mut starts = vec![];
    if let (Some(fs), Some(le), Some(text)) = (fs, le, text) {
        if let Some(b) = cache.read(le.wrapping_add(fs.0), fs.1) {
            let (mut i, mut a) = (0, text);
            while i < b.len() {
                let v = read_uleb(b, &mut i);
                if v == 0 {
                    break;
                }
                a = a.wrapping_add(v);
                starts.push(a);
            }
        }
    }
    let ex = match (tr, le) {
        (Some(tr), Some(le)) => cache.read(le.wrapping_add(tr.0), tr.1).map(|b| parse_export_trie(mh, b)).unwrap_or_default(),
        _ => vec![],
    };
    (ex, starts)
}

/// The crash report Xcode attaches to a crashed test's failure (an .ips: its header line, then its JSON body: process,
/// exception, the crashing thread's frames by image, offset and symbol, the images), from the translator's dump
#[allow(clippy::too_many_arguments)]
pub fn crash_ips(log: &Path, proc_: &str, pid: Option<i64>, proc_path: Option<&str>, runtime_root: &Path, os_version: &str, model_code: &str, sym: &dyn Sym) -> Option<String> {
    let text = super::writer::read_text(log)?;
    let lines: Vec<&str> = text.lines().collect();
    let (head, body) = crash_dump(&lines)?;
    let brk = R_INSN.captures(&head).is_some_and(|m| m[1].starts_with("d42")); // (brk: Swift's traps)
    let (etype, signal) = if brk {
        ("EXC_BREAKPOINT", "SIGTRAP")
    } else if head.contains("SIGABRT") {
        ("EXC_CRASH", "SIGABRT")
    } else {
        ("EXC_BAD_ACCESS", "SIGSEGV")
    };
    let cache = crate::dyldcache::Cache::open(runtime_root).ok();
    let mut images: Vec<Value> = vec![];
    let mut image = |path: &str, base: u64| -> usize {
        if let Some(k) = images.iter().position(|x| x["path"] == path) {
            return k;
        }
        images.push(json!({"source": "P", "arch": "arm64", "base": base, "name": super::file_name(path), "path": path}));
        images.len() - 1
    };
    let mut exports: HashMap<u64, CacheSyms> = HashMap::new();
    let mut dump: Vec<String> =
        R_PC.captures(&head).map(|m| format!("arm64host:   #-1 0x{} {}", &m[1], if m.get(4).is_some() { "cache".into() } else { format!("{}+0x{}", &m[2], &m[3]) })).into_iter().collect();
    dump.extend(body);
    let mut frames: Vec<Value> = vec![];
    for l in &dump {
        let Some(m) = R_DUMP_ANY.captures(l) else { continue };
        let addr = u64::from_str_radix(&m[1], 16).unwrap_or(0);
        let mut found = None;
        let mut fr = if let Some(p) = m.get(2) {
            let (path, off) = (p.as_str(), u64::from_str_radix(&m[3], 16).unwrap_or(0));
            let (text, syms) = macho_syms(path);
            if let Some(k) = below(&syms, text + off) {
                found = Some((syms[k].1.clone(), text + off - syms[k].0));
            }
            let dev = path.split_once("/data/").filter(|_| path.contains("/var/device-")).map(|x| format!("/{}", x.1));
            json!({"imageIndex": image(dev.as_deref().unwrap_or(path), 0), "imageOffset": off})
        } else if let Some(c) = &cache {
            let Some(img) = c.images.iter().filter(|i| i.addr <= addr).max_by_key(|i| i.addr) else { continue };
            let (ex, starts) = exports.entry(img.addr).or_insert_with(|| cache_image_symbols(c, img.addr));
            if let Some(k) = below(ex, addr) {
                let j = starts.partition_point(|s| *s <= addr).checked_sub(1);
                // named only when the export is the function the address is in (the runtime's cache has no locals)
                if starts.is_empty() || j.is_some_and(|j| starts[j] == ex[k].0) {
                    found = Some((ex[k].1.clone(), addr - ex[k].0));
                }
            }
            json!({"imageIndex": image(&img.path, img.addr), "imageOffset": addr - img.addr})
        } else {
            continue;
        };
        if let Some((s, loc)) = found {
            fr["symbol"] = Value::from(plain_symbol(&s, sym));
            fr["symbolLocation"] = Value::from(loc);
        }
        frames.push(fr);
    }
    let now = super::now();
    let header = json!({"app_name": proc_, "timestamp": super::strftime(now, "%Y-%m-%d %H:%M:%S.00 %z", false), "bug_type": "309", "os_version": os_version, "name": proc_,
        "incident_id": crate::mksimdevice::uuid5_url(crate::simctl::rand_hex(16).as_bytes())});
    let b = json!({"procName": proc_, "procPath": proc_path, "pid": pid, "procRole": "Foreground", "version": 2, "modelCode": model_code, "captureTime": super::strftime(now, "%Y-%m-%d %H:%M:%S.0000 %z", false),
        "exception": {"type": etype, "signal": signal}, "termination": {"namespace": "SIGNAL", "indicator": if brk { "Trace/BPT trap: 5" } else { signal }},
        "faultingThread": 0, "threads": [{"triggered": true, "id": 0, "frames": frames}], "usedImages": images});
    Some(format!("{header}\n{}", serde_json::to_string_pretty(&b).ok()?))
}

/// "iPhone OS 27.2 (23C54)" etc.: the os_version an .ips names
pub fn ips_os(platform: &str, version: &str, build: &str) -> String {
    format!("{} {version} ({build})", if platform == "ios" { "iPhone OS" } else { platform })
}

// ---- In-process Mach-O test-symbol discovery (`FEAT-S-DX` / Wave S)

/// Kind of test symbol discovered in-process from a Mach-O `.xctest` binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestSymbolKind {
    ObjcXCTest,
    SwiftXCTest,
    SwiftTesting,
}

/// One test case discovered directly from a Mach-O binary without booting a simulator.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredTest {
    pub class: String,
    pub name: String,
    pub kind: TestSymbolKind,
}

/// Output of in-process Mach-O test-symbol discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredTests {
    pub tests: Vec<DiscoveredTest>,
    pub has_swift_testing_section: bool,
}

/// Reads a Swift 5 length-prefixed identifier (`<decimal-len><ident>`) at the start of `s`.
fn take_swift_ident(s: &str) -> Option<(&str, &str)> {
    let digit_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_end == 0 {
        return None;
    }
    let len: usize = s[..digit_end].parse().ok()?;
    if len == 0 {
        return None;
    }
    let rest = &s[digit_end..];
    if rest.len() < len || !rest.is_char_boundary(len) {
        return None;
    }
    Some((&rest[..len], &rest[len..]))
}

/// Parses a Swift 5 mangled XCTest method symbol of the form
/// `_$s<len><Module><len><Class>C<len><testMethod>yy[Ya][K]F` -> `(module, class, method)`.
/// Skips `@objc` thunks (`...FTo`) and methods with parameters.
pub fn parse_swift_xctest_symbol(sym: &str) -> Option<(String, String, String)> {
    let body = sym.strip_prefix("_$s").or_else(|| sym.strip_prefix("$s"))?;
    let (module, rest) = take_swift_ident(body)?;
    let (class_name, rest) = take_swift_ident(rest)?;
    let rest = rest.strip_prefix('C')?;
    let (method, suffix) = take_swift_ident(rest)?;
    if !method.starts_with("test") || method.len() <= 4 {
        return None;
    }
    if !method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    if matches!(suffix, "yyF" | "yyKF" | "yyYaF" | "yyYaKF") {
        Some((module.to_string(), class_name.to_string(), method.to_string()))
    } else {
        None
    }
}

/// Parses a Swift Testing container/entry symbol (`__$test_container__`) when emitted in `LC_SYMTAB`.
fn parse_swift_testing_symbol(sym: &str) -> Option<(String, String)> {
    let body = sym.strip_prefix("_$s").or_else(|| sym.strip_prefix("$s"))?;
    let (module, rest) = take_swift_ident(body)?;
    let marker = "__$test_container__";
    let idx = rest.find(marker)?;
    // Try extracting an enclosing type before the marker; otherwise fall back to the module name.
    let prefix = &rest[..idx];
    let suite = take_swift_ident(prefix).map(|(id, _)| id).filter(|id| !id.is_empty()).unwrap_or(module);
    let after = &rest[idx + marker.len()..];
    let func = take_swift_ident(after)
        .map(|(id, _)| id)
        .or_else(|| {
            let trimmed = after.trim_start_matches(|c: char| !c.is_ascii_alphabetic() && c != '_');
            let end = trimmed.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
            (end > 0).then_some(&trimmed[..end])
        })?;
    Some((suite.to_string(), format!("{func}()")))
}

/// Scans a Mach-O binary slice (thin 64-bit or Fat/Universal arm64 slice) in-process and discovers
/// Objective-C XCTest methods, Swift XCTest methods, and Swift Testing metadata/symbols without
/// launching a simulator process. Fully bounds-checked against truncated or malformed binaries.
pub fn discover_macho_tests(bytes: &[u8]) -> DiscoveredTests {
    let (base, size) = crate::macho::arm64_slice(bytes).unwrap_or((0, bytes.len()));
    let Some(end) = base.checked_add(size) else { return DiscoveredTests::default() };
    let Some(slice) = bytes.get(base..end) else { return DiscoveredTests::default() };
    if slice.len() < 32 || crate::macho::le32(slice, 0) != Some(crate::macho::MH_MAGIC_64) {
        return DiscoveredTests::default();
    }
    let Some(ncmds) = crate::macho::le32(slice, 16) else { return DiscoveredTests::default() };

    let mut has_swift_testing_section = false;
    let mut o = 32usize;
    for _ in 0..ncmds {
        let (Some(cmd), Some(cmdsize)) = (
            crate::macho::le32(slice, o),
            crate::macho::le32(slice, o + 4).map(|v| v as usize),
        ) else {
            break;
        };
        if cmdsize < 8 {
            break;
        }
        let Some(next_o) = o.checked_add(cmdsize) else { break };
        if next_o > slice.len() {
            break;
        }
        // LC_SEGMENT_64 (0x19): inspect section_64 headers (80 bytes each starting at o + 72)
        if cmd == 0x19 && cmdsize >= 72 {
            let nsects = crate::macho::le32(slice, o + 64).unwrap_or(0) as usize;
            for s in 0..nsects {
                let Some(so) = s.checked_mul(80).and_then(|d| o.checked_add(72)?.checked_add(d)) else { break };
                if so.checked_add(80).is_none_or(|x| x > next_o) {
                    break;
                }
                if let Some(sect_raw) = slice.get(so..so + 16) {
                    let sect_name = sect_raw.split(|b| *b == 0).next().unwrap_or(b"");
                    if sect_name == b"__swift5_tests" {
                        has_swift_testing_section = true;
                    }
                }
            }
        }
        o = next_o;
    }

    let (_, syms) = parse_macho_syms(bytes);
    let mut seen: std::collections::BTreeMap<(String, String), DiscoveredTest> = std::collections::BTreeMap::new();
    for (_, name) in &syms {
        // 1. Objective-C XCTest: `-[ClassName testFoo]` (0-arg test methods only, no ':')
        if let Some((cls, method)) = super::objc_test(name) {
            if method.starts_with("test")
                && method.len() > 4
                && !method.contains(':')
                && !seen.contains_key(&(cls.clone(), format!("{method}()")))
            {
                seen.entry((cls.clone(), method.clone())).or_insert(DiscoveredTest {
                    class: cls,
                    name: method,
                    kind: TestSymbolKind::ObjcXCTest,
                });
            }
            continue;
        }
        // 2. Swift XCTest: `_$s<M><C>C<testFoo>yy[Ya][K]F`
        if let Some((_module, cls, method)) = parse_swift_xctest_symbol(name) {
            let display = format!("{method}()");
            // Prefer SwiftXCTest entry if an ObjC symbol with the same bare name was not already present,
            // or normalize duplicates against bare ObjC method names.
            seen.remove(&(cls.clone(), method.clone()));
            seen.entry((cls.clone(), display.clone())).or_insert(DiscoveredTest {
                class: cls,
                name: display,
                kind: TestSymbolKind::SwiftXCTest,
            });
            continue;
        }
        // 3. Swift Testing container symbols
        if let Some((suite, func)) = parse_swift_testing_symbol(name) {
            seen.entry((suite.clone(), func.clone())).or_insert(DiscoveredTest {
                class: suite,
                name: func,
                kind: TestSymbolKind::SwiftTesting,
            });
        }
    }

    DiscoveredTests {
        tests: seen.into_values().collect(),
        has_swift_testing_section,
    }
}

/// Reads `binary` from disk and runs [`discover_macho_tests`].
pub fn discover_binary_tests(binary: &Path) -> anyhow::Result<DiscoveredTests> {
    let bytes = std::fs::read(binary)?;
    Ok(discover_macho_tests(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(HashMap<(String, i64), Loc>, HashMap<i64, String>, Mutex<Vec<(String, Vec<i64>)>>);

    impl Sym for Fake {
        fn symbolize(&self, b: &Path, offs: &[i64]) -> Vec<Option<Loc>> {
            self.2.lock().unwrap().push((super::super::file_name(b), offs.to_vec()));
            offs.iter().map(|o| self.0.get(&(super::super::file_name(b), *o)).cloned()).collect()
        }
        fn names(&self, b: &Path, offs: &[i64]) -> Vec<Option<String>> {
            self.2.lock().unwrap().push((format!("names:{}", super::super::file_name(b)), offs.to_vec()));
            offs.iter().map(|o| self.1.get(o).cloned()).collect()
        }
        fn demangle(&self, names: &[String]) -> HashMap<String, String> {
            names.iter().map(|n| (n.clone(), format!("dm({n})"))).collect()
        }
    }

    /// row 15: the frame Xcode shows of an inlining chain
    #[test]
    fn source_frames() {
        let macro_ = "/tmp/swift-generated-sources/@__swiftmacro_10GammaTests0021GammaTestsswift_IfFDefMX6_49_6expectfMf_.swift";
        let c = |v: Value| v.as_array().unwrap().clone();
        assert_eq!(
            source_frame(&c(json!([{"FunctionName": "m", "FileName": macro_, "Line": 1}, {"FunctionName": "f", "FileName": "/p/G.swift", "Line": 7}]))),
            Some(("/p/G.swift".into(), 7, "f".into()))
        );
        assert_eq!(source_frame(&c(json!([{"FunctionName": "c", "FileName": macro_, "Line": 1}]))), None);
        assert_eq!(source_frame(&c(json!([{"FunctionName": "t", "FileName": "/<compiler-generated>", "Line": 0}]))), None);
        assert_eq!(source_frame(&c(json!([{"FunctionName": "t", "FileName": "/p/x.swift", "Line": 0}]))), Some(("/p/x.swift".into(), 0, "t".into())));
        assert_eq!(
            source_frame(&c(json!([{"FunctionName": "i", "FileName": "/p/h.h", "Line": 0}, {"FunctionName": "t", "FileName": "/p/x.swift", "Line": 9}]))),
            Some(("/p/x.swift".into(), 9, "t".into()))
        );
    }

    /// rows 13, 15, 16: stacks symbolicated per image, return addresses one back, the UI runner's frames by symbol
    #[test]
    fn stacks_and_throws() {
        let d = std::env::temp_dir().join(format!("xct-sym-{}", std::process::id()));
        let app = d.join("UITests-Runner.app");
        let b = app.join("PlugIns/DeltaTests.xctest/DeltaTests");
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        for f in [b.clone(), app.join("UITests-Runner"), d.join("XCTestCore")] {
            std::fs::write(&f, "").unwrap();
        }
        let dv = |p: &Path| json!(super::super::dv(p));
        let sym = Fake(
            [(("DeltaTests".into(), 0x10), ("/p/D.swift".into(), 66, "oops".into())), (("DeltaTests".into(), 0x1f), ("/p/D.swift".into(), 62, "thrown".into()))].into(),
            [(0x1df1, "_XCTRunnerRunTests".to_string())].into(),
            Mutex::new(vec![]),
        );
        let frames = vec![
            json!([dv(&d.join("XCTestCore")), 100, 5000]),
            json!([dv(&b), 0x10, 6000]),
            json!([dv(&b), 0x20, 7000]),
            json!([dv(&app.join("UITests-Runner")), 0x1df2, 0x101df2]),
            json!([null, 9, 9]),
        ];
        let st = &call_stacks(std::slice::from_ref(&frames), None, &sym)[0];
        assert_eq!(
            st.iter().map(|f| (f.address, f.symbol.clone(), f.line)).collect::<Vec<_>>(),
            vec![
                (Some(5000), None, None),
                (Some(5999), None, None),
                (Some(6999), Some("dm(thrown)".into()), Some(62)),
                (Some(0x101df1), Some("dm(_XCTRunnerRunTests)".into()), None),
                (Some(8), None, None)
            ]
        );
        assert!(symbolicated(st) && !symbolicated(&st[3..]));
        assert_eq!(sym.2.lock().unwrap()[0], ("DeltaTests".to_string(), vec![0xf, 0x1f]));
        assert_eq!(throw_location(&frames, None, &sym), Some(("/p/D.swift".into(), 62)));
        assert_eq!(throw_location(&frames[..1], None, &sym), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn symbolize_args_includes_text_vmaddr_and_default_arch() {
        let d = std::env::temp_dir().join(format!("xct-sym-vmaddr-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let make_bin = |vmaddr: u64, filetype: u32| -> Vec<u8> {
            let mut b = vec![0u8; 128];
            b[0..4].copy_from_slice(&crate::macho::MH_MAGIC_64.to_le_bytes());
            b[4..8].copy_from_slice(&crate::macho::CPU_TYPE_ARM64.to_le_bytes());
            b[12..16].copy_from_slice(&filetype.to_le_bytes());
            b[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
            b[32..36].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
            b[36..40].copy_from_slice(&72u32.to_le_bytes());
            b[40..46].copy_from_slice(b"__TEXT");
            b[56..64].copy_from_slice(&vmaddr.to_le_bytes());
            b
        };
        let app = d.join("HostApp");
        let xct = d.join("UnitTests");
        std::fs::write(&app, make_bin(0x1_0000_0000, crate::macho::MH_EXECUTE)).unwrap();
        std::fs::write(&xct, make_bin(0, crate::macho::MH_BUNDLE)).unwrap();

        let app_args = symbolize_args(&app, text_vmaddr(&app), Some(Path::new("/tmp/HostApp.dSYM")), &[0x4000]);
        assert!(app_args.contains(&"--default-arch=arm64".to_string()));
        assert!(app_args.contains(&"0x100004000".to_string()), "expected text_vmaddr + offset, got {app_args:?}");

        let xct_args = symbolize_args(&xct, text_vmaddr(&xct), None, &[0x4000]);
        assert!(xct_args.contains(&"--default-arch=arm64".to_string()));
        assert!(xct_args.contains(&"0x4000".to_string()), "expected raw offset for MH_BUNDLE, got {xct_args:?}");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn zero_offset_and_embedded_framework_throw_location() {
        let d = std::env::temp_dir().join(format!("xct-sym-fw-{}", std::process::id()));
        let bundle = d.join("FooTests.xctest");
        let helper = bundle.join("Frameworks/Helper.framework/Helper");
        let main_bin = bundle.join("FooTests");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "").unwrap();
        std::fs::write(&main_bin, "").unwrap();
        let dv = |p: &Path| json!(super::super::dv(p));
        let sym = Fake(
            [(("FooTests".into(), 0x1f), ("/p/FooTests.swift".into(), 42, "testThrow".into()))].into(),
            HashMap::new(),
            Mutex::new(vec![]),
        );
        // Frame 0 is a stripped embedded helper inside .xctest/Frameworks/; frame 1 has offset 0 (must not underflow to -1);
        // frame 2 is the real .xctest binary.
        let frames = vec![
            json!([dv(&helper), 0x10, 0x1010]),
            json!([dv(&main_bin), 0, 0]),
            json!([dv(&main_bin), 0x20, 0x2020]),
        ];
        assert_eq!(throw_location(&frames, None, &sym), Some(("/p/FooTests.swift".into(), 42)));
        let st = &call_stacks(std::slice::from_ref(&frames), None, &sym)[0];
        assert_eq!(st[1].address, Some(0));
        assert_eq!(st[2].line, Some(42));
        // Ensure zero offset was never decremented to -1 when passed to symbolize.
        let recorded = sym.2.lock().unwrap();
        assert!(!recorded.iter().any(|(_, offs)| offs.contains(&-1)), "unexpected -1 offset: {recorded:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn malformed_macho_and_cyclic_export_trie_never_panic() {
        // Non-Mach-O magic
        assert_eq!(parse_macho_syms(b"not-a-macho-at-all-0123456789abcdef"), (0, vec![]));
        // Zero cmdsize with huge ncmds must stop immediately without looping/panicking
        let mut zero_cs = vec![0u8; 64];
        zero_cs[0..4].copy_from_slice(&crate::macho::MH_MAGIC_64.to_le_bytes());
        zero_cs[4..8].copy_from_slice(&crate::macho::CPU_TYPE_ARM64.to_le_bytes());
        zero_cs[16..20].copy_from_slice(&10_000u32.to_le_bytes());
        assert_eq!(parse_macho_syms(&zero_cs), (0, vec![]));
        // Out-of-bounds string table offset must be skipped cleanly
        let mut bad_str = vec![0u8; 96];
        bad_str[0..4].copy_from_slice(&crate::macho::MH_MAGIC_64.to_le_bytes());
        bad_str[4..8].copy_from_slice(&crate::macho::CPU_TYPE_ARM64.to_le_bytes());
        bad_str[16..20].copy_from_slice(&1u32.to_le_bytes());
        bad_str[32..36].copy_from_slice(&2u32.to_le_bytes()); // LC_SYMTAB
        bad_str[36..40].copy_from_slice(&24u32.to_le_bytes());
        bad_str[40..44].copy_from_slice(&64u32.to_le_bytes()); // symoff
        bad_str[44..48].copy_from_slice(&1u32.to_le_bytes());  // nsyms
        bad_str[48..52].copy_from_slice(&90u32.to_le_bytes()); // stroff
        bad_str[64..68].copy_from_slice(&9999u32.to_le_bytes()); // huge strx
        bad_str[68] = 0x0f;
        bad_str[69] = 1;
        bad_str[72..80].copy_from_slice(&0x1000u64.to_le_bytes());
        assert_eq!(parse_macho_syms(&bad_str), (0, vec![]));

        // Export trie missing NUL terminator on edge
        assert!(parse_export_trie(0x1000, &[0, 2, b'a', b'b', b'c']).is_empty());
        // Cyclic export trie: node 0 -> edge "a" -> node 5 -> edge "b" -> node 5 (self-loop) & node 0
        let cyclic = [
            0u8, 1, b'a', 0, 5, // node 0: ts=0, 1 child "a" -> offset 5
            0u8, 1, b'b', 0, 5, // node 5: ts=0, 1 child "b" -> offset 5 (cycle)
        ];
        assert!(parse_export_trie(0x1000, &cyclic).is_empty());
        // Valid export trie still parses
        let valid = [
            0u8, 1, b'_', b'f', 0, 6, // node 0 -> "_f" at offset 6
            2u8, 0, 0x20, 0,          // node 6: ts=2, flags=0, addr=0x20, 0 children
        ];
        assert_eq!(parse_export_trie(0x1000, &valid), vec![(0x1020, "_f".to_string())]);
    }

    fn build_synthetic_test_macho(syms: &[&str], with_swift5_tests: bool) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let mut strx = Vec::with_capacity(syms.len());
        for s in syms {
            strx.push(strtab.len() as u32);
            strtab.extend_from_slice(s.as_bytes());
            strtab.push(0);
        }
        let seg_cmd_size: u32 = if with_swift5_tests { 72 + 80 } else { 72 };
        let symtab_cmd_size: u32 = 24;
        let sizeofcmds = seg_cmd_size + symtab_cmd_size;
        let symoff = 32 + sizeofcmds;
        let stroff = symoff + (syms.len() as u32) * 16;

        let mut b = Vec::new();
        // mach_header_64 (32 bytes)
        b.extend_from_slice(&crate::macho::MH_MAGIC_64.to_le_bytes());
        b.extend_from_slice(&crate::macho::CPU_TYPE_ARM64.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        b.extend_from_slice(&crate::macho::MH_BUNDLE.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        b.extend_from_slice(&sizeofcmds.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // flags
        b.extend_from_slice(&0u32.to_le_bytes()); // reserved

        // LC_SEGMENT_64 (__TEXT)
        let mut seg = vec![0u8; seg_cmd_size as usize];
        seg[0..4].copy_from_slice(&0x19u32.to_le_bytes());
        seg[4..8].copy_from_slice(&seg_cmd_size.to_le_bytes());
        seg[8..14].copy_from_slice(b"__TEXT");
        if with_swift5_tests {
            seg[64..68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
            seg[72..72 + 14].copy_from_slice(b"__swift5_tests");
            seg[88..94].copy_from_slice(b"__TEXT");
        }
        b.extend_from_slice(&seg);

        // LC_SYMTAB (24 bytes)
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&symtab_cmd_size.to_le_bytes());
        b.extend_from_slice(&symoff.to_le_bytes());
        b.extend_from_slice(&(syms.len() as u32).to_le_bytes());
        b.extend_from_slice(&stroff.to_le_bytes());
        b.extend_from_slice(&(strtab.len() as u32).to_le_bytes());

        // nlist_64 entries (16 bytes each)
        for (i, sx) in strx.into_iter().enumerate() {
            b.extend_from_slice(&sx.to_le_bytes());
            b.push(0x0f); // N_SECT | N_EXT
            b.push(1); // n_sect = 1
            b.extend_from_slice(&0u16.to_le_bytes());
            b.extend_from_slice(&(0x1000u64 + (i as u64) * 16).to_le_bytes());
        }
        b.extend_from_slice(&strtab);
        b
    }

    #[test]
    fn discover_macho_tests_extracts_objc_swift_and_swift_testing() {
        let thin = build_synthetic_test_macho(
            &[
                "-[LoginTests testValidLogin]",
                "-[LoginTests testWithArg:]",        // excluded: takes arg
                "-[LoginTests helperSetup]",         // excluded: not test*
                "_$s10MyAppTests12ProfileTestsC11testRefreshyyYaKF",
                "_$s10MyAppTests12ProfileTestsC11testRefreshyyYaKFTo", // @objc thunk skipped
                "_$s10MyAppTests10LoginTestsC14testValidLoginyyF",
                "_$s10MyAppTests9AuthSuiteV__$test_container__12checkSessionyyF",
            ],
            true,
        );
        let d = discover_macho_tests(&thin);
        assert!(d.has_swift_testing_section);
        let got: Vec<(String, String, TestSymbolKind)> = d
            .tests
            .iter()
            .map(|t| (t.class.clone(), t.name.clone(), t.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("AuthSuite".into(), "checkSession()".into(), TestSymbolKind::SwiftTesting),
                ("LoginTests".into(), "testValidLogin()".into(), TestSymbolKind::SwiftXCTest),
                ("ProfileTests".into(), "testRefresh()".into(), TestSymbolKind::SwiftXCTest),
            ]
        );

        // Wrap in a Fat/Universal Mach-O container (arm64 slice at offset 64)
        let mut fat = Vec::new();
        fat.extend_from_slice(&crate::macho::FAT_MAGIC.to_be_bytes());
        fat.extend_from_slice(&1u32.to_be_bytes()); // nfat_arch
        fat.extend_from_slice(&crate::macho::CPU_TYPE_ARM64.to_be_bytes());
        fat.extend_from_slice(&0u32.to_be_bytes()); // cpusubtype
        fat.extend_from_slice(&64u32.to_be_bytes()); // offset
        fat.extend_from_slice(&(thin.len() as u32).to_be_bytes());
        fat.extend_from_slice(&14u32.to_be_bytes()); // align
        fat.resize(64, 0);
        fat.extend_from_slice(&thin);
        assert_eq!(discover_macho_tests(&fat), d);

        // Truncated or non-Mach-O inputs never panic
        assert_eq!(discover_macho_tests(b""), DiscoveredTests::default());
        assert_eq!(discover_macho_tests(&thin[..20]), DiscoveredTests::default());
    }
}
