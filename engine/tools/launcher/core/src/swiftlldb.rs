//! The Swift toolchain's lldb made to run here for `x86sim debug` (Swift values in `frame variable`, `po`,
//! `expression`). Two things keep it from running as installed:
//! 1. liblldb links the libpython3.X it was built with. When the system has another one, a private CPython of that
//!    version (python-build-standalone, pinned by sha256) goes in <base>/python-3.X, used through LD_LIBRARY_PATH /
//!    PYTHONHOME for lldb only.
//! 2. Swift expressions compile with the resource dir lldb derives from liblldb's real path, which on Linux is the
//!    Linux one (its module maps collide with the iOS SDK's). <base>/toolchain is a view with copies of lldb, lldb-dap
//!    and liblldb (reflinks where the file system has them) whose usr/lib/swift is the Darwin resource dir.
use crate::aot::repo_root;
use crate::dev::{dev_home, sdk_bundle, which};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// python-build-standalone x86_64 install_only_stripped builds: (Python X.Y, release tag, full version, sha256)
const PBS: &[(&str, &str, &str, &str)] = &[
    ("3.9", "20251014", "3.9.24", "0339804b69bc00d5dde58c6694174c8e97e6f16c8ace90fe9a1b1a15456ac510"),
    ("3.10", "20251014", "3.10.19", "c0b09b744293f2aad85b1ef84544f8a7ba383675b29d1f7efd1e96bb9984399f"),
    ("3.11", "20261026", "3.11.18", "17c4978a36c496dc53c08899ef8dad1ad2734f6325f08d6033a1e66419e0af26"),
    ("3.12", "20261026", "3.12.16", "ce4f6d0a6cfdb3bed6e44c2f9affd85943c76a42e25ad3a259002f31d6fb8a20"),
    ("3.13", "20261026", "3.13.18", "df15fe60d3ff55bf9dcf25824b5572756bb8816ff93865a273d3301d7066a8b7"),
    ("3.14", "20261026", "3.14.10", "4d3c16c59ed0802a3d1d34d8bce504b15ceeaff39d62dadecc6a9fa803412aed"),
];
/// 3: lldb-dap in the view (the MCP debug session); 4: usr/lib*/python* in the view (ubi9 toolchains)
const STAMP_VERSION: u32 = 4;

/// A set-up Swift lldb (<base>/stamp.json)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwiftLldb {
    pub version: u32,
    pub toolchain: PathBuf,
    /// liblldb's path, size and mtime: a toolchain update sets up again
    pub liblldb: (PathBuf, u64, i64),
    pub python_home: Option<PathBuf>,
    pub ld_library_path: Vec<PathBuf>,
    /// the Darwin resource dir: None means po / expression of Swift values do not work
    pub resource_dir: Option<PathBuf>,
    pub lldb: PathBuf,
    pub lldb_dap: Option<PathBuf>,
    pub lldb_version: String,
}

impl SwiftLldb {
    /// Sets up `cmd` to run this lldb (or, with None, the system's)
    pub fn apply_env(info: Option<&SwiftLldb>, cmd: &mut Command) {
        // a debuginfod lookup per image (0.4 s each, ~1000 images in an app)
        cmd.env_remove("DEBUGINFOD_URLS");
        let Some(info) = info else { return };
        if !info.ld_library_path.is_empty() {
            let mut p: Vec<PathBuf> = info.ld_library_path.clone();
            p.extend(std::env::var_os("LD_LIBRARY_PATH").filter(|v| !v.is_empty()).map(PathBuf::from));
            cmd.env("LD_LIBRARY_PATH", std::env::join_paths(p).unwrap_or_default());
        }
        if let Some(h) = &info.python_home {
            cmd.env("PYTHONHOME", h).env_remove("PYTHONPATH");
        }
    }
}

pub fn base() -> PathBuf {
    dev_home().join("swift-lldb")
}

fn realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// A Darwin-layout Swift resource dir: the SDK bundle's, or the repo's sdks/swift-lib
fn darwin_resource_dir() -> Option<PathBuf> {
    [sdk_bundle().join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"), repo_root().join("sdks/swift-lib")]
        .into_iter()
        .find(|d| d.join("iphonesimulator").is_dir())
        .map(|d| realpath(&d))
}

/// The simulator SDK of ios / tvos / watchos / xros
pub fn sim_sdk(platform: &str) -> Option<PathBuf> {
    let name = match platform {
        "tvos" => "AppleTVSimulator",
        "watchos" => "WatchSimulator",
        "xros" => "XRSimulator",
        _ => "iPhoneSimulator",
    };
    [sdk_bundle().join(format!("Developer/Platforms/{name}.platform/Developer/SDKs/{name}.sdk")), repo_root().join(format!("sdks/{name}.sdk"))]
        .into_iter()
        .find(|d| d.join("SDKSettings.json").is_file())
        .map(|d| realpath(&d))
}

/// usr/ dirs of Swift toolchains that have an lldb, most preferred first
pub fn toolchains() -> Vec<PathBuf> {
    let mut c: Vec<PathBuf> = std::env::var_os("X86SIM_SWIFT_TOOLCHAIN").map(|t| PathBuf::from(t).join("usr")).into_iter().collect();
    c.push(dev_home().join("swift/usr"));
    if let Some(sw) = which("swift") {
        c.extend(realpath(&sw).parent().and_then(Path::parent).map(Path::to_path_buf));
    }
    c.extend(["/usr/lib/swift/usr", "/usr/share/swift/usr", "/opt/swift/usr"].map(PathBuf::from));
    let mut out: Vec<PathBuf> = vec![];
    for u in c.iter().map(|u| realpath(u)) {
        // lib/swift: a Swift toolchain, not an upstream LLVM
        if !out.contains(&u) && u.join("bin/lldb").is_file() && liblldb(&u).is_some() && u.join("lib/swift").is_dir() {
            out.push(u);
        }
    }
    out
}

/// The toolchain's real liblldb file
fn liblldb(usr: &Path) -> Option<PathBuf> {
    let mut names: Vec<String> = std::fs::read_dir(usr.join("lib")).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.starts_with("liblldb.so")).collect();
    names.sort();
    names.last().map(|n| realpath(&usr.join("lib").join(n)))
}

/// DT_NEEDED names of an ELF64 little-endian file (its SHT_DYNAMIC section and that section's string table)
fn elf_needed(path: &Path) -> Option<Vec<String>> {
    let f = std::fs::File::open(path).ok()?;
    let b = unsafe { memmap2::Mmap::map(&f) }.ok()?;
    let int = |o: usize, n: usize| -> Option<usize> { Some(b.get(o..o + n)?.iter().rev().fold(0, |v, x| v << 8 | *x as usize)) };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return None;
    }
    let (shoff, shentsize, shnum) = (int(0x28, 8)?, int(0x3a, 2)?, int(0x3c, 2)?);
    // a section header's (type, link, offset, size)
    let sec = |i: usize| -> Option<(usize, usize, usize, usize)> {
        let o = shoff + i * shentsize;
        Some((int(o + 4, 4)?, int(o + 40, 4)?, int(o + 24, 8)?, int(o + 32, 8)?))
    };
    let (_, link, off, size) = (0..shnum).filter_map(sec).find(|s| s.0 == 6)?;
    let (_, _, stroff, strsize) = sec(link)?;
    let strs = b.get(stroff..stroff + strsize)?;
    let name = |v: usize| strs.get(v..).and_then(|t| t.split(|c| *c == 0).next()).map(|n| String::from_utf8_lossy(n).into_owned());
    let mut out = vec![];
    // (d_tag, d_val) pairs up to DT_NULL; DT_NEEDED = 1
    for e in (off..off + size).step_by(16) {
        match int(e, 8)? {
            0 => break,
            1 => out.extend(name(int(e + 8, 8)?)),
            _ => {}
        }
    }
    Some(out)
}

/// The libpython3.X a library links
fn python_needed(lib: &Path) -> Option<String> {
    elf_needed(lib)?.iter().find_map(|n| n.strip_prefix("libpython")?.split(".so").next().map(String::from))
}

fn file_key(p: &Path) -> Result<(PathBuf, u64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p)?;
    Ok((p.to_path_buf(), m.size(), m.mtime()))
}

/// (exit ok, stdout, stderr) of a command
fn runs(mut cmd: Command) -> (bool, String, String) {
    cmd.stdin(Stdio::null());
    match crate::cancel::output(cmd.stdout(Stdio::piped()).stderr(Stdio::piped())) {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_string(), String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => (false, String::new(), e.to_string()),
    }
}

/// The private CPython `ver` in <base>/python-<ver>: its prefix
fn install_python(ver: &str, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let dest = base().join(format!("python-{ver}"));
    if dest.join(format!("lib/libpython{ver}.so.1.0")).is_file() {
        return Ok(dest);
    }
    let Some(&(_, tag, full, sha)) = PBS.iter().find(|p| p.0 == ver) else {
        bail!("lldb needs libpython{ver} and x86sim has no private build of it pinned (install Python {ver}'s shared library, or X86SIM_LLDB=/path/to/lldb)");
    };
    ensure!(std::env::consts::ARCH == "x86_64", "no private Python for {} hosts (install libpython{ver})", std::env::consts::ARCH);
    let url = format!("https://github.com/astral-sh/python-build-standalone/releases/download/{tag}/cpython-{full}%2B{tag}-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz");
    std::fs::create_dir_all(base())?;
    let tmp = base().join(format!(".python-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let r = (|| -> Result<()> {
        let tgz = tmp.join("python.tar.gz");
        say(&format!("== swift lldb: download Python {full} ({url})"));
        // quiet (no progress bar), and a stalled download fails instead of hanging the first `x86sim debug`
        let ok = Command::new("curl")
            .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--retry", "3", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "-o"])
            .arg(&tgz)
            .arg(&url)
            .stdin(Stdio::null())
            .status()?
            .success();
        ensure!(ok, "Python download failed");
        let got = crate::ocr::sha256_file(&tgz)?;
        ensure!(got == sha, "Python download: sha256 {got}, expected {sha}");
        say(&format!("== swift lldb: unpack into {}", dest.display()));
        ensure!(Command::new("tar").arg("-xzf").arg(&tgz).arg("-C").arg(&tmp).status()?.success(), "unpacking Python failed");
        let src = tmp.join("python");
        ensure!(src.join(format!("lib/libpython{ver}.so.1.0")).is_file(), "no libpython{ver}.so.1.0 in the archive");
        // lldb needs libpython and the standard library, not Tk, IDLE, pip, headers or man pages (~30 MB)
        let lib = src.join("lib");
        let mut drop = vec![src.join("share"), src.join("include")];
        drop.extend(
            std::fs::read_dir(&lib)?
                .flatten()
                .filter(|e| ["tcl", "tk", "itcl", "thread", "libtcl", "libtk", "libitcl"].iter().any(|p| e.file_name().to_string_lossy().starts_with(p)))
                .map(|e| e.path()),
        );
        drop.extend(["idlelib", "ensurepip", "tkinter", "turtledemo", "lib2to3", "site-packages"].map(|d| lib.join(format!("python{ver}/{d}"))));
        for p in drop {
            let _ = if p.is_dir() && !p.is_symlink() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
        std::fs::create_dir_all(lib.join(format!("python{ver}/site-packages")))?;
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::rename(&src, &dest)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r.map(|_| dest)
}

/// <base>/toolchain/usr: copies of lldb, lldb-dap and liblldb whose usr/lib/swift is the Darwin resource dir
fn make_shadow(usr: &Path, lib: &Path, res: &Path, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    use std::os::unix::fs::symlink;
    let root = base().join("toolchain");
    let tmp = base().join("toolchain.tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    say(&format!("== swift lldb: toolchain view with the Darwin resource dir in {}", root.display()));
    let (b, l) = (tmp.join("usr/bin"), tmp.join("usr/lib"));
    std::fs::create_dir_all(&b)?;
    std::fs::create_dir_all(&l)?;
    // lldb finds its resource dir from liblldb's resolved path, and each binary loads liblldb through $ORIGIN: copies
    let copy = |from: &Path, to: &Path| -> Result<()> {
        let o = Command::new("cp").arg("--reflink=auto").arg(from).arg(to).output()?;
        ensure!(o.status.success(), "copying {} failed: {}", from.display(), String::from_utf8_lossy(&o.stderr).trim());
        Ok(())
    };
    for e in std::fs::read_dir(usr.join("bin"))?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        match n.as_str() {
            "lldb" | "lldb-dap" => copy(&e.path(), &b.join(&n))?,
            _ if n.starts_with("lldb") || n == "repl_swift" => symlink(e.path(), b.join(&n))?,
            _ => {}
        }
    }
    let name = lib.file_name().unwrap_or_default().to_string_lossy().into_owned();
    // liblldb.so.21.0.0 -> its soname liblldb.so.21.0
    let soname = name.match_indices('.').nth(3).map(|(i, _)| name[..i].to_string()).unwrap_or(name.clone());
    copy(lib, &l.join(&soname))?;
    if soname != "liblldb.so" {
        symlink(&soname, l.join("liblldb.so"))?;
    }
    symlink(res, l.join("swift"))?;
    for e in std::fs::read_dir(usr.join("lib"))?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n == "clang" || n == "lldb" || (n.starts_with("lib") && !n.starts_with("liblldb")) {
            symlink(e.path(), l.join(&n))?;
        }
    }
    // lldb's Python package, which lldb imports at startup from a place fixed at build time relative to liblldb
    // (usr/local/lib64/python3.x on the Ubuntu builds, usr/lib64/python3.9 on ubi9): copies, since its _lldb is a
    // relative link to ../lib/liblldb.so, which must be the view's copy
    let mut py = vec![PathBuf::from("local")];
    for d in ["lib", "lib64"] {
        py.extend(
            std::fs::read_dir(usr.join(d))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("python") && e.path().is_dir())
                .map(|e| Path::new(d).join(e.file_name())),
        );
    }
    for p in py.iter().filter(|p| usr.join(p).is_dir()) {
        std::fs::create_dir_all(tmp.join("usr").join(p).parent().unwrap_or(Path::new("")))?;
        ensure!(Command::new("cp").arg("-a").arg(usr.join(p)).arg(tmp.join("usr").join(p)).status()?.success(), "copying {} failed", usr.join(p).display());
    }
    let _ = std::fs::remove_dir_all(&root);
    std::fs::rename(&tmp, &root)?;
    Ok(root.join("usr"))
}

/// Sets up the newest usable toolchain's lldb (the others when one fails)
pub fn setup(say: &mut dyn FnMut(&str)) -> Result<SwiftLldb> {
    let tcs = toolchains();
    ensure!(!tcs.is_empty(), "no Swift toolchain with lldb found (x86sim dev setup swift, or a swift package)");
    let mut errors = vec![];
    for usr in tcs {
        match setup_one(&usr, say) {
            Ok(i) => return Ok(i),
            Err(e) => {
                say(&format!("   {}: {e:#}", usr.display()));
                errors.push(format!("{}: {e:#}", usr.display()));
            }
        }
    }
    bail!("{}", errors.join("; "))
}

fn setup_one(usr: &Path, say: &mut dyn FnMut(&str)) -> Result<SwiftLldb> {
    let lib = liblldb(usr).context("no liblldb")?;
    let ver = python_needed(&lib);
    say(&format!("== swift lldb: {} (liblldb needs {})", usr.join("bin/lldb").display(), ver.as_deref().map_or("no Python".into(), |v| format!("libpython{v}"))));
    let mut info = SwiftLldb {
        version: STAMP_VERSION,
        toolchain: usr.to_path_buf(),
        liblldb: file_key(&lib)?,
        python_home: None,
        ld_library_path: vec![],
        resource_dir: None,
        lldb: usr.join("bin/lldb"),
        lldb_dap: Some(usr.join("bin/lldb-dap")).filter(|p| p.is_file()),
        lldb_version: String::new(),
    };
    if let Some(ver) = &ver {
        let mut c = Command::new(usr.join("bin/lldb"));
        c.arg("--version");
        SwiftLldb::apply_env(None, &mut c);
        if !runs(c).0 {
            let py = install_python(ver, say)?;
            info.ld_library_path.push(py.join("lib"));
            info.python_home = Some(py);
        }
    }
    match darwin_resource_dir() {
        Some(res) => {
            let view = make_shadow(usr, &lib, &res, say)?;
            info.lldb = view.join("bin/lldb");
            info.lldb_dap = Some(view.join("bin/lldb-dap")).filter(|p| p.is_file());
            info.resource_dir = Some(res);
        }
        None => say("   no Darwin Swift resource dir (the SDK bundle of `x86sim dev setup`): frame variable works, po / expression of Swift values do not"),
    }
    // liblldb needs libswiftCore (its RUNPATH points into the view, whose lib/swift is the Darwin dir)
    info.ld_library_path.extend([usr.join("lib/swift/linux"), usr.join("lib/swift/host/compiler")]);
    let mut c = Command::new(&info.lldb);
    c.arg("--version");
    SwiftLldb::apply_env(Some(&info), &mut c);
    let (ok, out, errs) = runs(c);
    ensure!(ok && out.contains("Swift"), "lldb does not start: {errs}");
    info.lldb_version = out.split_whitespace().collect::<Vec<_>>().join(" ");
    std::fs::create_dir_all(base())?;
    std::fs::write(base().join("stamp.json"), serde_json::to_string_pretty(&info)?)?;
    say(&format!("Swift lldb ready: {} ({})", info.lldb.display(), info.lldb_version));
    Ok(info)
}

/// The set-up Swift lldb if it is still valid
pub fn load() -> Option<SwiftLldb> {
    let info: SwiftLldb = serde_json::from_slice(&std::fs::read(base().join("stamp.json")).ok()?).ok()?;
    let valid = info.version == STAMP_VERSION
        && file_key(&info.liblldb.0).ok().as_ref() == Some(&info.liblldb)
        && info.lldb.is_file()
        && info.python_home.as_ref().is_none_or(|p| p.is_dir())
        // the SDK bundle arrived (or went) since: set up again
        && info.resource_dir.as_ref().map_or(darwin_resource_dir().is_none(), |d| d.is_dir())
        // a preferred toolchain appeared (x86sim dev setup swift)
        && toolchains().first().is_none_or(|t| *t == info.toolchain);
    valid.then_some(info)
}

/// load() or setup(); None (the reason said) without a Swift lldb
pub fn ensure(say: &mut dyn FnMut(&str)) -> Option<SwiftLldb> {
    load().or_else(|| setup(say).map_err(|e| say(&format!("Swift lldb unavailable: {e:#}"))).ok())
}

/// (state ok / missing / warn, detail, fix) for `x86sim dev status`
pub fn status() -> (&'static str, String, &'static str) {
    if let Some(i) = load() {
        let po = if i.resource_dir.is_some() { "" } else { "; no Darwin resource dir: po / expression of Swift values do not work" };
        return ("ok", format!("{}{po}", i.lldb_version), "");
    }
    match toolchains().first() {
        None => ("missing", "no Swift toolchain with lldb (x86sim dev setup swift)".into(), "x86sim dev setup swift"),
        Some(t) => ("warn", format!("{}/bin/lldb not set up yet (done on the first x86sim debug)", t.display()), "x86sim dev setup lldb"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn needed_of_an_elf() {
        // this test binary: an ELF64 that links libc
        let me = std::env::current_exe().unwrap();
        assert!(super::elf_needed(&me).unwrap().iter().any(|n| n.starts_with("libc.so")));
        assert_eq!(super::python_needed(&me), None);
    }
}
