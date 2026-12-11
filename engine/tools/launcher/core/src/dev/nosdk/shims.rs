//! The shims `flutter assemble` (and Dart build hooks) run by name in the no-Xcode mode, in $SDKFREE_HOME/shims
//! (flutter-build puts them first on PATH): xcrun answers every SDK query with the sysroot and sends tools to LLVM's;
//! clang-darwin is the toolchain's clang with the iOS device triple and the toolset's ld64.lld; lipo and otool read
//! Mach-O themselves (LLVM's for the rest); install_name_tool edits load commands itself when there is no
//! llvm-install-name-tool; strip falls back to llvm-objcopy -x; codesign does nothing (shared with Flutter's, dev/shims.rs).
use super::{home, sysroot};
use crate::dev::shims::{align, log, on_path, strip_with, xcode_version};
use crate::dev::ship::stamp::{dylib_name, load_commands};
use crate::dev::tools::strings;
use crate::exit::Exit;
use crate::macho::{self, CPU_TYPE_ARM64, FAT_MAGIC, FAT_MAGIC_64, MH_MAGIC, MH_MAGIC_64};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

fn exec(prog: impl AsRef<std::ffi::OsStr>, args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> Result<i32> {
    let e = Command::new(prog.as_ref()).args(args).exec();
    Err(e).with_context(|| prog.as_ref().to_string_lossy().into_owned())
}

/// The toolchain's clang with the device triple (no -target given) and the sysroot (no -isysroot), linking with the
/// toolset's ld64.lld
pub fn clang_darwin(args: Vec<OsString>) -> Result<i32> {
    let s = strings(args.clone());
    let mut pre: Vec<OsString> = vec![];
    if !s.iter().any(|a| a == "-target" || a.starts_with("--target=")) {
        pre.extend(["-target".into(), "arm64-apple-ios15.0".into()]);
    }
    if !s.iter().any(|a| a == "-isysroot") {
        pre.extend(["-isysroot".into(), sysroot().into()]);
    }
    pre.push(super::cat("-fuse-ld=", home().join("toolset/ld64.lld")));
    pre.push("-mlinker-version=1200".into());
    exec(super::clang(), pre.into_iter().chain(args))
}

pub fn dsymutil(args: Vec<OsString>) -> Result<i32> {
    exec(home().join("toolset/dsymutil"), args)
}

pub fn ld(args: Vec<OsString>) -> Result<i32> {
    exec(home().join("toolset/ld64.lld"), args)
}

/// Flutter only asks for the Xcode version
pub fn xcodebuild(_: Vec<OsString>) -> Result<i32> {
    xcode_version();
    Ok(0)
}

pub fn strip(args: Vec<OsString>) -> Result<i32> {
    strip_with(args, true)
}

/// xcrun: --show-sdk-path / --show-sdk-version answer with the sysroot whatever the --sdk, --find prefers the shims,
/// a tool runs as the shim of that name, else LLVM's, else the tool itself; $XCRUN_SHIM_LOG records the calls
pub fn xcrun(argv: Vec<OsString>) -> Result<i32> {
    let a = strings(argv.clone());
    log(&format!("xcrun {}", a.join(" ")));
    let dir = super::shims_dir();
    let mut rest: Vec<OsString> = vec![];
    let mut i = 0;
    while i < a.len() {
        match a[i].as_str() {
            "--sdk" | "-sdk" => i += 1,
            "--show-sdk-path" => {
                println!("{}", sysroot().display());
                return Ok(0);
            }
            "--show-sdk-version" | "--show-sdk-platform-version" => {
                let p = sysroot().join("SDKSettings.json");
                let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).with_context(|| p.display().to_string())?)?;
                println!("{}", v["Version"].as_str().map(String::from).unwrap_or_else(|| v["Version"].to_string()));
                return Ok(0);
            }
            "--find" | "-f" => {
                let t = a.get(i + 1).map(String::as_str).unwrap_or("");
                if matches!(t, "clang" | "clang++" | "cc") {
                    println!("{}", dir.join("clang-darwin").display());
                    return Ok(0);
                }
                let found = [dir.join(t)].into_iter().filter(|p| !t.is_empty() && is_exe(p)).chain(on_path(&format!("llvm-{t}"))).chain(on_path(t).filter(|_| !t.is_empty())).next();
                return Ok(match found {
                    Some(p) => {
                        println!("{}", p.display());
                        0
                    }
                    None => 1,
                });
            }
            _ => rest.push(argv[i].clone()),
        }
        i += 1;
    }
    let Some((tool, rest)) = rest.split_first() else { return Ok(0) };
    let t = tool.to_string_lossy();
    match t.as_ref() {
        "clang" | "clang++" | "cc" => clang_darwin(rest.to_vec()),
        "codesign" => Ok(0),
        _ if is_exe(&dir.join(t.as_ref())) => exec(dir.join(t.as_ref()), rest),
        _ => match on_path(&format!("llvm-{}", t.replace('_', "-"))) {
            Some(p) => exec(p, rest),
            None => exec(tool, rest),
        },
    }
}

fn is_exe(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

// ------------------------------------------------------------------------------------------------ Mach-O

const LC_ID_DYLIB: u32 = 0xD;
const LC_LOAD_DYLIB: u32 = 0xC;
const LC_LOAD_WEAK_DYLIB: u32 = 0x80000018;
const LC_REEXPORT_DYLIB: u32 = 0x8000001F;
const LC_RPATH: u32 = 0x8000001C;
const DYLIB_CMDS: [u32; 4] = [LC_LOAD_DYLIB, LC_ID_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB];

fn le(d: &[u8], o: usize) -> Result<u32> {
    macho::le32(d, o).context("short Mach-O file")
}

fn be(d: &[u8], o: usize) -> Result<u32> {
    macho::be32(d, o).context("short Mach-O file")
}

fn be64(d: &[u8], o: usize) -> Result<u64> {
    macho::be64(d, o).context("short Mach-O file")
}

/// (cputype, offset, size)
type Slice = (u32, usize, usize);

/// A file's slices: (cputype, offset, size); None when it is no Mach-O; whether it is fat
fn slices(d: &[u8]) -> Result<Option<(bool, Vec<Slice>)>> {
    // each field read on its own: an entry cut after its size still counts (Fat::arch wants the whole entry)
    if let Some(fat) = macho::Fat::parse(d) {
        let mut v = vec![];
        for i in 0..be(d, 4)? as usize {
            let e = 8 + fat.entry * i;
            v.push(if fat.wide { (be(d, e)?, be64(d, e + 8)? as usize, be64(d, e + 16)? as usize) } else { (be(d, e)?, be(d, e + 8)? as usize, be(d, e + 12)? as usize) });
        }
        return Ok(Some((true, v)));
    }
    Ok([MH_MAGIC_64, MH_MAGIC].contains(&le(d, 0)?).then(|| (false, vec![(le(d, 4).unwrap_or(0), 0, d.len())])))
}

fn arch(cpu: u32) -> String {
    match cpu {
        CPU_TYPE_ARM64 => "arm64".into(),
        0x01000007 => "x86_64".into(),
        c => format!("cpu{c:#x}"),
    }
}

fn read(p: &str) -> Result<Vec<u8>> {
    std::fs::read(p).with_context(|| p.to_string())
}

/// The last argument that is no option and not one of `not`
fn operand<'a>(a: &'a [String], not: &[&str]) -> Result<&'a str> {
    a.iter().rev().find(|x| !x.starts_with('-') && !not.contains(&x.as_str())).map(String::as_str).context("no file")
}

fn value<'a>(a: &'a [String], flag: &str) -> Option<&'a str> {
    a.iter().position(|x| x == flag).and_then(|i| a.get(i + 1)).map(String::as_str)
}

/// lipo: -info, -archs, -verify_arch, -thin ARCH -output OUT, a one-file -create; the rest to llvm-lipo
pub fn lipo(argv: Vec<OsString>) -> Result<i32> {
    let a = strings(argv.clone());
    let has = |f: &str| a.iter().any(|x| x == f);
    if let Some(i) = a.iter().position(|x| x == "-verify_arch") {
        let want: Vec<&str> = a[i + 1..].iter().map(String::as_str).collect();
        let d = read(operand(&a, &want)?)?;
        let have: Vec<String> = slices(&d)?.map(|(_, s)| s.iter().map(|x| arch(x.0)).collect()).unwrap_or_default();
        return Ok(!want.iter().all(|w| have.iter().any(|h| h == w)) as i32);
    }
    if has("-info") || has("-archs") {
        let path = operand(&a, &[])?;
        let Some((fat, sl)) = slices(&read(path)?)? else { bail!(Exit(1, format!("{path} is not a Mach-O file"))) };
        let names: Vec<String> = sl.iter().map(|x| arch(x.0)).collect();
        if has("-archs") {
            println!("{}", names.join(" "));
        } else if fat {
            println!("Architectures in the fat file: {path} are: {}", names.join(" "));
        } else {
            println!("Non-fat file: {path} is architecture: {}", names[0]);
        }
        return Ok(0);
    }
    if let (Some(want), Some(out)) = (value(&a, "-thin"), value(&a, "-output")) {
        let path = operand(&a, &[want, out])?;
        let d = read(path)?;
        let s = slices(&d)?.map(|x| x.1).unwrap_or_default();
        let Some(&(_, o, n)) = s.iter().find(|x| arch(x.0) == want) else { bail!(Exit(1, format!("{path} does not contain architecture {want}"))) };
        std::fs::write(out, d.get(o..o + n).context("short fat file")?)?;
        return Ok(0);
    }
    if let (true, Some(out)) = (has("-create"), value(&a, "-output")) {
        let ins: Vec<&String> = a.iter().filter(|x| !x.starts_with('-') && *x != out).collect();
        if ins.len() == 1 {
            std::fs::copy(ins[0], out)?;
            return Ok(0);
        }
    }
    match on_path("llvm-lipo") {
        Some(p) => exec(p, argv),
        None => bail!(Exit(1, format!("unsupported arguments: {}", a.join(" ")))),
    }
}

/// The load commands of a thin 64-bit image: (cmd, the command's bytes)
fn commands(d: &[u8]) -> Vec<(u32, Vec<u8>)> {
    load_commands(d).into_iter().map(|(o, c, n)| (c, d[o..o + n].to_vec())).collect()
}

/// The name a dylib or rpath command carries
fn cmd_name(blob: &[u8]) -> String {
    String::from_utf8_lossy(dylib_name(blob, 0, blob.len())).into_owned()
}

/// otool -D (install name) / -L (the libraries) of the arm64 slice; the rest to llvm-otool
pub fn otool(argv: Vec<OsString>) -> Result<i32> {
    let a = strings(argv.clone());
    let (flags, files): (Vec<&String>, Vec<&String>) = a.iter().partition(|x| x.starts_with('-'));
    let flag = match flags.as_slice() {
        [f] if (*f == "-D" || *f == "-L") && !files.is_empty() => f.as_str(),
        _ => {
            return match on_path("llvm-otool") {
                Some(p) => exec(p, argv),
                None => bail!(Exit(1, format!("unsupported arguments: {}", a.join(" ")))),
            }
        }
    };
    for path in files {
        let d = read(path)?;
        let m = be(&d, 0)?;
        let thin = if m == FAT_MAGIC || m == FAT_MAGIC_64 {
            let sl = slices(&d)?.map(|x| x.1).unwrap_or_default();
            match sl.iter().find(|x| x.0 == CPU_TYPE_ARM64) {
                Some(&(_, o, n)) => d.get(o..o + n).context("short fat file")?,
                None => d.get(be(&d, 16)? as usize..).unwrap_or_default(),
            }
        } else {
            &d
        };
        println!("{path}:");
        for (cmd, blob) in commands(thin) {
            if flag == "-D" && cmd == LC_ID_DYLIB {
                println!("{}", cmd_name(&blob));
            }
            if flag == "-L" && DYLIB_CMDS.contains(&cmd) {
                println!("\t{} (compatibility version 1.0.0, current version 1.0.0)", cmd_name(&blob));
            }
        }
    }
    Ok(0)
}

/// A dylib or rpath command with a new name (a dylib command keeps its version fields), padded to 8
fn rebuild(cmd: u32, blob: &[u8], name: &str) -> Vec<u8> {
    let mut data = if DYLIB_CMDS.contains(&cmd) { [&24u32.to_le_bytes()[..], blob.get(12..blob.len().min(24)).unwrap_or_default()].concat() } else { 12u32.to_le_bytes().to_vec() };
    data.extend(name.as_bytes());
    data.push(0);
    data.resize(data.len().next_multiple_of(8), 0);
    [cmd.to_le_bytes(), (8 + data.len() as u32).to_le_bytes()].concat().into_iter().chain(data).collect()
}

/// install_name_tool -id NAME, -change OLD NEW, -rpath OLD NEW, -add_rpath PATH on a thin 64-bit image, in place: the
/// load commands rewritten inside the header padding, no __LINKEDIT data moved; refused when they don't fit
pub fn edit_names(d: &mut Vec<u8>, ops: &[String]) -> Result<()> {
    if le(d, 0)? != MH_MAGIC_64 {
        bail!(Exit(1, "only thin 64-bit Mach-O files".into()));
    }
    let sizeofcmds = le(d, 20)? as usize;
    let mut cmds = commands(d);
    // the first section's file offset: the load commands may grow up to it (the fork's script read the segment's
    // filesize there and refused every real image)
    let first = cmds
        .iter()
        .filter(|(c, _)| *c == 0x19)
        .flat_map(|(_, b)| (0..le(b, 64).unwrap_or(0) as usize).filter_map(move |k| le(b, 72 + 80 * k + 48).ok()))
        .filter(|&o| o != 0)
        .min()
        .map_or(d.len(), |v| v as usize);
    let arg = |i: usize| ops.get(i).cloned().context("missing value");
    let mut i = 0;
    while i < ops.len() {
        match ops[i].as_str() {
            "-id" => {
                let n = arg(i + 1)?;
                cmds.iter_mut().filter(|(c, _)| *c == LC_ID_DYLIB).for_each(|(c, b)| *b = rebuild(*c, b, &n));
                i += 2;
            }
            op @ ("-change" | "-rpath") => {
                let (old, new) = (arg(i + 1)?, arg(i + 2)?);
                let hit = |c: u32| if op == "-change" { c != LC_ID_DYLIB && DYLIB_CMDS.contains(&c) } else { c == LC_RPATH };
                cmds.iter_mut().filter(|(c, b)| hit(*c) && cmd_name(b) == old).for_each(|(c, b)| *b = rebuild(*c, b, &new));
                i += 3;
            }
            "-add_rpath" => {
                cmds.push((LC_RPATH, rebuild(LC_RPATH, &[], &arg(i + 1)?)));
                i += 2;
            }
            op => bail!(Exit(1, format!("unsupported option {op}"))),
        }
    }
    let new: Vec<u8> = cmds.iter().flat_map(|(_, b)| b.iter().copied()).collect();
    if 32 + new.len() > first {
        bail!(Exit(1, "no room in the header padding".into()));
    }
    let end = (32 + new.len()).max(32 + sizeofcmds);
    if d.len() < end {
        d.resize(end, 0);
    }
    d[32..32 + new.len()].copy_from_slice(&new);
    if new.len() < sizeofcmds {
        d[32 + new.len()..32 + sizeofcmds].fill(0);
    }
    d[16..20].copy_from_slice(&(cmds.len() as u32).to_le_bytes());
    d[20..24].copy_from_slice(&(new.len() as u32).to_le_bytes());
    Ok(())
}

/// install_name_tool: LLVM's when installed, else edit_names; then the __LINKEDIT layout dyld insists on
pub fn install_name_tool(argv: Vec<OsString>) -> Result<i32> {
    if on_path("llvm-install-name-tool").is_some() {
        return crate::dev::shims::install_name_tool(argv);
    }
    let a = strings(argv);
    let (file, ops) = a.split_last().context(Exit(1, "no file".into()))?;
    let mut d = read(file)?;
    edit_names(&mut d, ops)?;
    std::fs::write(file, d)?;
    if !align(Path::new(file))? {
        bail!(Exit(1, format!("cannot re-align {file}")));
    }
    Ok(0)
}

#[cfg(test)]
pub(super) mod test_macho {
    use super::*;

    pub fn lc(cmd: u32, body: &[u8]) -> Vec<u8> {
        let size = (8 + body.len()).next_multiple_of(8);
        let mut v = [cmd.to_le_bytes(), (size as u32).to_le_bytes()].concat();
        v.extend(body);
        v.resize(size, 0);
        v
    }

    pub fn dylib(cmd: u32, name: &str) -> Vec<u8> {
        let mut b = [24u32, 0, 0, 0].iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        b.extend(name.as_bytes());
        b.push(0);
        lc(cmd, &b)
    }

    pub fn rpath(name: &str) -> Vec<u8> {
        let mut b = 12u32.to_le_bytes().to_vec();
        b.extend(name.as_bytes());
        b.push(0);
        lc(LC_RPATH, &b)
    }

    pub fn segment(fileoff: u32) -> Vec<u8> {
        let mut b = b"__TEXT".to_vec();
        b.resize(16, 0);
        b.extend([0u64, 0, fileoff as u64].iter().flat_map(|x| x.to_le_bytes()));
        b.extend([fileoff, 0, 0, 0].iter().flat_map(|x| x.to_le_bytes()));
        lc(0x19, &b)
    }

    pub fn macho(cpu: u32, cmds: &[Vec<u8>]) -> Vec<u8> {
        let body = cmds.concat();
        let mut v: Vec<u8> = [MH_MAGIC_64, cpu, 0, 6, cmds.len() as u32, body.len() as u32, 0, 0].iter().flat_map(|x| x.to_le_bytes()).collect();
        v.extend(body);
        v
    }

    pub fn fat(sl: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut v = [FAT_MAGIC, sl.len() as u32].iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();
        let mut off = 8 + 20 * sl.len();
        for (cpu, d) in sl {
            v.extend([*cpu, 0, off as u32, d.len() as u32, 0].iter().flat_map(|x| x.to_be_bytes()));
            off += d.len();
        }
        sl.iter().for_each(|(_, d)| v.extend(d));
        v
    }

    pub fn names(d: &[u8], kinds: &[u32]) -> Vec<String> {
        commands(d).iter().filter(|(c, _)| kinds.contains(c)).map(|(_, b)| cmd_name(b)).collect()
    }
}
