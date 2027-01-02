//! `x86sim tool NAME ARGS`: the programs other programs run by name (Swift Build, sweetpad, xtool, CocoaPods,
//! Carthage and users' CI run xcodebuild, xcrun, ibtool, momc, xcstringstool and the PATH shims). Setup writes a
//! wrapper for each where they are looked for (`exec "<x86sim>" tool NAME "$@"`, the one exception to "no links"):
//! on x86Sim's bin dir, in the Darwin SDK bundle, in a shim dir a caller puts on PATH.
//!
//! A tool is one line in [`TOOLS`]. The dispatch runs before x86sim's config and logging (`main`): xcrun runs
//! thousands of times in one build, so a tool sets up only what it needs itself. A name "FILE@VARIANT" is a tool whose
//! wrapper is named FILE: the same program name doing what one caller's PATH dir did (xcrun@carthage, codesign@lines).
use super::xcodebuild as xb;
use super::{dev_home, sdk_bundle};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Where a tool's wrapper goes
#[derive(Debug, Clone, Copy)]
pub enum Place {
    /// x86Sim's bin dir for users and CI (dev_home()/bin: xcodebuild, xcrun, xcode-select, fastlane)
    Bin,
    /// the SDK bundle's Developer/usr/bin (Xcode's; `xcode-select -p` points there)
    SdkDeveloper,
    /// every platform's Developer/usr/bin in the SDK bundle (Swift Build and xtool look for ibtool, momc, ... there)
    SdkPlatforms,
    /// a shim dir a caller puts first on PATH: dev_home()/shims/NAME (xcbuild, CocoaPods, Carthage, ...)
    Shims(&'static str),
    /// a fixed dir its own setup step writes the wrapper into (the `pod` wrapper in the CocoaPods home)
    Dir(fn() -> PathBuf),
}

/// A program run by name
pub struct Tool {
    /// what `x86sim tool` takes; its wrapper's file name is the part before any "@"
    pub name: &'static str,
    pub places: &'static [Place],
    /// the tool's main: its arguments (after the name); returns the exit status
    pub run: fn(Vec<OsString>) -> Result<i32>,
}

/// Every tool. Add one line per tool; its module owns the rest.
pub const TOOLS: &[Tool] = &[
    #[cfg(unix)]
    Tool { name: "pod", places: &[Place::Dir(super::setup::pods::bin_dir)], run: super::setup::pods::run },
    Tool { name: "xcbuild", places: &[], run: super::xcbuild::run },
    Tool { name: "intentbuilderc", places: &[], run: super::intentbuilder::run },
    Tool { name: "plutil", places: &[Place::Bin, Place::Shims("cocoapods")], run: super::shims::plutil },
    Tool { name: "PlistBuddy", places: &[Place::Bin, Place::Shims("cocoapods")], run: super::shims::plist_buddy },
    Tool { name: "ditto", places: &[Place::Shims("cocoapods")], run: super::shims::ditto },
    Tool { name: "command", places: &[Place::Shims("cocoapods")], run: super::shims::command },
    Tool { name: "codesign@cocoapods", places: &[Place::Shims("cocoapods")], run: super::shims::codesign },
    #[cfg(unix)]
    Tool { name: "codesign@flutter", places: &[Place::Shims("flutter"), Place::Dir(super::nosdk::shims_dir)], run: super::shims::codesign_flutter },
    #[cfg(not(unix))]
    Tool { name: "codesign@flutter", places: &[Place::Shims("flutter")], run: super::shims::codesign_flutter },
    Tool { name: "xcodebuild@flutter", places: &[Place::Shims("flutter")], run: super::shims::xcodebuild_flutter },
    Tool { name: "strip", places: &[Place::Shims("flutter")], run: super::shims::strip },
    Tool { name: "install_name_tool", places: &[Place::Shims("flutter")], run: super::shims::install_name_tool },
    Tool { name: "clang", places: &[Place::Shims("flutter/clang-darwin.d")], run: super::shims::clang },
    Tool { name: "dsymutil", places: &[Place::Shims("flutter")], run: super::shims::dsymutil },
    Tool { name: "ld", places: &[Place::Shims("flutter")], run: super::shims::ld },
    Tool { name: "lipo", places: &[Place::Shims("flutter"), Place::Shims("carthage")], run: super::shims::lipo },
    Tool { name: "otool", places: &[Place::Shims("flutter")], run: super::shims::otool },
    // the no-Xcode mode: its build commands (wrappers under the sysroot's home, nosdk::write_wrappers) and its shims
    #[cfg(unix)]
    Tool { name: "nosdk", places: &[], run: super::nosdk::run },
    #[cfg(unix)]
    Tool { name: "clang-darwin", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::clang_darwin },
    #[cfg(unix)]
    Tool { name: "xcrun@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::xcrun },
    #[cfg(unix)]
    Tool { name: "xcodebuild@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::xcodebuild },
    #[cfg(unix)]
    Tool { name: "lipo@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::lipo },
    #[cfg(unix)]
    Tool { name: "otool@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::otool },
    #[cfg(unix)]
    Tool { name: "install_name_tool@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::install_name_tool },
    #[cfg(unix)]
    Tool { name: "strip@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::strip },
    #[cfg(unix)]
    Tool { name: "dsymutil@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::dsymutil },
    #[cfg(unix)]
    Tool { name: "ld@nosdk", places: &[Place::Dir(super::nosdk::shims_dir)], run: super::nosdk::shims::ld },
    // cargo's linker and cc-rs's compiler for the two iOS targets (build/rust.rs)
    #[cfg(unix)]
    Tool { name: "aarch64-apple-ios-sim-cc", places: &[Place::Shims("rust")], run: super::build::rust::cc_sim },
    #[cfg(unix)]
    Tool { name: "aarch64-apple-ios-cc", places: &[Place::Shims("rust")], run: super::build::rust::cc_device },
    // the Mac tools the .NET iOS workload's tasks run (build/dotnet.rs)
    #[cfg(unix)]
    Tool { name: "codesign", places: &[Place::Shims("dotnet")], run: super::build::dotnet::codesign },
    #[cfg(unix)]
    Tool { name: "derq", places: &[Place::Shims("dotnet")], run: super::build::dotnet::derq },
    Tool { name: "xcodebuild", places: &[Place::Bin, Place::SdkDeveloper], run: xb::run },
    Tool { name: "xcode-select", places: &[Place::Bin, Place::SdkDeveloper], run: xb::helpers::xcode_select_main },
    Tool { name: "fastlane", places: &[Place::Bin], run: xb::helpers::fastlane_main },
    Tool { name: "xcrun", places: &[Place::Bin, Place::Shims("flutter"), Place::Shims("rust")], run: super::xcrun::run },
    Tool { name: "xcrun@carthage", places: &[Place::Shims("carthage")], run: super::xcrun::run_carthage },
    Tool { name: "xcrun@dotnet", places: &[Place::Shims("dotnet")], run: super::xcrun::run_dotnet },
    #[cfg(unix)]
    Tool { name: "swbuild-events", places: &[Place::Shims("swiftbuild")], run: xb::helpers::swbuild_events_main },
    #[cfg(unix)]
    Tool { name: "xcode-provisioning", places: &[Place::Shims("swiftbuild")], run: xb::helpers::provisioning_main },
    Tool { name: "ld@swiftbuild", places: &[Place::Shims("swiftbuild-bin")], run: xb::helpers::ld_main },
    Tool { name: "codesign@lines", places: &[Place::Shims("apple-tool-lines")], run: xb::helpers::codesign_lines },
    Tool { name: "actool@lines", places: &[Place::Shims("apple-tool-lines")], run: xb::helpers::actool_lines },
    Tool { name: "appintentsmetadataprocessor", places: &[Place::Shims("apple-tool-lines")], run: xb::helpers::metadata_lines },
    Tool { name: "appintentsnltrainingprocessor", places: &[Place::Shims("apple-tool-lines")], run: xb::helpers::nltraining_lines },
    Tool { name: "exutil", places: &[Place::Shims("apple-tool-lines"), Place::SdkDeveloper, Place::SdkPlatforms, Place::Bin], run: xb::helpers::exutil_main },
    // the Xcode-project kinds' tools (build/): Carthage and Tuist as the build runs them, NativeScript's CLI for iOS,
    // Unity's libtool (its wrapper written into the exported project)
    #[cfg(unix)]
    Tool { name: "carthage", places: &[], run: super::build::gen::carthage_main },
    #[cfg(unix)]
    Tool { name: "tuist", places: &[], run: super::build::tuist::main },
    #[cfg(unix)]
    Tool { name: "ns", places: &[Place::Shims("nativescript")], run: super::build::shells::ns_main },
    #[cfg(unix)]
    Tool { name: "libtool", places: &[], run: super::build::shells::libtool },
    Tool { name: "ibtool", places: &[Place::SdkPlatforms], run: super::ib::run },
    Tool { name: "actool", places: &[Place::Bin, Place::SdkPlatforms], run: super::shims::actool },
    Tool { name: "momc", places: &[Place::SdkPlatforms], run: super::momc::run },
    Tool { name: "xcstringstool", places: &[Place::SdkPlatforms], run: super::xcstrings::run },
    #[cfg(unix)]
    Tool { name: "metal", places: &[Place::Bin, Place::SdkDeveloper, Place::SdkPlatforms], run: super::metal::run_metal },
    #[cfg(unix)]
    Tool { name: "metallib", places: &[Place::Bin, Place::SdkDeveloper, Place::SdkPlatforms], run: super::metal::run_metallib },
    #[cfg(unix)]
    Tool { name: "darwin-exec", places: &[Place::Bin], run: super::darwin_exec::run },
    #[cfg(windows)]
    Tool { name: "metal", places: &[Place::Bin, Place::SdkDeveloper, Place::SdkPlatforms], run: run_metal_windows },
    #[cfg(windows)]
    Tool { name: "metallib", places: &[Place::Bin, Place::SdkDeveloper, Place::SdkPlatforms], run: run_metallib_windows },
    #[cfg(windows)]
    Tool { name: "darwin-exec", places: &[Place::Bin], run: run_darwin_exec_windows },
];

#[cfg(windows)]
fn metalc_mode_windows() -> &'static str {
    if let Some(m) = super::var("DARWINKIT_METALC_MODE") {
        match m.trim().to_ascii_lowercase().as_str() {
            "darling" | "off" | "disabled" | "0" => return "darling",
            "tier1" | "strict" | "only" => return "tier1",
            "auto" | "1" | "on" => return "auto",
            _ => {}
        }
    }
    if let Some(t) = super::var("DARWINKIT_METALC") {
        if matches!(t.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off") {
            return "darling";
        }
    }
    "auto"
}

#[cfg(windows)]
fn find_metalc_windows() -> Option<PathBuf> {
    if let Some(p) = super::var("DARWINKIT_METALC") {
        let lower = p.to_ascii_lowercase();
        if !matches!(lower.as_str(), "0" | "1" | "true" | "false" | "yes" | "no" | "off" | "on") {
            let pb = PathBuf::from(&p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    if let Ok(exe) = crate::canonical_current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("darwinkit-metalc.exe");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let home_bin = dev_home().join("bin").join("darwinkit-metalc.exe");
    if home_bin.is_file() {
        return Some(home_bin);
    }
    crate::platform::find_on_path("darwinkit-metalc")
}

#[cfg(windows)]
fn run_metal_tool_windows(tool: &str, argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    let mode = metalc_mode_windows();
    if mode != "darling" {
        match find_metalc_windows() {
            Some(bin) => {
                let status = std::process::Command::new(&bin)
                    .arg(tool)
                    .args(&args)
                    .status()
                    .with_context(|| format!("running darwinkit-metalc ({})", bin.display()))?;
                let code = status.code().unwrap_or(1);
                if code == 42 {
                    if mode == "tier1" {
                        anyhow::bail!(
                            "shader requires Tier-2 Metal features under DARWINKIT_METALC_MODE=tier1"
                        );
                    }
                    eprintln!(
                        "metal: Tier-1 darwinkit-metalc requested Tier-2 fallback; delegating to guest {tool}"
                    );
                } else {
                    return Ok(code);
                }
            }
            None if mode == "tier1" => {
                anyhow::bail!(
                    "DARWINKIT_METALC_MODE=tier1 requested, but darwinkit-metalc.exe was not found"
                );
            }
            None => {}
        }
    }
    crate::sim_backend::run_guest_tool(tool, &args)
}

#[cfg(windows)]
fn run_metal_windows(argv: Vec<OsString>) -> Result<i32> {
    run_metal_tool_windows("metal", argv)
}

#[cfg(windows)]
fn run_metallib_windows(argv: Vec<OsString>) -> Result<i32> {
    run_metal_tool_windows("metallib", argv)
}

#[cfg(windows)]
fn run_darwin_exec_windows(argv: Vec<OsString>) -> Result<i32> {
    crate::sim_backend::run_guest_tool("darwin-exec", &strings(argv))
}

/// A tool's arguments as text
pub fn strings(argv: Vec<OsString>) -> Vec<String> {
    argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect()
}

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

/// Resolves the actual written wrapper path in `dir` for `file` (accounting for `.exe`/`.cmd` on Windows).
fn wrapper_path_in(dir: &Path, file: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let stem = file.strip_suffix(".exe").unwrap_or(file);
        let exe = dir.join(format!("{stem}.exe"));
        if exe.is_file() {
            return exe;
        }
        let cmd = dir.join(format!("{stem}.cmd"));
        if cmd.is_file() {
            return cmd;
        }
        exe
    }
    #[cfg(not(windows))]
    {
        dir.join(file)
    }
}

/// A tool's wrapper in `dir`, written when missing or stale: its path
pub fn shim_path_in(dir: &Path, name: &str) -> Result<PathBuf> {
    write_wrapper(dir, name)?;
    Ok(wrapper_path_in(dir, file_name(name)))
}

/// The file name a tool's wrapper has (its name before any "@")
pub fn file_name(name: &str) -> &str {
    name.split('@').next().unwrap_or(name)
}

/// The wrapper of the tool named NAME in the shim dir DIR (`shim_path("flutter", "strip")`; a NAME with a "/" is in a
/// dir below: "clang-darwin.d/clang"), written when missing; None when no tool goes there
pub fn shim_path(dir: &str, name: &str) -> Option<PathBuf> {
    let (sub, file) = match name.rsplit_once('/') {
        Some((s, f)) => (format!("{dir}/{s}"), f),
        None => (dir.to_string(), name),
    };
    let t = TOOLS.iter().find(|t| file_name(t.name) == file && t.places.iter().any(|p| matches!(p, Place::Shims(d) if *d == sub)))?;
    let d = dev_home().join("shims").join(&sub);
    write_wrapper(&d, t.name).ok()?;
    Some(wrapper_path_in(&d, file))
}

/// The first dir of a place with every wrapper that goes there written: what a caller puts on PATH
pub fn ready(p: Place) -> Result<PathBuf> {
    let d = dirs(p).into_iter().next().context("no such dir")?;
    let same = |q: &Place| std::mem::discriminant(q) == std::mem::discriminant(&p) && !matches!((q, p), (Place::Shims(a), Place::Shims(b)) if *a != b);
    for t in TOOLS.iter().filter(|t| t.places.iter().any(same)) {
        write_wrapper(&d, t.name)?;
    }
    Ok(d)
}

/// `x86sim tool NAME ARGS` (from main, before anything else)
pub fn main(mut args: Vec<OsString>) -> ExitCode {
    crate::platform::ignore_sigpipe();
    if args.is_empty() {
        eprintln!("usage: x86sim tool NAME [ARGS]: {}", TOOLS.iter().map(|t| t.name).collect::<Vec<_>>().join(", "));
        return ExitCode::from(2);
    }
    let name = args.remove(0);
    // `x86sim tool --wrappers DIR`: the bin dir's wrappers (xcodebuild, xcrun, ...) for this x86sim written into DIR (a
    // test's own PATH dir)
    if name == "--wrappers" {
        let Some(dir) = args.first().map(PathBuf::from) else {
            eprintln!("usage: x86sim tool --wrappers DIR");
            return ExitCode::from(2);
        };
        let r = TOOLS.iter().filter(|t| t.places.iter().any(|p| matches!(p, Place::Bin))).try_for_each(|t| write_wrapper(&dir, t.name).map(drop));
        return ExitCode::from(crate::exit::report(r.map(|_| 0)) as u8);
    }
    let Some(t) = name.to_str().and_then(find) else {
        eprintln!("x86sim tool: no tool {}", name.to_string_lossy());
        return ExitCode::from(2);
    };
    crate::platform::name_process(file_name(t.name));
    // an error prints as "NAME: why" (an exit::Exit keeps its status)
    ExitCode::from(crate::exit::report((t.run)(args).map_err(|e| e.context(file_name(t.name)))).clamp(0, 255) as u8)
}

/// The platforms whose Developer/usr/bin Swift Build and xtool look in
pub const PLATFORMS: &[&str] = &["iPhoneOS", "MacOSX", "AppleTVOS", "WatchOS", "XROS", "iPhoneSimulator", "AppleTVSimulator", "WatchSimulator", "XRSimulator"];

/// The directories a place stands for (SdkPlatforms: the platforms the SDK bundle has)
pub fn dirs(p: Place) -> Vec<PathBuf> {
    match p {
        Place::Bin => vec![dev_home().join("bin")],
        Place::SdkDeveloper => vec![sdk_bundle().join("Developer/usr/bin")],
        Place::SdkPlatforms => {
            let b = sdk_bundle().join("Developer/Platforms");
            PLATFORMS.iter().map(|p| b.join(format!("{p}.platform"))).filter(|d| d.is_dir()).map(|d| d.join("Developer/usr/bin")).collect()
        }
        Place::Shims(n) => vec![dev_home().join("shims").join(n)],
        Place::Dir(f) => vec![f()],
    }
}

/// The x86sim the wrappers run: the install's stable path (X86SIM_ROOT's build, which an AppImage keeps across
/// versions), else this binary
pub fn exe() -> PathBuf {
    let p = crate::dev::repo_root_dir().join(format!("tools/launcher/target/release/x86sim{}", crate::platform::EXE_SUFFIX));
    if p.is_file() {
        p
    } else {
        crate::dev::current_bin()
    }
}

pub fn wrapper(name: &str) -> String {
    format!("#!/bin/sh\nexec \"{}\" tool {name} \"$@\"\n", exe().display())
}

/// Writes one wrapper (only when its text changed); returns whether it did
pub fn write_wrapper(dir: &Path, name: &str) -> Result<bool> {
    #[cfg(unix)]
    {
        write_file(dir, file_name(name), &wrapper(name))
    }
    #[cfg(windows)]
    {
        crate::platform::write_pe_tool_shim(dir, file_name(name), &exe(), name)
    }
}

/// Writes an executable DIR/FILE with TEXT (only when its text changed); returns whether it did
pub fn write_file(dir: &Path, file: &str, text: &str) -> Result<bool> {
    let p = dir.join(file);
    if std::fs::read_to_string(&p).is_ok_and(|s| s == text) {
        return Ok(false);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(".{file}.tmp"));
    std::fs::write(&tmp, text)?;
    crate::platform::set_executable(&tmp)?;
    // a link or another file there (an older install's) is replaced
    let _ = std::fs::remove_file(&p);
    std::fs::rename(&tmp, &p).with_context(|| format!("writing {}", p.display()))?;
    Ok(true)
}

/// Every wrapper an install has, as (required, dir, file, text): the bin and shim dirs (not required: written when
/// used), the SDK bundle's places when it has a Developer dir, a fixed dir once its setup made it (`pod`, the no-Xcode
/// shims), the no-Xcode mode's commands and the Developer dir `xcode-select -p` made
fn targets() -> Vec<(bool, PathBuf, String, String)> {
    let sdk = sdk_bundle().join("Developer").is_dir();
    let mut v = vec![];
    for t in TOOLS {
        for &pl in t.places {
            let keep = match pl {
                Place::SdkDeveloper | Place::SdkPlatforms => sdk,
                Place::Dir(f) => f().is_dir(),
                Place::Bin | Place::Shims(_) => true,
            };
            let req = !matches!(pl, Place::Bin | Place::Shims(_));
            v.extend(dirs(pl).into_iter().filter(|_| keep).map(|d| (req, d, file_name(t.name).to_string(), wrapper(t.name))));
        }
    }
    #[cfg(unix)]
    if super::nosdk::home().is_dir() {
        v.extend(super::nosdk::WRAPPERS.iter().map(|(f, cmd)| {
            let p = super::nosdk::home().join(f);
            (true, p.parent().unwrap().to_path_buf(), p.file_name().unwrap().to_string_lossy().into_owned(), wrapper(&format!("nosdk {cmd}")))
        }));
    }
    let dev = xb::helpers::developer_dir().join("usr/bin");
    if dev.is_dir() {
        v.extend(["xcodebuild", "xcode-select"].map(|t| (true, dev.clone(), t.to_string(), wrapper(t))));
    }
    v
}

/// Writes every wrapper an install has (an older install's files and links there replaced: the upgrade from
/// omarchy-apple-dev's, a moved x86Sim); returns how many changed
pub fn write_wrappers() -> Result<usize> {
    targets().iter().try_fold(0, |n, (_, d, f, text)| Ok(n + write_file(d, f, text)? as usize))
}

/// The installed wrappers that are not this x86sim's (`x86sim dev setup repair` rewrites them)
pub fn stale() -> Vec<PathBuf> {
    targets()
        .into_iter()
        .map(|(req, d, f, text)| (req, d.join(f), text))
        .filter(|(req, p, text)| match std::fs::symlink_metadata(p) {
            Ok(m) => m.is_symlink() || std::fs::read_to_string(p).ok().as_ref() != Some(text),
            Err(_) => *req,
        })
        .map(|(_, p, _)| p)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_is_one_exec() {
        let w = wrapper("xcrun");
        assert!(w.starts_with("#!/bin/sh\nexec \""));
        assert!(w.ends_with("\" tool xcrun \"$@\"\n"));
        assert_eq!(w.lines().count(), 2);
    }

    #[test]
    fn names_are_unique() {
        let mut v: Vec<_> = TOOLS.iter().map(|t| t.name).collect();
        v.sort();
        v.dedup();
        assert_eq!(v.len(), TOOLS.len());
    }

    #[test]
    fn write_once() {
        let d = std::env::temp_dir().join(format!("x86sim-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert!(write_wrapper(&d, "momc").unwrap());
        assert!(!write_wrapper(&d, "momc").unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.join("momc")).unwrap().permissions().mode() & 0o777, 0o755);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
