//! The PATH shims: Mac programs that build scripts run by name, answered on Linux. Each is an `x86sim tool` whose
//! wrapper setup puts in a shim dir (tools.rs):
//!   - shims/cocoapods (CocoaPods runs, xcbuild's script phases, Swift Build's): plutil, ditto, command, codesign
//!     (sweetpad's when Swift Build is installed);
//!   - shims/flutter (after those; also Flutter's builds): strip and install_name_tool (LLVM's, then the __LINKEDIT
//!     string pool padded as dyld wants), clang-darwin.d/clang (the toolchain's clang linking with the SDK's ld64.lld),
//!     dsymutil, ld, lipo, otool, codesign (nothing: xtool signs the finished app), xcodebuild (-version from the
//!     SDK; builds go to xcbuild).
use super::tools;
use crate::macho::{le32, le64, Fat, LoadCommand, LoadCommands, MH_MAGIC_64};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// exec a program (127 when it can't run, as the shell's exec)
fn exec(prog: impl AsRef<std::ffi::OsStr>, args: &[impl AsRef<std::ffi::OsStr>]) -> Result<i32> {
    let mut cmd = Command::new(prog.as_ref());
    cmd.args(args);
    match crate::platform::exec_replace(&mut cmd) {
        Ok(rc) => Ok(rc),
        Err(e) => {
            eprintln!("{}: {e}", prog.as_ref().to_string_lossy());
            Ok(127)
        }
    }
}

/// One line to $XCRUN_SHIM_LOG, when set
pub(crate) fn log(line: &str) {
    if let Some(f) = std::env::var_os("XCRUN_SHIM_LOG").filter(|v| !v.is_empty()) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// The shim dirs a CocoaPods run and xcbuild's script phases put first on PATH: CocoaPods', then Flutter's
pub fn path_dirs() -> Vec<PathBuf> {
    ["cocoapods", "flutter"].into_iter().map(|d| shim_dir(d).unwrap_or_else(|_| tools::dirs(tools::Place::Shims(d)).remove(0))).collect()
}

/// A shim dir with its wrappers (and those of the dirs below it) written when missing
pub fn shim_dir(dir: &'static str) -> Result<PathBuf> {
    for t in tools::TOOLS {
        for p in t.places {
            if let tools::Place::Shims(d) = *p {
                if d == dir || d.strip_prefix(dir).is_some_and(|r| r.starts_with('/')) {
                    tools::write_wrapper(&tools::dirs(*p)[0], t.name)?;
                }
            }
        }
    }
    Ok(tools::dirs(tools::Place::Shims(dir)).remove(0))
}

/// The Darwin SDK bundle as the shims find it: $DARWIN_SDK_BUNDLE, else SwiftPM's in $XDG_CONFIG_HOME (~/.config),
/// else ~/.swiftpm
pub fn bundle() -> PathBuf {
    if let Some(b) = std::env::var_os("DARWIN_SDK_BUNDLE").filter(|v| !v.is_empty()) {
        return b.into();
    }
    let b = super::xdg("XDG_CONFIG_HOME", ".config").join("swiftpm/swift-sdks/darwin.artifactbundle");
    if b.is_dir() {
        b
    } else {
        super::home().join(".swiftpm/swift-sdks/darwin.artifactbundle")
    }
}

/// A program on PATH
pub fn on_path(name: &str) -> Option<PathBuf> {
    crate::platform::find_on_path(name)
}

/// The Swift toolchain's bin dir (where `swift` on PATH really is)
pub fn toolchain() -> PathBuf {
    let swift = on_path("swift").unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "swift.exe" } else { "/usr/bin/swift" }));
    let resolved = std::fs::canonicalize(&swift).unwrap_or(swift);
    #[cfg(windows)]
    let resolved = {
        let s = resolved.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{stripped}"))
        } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
            PathBuf::from(stripped)
        } else {
            resolved
        }
    };
    resolved.parent().map(Path::to_path_buf).unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------ CocoaPods'

/// codesign for CocoaPods' embed scripts (linux.rb makes them call it by name): sweetpad's when Swift Build is
/// installed, else nothing to do (Swift Build signs the app itself)
pub fn codesign(args: Vec<OsString>) -> Result<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        match super::setup::swiftbuild::sweetpad() {
            Some(sp) => {
                let real = std::fs::canonicalize(&sp).unwrap_or(sp);
                let e = Command::new(&real).arg0("codesign").args(args).exec();
                Err(e).with_context(|| real.display().to_string())
            }
            None => Ok(0),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        Ok(0)
    }
}

/// macOS has /usr/bin/command (the shell builtin as a program): Ruby's `command -v ccache` (React Native's Podfile
/// helpers) runs it without a shell
pub fn command(args: Vec<OsString>) -> Result<i32> {
    #[cfg(unix)]
    {
        exec("/bin/sh", &[vec![OsString::from("-c"), "command \"$@\"".into(), "command".into()], args].concat())
    }
    #[cfg(not(unix))]
    {
        let a = strings(args);
        if a.first().is_some_and(|x| x == "-v" || x == "-V") {
            if let Some(name) = a.get(1) {
                if let Some(p) = on_path(name) {
                    println!("{}", p.display());
                    return Ok(0);
                }
            }
            return Ok(1);
        }
        Ok(1)
    }
}

/// ditto SRC... DST (CocoaPods' "Copy generated compatibility header"): a file copied, or a directory's contents merged
/// into DST, DST's parents made; -V and the resource-fork options are ignored
pub fn ditto(args: Vec<OsString>) -> Result<i32> {
    const SKIP: &[&str] = &["-V", "-v", "--rsrc", "--norsrc", "--extattr", "--noextattr", "--qtn", "--noqtn", "--acl", "--noacl", "--keepParent", "-x", "-c", "-k"];
    let mut a: Vec<OsString> = args.into_iter().filter(|a| !a.to_str().is_some_and(|s| SKIP.contains(&s))).collect();
    if a.len() < 2 {
        eprintln!("usage: ditto SRC ... DST");
        return Ok(64);
    }
    let dst = PathBuf::from(a.pop().unwrap());
    #[cfg(unix)]
    {
        let cp = |args: &[&std::ffi::OsStr]| -> Result<i32> { Ok(Command::new("cp").args(args).status()?.code().unwrap_or(1)) };
        for src in a {
            let s = Path::new(&src);
            let rc = if s.is_dir() {
                std::fs::create_dir_all(&dst)?;
                cp(&["-a".as_ref(), s.join(".").as_os_str(), dst.join("").as_os_str()])?
            } else if dst.is_dir() {
                cp(&["-pL".as_ref(), &src, dst.join("").as_os_str()])?
            } else {
                std::fs::create_dir_all(dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
                cp(&["-pL".as_ref(), &src, dst.as_os_str()])?
            };
            if rc != 0 {
                return Ok(rc);
            }
        }
    }
    #[cfg(not(unix))]
    {
        fn copy_dir_merge(src: &Path, dst: &Path) -> Result<()> {
            std::fs::create_dir_all(dst)?;
            for e in std::fs::read_dir(src)?.flatten() {
                let s = e.path();
                let d = dst.join(e.file_name());
                if s.is_dir() {
                    copy_dir_merge(&s, &d)?;
                } else {
                    std::fs::copy(&s, &d)?;
                }
            }
            Ok(())
        }
        for src in a {
            let s = Path::new(&src);
            if s.is_dir() {
                copy_dir_merge(s, &dst)?;
            } else if dst.is_dir() {
                let target = dst.join(s.file_name().context("source has no filename")?);
                std::fs::copy(s, target)?;
            } else {
                std::fs::create_dir_all(dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
                std::fs::copy(s, &dst)?;
            }
        }
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ plutil

const PLUTIL_USAGE: &str = "plutil (x86Sim): -lint, -p, -convert xml1|binary1|json [-o out|-e ext], -extract keypath fmt [-o out] [-raw], \
-replace / -insert keypath -type value (or -bool -integer -float -string -date -data -xml -json), -remove keypath, -create xml1|binary1. \
Key paths use dots; array members are numbers.";

use super::sorted_plist as sorted;
use crate::dev::tools::strings;
use plist::Value as P;

/// Parse a property list (binary1, xml1, json, or OpenStep / .strings in UTF-8 or UTF-16 with BOM)
/// and return the value along with its detected write-back format ("binary1", "json", or "xml1").
fn parse_plist_bytes(data: &[u8]) -> Result<(P, &'static str)> {
    if data.starts_with(b"bplist") {
        let v = plist::from_bytes(data)?;
        return Ok((v, "binary1"));
    }
    if data.trim_ascii_start().first().is_some_and(|c| b"{[".contains(c)) {
        // (in the file's order; null has no plist form)
        if let Ok(v) = serde_json::from_slice::<P>(data) {
            return Ok((v, "json"));
        }
    }
    if let Ok(v) = plist::from_bytes(data) {
        return Ok((v, "xml1"));
    }
    let v = super::pbxproj::parse_openstep(data)?;
    Ok((v, "xml1"))
}

/// A plist (XML, binary, JSON, or OpenStep / .strings) file ("-": stdin) with detected write-back format
fn load_with_format(path: &str) -> Result<(P, &'static str)> {
    let data = if path == "-" {
        let mut v = vec![];
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut v)?;
        v
    } else {
        std::fs::read(path).with_context(|| path.to_string())?
    };
    parse_plist_bytes(&data).with_context(|| format!("{path}: not a property list"))
}

/// A plist (XML, binary, JSON, or OpenStep / .strings) file ("-": stdin)
fn load(path: &str) -> Result<P> {
    load_with_format(path).map(|(v, _)| v)
}

/// a plist as JSON, dictionaries in their order
struct Json<'a>(&'a P);

impl serde::Serialize for Json<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeMap, SerializeSeq};
        match self.0 {
            P::Dictionary(d) => {
                let mut m = s.serialize_map(Some(d.len()))?;
                d.iter().try_for_each(|(k, v)| m.serialize_entry(k, &Json(v)))?;
                m.end()
            }
            P::Array(a) => {
                let mut q = s.serialize_seq(Some(a.len()))?;
                a.iter().try_for_each(|v| q.serialize_element(&Json(v)))?;
                q.end()
            }
            P::Boolean(b) => s.serialize_bool(*b),
            P::Integer(i) => match i.as_signed() {
                Some(i) => s.serialize_i64(i),
                None => s.serialize_u64(i.as_unsigned().unwrap_or(0)),
            },
            P::Real(r) => s.serialize_f64(*r),
            P::String(t) => s.serialize_str(t),
            P::Date(d) => s.serialize_str(&d.to_xml_format()),
            _ => Err(S::Error::custom("invalid object in plist for destination format")),
        }
    }
}

/// str() of a scalar as Python printed it
fn scalar(v: &P) -> String {
    match v {
        P::String(s) => s.clone(),
        P::Boolean(b) => if *b { "True" } else { "False" }.into(),
        P::Integer(i) => i.to_string(),
        P::Real(r) if r.fract() == 0.0 && r.abs() < 1e16 => format!("{r:.1}"),
        P::Real(r) => r.to_string(),
        P::Date(d) => d.to_xml_format().replace('T', " ").trim_end_matches('Z').to_string(),
        // Python's bytes repr
        P::Data(d) => {
            let body: String = d
                .iter()
                .map(|&c| match c {
                    b'\\' => "\\\\".into(),
                    b'\'' => "\\'".into(),
                    b'\t' => "\\t".into(),
                    b'\n' => "\\n".into(),
                    b'\r' => "\\r".into(),
                    0x20..0x7f => (c as char).to_string(),
                    c => format!("\\x{c:02x}"),
                })
                .collect();
            format!("b'{body}'")
        }
        v => format!("{v:?}"),
    }
}

fn dump(v: &P, fmt: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    let mut out = vec![];
    match fmt {
        "json" => serde_json::to_writer(&mut out, &Json(v))?,
        // (keys sorted at every level: plistlib writes them so)
        "binary1" => plist::to_writer_binary(&mut out, &sorted(v.clone()))?,
        "xml1" => {
            plist::to_writer_xml(&mut out, &sorted(v.clone()))?;
            out.push(b'\n');
        }
        "raw" => match v {
            P::Boolean(b) => out.extend(if *b { "true" } else { "false" }.bytes()),
            P::Data(d) => out.extend(base64::engine::general_purpose::STANDARD.encode(d).bytes()),
            P::Dictionary(_) | P::Array(_) => bail!(crate::exit::Exit(1, "-raw needs a string, number, boolean, date or data value".into())),
            v => out.extend(scalar(v).bytes()),
        },
        f => bail!(crate::exit::Exit(1, format!("format {f} is not supported here"))),
    }
    Ok(out)
}

fn write(out: &str, data: &[u8], append_nl: bool) -> Result<()> {
    if out == "-" {
        let mut o = std::io::stdout().lock();
        o.write_all(data)?;
        if append_nl && !data.ends_with(b"\n") {
            o.write_all(b"\n")?;
        }
        Ok(())
    } else {
        std::fs::write(out, data).with_context(|| out.to_string())
    }
}

fn pretty(v: &P, ind: usize) -> String {
    let pad = "  ".repeat(ind);
    match v {
        P::Dictionary(d) => {
            let mut keys: Vec<&String> = d.keys().collect();
            keys.sort();
            let items: String = keys.iter().map(|k| format!("{pad}  \"{k}\" => {}\n", pretty(&d[k.as_str()], ind + 1))).collect();
            format!("{{\n{items}{pad}}}")
        }
        P::Array(a) => format!("[\n{}{pad}]", a.iter().enumerate().map(|(i, x)| format!("{pad}  {i} => {}\n", pretty(x, ind + 1))).collect::<String>()),
        P::Boolean(b) => b.to_string(),
        P::String(s) => format!("\"{s}\""),
        v => scalar(v),
    }
}

fn index(s: &str, len: usize) -> Option<usize> {
    let i: i64 = s.trim().parse().ok()?;
    let i = if i < 0 { len as i64 + i } else { i };
    (0..len as i64).contains(&i).then_some(i as usize)
}

/// The value at a dotted key path (array members by number)
fn walk<'a>(mut cur: &'a mut P, parts: &[&str]) -> Option<&'a mut P> {
    for p in parts {
        cur = match cur {
            P::Array(a) => {
                let i = index(p, a.len())?;
                &mut a[i]
            }
            P::Dictionary(d) => d.get_mut(p)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn typed(kind: &str, val: &str) -> Result<P> {
    use base64::Engine;
    Ok(match kind {
        "bool" => P::Boolean(matches!(val.to_lowercase().as_str(), "yes" | "true" | "1")),
        "integer" => P::Integer(val.trim().replace('_', "").parse::<i64>().with_context(|| format!("invalid integer {val:?}"))?.into()),
        "float" => P::Real(val.trim().parse().with_context(|| format!("invalid float {val:?}"))?),
        "string" => P::String(val.into()),
        "date" => P::Date(plist::Date::from_xml_format(val).or_else(|_| plist::Date::from_xml_format(&format!("{val}T00:00:00Z"))).map_err(|_| anyhow::anyhow!("invalid date {val:?}"))?),
        "data" => P::Data(base64::engine::general_purpose::STANDARD.decode(val.trim())?),
        "xml" => plist::from_bytes(val.as_bytes())?,
        "json" => serde_json::from_str(val)?,
        "dictionary" => P::Dictionary(Default::default()),
        "array" => P::Array(vec![]),
        k => bail!(crate::exit::Exit(1, format!("unknown type {k}"))),
    })
}

/// Takes `-o FILE` out of args
fn take_out(rest: &mut Vec<String>) -> Option<String> {
    let i = rest.iter().position(|a| a == "-o")?;
    let o = rest.get(i + 1).cloned();
    rest.drain(i..(i + 2).min(rest.len()));
    o
}

/// plutil, the subset build scripts use (Expo's autolinking, React Native's and CocoaPods' script phases)
pub fn plutil(argv: Vec<OsString>) -> Result<i32> {
    let a = strings(argv);
    let Some((cmd, args)) = a.split_first() else {
        eprintln!("{PLUTIL_USAGE}");
        return Ok(64);
    };
    let fail = |m: String| -> Result<i32> {
        eprintln!("{m}");
        Ok(1)
    };
    match cmd.as_str() {
        "-help" => println!("{PLUTIL_USAGE}"),
        "-lint" => {
            let silent = args.iter().any(|x| x == "-s");
            let mut rc = 0;
            for f in args.iter().filter(|x| *x == "-" || !x.starts_with('-')) {
                match load(f) {
                    Ok(_) => {
                        if !silent {
                            println!("{f}: OK");
                        }
                    }
                    Err(e) => {
                        println!("{f}: {}", e.root_cause());
                        rc = 1;
                    }
                }
            }
            return Ok(rc);
        }
        "-p" => {
            for f in args {
                println!("{}", pretty(&load(f)?, 0));
            }
        }
        "-create" => {
            let fmt = &args[0];
            write(args.get(1).context("-create FORMAT FILE")?, &dump(&P::Dictionary(Default::default()), fmt)?, fmt != "binary1")?;
        }
        "-convert" => {
            let fmt = args.first().context("-convert FORMAT FILE")?;
            let (mut out, mut ext, mut files) = (None, None, vec![]);
            let mut it = args[1..].iter();
            while let Some(x) = it.next() {
                match x.as_str() {
                    "-o" => out = it.next(),
                    "-e" => ext = it.next(),
                    "-r" | "-s" | "--" => {}
                    _ => files.push(x),
                }
            }
            for f in files {
                let dest = match (out, ext) {
                    (Some(o), _) => o.clone(),
                    (None, Some(e)) => format!("{}.{e}", super::xcbuild::path::splitext(f).0),
                    (None, None) => f.clone(),
                };
                write(&dest, &dump(&load(f)?, fmt)?, fmt != "binary1")?;
            }
        }
        "-extract" => {
            let [kp, fmt, ..] = args else { return fail("plutil: -extract KEYPATH FORMAT FILE".into()) };
            let mut rest: Vec<String> = args[2..].to_vec();
            let raw = rest.iter().any(|x| x == "-raw");
            rest.retain(|x| x != "-raw" && x != "-expect");
            let out = take_out(&mut rest);
            let f = rest.last().context("no file")?;
            let mut root = load(f)?;
            let parts: Vec<&str> = if kp.is_empty() { vec![] } else { kp.split('.').collect() };
            let Some(v) = walk(&mut root, &parts) else {
                return fail(format!("{f}: Could not extract value, error: No value at that key path or invalid key path: {kp}"));
            };
            let out_fmt = if raw { "raw" } else { fmt };
            write(out.as_deref().unwrap_or("-"), &dump(v, out_fmt)?, out_fmt != "binary1")?;
        }
        "-replace" | "-insert" | "-remove" => {
            let kp = args.first().context("KEYPATH")?;
            let mut rest: Vec<String> = args[1..].to_vec();
            let out = take_out(&mut rest);
            let f = rest.last().context("no file")?.clone();
            let (mut root, in_fmt) = load_with_format(&f)?;
            let parts: Vec<&str> = if kp.is_empty() { vec![] } else { kp.split('.').collect() };
            let (last, up) = parts.split_last().context("an empty key path")?;
            let parent = walk(&mut root, up).with_context(|| format!("{f}: no value at {kp}"))?;
            if cmd == "-remove" {
                match parent {
                    P::Array(a) => {
                        let i = index(last, a.len()).context("index out of range")?;
                        a.remove(i);
                    }
                    P::Dictionary(d) => {
                        d.remove(last);
                    }
                    _ => bail!("{f}: {kp}: not in a dictionary or array"),
                }
            } else {
                let val = if rest[0] == "-type" {
                    typed(rest.get(1).context("-type TYPE")?, if rest.len() > 3 { &rest[2] } else { "" })?
                } else {
                    typed(rest[0].trim_start_matches('-'), if rest.len() > 2 { &rest[1] } else { "" })?
                };
                match parent {
                    P::Array(a) => match last.trim().parse::<usize>() {
                        _ if last.is_empty() => a.push(val),
                        Ok(i) if i >= a.len() => a.push(val),
                        Ok(i) if cmd == "-insert" => a.insert(i, val),
                        Ok(i) => a[i] = val,
                        Err(e) => bail!("{f}: {last}: {e}"),
                    },
                    P::Dictionary(d) => {
                        if cmd == "-insert" && d.contains_key(last) {
                            return fail(format!("{f}: Could not modify plist, error: Value already exists at key path {kp}"));
                        }
                        d.insert(last.to_string(), val);
                    }
                    _ => bail!("{f}: {kp}: not in a dictionary or array"),
                }
            }
            write(out.as_deref().unwrap_or(&f), &dump(&root, in_fmt)?, in_fmt != "binary1")?;
        }
        c => {
            eprintln!("plutil: {c} is not supported here");
            return Ok(64);
        }
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ PlistBuddy

fn pb_parse_tokens(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = in_quote {
            if ch == '\\' && q == '"' {
                if let Some(nxt) = chars.next() {
                    buf.push(nxt);
                    continue;
                }
            }
            if ch == q {
                in_quote = None;
            } else {
                buf.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            in_quote = Some(ch);
        } else if ch == '\\' {
            if let Some(nxt) = chars.next() {
                if nxt == ':' {
                    buf.push_str("\\:");
                } else {
                    buf.push(nxt);
                }
            }
        } else if ch.is_whitespace() {
            if !buf.is_empty() {
                tokens.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() || in_quote.is_some() {
        tokens.push(buf);
    }
    tokens
}

fn pb_split_entry(entry: &str) -> Vec<String> {
    if entry.is_empty() || entry == ":" {
        return Vec::new();
    }
    let s = entry.strip_prefix(':').unwrap_or(entry);
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&':') {
            chars.next();
            buf.push(':');
        } else if ch == ':' {
            parts.push(std::mem::take(&mut buf));
        } else {
            buf.push(ch);
        }
    }
    parts.push(buf);
    parts
}

fn pb_typed(kind: &str, raw: Option<&str>) -> Result<P> {
    let val = raw.unwrap_or("");
    match kind.to_ascii_lowercase().as_str() {
        "dict" | "dictionary" => Ok(P::Dictionary(Default::default())),
        "array" => Ok(P::Array(Vec::new())),
        "string" => Ok(P::String(val.to_string())),
        "bool" => Ok(P::Boolean(matches!(val.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))),
        "integer" => {
            if raw.is_none() {
                Ok(P::Integer(0i64.into()))
            } else {
                typed("integer", val)
            }
        }
        "real" | "float" => {
            if raw.is_none() {
                Ok(P::Real(0.0))
            } else {
                typed("float", val)
            }
        }
        "data" => {
            if raw.is_none() {
                Ok(P::Data(Vec::new()))
            } else {
                typed("data", val).or_else(|_| Ok(P::Data(val.as_bytes().to_vec())))
            }
        }
        "date" => {
            if raw.is_none() {
                Ok(P::Date(plist::Date::from(std::time::SystemTime::now())))
            } else {
                typed("date", val)
            }
        }
        other => typed(other, val),
    }
}

fn pb_coerce_existing(existing: &P, raw: &str) -> Result<P> {
    match existing {
        P::Boolean(_) => pb_typed("bool", Some(raw)),
        P::Integer(_) => pb_typed("integer", Some(raw)),
        P::Real(_) => pb_typed("real", Some(raw)),
        P::Data(_) => pb_typed("data", Some(raw)),
        P::Date(_) => pb_typed("date", Some(raw)),
        _ => Ok(P::String(raw.to_string())),
    }
}

fn pb_plain(v: &P, ind: usize) -> String {
    let pad = " ".repeat(ind);
    match v {
        P::Dictionary(d) => {
            let mut out = String::from("Dict {\n");
            for (k, val) in d.iter() {
                out.push_str(&format!("{pad}    {k} = {}\n", pb_plain(val, ind + 4)));
            }
            out.push_str(&format!("{pad}}}"));
            out
        }
        P::Array(a) => {
            let mut out = String::from("Array {\n");
            for val in a.iter() {
                out.push_str(&format!("{pad}    {}\n", pb_plain(val, ind + 4)));
            }
            out.push_str(&format!("{pad}}}"));
            out
        }
        P::Boolean(b) => if *b { "true" } else { "false" }.to_string(),
        P::String(s) => s.clone(),
        P::Data(d) => String::from_utf8_lossy(d).into_owned(),
        v => scalar(v),
    }
}

/// Apple `/usr/libexec/PlistBuddy` compatible plist editor for Xcode Run Script phases.
pub fn plist_buddy(argv: Vec<OsString>) -> Result<i32> {
    let a = strings(argv);
    let mut commands: Vec<String> = Vec::new();
    let mut xml_out = false;
    let mut file_path: Option<String> = None;

    let mut i = 0;
    while i < a.len() {
        match a[i].as_str() {
            "-c" => {
                let Some(cmd) = a.get(i + 1) else {
                    eprintln!("PlistBuddy: -c requires an argument");
                    return Ok(1);
                };
                commands.push(cmd.clone());
                i += 2;
            }
            "-x" => {
                xml_out = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: PlistBuddy [-x] [-h] [-c command]... file.plist");
                return Ok(0);
            }
            s if s.starts_with('-') && s.len() > 1 && file_path.is_none() => {
                if s.contains('x') {
                    xml_out = true;
                }
                if s.contains('c') {
                    if let Some(cmd) = a.get(i + 1) {
                        commands.push(cmd.clone());
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
            s => {
                file_path = Some(s.to_string());
                i += 1;
            }
        }
    }

    let Some(path) = file_path else {
        eprintln!("Usage: PlistBuddy [-x] [-h] [-c command]... file.plist");
        return Ok(1);
    };

    let (mut root, in_fmt, existed) = match std::fs::read(&path) {
        Ok(raw) if !raw.is_empty() => {
            let (val, fmt) = parse_plist_bytes(&raw).with_context(|| format!("{path}: not a property list"))?;
            (val, fmt, true)
        }
        _ => {
            eprintln!("File Doesn't Exist, Will Create: {path}");
            (P::Dictionary(Default::default()), "xml1", false)
        }
    };

    let mut dirty = false;
    let save_file = |val: &P| -> Result<()> {
        if let Some(parent) = Path::new(&path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        write(&path, &dump(val, in_fmt)?, in_fmt != "binary1")
    };

    for raw_cmd in &commands {
        let tokens = pb_parse_tokens(raw_cmd.trim());
        if tokens.is_empty() {
            continue;
        }
        match tokens[0].to_ascii_lowercase().as_str() {
            "exit" => break,
            "save" => {
                save_file(&root)?;
                dirty = false;
            }
            "clear" => {
                let kind = tokens.get(1).map(String::as_str).unwrap_or("dict");
                root = pb_typed(kind, None)?;
                dirty = true;
            }
            "print" => {
                let entry = tokens.get(1).map(String::as_str).unwrap_or("");
                let parts = pb_split_entry(entry);
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let Some(val) = walk(&mut root, &refs) else {
                    eprintln!("Print: Entry, \"{entry}\", Does Not Exist");
                    return Ok(1);
                };
                if xml_out {
                    let bytes = dump(val, "xml1")?;
                    std::io::stdout().write_all(&bytes)?;
                } else {
                    println!("{}", pb_plain(val, 0));
                }
            }
            "add" => {
                if tokens.len() < 3 {
                    eprintln!("Add: missing arguments");
                    return Ok(1);
                }
                let entry = &tokens[1];
                let kind = &tokens[2];
                let raw_val = (tokens.len() > 3).then(|| tokens[3..].join(" "));
                let new_val = pb_typed(kind, raw_val.as_deref())?;
                let parts = pb_split_entry(entry);
                if parts.is_empty() {
                    root = new_val;
                    dirty = true;
                    continue;
                }
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let (last, up) = refs.split_last().unwrap();
                let Some(parent) = walk(&mut root, up) else {
                    eprintln!("Add: \"{entry}\" parent Does Not Exist");
                    return Ok(1);
                };
                match parent {
                    P::Dictionary(d) => {
                        if d.contains_key(*last) {
                            eprintln!("Add: \"{entry}\" Entry Already Exists");
                            return Ok(1);
                        }
                        d.insert((*last).to_string(), new_val);
                    }
                    P::Array(arr) => {
                        if last.is_empty() {
                            arr.push(new_val);
                        } else if let Ok(idx) = last.parse::<usize>() {
                            if idx >= arr.len() {
                                arr.push(new_val);
                            } else {
                                arr.insert(idx, new_val);
                            }
                        } else {
                            eprintln!("Add: \"{entry}\" invalid array index");
                            return Ok(1);
                        }
                    }
                    _ => {
                        eprintln!("Add: \"{entry}\" parent is not a container");
                        return Ok(1);
                    }
                }
                dirty = true;
            }
            "set" => {
                if tokens.len() < 2 {
                    eprintln!("Set: missing arguments");
                    return Ok(1);
                }
                let entry = &tokens[1];
                let raw_val = if tokens.len() > 2 { tokens[2..].join(" ") } else { String::new() };
                let parts = pb_split_entry(entry);
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let Some(slot) = walk(&mut root, &refs) else {
                    eprintln!("Set: Entry, \"{entry}\", Does Not Exist");
                    return Ok(1);
                };
                *slot = pb_coerce_existing(slot, &raw_val)?;
                dirty = true;
            }
            "delete" => {
                if tokens.len() < 2 {
                    eprintln!("Delete: missing entry");
                    return Ok(1);
                }
                let entry = &tokens[1];
                let parts = pb_split_entry(entry);
                if parts.is_empty() {
                    root = P::Dictionary(Default::default());
                    dirty = true;
                    continue;
                }
                let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let (last, up) = refs.split_last().unwrap();
                let Some(parent) = walk(&mut root, up) else {
                    eprintln!("Delete: Entry, \"{entry}\", Does Not Exist");
                    return Ok(1);
                };
                match parent {
                    P::Dictionary(d) => {
                        if d.remove(*last).is_none() {
                            eprintln!("Delete: Entry, \"{entry}\", Does Not Exist");
                            return Ok(1);
                        }
                    }
                    P::Array(arr) => {
                        let Some(idx) = index(last, arr.len()) else {
                            eprintln!("Delete: Entry, \"{entry}\", Does Not Exist");
                            return Ok(1);
                        };
                        arr.remove(idx);
                    }
                    _ => {
                        eprintln!("Delete: Entry, \"{entry}\", Does Not Exist");
                        return Ok(1);
                    }
                }
                dirty = true;
            }
            "copy" => {
                if tokens.len() < 3 {
                    eprintln!("Copy: missing arguments");
                    return Ok(1);
                }
                let (src_entry, dst_entry) = (&tokens[1], &tokens[2]);
                let src_parts = pb_split_entry(src_entry);
                let src_refs: Vec<&str> = src_parts.iter().map(String::as_str).collect();
                let Some(cloned) = walk(&mut root, &src_refs).cloned() else {
                    eprintln!("Copy: Entry, \"{src_entry}\", Does Not Exist");
                    return Ok(1);
                };
                let dst_parts = pb_split_entry(dst_entry);
                if dst_parts.is_empty() {
                    root = cloned;
                    dirty = true;
                    continue;
                }
                let dst_refs: Vec<&str> = dst_parts.iter().map(String::as_str).collect();
                let (last, up) = dst_refs.split_last().unwrap();
                let Some(parent) = walk(&mut root, up) else {
                    eprintln!("Copy: Destination \"{dst_entry}\" parent Does Not Exist");
                    return Ok(1);
                };
                match parent {
                    P::Dictionary(d) => {
                        if d.contains_key(*last) {
                            eprintln!("Copy: \"{dst_entry}\" Entry Already Exists");
                            return Ok(1);
                        }
                        d.insert((*last).to_string(), cloned);
                    }
                    P::Array(arr) => {
                        if last.is_empty() {
                            arr.push(cloned);
                        } else if let Ok(idx) = last.parse::<usize>() {
                            if idx >= arr.len() {
                                arr.push(cloned);
                            } else {
                                arr.insert(idx, cloned);
                            }
                        } else {
                            eprintln!("Copy: \"{dst_entry}\" invalid array index");
                            return Ok(1);
                        }
                    }
                    _ => {
                        eprintln!("Copy: \"{dst_entry}\" parent is not a container");
                        return Ok(1);
                    }
                }
                dirty = true;
            }
            "merge" => {
                if tokens.len() < 2 {
                    eprintln!("Merge: missing source file");
                    return Ok(1);
                }
                let src_val = load(&tokens[1])?;
                let dst_entry = tokens.get(2).map(String::as_str).unwrap_or("");
                let dst_parts = pb_split_entry(dst_entry);
                let dst_refs: Vec<&str> = dst_parts.iter().map(String::as_str).collect();
                let Some(target) = walk(&mut root, &dst_refs) else {
                    eprintln!("Merge: Entry, \"{dst_entry}\", Does Not Exist");
                    return Ok(1);
                };
                match (target, src_val) {
                    (P::Dictionary(dst), P::Dictionary(src)) => {
                        for (k, v) in src {
                            if dst.contains_key(&k) {
                                eprintln!("Skipping duplicate key: {k}");
                            } else {
                                dst.insert(k, v);
                            }
                        }
                    }
                    (P::Array(dst), P::Array(src)) => dst.extend(src),
                    (P::Array(dst), other) => dst.push(other),
                    _ => {
                        eprintln!("Merge: cannot merge into \"{dst_entry}\"");
                        return Ok(1);
                    }
                }
                dirty = true;
            }
            other => {
                eprintln!("Unrecognized command: {other}");
                return Ok(1);
            }
        }
    }

    if dirty || !existed {
        save_file(&root)?;
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ Flutter's / LLVM's

/// Flutter ad hoc signs frameworks mid-build; xtool signs the finished app
pub fn codesign_flutter(args: Vec<OsString>) -> Result<i32> {
    log(&format!("codesign {}", strings(args).join(" ")));
    Ok(0)
}

/// The toolchain's clang, linking with the SDK bundle's ld64.lld (the toolchain's lld refuses iOS; without
/// -mlinker-version clang assumes an old linker and leaves out -platform_version)
pub fn clang(args: Vec<OsString>) -> Result<i32> {
    let ld = format!("-fuse-ld={}", bundle().join("toolset/bin/ld64.lld").display());
    exec(toolchain().join("clang"), &[vec![OsString::from(ld), "-mlinker-version=1200".into()], args].concat())
}

/// Finds a bundled sibling binary next to `canonical_current_exe()`, under `<exe_dir>/../<sub_dir>/`,
/// or inside `$X86SIM_APP/bin` (Linux AppImage).
pub fn find_bundled_binary(name: &str, extra_subdirs: &[&str]) -> Option<PathBuf> {
    let fname = format!("{name}{}", crate::platform::EXE_SUFFIX);
    if let Ok(cur) = crate::canonical_current_exe() {
        if let Some(dir) = cur.parent() {
            let direct = dir.join(&fname);
            if direct.is_file() {
                return Some(direct);
            }
            if let Some(root) = dir.parent() {
                let in_bin = root.join("bin").join(&fname);
                if in_bin.is_file() {
                    return Some(in_bin);
                }
                for sub in extra_subdirs {
                    let p = root.join(sub).join(&fname);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    if let Some(app_dir) = std::env::var_os("X86SIM_APP").filter(|v| !v.is_empty()) {
        let root = PathBuf::from(app_dir);
        let in_bin = root.join("bin").join(&fname);
        if in_bin.is_file() {
            return Some(in_bin);
        }
        for sub in extra_subdirs {
            let p = root.join(sub).join(&fname);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_llvm_tool(names: &[&str]) -> Option<PathBuf> {
    for n in names {
        if let Some(p) = on_path(n) {
            return Some(p);
        }
    }
    #[cfg(windows)]
    {
        for dir in [r"C:\Program Files\LLVM\bin", r"C:\Program Files (x86)\LLVM\bin"] {
            for n in names {
                let p = Path::new(dir).join(format!("{n}.exe"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Asset catalog compiler (`actool`): dispatches to the bundled DarwinKit `actool` binary.
pub fn actool(args: Vec<OsString>) -> Result<i32> {
    if std::env::var_os("DARWINKIT_IN_ACTOOL_SHIM").is_some() {
        eprintln!("actool: detected recursive shim invocation; bundled actool binary not found");
        return Ok(127);
    }
    let self_exe = crate::canonical_current_exe().ok();
    let is_self_wrapper = |p: &Path| -> bool {
        if let (Some(se), Ok(cp)) = (&self_exe, std::fs::canonicalize(p)) {
            if &crate::strip_win_verbatim_prefix(&cp) == se {
                return true;
            }
        }
        // Skip our own generated PE64 .shim or POSIX shell wrapper pointing back to `x86sim tool actool`.
        let shim_cfg = p.with_extension("shim");
        if std::fs::read_to_string(&shim_cfg)
            .is_ok_and(|s| s.contains("arg=tool") && s.contains("arg=actool"))
        {
            return true;
        }
        if let Ok(head) = std::fs::read(p) {
            if head.starts_with(b"#!/bin/sh")
                && String::from_utf8_lossy(&head).contains(" tool actool ")
            {
                return true;
            }
        }
        false
    };
    let candidate = find_bundled_binary(
        "actool",
        &["xtool", "xtool/usr/bin", "actool", "usr/share/x86sim/xtool/usr/bin", "usr/share/x86sim/actool"],
    )
    .filter(|p| !is_self_wrapper(p))
    .or_else(|| on_path("actool").filter(|p| !is_self_wrapper(p)));
    if let Some(p) = candidate {
        let mut cmd = Command::new(&p);
        cmd.args(&args).env("DARWINKIT_IN_ACTOOL_SHIM", "1");
        return match crate::platform::exec_replace(&mut cmd) {
            Ok(rc) => Ok(rc),
            Err(e) => {
                eprintln!("{}: {e}", p.display());
                Ok(127)
            }
        };
    }
    eprintln!("actool: bundled actool binary not found (reinstall darwinkit or ensure actool is on PATH)");
    Ok(127)
}

pub fn dsymutil(args: Vec<OsString>) -> Result<i32> {
    let sdk_bin = bundle().join(format!("toolset/bin/dsymutil{}", crate::platform::EXE_SUFFIX));
    if sdk_bin.is_file() {
        return exec(&sdk_bin, &args);
    }
    if let Some(p) = find_llvm_tool(&["dsymutil", "llvm-dsymutil"]) {
        return exec(&p, &args);
    }
    eprintln!(
        "dsymutil: not found at {} or on PATH (install LLVM or an Apple SDK toolset)",
        sdk_bin.display()
    );
    Ok(127)
}

pub fn ld(args: Vec<OsString>) -> Result<i32> {
    let sdk_bin = bundle().join(format!("toolset/bin/ld64.lld{}", crate::platform::EXE_SUFFIX));
    if sdk_bin.is_file() {
        return exec(&sdk_bin, &args);
    }
    if let Some(p) = find_llvm_tool(&["ld64.lld"]) {
        return exec(&p, &args);
    }
    eprintln!(
        "ld: ld64.lld not found at {} or on PATH (install LLVM or an Apple SDK toolset)",
        sdk_bin.display()
    );
    Ok(127)
}

pub fn lipo(args: Vec<OsString>) -> Result<i32> {
    if let Some(p) = find_llvm_tool(&["llvm-lipo"]) {
        return exec(&p, &args);
    }
    if let Some(pkg) = find_bundled_binary("darwinkit-pkgtools", &[]) {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push(OsString::from("lipo"));
        full.extend(args);
        return exec(&pkg, &full);
    }
    exec("llvm-lipo", &args)
}

pub fn otool(args: Vec<OsString>) -> Result<i32> {
    if let Some(p) = find_llvm_tool(&["llvm-otool"]) {
        return exec(&p, &args);
    }
    exec("llvm-otool", &args)
}

fn status(prog: &str, args: &[OsString]) -> Result<i32> {
    Ok(Command::new(prog).args(args).status().with_context(|| prog.to_string())?.code().unwrap_or(1))
}

/// strip via llvm-strip, then the layout dyld insists on (align()); an image that can't be repaired is left
/// unstripped: larger, but loadable
pub fn strip(args: Vec<OsString>) -> Result<i32> {
    strip_with(args, false)
}

/// strip; `objcopy`: without llvm-strip on the host, `llvm-objcopy -x` (the Swift toolchain ships it; the no-Xcode mode's)
pub(crate) fn strip_with(args: Vec<OsString>, objcopy: bool) -> Result<i32> {
    let a = strings(args.clone());
    // the image: the last argument that is no option and not a value-taking option's argument; the output: -o's value, else the image
    let (mut input, mut output, mut prev) = (None, None, "");
    for x in &a {
        if prev == "-o" {
            output = Some(x.as_str());
            prev = "";
            continue;
        } else if matches!(prev, "-arch" | "-s" | "-R" | "-d") {
            prev = "";
            continue;
        }
        if x.starts_with('-') {
            prev = x.as_str();
        } else {
            input = Some(x.as_str());
            prev = "";
        }
    }
    let input = input.context("no file")?;
    let output = output.unwrap_or(input);
    let keep = std::fs::read(input).with_context(|| input.to_string())?;
    let use_objcopy = objcopy && on_path("llvm-strip").is_none();
    let (prog, prog_args): (&str, Vec<OsString>) = if use_objcopy {
        ("llvm-objcopy", vec!["-x".into(), input.into(), output.into()])
    } else {
        // Filter Darwin-only `-no_atom_info` which llvm-strip does not recognize.
        let filtered = args.into_iter().filter(|a| a != "-no_atom_info").collect();
        ("llvm-strip", filtered)
    };
    let out = match Command::new(prog).args(&prog_args).output() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{prog}: {e}");
            return Ok(127);
        }
    };
    let rc = out.status.code().unwrap_or(1);
    if rc != 0 {
        let stderr_str = String::from_utf8_lossy(&out.stderr);
        if stderr_str.contains("unsupported load command") {
            // LLVM llvm-strip lacks support for newer Apple Mach-O load commands (e.g. LC_ATOM_INFO cmd=0x36).
            // Leave the Mach-O binary unstripped (larger, but valid and dyld-loadable).
            std::fs::write(output, &keep)?;
            log(&format!("strip: left {output} unstripped (unsupported Mach-O load command)"));
            return Ok(0);
        }
        let _ = std::io::stdout().write_all(&out.stdout);
        let _ = std::io::stderr().write_all(&out.stderr);
        return Ok(rc);
    }
    let _ = std::io::stdout().write_all(&out.stdout);
    let _ = std::io::stderr().write_all(&out.stderr);
    if !align(Path::new(output)).unwrap_or(false) {
        std::fs::write(output, keep)?;
        log(&format!("strip: left {output} unstripped (layout could not be repaired)"));
    }
    Ok(0)
}

/// install_name_tool via LLVM, then the layout dyld insists on (the image is the last argument, edited in place)
pub fn install_name_tool(args: Vec<OsString>) -> Result<i32> {
    let rc = status("llvm-install-name-tool", &args)?;
    if rc != 0 {
        return Ok(rc);
    }
    let f = PathBuf::from(args.last().context("no file")?);
    if !align(&f)? {
        eprintln!("macho-align: cannot re-align {}", f.display());
        return Ok(1);
    }
    Ok(0)
}

/// xcodebuild for Flutter, CocoaPods and xcbuild's script phases: -version from the SDK xtool built (Flutter and React
/// Native ask it); builds of a workspace, a project or a Swift package go to xcbuild
pub fn xcodebuild_flutter(args: Vec<OsString>) -> Result<i32> {
    if args.iter().all(|a| a.is_empty()) || args.iter().any(|a| a == "-version") {
        xcode_version();
        return Ok(0);
    }
    super::xcbuild::run(args)
}

/// "Xcode V\nBuild version B" from the SDK xtool built (Flutter and React Native ask it)
pub(crate) fn xcode_version() {
    #[cfg(unix)]
    let (x, b) = super::ship::stamp::xcode_version().unwrap_or(("27.0".into(), "27A266a".into()));
    #[cfg(not(unix))]
    let (x, b) = super::xcodebuild::archive::xcode_version();
    println!("Xcode {x}\nBuild version {b}");
}

// ------------------------------------------------------------------------------------------------ __LINKEDIT alignment

const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x2;
const LC_CODE_SIGNATURE: u32 = 0x1D;
const PAGE: u64 = 0x4000;

/// llvm-strip and llvm-install-name-tool put the string pool right after the indirect symbol table (4-byte entries):
/// with an odd count it starts on a 4-byte boundary, and dyld refuses images built against a recent SDK ("mis-aligned
/// LINKEDIT string pool"). Apple's tools pad it to 8; this does. Some(None): nothing to do; Some(fixed); None: can't
/// (not a 64-bit image, signed, or the strings not last).
fn align_thin(img: &[u8]) -> Option<Option<Vec<u8>>> {
    if le32(img, 0)? != MH_MAGIC_64 {
        return None;
    }
    let (mut symtab, mut linkedit, mut signed) = (None, None, false);
    let mut cmds = LoadCommands::new(img)?;
    for LoadCommand { off, cmd, .. } in cmds.by_ref() {
        match cmd {
            LC_SYMTAB => symtab = Some(off),
            LC_SEGMENT_64 if img.get(off + 8..off + 24)?.split(|&c| c == 0).next() == Some(b"__LINKEDIT") => linkedit = Some(off),
            LC_CODE_SIGNATURE => signed = true,
            _ => {}
        }
    }
    if cmds.left != 0 {
        return None;
    }
    let (Some(st), Some(le)) = (symtab, linkedit) else { return Some(None) };
    let (stroff, strsize) = (le32(img, st + 16)? as usize, le32(img, st + 20)?);
    let pad = (8 - stroff % 8) % 8;
    if pad == 0 || strsize == 0 {
        return Some(None);
    }
    if signed || stroff + strsize as usize != img.len() {
        return None;
    }
    let mut f = [&img[..stroff], &vec![0; pad], &img[stroff..]].concat();
    f[st + 16..st + 20].copy_from_slice(&((stroff + pad) as u32).to_le_bytes());
    let (vmsize, filesize) = (le64(&f, le + 32)?, le64(&f, le + 48)? + pad as u64);
    f[le + 48..le + 56].copy_from_slice(&filesize.to_le_bytes());
    f[le + 32..le + 40].copy_from_slice(&vmsize.max(filesize.div_ceil(PAGE) * PAGE).to_le_bytes());
    Some(Some(f))
}

/// align_thin over a thin or fat file, in place; false when an image can't be fixed (the file is left alone)
pub fn align(path: &Path) -> Result<bool> {
    let data = std::fs::read(path).with_context(|| path.display().to_string())?;
    let Some(fat) = Fat::parse(&data) else {
        return Ok(match align_thin(&data) {
            None => false,
            Some(None) => true,
            Some(Some(f)) => {
                std::fs::write(path, f)?;
                true
            }
        });
    };
    let (wide, esize) = (fat.wide, fat.entry);
    let mut out = data.get(..8 + fat.count.unwrap_or(0) * esize).context("short fat header")?.to_vec();
    let mut changed = false;
    // the header is all there: every entry reads
    for (i, a) in fat.archs().enumerate() {
        let e = 8 + i * esize;
        let (offset, size, al) = (a.offset as usize, a.size as usize, a.align);
        let img = data.get(offset..offset + size).context("fat slice")?;
        let fixed = match align_thin(img) {
            None => return Ok(false),
            Some(f) => f,
        };
        changed |= fixed.is_some();
        let start = out.len().div_ceil(1 << al) * (1 << al);
        out.resize(start, 0);
        let len = fixed.as_ref().map_or(img.len(), Vec::len);
        out.extend(fixed.as_deref().unwrap_or(img));
        let put = |out: &mut Vec<u8>, o: usize, v: u64| {
            if wide {
                out[o..o + 8].copy_from_slice(&v.to_be_bytes())
            } else {
                out[o..o + 4].copy_from_slice(&(v as u32).to_be_bytes())
            }
        };
        put(&mut out, e + 8, start as u64);
        put(&mut out, e + if wide { 16 } else { 12 }, len as u64);
    }
    if changed {
        std::fs::write(path, out)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a 64-bit image: header, __LINKEDIT, LC_SYMTAB [, LC_CODE_SIGNATURE], symbols, `indirect` 4-byte entries, strings
    fn image(indirect: usize, signed: bool) -> Vec<u8> {
        let strings = b"\0_sym\0\0";
        let header = 32 + 72 + 24 + if signed { 16 } else { 0 };
        let symoff = header + (8 - header % 8) % 8;
        let stroff = symoff + 16 + 4 * indirect;
        let mut b = vec![0u8; stroff + strings.len()];
        let put32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        put32(&mut b, 0, MH_MAGIC_64);
        put32(&mut b, 16, if signed { 3 } else { 2 });
        put32(&mut b, 32, LC_SEGMENT_64);
        put32(&mut b, 36, 72);
        b[40..50].copy_from_slice(b"__LINKEDIT");
        put64(&mut b, 64, PAGE);
        put64(&mut b, 72, symoff as u64);
        let len = b.len();
        put64(&mut b, 80, (len - symoff) as u64);
        put32(&mut b, 104, LC_SYMTAB);
        put32(&mut b, 108, 24);
        put32(&mut b, 112, symoff as u32);
        put32(&mut b, 116, 1);
        put32(&mut b, 120, stroff as u32);
        put32(&mut b, 124, strings.len() as u32);
        if signed {
            put32(&mut b, 128, LC_CODE_SIGNATURE);
            put32(&mut b, 132, 16);
        }
        b[stroff..].copy_from_slice(strings);
        b
    }

    #[test]
    fn linkedit_padding() {
        let odd = image(1, false);
        assert_eq!(le32(&odd, 120).unwrap() % 8, 4);
        let fixed = align_thin(&odd).unwrap().unwrap();
        let stroff = le32(&fixed, 120).unwrap() as usize;
        assert_eq!((stroff % 8, stroff), (0, le32(&odd, 120).unwrap() as usize + 4));
        assert_eq!(fixed.len(), odd.len() + 4);
        assert_eq!(le64(&fixed, 72).unwrap() + le64(&fixed, 80).unwrap(), fixed.len() as u64);
        assert_eq!((&fixed[stroff..], le64(&fixed, 64).unwrap()), (&b"\0_sym\0\0"[..], PAGE));
        assert!(align_thin(&fixed).unwrap().is_none(), "a second pass changes nothing");
        assert!(align_thin(&image(2, false)).unwrap().is_none());
        assert!(align_thin(&image(1, true)).is_none(), "a signed misaligned image is refused");
        assert!(align_thin(&image(2, true)).unwrap().is_none());

        let dir = std::env::temp_dir().join(format!("x86sim-align-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fat = dir.join("fat");
        let mut blob = vec![0u8; 0x4000];
        blob[..8].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 1]);
        let fields = [0x0100000C, 0, 0x4000, odd.len() as u32, 14];
        blob[8..28].copy_from_slice(&fields.map(u32::to_be_bytes).concat());
        blob.extend(&odd);
        std::fs::write(&fat, &blob).unwrap();
        assert!(align(&fat).unwrap());
        let out = std::fs::read(&fat).unwrap();
        let (off, size) = (u32::from_be_bytes(out[16..20].try_into().unwrap()) as usize, u32::from_be_bytes(out[20..24].try_into().unwrap()) as usize);
        assert_eq!((size, off + size), (odd.len() + 4, out.len()));
        assert_eq!(le32(&out[off..], 120).unwrap() % 8, 0);
        let junk = dir.join("junk");
        std::fs::write(&junk, b"not a mach-o image").unwrap();
        assert!(!align(&junk).unwrap());
        assert_eq!(std::fs::read(&junk).unwrap(), b"not a mach-o image");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plutil_values() {
        let v: P = serde_json::from_str(r#"{"b": [1, true, "x"], "a": {"c": 1.5}}"#).unwrap();
        assert_eq!(String::from_utf8(dump(&v, "json").unwrap()).unwrap(), r#"{"b":[1,true,"x"],"a":{"c":1.5}}"#);
        assert_eq!(pretty(&v, 0), "{\n  \"a\" => {\n    \"c\" => 1.5\n  }\n  \"b\" => [\n    0 => 1\n    1 => true\n    2 => \"x\"\n  ]\n}");
        let mut v = v;
        assert_eq!(walk(&mut v, &["b", "2"]).map(|x| scalar(x)), Some("x".into()));
        assert_eq!(walk(&mut v, &["b", "-1"]).map(|x| scalar(x)), Some("x".into()));
        assert!(walk(&mut v, &["b", "3"]).is_none());
        assert_eq!(dump(&P::Real(2.0), "raw").unwrap(), b"2.0");
        assert!(dump(&v, "raw").is_err());
    }

    #[test]
    fn plist_buddy_commands() {
        let dir = std::env::temp_dir().join(format!("x86sim-pb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plist_path = dir.join("Info.plist");
        let pstr = plist_path.to_string_lossy().to_string();
        let run = |args: &[&str]| plist_buddy(args.iter().map(OsString::from).collect()).unwrap();

        assert_eq!(run(&["-c", "Add :CFBundleIdentifier string org.example.app", &pstr]), 0);
        assert_eq!(run(&["-c", "Add :CFBundleIdentifier string dup", &pstr]), 1);
        assert_eq!(run(&["-c", "Set :CFBundleIdentifier org.example.firefox", &pstr]), 0);
        assert_eq!(run(&["-c", "Add :NSUserActivityTypes array", &pstr]), 0);
        assert_eq!(run(&["-c", "Add :NSUserActivityTypes: string com.apple.datatransfer", &pstr]), 0);
        assert_eq!(run(&["-c", "Add :Flag bool true", &pstr]), 0);
        assert_eq!(run(&["-c", "Set :Flag false", &pstr]), 0);
        assert_eq!(run(&["-c", "Print :NSUserActivityTypes:0", &pstr]), 0);
        assert_eq!(run(&["-c", "Print :MissingKey", &pstr]), 1);
        assert_eq!(run(&["-c", "Copy :NSUserActivityTypes :CopiedTypes", &pstr]), 0);
        assert_eq!(run(&["-c", "Delete :CopiedTypes:0", &pstr]), 0);

        let loaded = load(&pstr).unwrap();
        let dict = loaded.as_dictionary().unwrap();
        assert_eq!(dict.get("CFBundleIdentifier").and_then(|v| v.as_string()), Some("org.example.firefox"));
        assert_eq!(dict.get("Flag").and_then(|v| v.as_boolean()), Some(false));
        assert_eq!(dict.get("NSUserActivityTypes").and_then(|v| v.as_array()).map(|a| a.len()), Some(1));
        assert_eq!(dict.get("CopiedTypes").and_then(|v| v.as_array()).map(|a| a.len()), Some(0));
        assert_eq!(pb_split_entry(r":A\:B:0:C"), vec!["A:B", "0", "C"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plutil_and_plist_buddy_read_openstep_strings() {
        let dir = std::env::temp_dir().join(format!("x86sim-strings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let strings_path = dir.join("InfoPlist.strings");
        let bin_path = dir.join("out.strings");
        let xml_path = dir.join("out.xml");
        let json_path = dir.join("out.json");
        let utf16_path = dir.join("utf16.strings");
        let bad_path = dir.join("bad.strings");

        std::fs::write(
            &strings_path,
            "/* en.lproj */\n\"CFBundleDisplayName\" = \"Parlor\";\n\"NSLocalNetworkUsageDescription\" = \"Parlor uses your local network to host or join nearby game rooms over Wi-Fi.\";\n",
        )
        .unwrap();

        let mut utf16 = vec![0xFF, 0xFE];
        for u in "\"CFBundleDisplayName\" = \"Parlor UTF-16\";\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&utf16_path, &utf16).unwrap();
        std::fs::write(&bad_path, b"not a valid plist at all").unwrap();

        let run_plutil = |args: &[&str]| plutil(args.iter().map(OsString::from).collect()).unwrap();
        let run_pb = |args: &[&str]| plist_buddy(args.iter().map(OsString::from).collect()).unwrap();

        let s = strings_path.to_str().unwrap();
        let b = bin_path.to_str().unwrap();
        let x = xml_path.to_str().unwrap();
        let j = json_path.to_str().unwrap();
        let u = utf16_path.to_str().unwrap();
        let bad = bad_path.to_str().unwrap();

        assert_eq!(run_plutil(&["-lint", s]), 0);
        assert_eq!(run_plutil(&["-lint", u]), 0);
        assert_eq!(run_plutil(&["-lint", bad]), 1);

        assert_eq!(run_plutil(&["-convert", "binary1", "-o", b, s]), 0);
        let raw_bin = std::fs::read(&bin_path).unwrap();
        assert!(raw_bin.starts_with(b"bplist00"));

        // PlistBuddy updates the converted binary1 InfoPlist.strings (exact Xcode Run Script flow)
        assert_eq!(run_pb(&["-c", "Set :CFBundleDisplayName Parlor Dev", b]), 0);
        let updated_raw = std::fs::read(&bin_path).unwrap();
        assert!(updated_raw.starts_with(b"bplist00"));
        let updated = load(b).unwrap();
        let ud = updated.as_dictionary().unwrap();
        assert_eq!(ud.get("CFBundleDisplayName").and_then(P::as_string), Some("Parlor Dev"));
        assert_eq!(
            ud.get("NSLocalNetworkUsageDescription").and_then(P::as_string),
            Some("Parlor uses your local network to host or join nearby game rooms over Wi-Fi.")
        );

        // Convert UTF-16 .strings to XML and JSON
        assert_eq!(run_plutil(&["-convert", "xml1", "-o", x, u]), 0);
        assert_eq!(run_plutil(&["-convert", "json", "-o", j, u]), 0);
        assert_eq!(load(x).unwrap().as_dictionary().unwrap().get("CFBundleDisplayName").and_then(P::as_string), Some("Parlor UTF-16"));
        let parsed_json: serde_json::Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
        assert_eq!(parsed_json["CFBundleDisplayName"], "Parlor UTF-16");

        // PlistBuddy can also read an unconverted .strings file directly
        assert_eq!(run_pb(&["-c", "Print :CFBundleDisplayName", s]), 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
