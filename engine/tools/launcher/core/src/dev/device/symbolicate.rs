//! An iOS .ips crash report (the JSON form: a header line, then one JSON body) printed with its frames symbolicated
//! against local Mach-O files. A frame the phone did not name resolves by its image's LC_UUID to the nearest preceding
//! code symbol of a binary (thin arm64, or any arm64 slice of a fat file), at imageOffset as given (no return-address
//! adjustment). Swift names go through swift-demangle when it is on PATH, once per name.
use crate::macho::{u32le, u64le, Fat, Header, CPU_TYPE_ARM64};
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// (image offset, name) sorted
type Symbols = Vec<(i64, String)>;

/// LC_UUID (hex) and code symbols of a thin arm64 Mach-O
fn thin(b: &[u8]) -> Option<(String, Symbols)> {
    let h = Header::parse(b)?;
    let uuid = crate::hex(&h.uuid?);
    let text = h.segments.iter().find(|s| s.name == "__TEXT").map_or(0, |s| s.vmaddr as i64);
    let mut syms = vec![];
    for i in 0..h.symtab.map_or(0, |s| s.1 as usize) {
        let (symoff, _, stroff, _) = h.symtab.unwrap();
        let Some(e) = b.get(symoff as usize + 16 * i..symoff as usize + 16 * (i + 1)) else { break };
        let (ty, sect) = (e[4], e[5] as usize);
        // defined in a section (N_SECT), not a debugger entry (N_STAB), and the section holds instructions: data
        // symbols must not shadow the nearest function
        if ty & 0x0e != 0x0e || ty & 0xe0 != 0 || sect == 0 || !h.sections.get(sect - 1).is_some_and(|s| s.is_code()) {
            continue;
        }
        let start = stroff as usize + u32le(e, 0) as usize;
        let Some(s) = b.get(start..).filter(|s| !s.is_empty()) else { continue };
        let name = String::from_utf8_lossy(&s[..memchr::memchr(0, s).unwrap_or(s.len())]);
        syms.push((u64le(e, 8) as i64 - text, name.strip_prefix('_').unwrap_or(&name).to_string()));
    }
    syms.sort();
    Some((uuid, syms))
}

/// Every arm64 slice (arm64 and arm64e) of a thin or fat Mach-O
fn slices(b: &[u8]) -> Vec<(String, Symbols)> {
    let Some(fat) = Fat::parse(b).filter(|f| !f.wide) else { return thin(b).into_iter().collect() };
    fat.archs().filter(|a| a.cputype == CPU_TYPE_ARM64).filter_map(|a| b.get(a.offset as usize..(a.offset + a.size) as usize)).filter_map(thin).collect()
}

/// A JSON value as Python's str() prints it
fn py(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        v => v.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn hex(v: i64) -> String {
    if v < 0 {
        format!("-{:#x}", v.unsigned_abs())
    } else {
        format!("{v:#x}")
    }
}

struct Resolver<'a> {
    images: Vec<&'a Map<String, Value>>,
    bins: HashMap<String, Symbols>,
    demangler: Option<PathBuf>,
    demangled: HashMap<String, String>,
}

impl Resolver<'_> {
    fn demangle(&mut self, name: &str) -> String {
        let Some(tool) = self.demangler.as_ref().filter(|_| name.contains("$s")) else { return name.into() };
        self.demangled
            .entry(name.into())
            .or_insert_with(|| {
                let out = Command::new(tool).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().and_then(|mut c| {
                    c.stdin.take().unwrap().write_all(name.as_bytes())?;
                    c.wait_with_output()
                });
                Some(out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()).filter(|s| !s.is_empty()).unwrap_or_else(|| name.into())
            })
            .clone()
    }

    /// One frame: "<image>  <symbol+offset>[ [note]]"
    fn frame(&mut self, f: &Value) -> String {
        let Some(f) = f.as_object() else { return "[unreadable frame]".into() };
        let img = f.get("imageIndex").and_then(Value::as_i64).and_then(|i| usize::try_from(i).ok()).and_then(|i| self.images.get(i).copied());
        let name = img.map_or("?".into(), |i| i.get("name").map_or("?".into(), py));
        if let Some(sym) = f.get("symbol").filter(|s| !s.is_null()) {
            return format!("{name}  {}+{}", py(sym), f.get("symbolLocation").filter(|l| !l.is_null()).map_or("?".into(), py));
        }
        let Some(img) = img else { return format!("{name}  ?") };
        let Some(off) = f.get("imageOffset").and_then(Value::as_i64) else { return format!("{name}  [unreadable imageOffset]") };
        let uuid = img.get("uuid").map_or(String::new(), py);
        let Some(syms) = self.bins.get(&uuid.replace('-', "").to_lowercase()) else {
            return format!("{name}  [no local binary for {name} {}]", img.get("uuid").map_or("?".into(), py));
        };
        match syms.iter().take_while(|(v, _)| *v <= off).last().cloned() {
            None => format!("{name}  {} [no local symbol]", hex(off)),
            Some((v, s)) => format!("{name}  {}+{} [resolved locally]", self.demangle(&s), hex(off - v)),
        }
    }
}

/// Prints REPORT with its frames resolved against BINARIES (stdout; warnings on stderr)
pub fn print(report: &Path, binaries: &[PathBuf]) -> Result<()> {
    let r = report.display();
    let text = String::from_utf8_lossy(&std::fs::read(report).with_context(|| format!("cannot read {r}"))?).into_owned();
    let (first, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let Ok(Value::Object(hdr)) = serde_json::from_str(first) else { bail!("{r}: line 1 is not JSON; not a valid .ips report") };
    let Ok(Value::Object(body)) = serde_json::from_str(rest) else { bail!("{r}: the report body after line 1 is not valid JSON (report truncated or corrupt)") };
    let get = |k: &str| hdr.get(k).map_or("?".into(), py);
    println!("App: {} {} ({})", get("app_name"), get("app_version"), get("bundleID"));
    println!("OS: {}", get("os_version"));
    if truthy(hdr.get("incident_id")) {
        println!("Incident: {}", get("incident_id"));
    }
    if let Some(exc) = body.get("exception").and_then(Value::as_object).filter(|e| !e.is_empty()) {
        let mut parts = vec![exc.get("type").map_or("?".into(), py)];
        if truthy(exc.get("signal")) {
            parts.push(format!("({})", py(&exc["signal"])));
        }
        if truthy(exc.get("subtype")) {
            parts.push(py(&exc["subtype"]));
        }
        println!("Exception: {}", parts.join(" "));
    }
    if let Some(term) = body.get("termination").and_then(Value::as_object).filter(|t| !t.is_empty()) {
        let mut line = ["namespace", "code"].iter().filter(|k| truthy(term.get(**k))).map(|k| py(&term[*k])).collect::<Vec<_>>().join(" ");
        if truthy(term.get("indicator")) {
            line += &format!(" ({})", py(&term["indicator"]));
        }
        println!("Termination: {}", if line.is_empty() { "?" } else { &line });
    }

    let mut bins = HashMap::new();
    for path in binaries {
        let found = slices(&std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?);
        if found.is_empty() {
            eprintln!("warning: {}: no arm64 Mach-O slice with LC_UUID, ignored", path.display());
        }
        for (uuid, syms) in found {
            match bins.entry(uuid) {
                std::collections::hash_map::Entry::Occupied(e) => eprintln!("warning: {}: LC_UUID {} already covered by an earlier --binary, keeping that one", path.display(), e.key()),
                std::collections::hash_map::Entry::Vacant(e) => drop(e.insert(syms)),
            }
        }
    }
    let images = body.get("usedImages").and_then(Value::as_array).map_or(vec![], |v| v.iter().filter_map(Value::as_object).collect());
    let demangler = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("swift-demangle")).find(|f| f.is_file()));
    let mut res = Resolver { images, bins, demangler, demangled: HashMap::new() };
    let empty = vec![];
    let threads = body.get("threads").and_then(Value::as_array).unwrap_or(&empty);
    let ct = match body.get("faultingThread").and_then(Value::as_i64) {
        Some(i) => Some(i),
        None => threads.iter().position(|t| truthy(t.get("triggered"))).map(|i| i as i64),
    };
    match ct {
        None => println!("Faulting thread: none of {}", threads.len()),
        Some(ct) => {
            let t = usize::try_from(ct).ok().and_then(|i| threads.get(i)).with_context(|| format!("{r}: faultingThread {ct} is not one of its {} threads", threads.len()))?;
            println!("Faulting thread: {ct} of {}", threads.len());
            for (i, f) in t.get("frames").and_then(Value::as_array).unwrap_or(&empty).iter().enumerate() {
                println!("  {i}  {}", res.frame(f));
            }
        }
    }
    if let Some(last) = body.get("lastExceptionBacktrace").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        println!("Last exception backtrace:");
        for (i, f) in last.iter().enumerate() {
            println!("  {i}  {}", res.frame(f));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thin arm64 Mach-O: __TEXT at 0x1000 with a code and a data section, LC_UUID, and symbols _a (0x1100, code),
    /// _d (0x1180, data) and _b (0x1200, code)
    fn macho() -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        let w32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        w32(&mut b, 0, 0xfeed_facf);
        w32(&mut b, 4, CPU_TYPE_ARM64);
        w32(&mut b, 16, 3);
        // LC_SEGMENT_64 __TEXT, 2 sections
        w32(&mut b, 32, 0x19);
        w32(&mut b, 36, 72 + 160);
        b[40..46].copy_from_slice(b"__TEXT");
        w64(&mut b, 56, 0x1000);
        w32(&mut b, 96, 2);
        w32(&mut b, 104 + 64, 0x8000_0400);
        // LC_UUID
        w32(&mut b, 264, 0x1b);
        w32(&mut b, 268, 24);
        b[272..288].copy_from_slice(&[0xaa; 16]);
        // LC_SYMTAB: 3 symbols at 0x200, strings at 0x300
        let st = 288;
        w32(&mut b, st, 0x2);
        w32(&mut b, st + 4, 24);
        w32(&mut b, st + 8, 0x200);
        w32(&mut b, st + 12, 3);
        w32(&mut b, st + 16, 0x300);
        b[0x300..0x30a].copy_from_slice(b"\0_a\0_d\0_b\0");
        for (i, (strx, sect, v)) in [(1u32, 1u8, 0x1100u64), (4, 2, 0x1180), (7, 1, 0x1200)].into_iter().enumerate() {
            let e = 0x200 + 16 * i;
            w32(&mut b, e, strx);
            b[e + 4] = 0x0f;
            b[e + 5] = sect;
            w64(&mut b, e + 8, v);
        }
        b
    }

    #[test]
    fn resolves_by_uuid_to_code_symbols() {
        let (uuid, syms) = thin(&macho()).unwrap();
        assert_eq!(uuid, "aa".repeat(16));
        // the data symbol _d is not a candidate
        assert_eq!(syms, vec![(0x100, "a".to_string()), (0x200, "b".to_string())]);
        let img = serde_json::json!({"name": "App", "uuid": "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA"});
        let other = serde_json::json!({"name": "Lib", "uuid": "00"});
        let mut r = Resolver { images: vec![img.as_object().unwrap(), other.as_object().unwrap()], bins: [(uuid, syms)].into(), demangler: None, demangled: HashMap::new() };
        let f = |r: &mut Resolver, v: serde_json::Value| r.frame(&v);
        assert_eq!(f(&mut r, serde_json::json!({"imageIndex": 0, "imageOffset": 0x1c0})), "App  a+0xc0 [resolved locally]");
        assert_eq!(f(&mut r, serde_json::json!({"imageIndex": 0, "imageOffset": 0x200})), "App  b+0x0 [resolved locally]");
        assert_eq!(f(&mut r, serde_json::json!({"imageIndex": 0, "imageOffset": 0x10})), "App  0x10 [no local symbol]");
        assert_eq!(f(&mut r, serde_json::json!({"imageIndex": 1, "imageOffset": 4})), "Lib  [no local binary for Lib 00]");
        assert_eq!(f(&mut r, serde_json::json!({"imageIndex": 1, "symbol": "main", "symbolLocation": 8})), "Lib  main+8");
        assert_eq!(f(&mut r, serde_json::json!(3)), "[unreadable frame]");
        // a fat file: its arm64 slice
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1];
        fat.extend(CPU_TYPE_ARM64.to_be_bytes());
        fat.extend([0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0, 4, 0, 0, 0, 0, 14]);
        fat.resize(0x1000, 0);
        fat.extend(macho());
        assert_eq!(slices(&fat).len(), 1);
    }
}
