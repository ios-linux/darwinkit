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

impl Sym for Llvm {
    fn symbolize(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<Loc>> {
        if offsets.is_empty() || super::llvm_tool("llvm-symbolizer").is_none() {
            return vec![None; offsets.len()];
        }
        let mut a = vec!["--obj".into(), binary.display().to_string(), "--output-style=JSON".into(), "--functions=linkage".into()];
        if let Some(d) = self.dsym_of(binary) {
            a.extend(["--dsym-hint".into(), d.display().to_string()]);
        }
        a.extend(offsets.iter().map(|o| format!("0x{o:x}")));
        let mut out: Vec<Option<Loc>> = Self::run(&a).iter().take(offsets.len()).map(|e| source_frame(e["Symbol"].as_array().map(Vec::as_slice).unwrap_or(&[]))).collect();
        out.resize(offsets.len(), None);
        out
    }

    fn names(&self, binary: &Path, offsets: &[i64]) -> Vec<Option<String>> {
        if offsets.is_empty() {
            return vec![];
        }
        let base = text_vmaddr(binary) as i64;
        let mut a = vec!["--obj".into(), binary.display().to_string(), "--default-arch=arm64".into(), "--output-style=JSON".into(), "--functions=linkage".into()];
        a.extend(offsets.iter().map(|o| format!("0x{:x}", base + o)));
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
                want.entry(p.unwrap()).or_default().insert(off - (i > 0) as i64);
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
                        let k = (p.clone(), off - (i > 0) as i64);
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
    let mine: Vec<(usize, String, i64)> = frames
        .iter()
        .enumerate()
        .filter_map(|(i, fr)| {
            let (p, off, _) = frame_parts(fr);
            in_test_bundle(&p).then(|| (i, p.unwrap(), off))
        })
        .collect();
    let binary = mine.first()?.1.clone();
    let offs: Vec<i64> = mine.iter().filter(|x| x.1 == binary).map(|(i, _, off)| off - (*i > 0) as i64).collect();
    let syms = sym.symbolize(Path::new(&binary), &offs);
    if let Some(s) = syms.iter().flatten().find(|s| !s.0.is_empty() && s.1 != 0) {
        return Some((absolute(&s.0, products), s.1));
    }
    syms.iter().flatten().find(|s| !s.0.is_empty()).map(|s| (absolute(&s.0, products), 0))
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

/// A Mach-O's defined section symbols
fn macho_syms(path: &str) -> Syms {
    static CACHE: LazyLock<Mutex<HashMap<String, Syms>>> = LazyLock::new(Default::default);
    if let Some(r) = CACHE.lock().unwrap().get(path) {
        return r.clone();
    }
    let r = (|| {
        let b = std::fs::read(path).ok()?;
        let (base, _) = crate::macho::arm64_slice(&b).or(Some((0, b.len())))?;
        let u32le = |o: usize| b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap()));
        let mut o = base + 32;
        let (mut text, mut syms) = (0, vec![]);
        for _ in 0..u32le(base + 16)? {
            let (c, cs) = (u32le(o)?, u32le(o + 4)? as usize);
            if c == 0x19 && b.get(o + 8..o + 24)?.split(|x| *x == 0).next() == Some(b"__TEXT") {
                text = u64::from_le_bytes(b.get(o + 24..o + 32)?.try_into().ok()?);
            }
            if c == 2 {
                let (so, ns, stro) = (u32le(o + 8)? as usize, u32le(o + 12)? as usize, u32le(o + 16)? as usize);
                for k in 0..ns {
                    let e = base + so + 16 * k;
                    let (sx, ty, sect) = (u32le(e)? as usize, *b.get(e + 4)?, *b.get(e + 5)?);
                    let v = u64::from_le_bytes(b.get(e + 8..e + 16)?.try_into().ok()?);
                    if sect != 0 && ty & 0xe0 == 0 && v != 0 {
                        let a = base + stro + sx;
                        let end = b[a..].iter().position(|x| *x == 0).map_or(b.len(), |x| a + x);
                        syms.push((v, String::from_utf8_lossy(&b[a..end]).into_owned()));
                    }
                }
            }
            o += cs;
        }
        syms.sort();
        Some((text, syms))
    })()
    .unwrap_or_default();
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

/// An image's exports (its export trie) and function starts (LC_FUNCTION_STARTS: ULEB deltas from __TEXT) in the
/// dyld shared cache
fn cache_image_symbols(cache: &crate::dyldcache::Cache, mh: u64) -> CacheSyms {
    let Some(head) = cache.read(mh, 32) else { return Default::default() };
    let (ncmds, sz) = (u32::from_le_bytes(head[16..20].try_into().unwrap()), u32::from_le_bytes(head[20..24].try_into().unwrap()) as usize);
    let Some(cmds) = cache.read(mh + 32, sz) else { return Default::default() };
    let u32le = |o: usize| u32::from_le_bytes(cmds[o..o + 4].try_into().unwrap());
    let u64le = |o: usize| u64::from_le_bytes(cmds[o..o + 8].try_into().unwrap());
    let (mut off, mut le, mut text, mut fs, mut tr) = (0, None, None, None, None);
    for _ in 0..ncmds {
        if off + 8 > cmds.len() {
            break;
        }
        let (c, cs) = (u32le(off), u32le(off + 4) as usize);
        if c == 0x19 {
            let name = cmds[off + 8..off + 24].split(|x| *x == 0).next().unwrap_or(b"");
            let (vm, fo) = (u64le(off + 24), u64le(off + 40));
            if name == b"__LINKEDIT" {
                le = Some(vm.wrapping_sub(fo));
            }
            if name == b"__TEXT" {
                text = Some(vm);
            }
        }
        if c == 0x26 {
            fs = Some((u32le(off + 8) as u64, u32le(off + 12) as usize));
        }
        if c == 0x80000033 {
            tr = Some((u32le(off + 8) as u64, u32le(off + 12) as usize));
        }
        off += cs;
    }
    let uleb = |b: &[u8], i: &mut usize| -> u64 {
        let (mut v, mut s) = (0u64, 0);
        while let Some(&c) = b.get(*i) {
            *i += 1;
            v |= ((c & 0x7f) as u64) << s;
            s += 7;
            if c < 0x80 || s > 63 {
                break;
            }
        }
        v
    };
    let mut starts = vec![];
    if let (Some(fs), Some(le), Some(text)) = (fs, le, text) {
        if let Some(b) = cache.read(le + fs.0, fs.1) {
            let (mut i, mut a) = (0, text);
            while i < b.len() {
                let v = uleb(b, &mut i);
                if v == 0 {
                    break;
                }
                a += v;
                starts.push(a);
            }
        }
    }
    let mut ex = vec![];
    if let (Some(tr), Some(le)) = (tr, le) {
        if let Some(b) = cache.read(le + tr.0, tr.1) {
            let mut stack = vec![(0usize, String::new())];
            while let Some((node, pre)) = stack.pop() {
                let mut i = node;
                let ts = uleb(b, &mut i) as usize;
                if ts != 0 {
                    let mut j = i;
                    let fl = uleb(b, &mut j);
                    if fl & 3 == 0 && fl & 8 == 0 {
                        ex.push((mh + uleb(b, &mut j), pre.clone()));
                    }
                }
                let mut k = i + ts;
                let Some(&n) = b.get(k) else { continue };
                k += 1;
                for _ in 0..n {
                    let e = b[k..].iter().position(|x| *x == 0).map_or(b.len(), |x| k + x);
                    let s = String::from_utf8_lossy(&b[k..e]).into_owned();
                    k = e + 1;
                    let o = uleb(b, &mut k) as usize;
                    if o != 0 && o < b.len() {
                        stack.push((o, format!("{pre}{s}")));
                    }
                }
            }
        }
    }
    ex.sort();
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
}
