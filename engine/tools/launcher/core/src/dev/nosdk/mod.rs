//! The no-Xcode mode's build tools: apps for a real iPhone built against the sysroot `x86sim dev setup --mode
//! no-xcode` makes (setup/nosdk.rs) instead of the SDK from Xcode.xip (docs/NO-XCODE.md). `x86sim dev nosdk CMD`, or
//! the wrappers setup writes under the sysroot's home ($SDKFREE_HOME, ~/.local/share/omarchy-apple-dev/sdk-free) with
//! the names they always had: cc.sh, swiftc.sh, flutter-build.sh, ship.sh, swiftui/swiftui-build.sh,
//! react-native/{rn-build,rncc,rn-js}.sh, swift/chk-undef.sh. The stand-ins for Xcode's tools that `flutter
//! assemble` runs are in shims.rs (`$SDKFREE_HOME/shims`). Non-Rust files: tools/dev/nosdk.
pub mod dumpgen;
pub mod flutter;
pub mod rn;
pub mod shims;
pub mod ship;

use super::shims::toolchain;
use super::{assets, shims::on_path, ship::glob_dir as glob, tools};
use crate::exit::Exit;
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub use super::setup::nosdk::home;

/// The sysroot clang and the shims build against ($NOSDK_SYSROOT, else the home's iPhoneOS.sdk)
fn sysroot() -> PathBuf {
    std::env::var_os("NOSDK_SYSROOT").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join("iPhoneOS.sdk"))
}

fn env_or(k: &str, d: &str) -> String {
    crate::dev::var(k).unwrap_or_else(|| d.into())
}

/// $SDKFREE_CLANG, else the Swift toolchain's clang
fn clang() -> PathBuf {
    std::env::var_os("SDKFREE_CLANG").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| toolchain().join("clang"))
}

pub fn assets_dir() -> PathBuf {
    assets().join("nosdk")
}

/// The wrappers under the home: (file, `x86sim tool nosdk` command)
pub const WRAPPERS: &[(&str, &str)] = &[
    ("cc.sh", "cc"),
    ("swiftc.sh", "swiftc"),
    ("flutter-build.sh", "flutter-build"),
    ("ship.sh", "ship"),
    ("swiftui/swiftui-build.sh", "swiftui-build"),
    ("swiftui/dumpgen", "dumpgen"),
    ("react-native/rn-build.sh", "rn-build"),
    ("react-native/rncc.sh", "rncc"),
    ("react-native/rn-js.sh", "rn-js"),
    ("swift/chk-undef.sh", "chk-undef"),
];

/// The user wrappers and the shims (setup, and every flutter-build)
pub fn write_wrappers() -> Result<()> {
    std::fs::create_dir_all(shims_dir())?;
    tools::write_wrappers().map(drop)
}

/// The shims `flutter assemble` finds first on PATH
pub fn shims_dir() -> PathBuf {
    home().join("shims")
}

#[derive(Parser, Debug)]
#[command(name = "x86sim dev nosdk")]
/// Build for a real iPhone without Xcode.xip, against the no-Xcode sysroot (x86sim dev setup toolchain --mode no-xcode)
enum Cmd {
    /// clang for arm64 iOS against the sysroot (NOSDK_MIN: deployment target, default 17.0)
    Cc {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// cc with libc++ headers first and the React Native header shims (NOSDK_SHIM), for ObjC++ app sources
    Rncc {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Swift files compiled and linked into one executable: [-Onone] -o OUT FILE.swift ... (NOSDK_SWIFT_MIN, default 17.0)
    Swiftc {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// A SwiftUI app against the no-Xcode SwiftUI module, its symbols checked against the stubs: [-Onone] -o OUT FILE.swift ...
    SwiftuiBuild {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// A Flutter app to <APP>/build/ios-sdkfree/<mode>/Runner.app and Runner-unsigned.ipa (PLUGIN_SRC, PLUGIN_LIBS, BUNDLE_ID)
    FlutterBuild {
        #[arg(long)]
        debug: bool,
        app: PathBuf,
    },
    /// flutter-build's release app signed for the App Store, validated offline, --upload to TestFlight
    Ship {
        #[arg(long)]
        upload: bool,
        app: PathBuf,
    },
    /// A React Native app target linked against the prebuilt React, ReactNativeDependencies and hermesvm frameworks
    RnBuild(rn::Build),
    /// A React Native app's JavaScript: Metro bundle, Hermes bytecode (HERMESC), codegen, into OUT
    RnJs { app: PathBuf, out: PathBuf },
    /// The Foundation / ObjC-class symbols an object needs that the sysroot's stubs do not list
    ChkUndef { object: PathBuf },
    /// The device layout of SwiftUI types from `ipsw swift-dump` of the iPhone's shared cache
    Dumpgen(dumpgen::Args),
    /// An Info.plist with "$(PRODUCT_MODULE_NAME)." taken out of its strings (Objective-C class names)
    Fixplist { src: PathBuf, out: PathBuf },
    /// MinimumOSVersion in every DIR/*.framework/Info.plist
    Setmin { dir: PathBuf, minimum: String },
}

/// `x86sim dev nosdk ARGS` and `x86sim tool nosdk ARGS`
pub fn run(args: Vec<OsString>) -> Result<i32> {
    let cmd = match Cmd::try_parse_from(std::iter::once(OsString::from("x86sim dev nosdk")).chain(args)) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return Ok(e.exit_code());
        }
    };
    let r = match cmd {
        Cmd::Cc { args } => exec(clang_cmd(false, None).args(args)),
        Cmd::Rncc { args } => exec(clang_cmd(true, None).args(args)),
        Cmd::Swiftc { args } => swiftc(&args, false),
        Cmd::SwiftuiBuild { args } => swiftc(&args, true),
        Cmd::FlutterBuild { debug, app } => flutter::build(&app, debug),
        Cmd::Ship { upload, app } => ship::ship(&app, upload),
        Cmd::RnBuild(b) => rn::build(&b),
        Cmd::RnJs { app, out } => rn::js(&app, &out),
        Cmd::ChkUndef { object } => chk_undef(&object),
        Cmd::Dumpgen(a) => dumpgen::run(&a),
        Cmd::Fixplist { src, out } => fixplist(&src, &out).map(|_| 0),
        Cmd::Setmin { dir, minimum } => {
            for n in setmin(&dir, &minimum)? {
                println!("MinimumOSVersion {minimum} -> {n}");
            }
            Ok(0)
        }
    };
    // a child that failed has said why: its status only
    match r {
        Err(e) if e.downcast_ref::<Exit>().is_some_and(|x| x.1.is_empty()) => Ok(crate::exit::code(&e)),
        r => r,
    }
}

fn exec(c: &mut Command) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    let e = c.exec();
    Err(e).with_context(|| c.get_program().to_string_lossy().into_owned())
}

/// Runs a command; a failure exits with its status (as `set -e` did)
fn run_cmd(c: &mut Command) -> Result<()> {
    let s = c.status().with_context(|| c.get_program().to_string_lossy().into_owned())?;
    if !s.success() {
        bail!(Exit(s.code().unwrap_or(1), String::new()));
    }
    Ok(())
}

/// A command's stdout (it must succeed)
fn output(c: &mut Command) -> Result<String> {
    let o = c.stderr(Stdio::inherit()).output().with_context(|| c.get_program().to_string_lossy().into_owned())?;
    ensure!(o.status.success(), "{} failed", c.get_program().to_string_lossy());
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// clang for arm64 iOS against the sysroot, no host headers (`rn`: libc++ and the React Native header shims first);
/// NOSDK_MIN (default 17.0) and a Flutter framework dir (`fw`)
fn clang_cmd(rn: bool, min_fw: Option<(&str, &Path)>) -> Command {
    let (sr, cl) = (sysroot(), clang());
    let min = min_fw.map(|(m, _)| m.to_string()).unwrap_or_else(|| env_or("NOSDK_MIN", "17.0"));
    let res = Command::new(&cl).arg("-print-resource-dir").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let mut c = Command::new(&cl);
    c.arg("-target").arg(format!("arm64-apple-ios{min}")).arg("-isysroot").arg(&sr).arg("-nostdinc");
    if rn {
        let shim = std::env::var_os("NOSDK_SHIM").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| assets_dir().join("react-native/headers"));
        c.args(["-I", "/usr/include/c++/v1", "-I"]).arg(home().join("swift/darwin/usr/include")).arg("-I").arg(shim);
    }
    c.arg("-isystem").arg(sr.join("usr/include")).arg("-isystem").arg(format!("{res}/include"));
    c.arg("-iframework").arg(sr.join("System/Library/Frameworks"));
    let fw = min_fw.map(|(_, f)| f.as_os_str().to_owned()).or_else(|| std::env::var_os("FLUTTER_FW_DIR").filter(|v| !v.is_empty()));
    if let (Some(f), false) = (fw, rn) {
        c.arg(cat("-F", &f));
    }
    c.arg("-fobjc-arc").arg(format!("-fobjc-runtime=ios-{min}"));
    if rn {
        c.arg("-fno-modules");
    }
    c
}

/// A scratch dir, removed when dropped
fn tmp(prefix: &str) -> Result<super::setup::pods::TempDir> {
    super::setup::pods::tempdir(&std::env::temp_dir(), prefix)
}

/// "-F" + DIR as one argument
fn cat(a: &str, b: impl AsRef<OsStr>) -> OsString {
    let mut s = OsString::from(a);
    s.push(b);
    s
}

/// ld64.lld from the toolset, its "does not support linking for platform iOS" lines dropped; fails when OUT is
/// missing or empty after
fn link(args: &[OsString], out: &Path) -> Result<()> {
    let o = Command::new(home().join("toolset/ld64.lld")).args(args).output().context("ld64.lld")?;
    for l in String::from_utf8_lossy(&o.stdout).lines().chain(String::from_utf8_lossy(&o.stderr).lines()) {
        if !l.contains("does not support linking for platform iOS") {
            println!("{l}");
        }
    }
    ensure!(std::fs::metadata(out).is_ok_and(|m| m.len() > 0), Exit(1, "link failed".into()));
    Ok(())
}

fn os<S: AsRef<OsStr>>(v: &[S]) -> Vec<OsString> {
    v.iter().map(|s| s.as_ref().to_owned()).collect()
}

/// Constant arguments as one whitespace-separated string
fn w(s: &str) -> Vec<OsString> {
    s.split_whitespace().map(OsString::from).collect()
}

/// The text of every file (stubs searched for symbols)
fn texts(files: impl Iterator<Item = PathBuf>) -> Vec<String> {
    files.filter_map(|p| std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())).collect()
}

/// The Swift toolchain's root (swiftc on PATH, links resolved) and the deployment target
fn swift_tc() -> Result<(PathBuf, PathBuf)> {
    let swiftc = on_path("swiftc").context(Exit(1, "swiftc is not on PATH: x86sim dev setup swift".into()))?;
    let tc = std::fs::canonicalize(&swiftc)?.parent().and_then(Path::parent).context("toolchain")?.to_path_buf();
    Ok((swiftc, tc))
}

/// The flags every Swift compile here takes: the sysroot, the stdlib modules, the overlays and their module maps (and
/// -swift-version 5 among them, where swiftui-build.sh had it)
pub fn swift_common(tc: &Path, min: &str, overlays: bool, version: bool) -> Vec<OsString> {
    let (h, sr) = (home(), home().join("iPhoneOS.sdk"));
    let sdkm = h.join("swift/sdkm");
    let darwin = h.join("swift/darwin/usr/include");
    let mut a: Vec<OsString> = vec!["-target".into(), format!("arm64-apple-ios{min}").into(), "-sdk".into(), sr.clone().into(), "-resource-dir".into(), h.join("swift/res").into()];
    let p = |s: &str, x: &Path| [OsString::from(s), x.into()];
    let xcc = |s: &str| [OsString::from("-Xcc"), s.into()];
    if version {
        a.extend(w("-swift-version 5"));
    }
    a.extend(p("-I", &h.join("swift/ovl")));
    if overlays {
        a.extend(p("-I", &darwin).into_iter().chain(xcc("-isystem")).chain(p("-Xcc", &darwin)));
        a.extend(p("-I", &sdkm.join("ovlshims")).into_iter().chain(p("-F", &sdkm.join("Frameworks"))).chain(xcc("-F")).chain(p("-Xcc", &sdkm.join("Frameworks"))));
        a.extend(w("-Xcc -fapinotes-modules -Xcc -fapinotes"));
    }
    a.extend(xcc(&format!("-fmodule-map-file={}/lib/swift/shims/module.modulemap", tc.display())));
    a.extend(xcc(&format!("-I{}/lib/swift/shims", tc.display())));
    a.extend(xcc("-isystem").into_iter().chain(p("-Xcc", &sr.join("usr/include"))));
    a
}

/// swiftc.sh / swiftui-build.sh: [-Onone|-O] -o OUT FILE.swift ...; SwiftUI apps also build the SwiftUI module (when
/// its source is newer) and check every SwiftUI symbol against the stubs before the link
fn swiftc(args: &[OsString], swiftui: bool) -> Result<i32> {
    let (mut opt, mut out, mut files) = ("-O", OsString::from("a.out"), vec![]);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("-o") => out = it.next().cloned().unwrap_or_default(),
            Some("-Onone") => opt = "-Onone",
            Some("-O") => opt = "-O",
            _ => files.push(a.clone()),
        }
    }
    let name = if swiftui { "swiftui-build" } else { "swiftc" };
    ensure!(!files.is_empty(), Exit(2, format!("usage: {name} [-Onone] -o OUT file.swift ...")));
    let (h, sr) = (home(), home().join("iPhoneOS.sdk"));
    let res = h.join("swift/res");
    ensure!(res.join("iphoneos/Swift.swiftmodule").is_dir(), Exit(1, format!("no Swift modules in {}: x86sim dev setup toolchain --mode no-xcode", res.display())));
    let min = env_or("NOSDK_SWIFT_MIN", "17.0");
    let (swiftc, tc) = swift_tc()?;
    let obj = tmp("x86sim-swiftc")?;
    let o = obj.0.join("main.o");
    let out = PathBuf::from(out);
    if swiftui {
        let common = swift_common(&tc, &min, true, true);
        let m = h.join("swift/swiftui");
        std::fs::create_dir_all(&m)?;
        let src = assets_dir().join("swiftui/SwiftUI.swift");
        println!("== module SwiftUI ({})", src.display());
        let mtime = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
        if !m.join("SwiftUI.swiftmodule").is_file() || mtime(&src) > mtime(&m.join("SwiftUI.swiftmodule")) {
            let mut a = w("-module-name SwiftUI -parse-as-library -wmo");
            a.extend(os(&[opt, "-enable-library-evolution"]).into_iter().chain(common.clone()).chain(w("-emit-module -emit-module-path")));
            a.extend([
                m.join("SwiftUI.swiftmodule").into(),
                "-emit-module-interface-path".into(),
                m.join("SwiftUI.swiftinterface").into(),
                "-no-verify-emitted-module-interface".into(),
                src.clone().into(),
            ]);
            run_cmd(Command::new(&swiftc).args(a))?;
        }
        println!("== app ({})", Path::new(&files[0]).file_name().unwrap_or_default().to_string_lossy());
        run_cmd(Command::new(&swiftc).args([opt, "-wmo", "-parse-as-library", "-enable-bare-slash-regex"]).args(&common).arg("-I").arg(&m).arg("-emit-object").arg("-o").arg(&o).args(&files))?;
        println!("== symbol check against the sysroot stubs");
        let fw = sr.join("System/Library/Frameworks");
        let stubs = texts(["SwiftUI", "SwiftUICore", "Combine"].iter().flat_map(|d| glob(&fw.join(format!("{d}.framework")), "", "")).chain(glob(&sr.join("usr/lib"), "", ".tbd")));
        let mut missing = 0;
        for s in undefined(&tc, &o)?.into_iter().filter(|s| s.contains("_$s7SwiftUI") || s.contains("_$s12SwiftUICore")) {
            if !stubs.iter().any(|t| t.contains(&s)) {
                println!("MISSING {s}");
                missing += 1;
            }
        }
        println!("SwiftUI symbols checked, missing {missing}");
        if missing > 0 {
            return Ok(1);
        }
        println!("== link");
    } else {
        let overlays = res.join("iphoneos/Foundation.swiftmodule/arm64-apple-ios.swiftmodule").is_file();
        let module = out.file_name().unwrap_or_default().to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect::<String>();
        let mut common = swift_common(&tc, &min, overlays, false);
        common.extend(os(&["-module-name", &module]));
        run_cmd(Command::new(&swiftc).args([opt, "-wmo", "-swift-version", "5", "-enable-bare-slash-regex"]).args(common).arg("-emit-object").arg("-o").arg(&o).args(&files))?;
    }
    let mut l = os(&["-arch", "arm64", "-platform_version", "ios", &min, "26.0", "-syslibroot"]);
    l.extend([sr.clone().into(), cat("-L", sr.join("usr/lib")), cat("-L", sr.join("usr/lib/swift"))]);
    l.extend(w("-lSystem -lobjc -lswiftCore -lswift_Concurrency -lswift_StringProcessing -lswift_RegexParser"));
    if swiftui {
        l.extend(w("-framework SwiftUI -framework SwiftUICore -framework Combine"));
    }
    if opt == "-Onone" {
        l.push("-lswiftSwiftOnoneSupport".into());
    }
    l.extend(os(&[OsStr::new("-rpath"), OsStr::new("/usr/lib/swift"), OsStr::new("-o"), out.as_os_str(), o.as_os_str()]));
    link(&l, &out)?;
    println!("built {}", out.display());
    Ok(0)
}

/// The undefined symbols of an object (llvm-nm -u), sorted, once each
fn undefined(tc: &Path, o: &Path) -> Result<Vec<String>> {
    let s = output(Command::new(tc.join("bin/llvm-nm")).arg("-u").arg(o))?;
    let mut v: Vec<String> = s.lines().map(|l| l.trim_start().trim_start_matches("U ").to_string()).filter(|l| !l.is_empty()).collect();
    v.sort();
    v.dedup();
    Ok(v)
}

/// chk-undef.sh: the Foundation / ObjC-class symbols an object needs that the stubs do not list
fn chk_undef(o: &Path) -> Result<i32> {
    let sr = home().join("iPhoneOS.sdk");
    let (_, tc) = swift_tc()?;
    let fw = sr.join("System/Library/Frameworks");
    let tbds = texts(glob(&fw, "", "").iter().flat_map(|f| glob(f, "", ".tbd")).chain(glob(&sr.join("usr/lib"), "", ".tbd")));
    let syms: Vec<String> = undefined(&tc, o)?.into_iter().filter(|s| framework_symbol(s)).collect();
    let mut miss = 0;
    for s in &syms {
        let found = match s.strip_prefix("_OBJC_CLASS_$_") {
            Some(n) => tbds.iter().any(|t| has_word(t, n)),
            None => tbds.iter().any(|t| t.contains(s.as_str())),
        };
        if !found {
            println!("MISSING {s}");
            miss += 1;
        }
    }
    println!("checked {} symbols, missing {miss}", syms.len());
    Ok((miss > 0) as i32)
}

/// chk-undef's filter: 10Foundation, _OBJC_CLASS_$_ of NS / UI / SF / CF / CA, or _NS / _UI / _SF / _CF + a capital
fn framework_symbol(s: &str) -> bool {
    let caps = |p: &str| s.match_indices(p).any(|(i, _)| s[i + p.len()..].starts_with(|c: char| c.is_ascii_uppercase()));
    s.contains("10Foundation") || ["NS", "UI", "SF", "CF", "CA"].iter().any(|p| s.contains(&format!("_OBJC_CLASS_$_{p}"))) || ["_NS", "_UI", "_SF", "_CF"].iter().any(|p| caps(p))
}

/// grep -w: WORD with no word character on either side
fn has_word(text: &str, word: &str) -> bool {
    let w = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    !word.is_empty() && text.match_indices(word).any(|(i, _)| !w(text[..i].chars().next_back()) && !w(text[i + word.len()..].chars().next()))
}

fn load_dict(p: &Path) -> Result<plist::Dictionary> {
    plist::from_file(p).with_context(|| p.display().to_string())
}

/// Info.plist written as plistlib wrote it (XML, keys sorted)
fn save_dict(p: &Path, d: &plist::Dictionary) -> Result<()> {
    std::fs::write(p, super::convert::plist_xml(d)?).with_context(|| p.display().to_string())
}

/// Objective-C classes have no module prefix: "$(PRODUCT_MODULE_NAME).SceneDelegate" -> "SceneDelegate"
pub fn fixplist(src: &Path, out: &Path) -> Result<()> {
    fn fix(v: &mut plist::Value) {
        match v {
            plist::Value::String(s) => *s = s.replace("$(PRODUCT_MODULE_NAME).", ""),
            plist::Value::Dictionary(d) => d.values_mut().for_each(fix),
            plist::Value::Array(a) => a.iter_mut().for_each(fix),
            _ => {}
        }
    }
    let mut v = plist::Value::Dictionary(load_dict(src)?);
    fix(&mut v);
    save_dict(out, v.as_dictionary().unwrap())
}

/// MinimumOSVersion in every DIR/*.framework/Info.plist (Flutter does it with plutil on a Mac); the frameworks' names
pub fn setmin(dir: &Path, min: &str) -> Result<Vec<String>> {
    glob(dir, "", ".framework")
        .iter()
        .filter(|f| f.join("Info.plist").is_file())
        .map(|fw| {
            let p = fw.join("Info.plist");
            let mut d = load_dict(&p)?;
            d.insert("MinimumOSVersion".into(), min.into());
            save_dict(&p, &d)?;
            Ok(fw.file_name().unwrap().to_string_lossy().into_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests;
