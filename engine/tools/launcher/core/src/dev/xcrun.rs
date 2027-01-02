//! xcrun on Linux: SDK paths and versions from the Darwin SDK bundle, Xcode's tools mapped to the toolchain's (clang
//! with an Apple target, LLVM's binutils, the SDK's ld64.lld), `simctl list` from x86Sim's devices, `xcresulttool`
//! Apple's own (x86sim xcresulttool). What it answers depends on whose PATH dir it is found in, as the fork's xcruns
//! did (the tests below list each one's answers):
//!
//! - `xcrun` (x86Sim's bin dir, the flutter and rust shim dirs): users, CI, Swift Build script phases, Flutter,
//!   xcbuild, CocoaPods and cargo. simctl lists the devices (fastlane scan picks its destination there), boot /
//!   shutdown answer done; $SDKROOT picks the SDK; --find / tools go to the flutter shims, then llvm-NAME, then NAME;
//!   clang gets the SDK's -target and -isysroot; codesign does nothing (xtool signs the app).
//! - `xcrun@carthage`: Carthage. xcodebuild is the stand-in, swift / dwarfdump / rm the system's, `simctl list` one
//!   simulator per simulator SDK (Carthage wants a UUID per platform); everything else as xcrun@dotnet.
//! - `xcrun@dotnet`: the .NET iOS SDK's MSBuild tasks. actool / ibtool (xml1 answers made from their text), clang with
//!   a -target from -arch and -m<os>-version-min and the SDK's ld64.lld, LLVM's binutils, codesign and derq (core
//!   dev::build::dotnet), `simctl list runtimes`; anything else is refused (exit 72).
use super::tools;
use anyhow::{Context, Result};
use indexmap::IndexMap;
use serde::Serialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use crate::dev::tools::strings;

/// What a call comes to
#[derive(Debug, PartialEq)]
enum Do {
    /// a line on stdout, then this status
    Out(String, i32),
    /// a line on stderr, then this status
    Err(String, i32),
    Status(i32),
    Exec(PathBuf, Vec<String>),
    /// run it; its text answer as an xml1 plist
    Xml1(PathBuf, Vec<String>),
    /// a tool of this process
    Tool(&'static str, Vec<String>),
    /// `simctl list` of x86Sim's devices (and boot / shutdown)
    Simctl(Vec<String>),
    /// Carthage's `simctl list`: one simulator per simulator SDK
    SdkSimulators,
}

/// What a call looks up
trait Look {
    /// a tool of the flutter shims (strip, install_name_tool, clang-darwin.d/clang, ...)
    fn shim(&self, name: &str) -> Option<PathBuf>;
    /// `command -v`
    fn which(&self, name: &str) -> Option<PathBuf>;
    /// an SDK's version (its SDKSettings.json or .plist)
    fn version(&self, settings: &Path) -> Option<String>;
    fn env(&self, k: &str) -> Option<String>;
    fn home(&self) -> PathBuf;
    /// bundled / built-in DarwinKit tool (actool, rcodesign, plutil, PlistBuddy, ...)
    fn bundled(&self, _name: &str) -> Option<PathBuf> {
        None
    }
    fn is_dir(&self, p: &Path) -> bool;
    fn is_file(&self, _p: &Path) -> bool {
        false
    }
}

struct Host;

impl Look for Host {
    fn shim(&self, name: &str) -> Option<PathBuf> {
        // Never materialize clang-darwin shim if neither the SDK bundle nor a host clang exists.
        if name == "clang-darwin.d/clang" {
            let has_clang = super::shims::on_path("clang").is_some()
                || super::shims::toolchain().join(format!("clang{}", crate::platform::EXE_SUFFIX)).is_file();
            let has_ld = super::shims::bundle().join(format!("toolset/bin/ld64.lld{}", crate::platform::EXE_SUFFIX)).is_file();
            if !has_clang || !has_ld {
                return None;
            }
        }
        let (dir, file) = name.rsplit_once('/').map_or(("flutter".to_string(), name), |(d, f)| (format!("flutter/{d}"), f));
        let p = tools::shim_path(&dir, file)?;
        p.is_file().then_some(p)
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        command_v(name)
    }
    fn bundled(&self, name: &str) -> Option<PathBuf> {
        match name {
            "actool" => super::shims::find_bundled_binary(
                "actool",
                &["xtool", "xtool/usr/bin", "actool", "usr/share/x86sim/xtool/usr/bin", "usr/share/x86sim/actool"],
            ),
            "rcodesign" => super::shims::find_bundled_binary("rcodesign", &[]),
            "lipo" => {
                // Return an executable `x86sim tool lipo` wrapper (which accepts standard lipo argv),
                // never raw `darwinkit-pkgtools` (whose argv[1] expects a subcommand name).
                if super::shims::find_bundled_binary("darwinkit-pkgtools", &[]).is_some() {
                    let p = tools::shim_path_in(&tools::dirs(tools::Place::Bin)[0], "lipo").ok()?;
                    return p.is_file().then_some(p);
                }
                None
            }
            "plutil" | "PlistBuddy" | "xcodebuild" | "xcode-select" | "ibtool" | "momc" | "xcstringstool" | "metal" | "metallib" => {
                let p = tools::shim_path_in(&tools::dirs(tools::Place::Bin)[0], name).ok()?;
                p.is_file().then_some(p)
            }
            _ => None,
        }
    }
    fn version(&self, f: &Path) -> Option<String> {
        if f.extension().is_some_and(|e| e == "json") {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(f).ok()?).ok()?;
            return v["Version"].as_str().map(String::from);
        }
        plist::from_file::<_, plist::Dictionary>(f).ok()?.get("Version")?.as_string().map(String::from)
    }
    fn env(&self, k: &str) -> Option<String> {
        std::env::var(k).ok().filter(|v| !v.is_empty())
    }
    fn home(&self) -> PathBuf {
        super::home()
    }
    fn is_dir(&self, p: &Path) -> bool {
        p.is_dir()
    }
    fn is_file(&self, p: &Path) -> bool {
        p.is_file()
    }
}

/// `command -v NAME`: a path that is an executable file, or NAME found on PATH
pub fn command_v(name: &str) -> Option<PathBuf> {
    crate::platform::find_on_path(name)
}

fn log_call(var: &str, args: &[String]) {
    if let Some(f) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(f, "xcrun {}", args.join(" "));
        }
    }
}

const PLATFORMS: [(&str, &str, &str); 9] = [
    ("iphonesimulator", "iPhoneSimulator", "ios-simulator"),
    ("iphoneos", "iPhoneOS", "ios"),
    ("appletvsimulator", "AppleTVSimulator", "tvos-simulator"),
    ("appletvos", "AppleTVOS", "tvos"),
    ("watchsimulator", "WatchSimulator", "watchos-simulator"),
    ("watchos", "WatchOS", "watchos"),
    ("xrsimulator", "XRSimulator", "xros-simulator"),
    ("xros", "XROS", "xros"),
    ("macosx", "MacOSX", "macos"),
];

/// SDK name (or a name it starts with: iphonesimulator27.2) -> (platform dir, clang's OS)
fn platform_of(sdk: &str) -> Option<(&'static str, &'static str)> {
    PLATFORMS.iter().find(|p| sdk.starts_with(p.0)).map(|p| (p.1, p.2))
}

fn join_slash(base: &Path, rel: &str) -> PathBuf {
    let b = base.to_string_lossy().replace('\\', "/");
    PathBuf::from(format!("{}/{}", b.trim_end_matches('/'), rel.trim_start_matches('/')))
}

fn sdk_path(bundle: &Path, plat: &str) -> PathBuf {
    join_slash(bundle, &format!("Developer/Platforms/{plat}.platform/Developer/SDKs/{plat}.sdk"))
}

fn exec_do(d: Do) -> Result<i32> {
    match d {
        Do::Out(s, c) => {
            println!("{s}");
            Ok(c)
        }
        Do::Err(s, c) => {
            eprintln!("{s}");
            Ok(c)
        }
        Do::Status(c) => Ok(c),
        Do::Exec(p, a) => {
            let mut cmd = Command::new(&p);
            cmd.args(&a);
            match crate::platform::exec_replace(&mut cmd) {
                Ok(rc) => Ok(rc),
                Err(e) => {
                    eprintln!("xcrun: {}: {e}", p.display());
                    // (the shell's exec: 2 for a word it takes as an option, 127 for a program it can't run)
                    Ok(if p.to_string_lossy().starts_with('-') { 2 } else { 127 })
                }
            }
        }
        Do::Xml1(p, a) => {
            let out = Command::new(&p).args(&a).stderr(std::process::Stdio::inherit()).output().with_context(|| p.display().to_string())?;
            use std::io::Write;
            #[cfg(unix)]
            std::io::stdout().write_all(&super::build::dotnet::xml1(&String::from_utf8_lossy(&out.stdout))?)?;
            #[cfg(not(unix))]
            std::io::stdout().write_all(&out.stdout)?;
            Ok(out.status.code().unwrap_or(1))
        }
        Do::Tool(name, a) => {
            let t = tools::find(name).with_context(|| format!("no tool {name}"))?;
            (t.run)(a.into_iter().map(OsString::from).collect())
        }
        Do::Simctl(a) => simctl(&a),
        Do::SdkSimulators => sdk_simulators(),
    }
}

// ------------------------------------------------------------------------------------------------ the general xcrun

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    if args.first().is_some_and(|a| a == "xcresulttool") {
        // Apple's own xcresulttool, from the user's Xcode.xip, run in a booted device
        let mut cmd = Command::new(crate::dev::current_bin());
        cmd.arg("xcresulttool").args(&args[1..]);
        return crate::platform::exec_replace(&mut cmd);
    }
    if args.first().is_none_or(|a| a != "simctl") {
        log_call("XCRUN_SHIM_LOG", &args);
    }
    exec_do(general(&args, &Host))
}

fn general(args: &[String], l: &dyn Look) -> Do {
    if args.first().is_some_and(|a| a == "simctl") {
        return Do::Simctl(args[1..].to_vec());
    }
    // the Darwin SDK bundle as the flutter shims find it ($DARWIN_SDK_BUNDLE, else SwiftPM's in ~/.config, ~/.swiftpm)
    let bundle = l.env("DARWIN_SDK_BUNDLE").map(PathBuf::from).unwrap_or_else(|| {
        let b = l.env("XDG_CONFIG_HOME").map_or_else(|| l.home().join(".config"), PathBuf::from).join("swiftpm/swift-sdks/darwin.artifactbundle");
        if l.is_dir(&b) {
            b
        } else {
            l.home().join(".swiftpm/swift-sdks/darwin.artifactbundle")
        }
    });
    let path_of = |sdk: &str| sdk_path(&bundle, platform_of(sdk).map_or("iPhoneOS", |p| p.0));
    let platform_usrbin = |sdk: &str, name: &str| {
        let plat = platform_of(sdk).map_or("iPhoneOS", |p| p.0);
        let p = join_slash(&bundle, &format!("Developer/Platforms/{plat}.platform/Developer/usr/bin/{name}"));
        l.is_file(&p).then_some(p)
    };
    // inside a build (Xcode sets SDKROOT to the SDK's path or name) xcrun follows it
    let mut sdk = match l.env("SDKROOT") {
        Some(r) if r.starts_with('/') || r.contains('/') || r.contains('\\') => {
            let b = Path::new(&r).file_name().map(|f| f.to_string_lossy().trim_end_matches(".sdk").to_lowercase()).unwrap_or_default();
            b.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').to_string()
        }
        Some(r) => r,
        None => "iphoneos".into(),
    };
    let clang = || l.shim("clang-darwin.d/clang").unwrap_or_else(|| "clang".into());
    // xcrun reads all its own options before the first positional tool name (`--show-sdk-path --sdk iphonesimulator`
    // stays supported), then stops option parsing once the tool name is seen so flags like `xcrun swift --version`
    // or `xcrun ibtool --sdk ...` go to the tool verbatim (#234).
    let (mut rest, mut action, mut find, mut seen_tool) = (vec![], None::<&str>, None::<String>, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if seen_tool {
            rest.push(a.clone());
            continue;
        }
        match a.as_str() {
            "--sdk" | "-sdk" => sdk = it.next().cloned().unwrap_or_default(),
            "--version" => return Do::Out("xcrun version 71.".into(), 0),
            "--show-sdk-path" | "--show-sdk-version" | "--show-sdk-platform-version" => action = Some(a.as_str()),
            "--find" | "-f" => find = Some(it.next().cloned().unwrap_or_default()),
            _ => {
                seen_tool = true;
                rest.push(a.clone());
            }
        }
    }
    match action {
        Some("--show-sdk-path") => {
            let p = path_of(&sdk);
            if l.is_dir(&p) {
                return Do::Out(p.display().to_string(), 0);
            }
            return Do::Err(
                format!("xcrun: SDK '{sdk}' cannot be located at {} (install an Apple SDK first)", p.display()),
                1,
            );
        }
        Some(_) => {
            return match l.version(&path_of(&sdk).join("SDKSettings.json")) {
                Some(v) => Do::Out(v, 0),
                None => Do::Err(format!("xcrun: no SDKSettings.json in {}", path_of(&sdk).display()), 1),
            }
        }
        None => {}
    }
    if let Some(n) = find {
        if n.is_empty() {
            return Do::Err("xcrun: --find requires a tool name".into(), 1);
        }
        if matches!(n.as_str(), "clang" | "clang++" | "cc") {
            let found = l.shim("clang-darwin.d/clang").or_else(|| l.which(&n));
            return match found {
                Some(p) => Do::Out(p.display().to_string(), 0),
                None => Do::Err(format!("xcrun: unable to find utility \"{n}\""), 1),
            };
        }
        if matches!(n.as_str(), "metal" | "metallib" | "plutil" | "PlistBuddy" | "actool" | "ibtool" | "momc" | "xcstringstool" | "xcodebuild" | "xcode-select" | "rcodesign") {
            if let Some(p) = l.bundled(&n).or_else(|| platform_usrbin(&sdk, &n)).or_else(|| l.which(&n)) {
                return Do::Out(p.display().to_string(), 0);
            }
        }
        return match l
            .shim(&n)
            .or_else(|| platform_usrbin(&sdk, &n))
            .or_else(|| l.which(&format!("llvm-{}", n.replace('_', "-"))))
            .or_else(|| l.which(&n))
            .or_else(|| l.bundled(&n))
        {
            Some(p) => Do::Out(p.display().to_string(), 0),
            None => Do::Status(1),
        };
    }
    let Some((tool, rest)) = rest.split_first() else { return Do::Status(0) };
    match tool.as_str() {
        "clang" | "clang++" | "cc" => {
            // Apple's clang targets the SDK xcrun picked; the Linux one targets Linux. Without -target / -isysroot in the
            // arguments (`xcrun --sdk macosx clang -dynamiclib ...` in CocoaPods hooks), the SDK's own
            let mut a = vec![];
            if !rest.iter().any(|x| matches!(x.as_str(), "-target" | "--target") || x.starts_with("--target=") || x.starts_with("-target=")) {
                let arch = rest.windows(2).filter(|w| w[0] == "-arch").map(|w| w[1].as_str()).next_back().unwrap_or("arm64");
                a.extend(["-target".to_string(), format!("{arch}-apple-{}", platform_of(&sdk).map_or("macos", |p| p.1))]);
            }
            if !rest.iter().any(|x| x == "-isysroot") {
                a.extend(["-isysroot".to_string(), path_of(&sdk).display().to_string()]);
            }
            a.extend(rest.iter().cloned());
            Do::Exec(clang(), a)
        }
        "swiftc" | "swift-frontend" => {
            // #237: cross-compile for the picked Apple SDK instead of emitting a host Linux/Windows binary.
            let Some(bin) = l.which(tool) else {
                return Do::Err(format!("xcrun: unable to find utility \"{tool}\""), 1);
            };
            let mut extra = vec![];
            if !rest.iter().any(|x| matches!(x.as_str(), "-target" | "--target") || x.starts_with("-target=") || x.starts_with("--target=")) {
                extra.extend(["-target".to_string(), format!("arm64-apple-{}", platform_of(&sdk).map_or("ios", |p| p.1))]);
            }
            if !rest.iter().any(|x| matches!(x.as_str(), "-sdk" | "-isysroot") || x.starts_with("-sdk=")) {
                extra.extend(["-sdk".to_string(), path_of(&sdk).display().to_string()]);
            }
            let rdir = join_slash(&bundle, "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift");
            if l.is_dir(&rdir) && !rest.iter().any(|x| x == "-resource-dir" || x.starts_with("-resource-dir=")) {
                extra.extend(["-resource-dir".to_string(), rdir.display().to_string()]);
            }
            // swift-frontend keys frontend/modulewrap mode strictly on argv[1].
            let mut a = Vec::with_capacity(extra.len() + rest.len());
            if rest.first().is_some_and(|x| matches!(x.as_str(), "-frontend" | "-modulewrap")) {
                a.push(rest[0].clone());
                a.extend(extra);
                a.extend(rest[1..].iter().cloned());
            } else {
                a.extend(extra);
                a.extend(rest.iter().cloned());
            }
            Do::Exec(bin, a)
        }
        "codesign" => Do::Status(0),
        "metal" => {
            let mut a = vec!["-sdk".to_string(), sdk];
            a.extend(rest.iter().cloned());
            Do::Tool("metal", a)
        }
        "metallib" => Do::Tool("metallib", rest.to_vec()),
        t => match l.shim(t).or_else(|| platform_usrbin(&sdk, t)).or_else(|| l.which(&format!("llvm-{}", t.replace('_', "-")))) {
            Some(p) => Do::Exec(p, rest.to_vec()),
            None => Do::Exec(t.into(), rest.to_vec()),
        },
    }
}

// ------------------------------------------------------------------------------------------------ Carthage's

pub fn run_carthage(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    log_call("XCRUN_LOG", &args);
    exec_do(carthage(&args, &Host)?)
}

fn carthage(args: &[String], l: &dyn Look) -> Result<Do> {
    // skip -sdk / -r / -v style options to find the tool
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-sdk" | "--sdk" => i += 2,
            "-r" | "--run" | "-l" | "--log" | "-n" | "--no-cache" | "-v" | "--verbose" => i += 1,
            "-f" | "--find" if args.get(i + 1).is_some_and(|n| n == "xcodebuild") => {
                return Ok(Do::Out(tools::shim_path_in(&tools::dirs(tools::Place::Bin)[0], "xcodebuild")?.display().to_string(), 0));
            }
            _ => break,
        }
    }
    let rest = args.get(i + 1..).unwrap_or_default().to_vec();
    Ok(match args.get(i).map(String::as_str).unwrap_or("") {
        "xcodebuild" => Do::Tool("xcodebuild", rest),
        t @ ("swift" | "swiftc" | "rm") => Do::Exec(t.into(), rest),
        "dwarfdump" => Do::Exec("llvm-dwarfdump".into(), rest),
        "simctl" if rest.first().is_some_and(|r| r == "list") => Do::SdkSimulators,
        "simctl" => Do::Err(format!("xcrun (linux): simctl {}: use x86sim", rest.join(" ")), 72),
        _ => dotnet(args, l),
    })
}

/// One available simulator per simulator SDK (x86Sim runs the build on any of its phones of that platform)
fn sdk_simulators() -> Result<i32> {
    let names = [("iphonesimulator", "iOS", "iPhone"), ("appletvsimulator", "tvOS", "Apple TV"), ("watchsimulator", "watchOS", "Apple Watch"), ("xrsimulator", "xrOS", "Apple Vision Pro")];
    let mut devices = IndexMap::new();
    for s in super::xcodebuild::sdks() {
        if let Some((_, os, dev)) = names.iter().find(|n| n.0 == s.platform) {
            let key = runtime_id(os, &s.sdk_version);
            #[cfg(unix)]
            let udid = crate::mksimdevice::uuid5_url(format!("x86sim:{key}").as_bytes());
            #[cfg(not(unix))]
            let udid = format!("X86SIM-{}", key.replace('.', "-"));
            devices.insert(key, vec![SdkSimulator { name: format!("x86Sim {dev}"), udid, is_available: true, state: "Shutdown" }]);
        }
    }
    #[derive(Serialize)]
    struct List {
        devices: IndexMap<String, Vec<SdkSimulator>>,
    }
    println!("{}", super::xcodebuild::py_json(&List { devices }, 2));
    Ok(0)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SdkSimulator {
    name: String,
    udid: String,
    is_available: bool,
    state: &'static str,
}

// ------------------------------------------------------------------------------------------------ .NET's

pub fn run_dotnet(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    log_call("XCRUN_LOG", &args);
    exec_do(dotnet(&args, &Host))
}

fn dotnet(args: &[String], l: &dyn Look) -> Do {
    let b =
        l.env("DARWIN_BUNDLE").map(PathBuf::from).unwrap_or_else(|| l.env("XDG_CONFIG_HOME").map_or_else(|| l.home().join(".config"), PathBuf::from).join("swiftpm/swift-sdks/darwin.artifactbundle"));
    let plat = |sdk: &str| platform_of(sdk).map_or("MacOSX", |p| p.0);
    let version = |p: &str| match l.version(&sdk_path(&b, p).join("SDKSettings.plist")) {
        Some(v) => Do::Out(v, 0),
        None => Do::Err(format!("xcrun: no SDKSettings.plist in {}", sdk_path(&b, p).display()), 1),
    };
    let mut sdk = "iphoneos".to_string();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-sdk" | "--sdk" => {
                sdk = args.get(i + 1).cloned().unwrap_or_default();
                i += 2;
            }
            "-r" | "--run" | "-l" | "--log" | "-n" | "--no-cache" | "-v" | "--verbose" => i += 1,
            "-f" | "--find" => {
                return match l.which(args.get(i + 1).map_or("", String::as_str)) {
                    Some(p) => Do::Out(p.display().to_string(), 0),
                    None => Do::Status(1),
                }
            }
            "--show-sdk-path" => return Do::Out(sdk_path(&b, plat(&sdk)).display().to_string(), 0),
            "--show-sdk-platform-path" => return Do::Out(join_slash(&b, &format!("Developer/Platforms/{}.platform", plat(&sdk))).display().to_string(), 0),
            "--show-sdk-version" => return version(plat(&sdk)),
            _ => break,
        }
    }
    let Some((tool, rest)) = args.get(i..).unwrap_or_default().split_first() else { return Do::Err("usage: xcrun [-sdk SDK] tool [args]".into(), 64) };
    let dev = join_slash(&b, "Developer/Platforms/iPhoneOS.platform/Developer/usr/bin");
    let toolset = join_slash(&b, "toolset/bin");
    match tool.as_str() {
        "actool" | "ibtool" => {
            // Xcode's ibtool takes the SDK's path; ours knows the platform from --target-device
            let mut a = vec![];
            let mut it = rest.iter();
            while let Some(x) = it.next() {
                if tool == "ibtool" && x == "--sdk" {
                    it.next();
                } else {
                    a.push(x.clone());
                }
            }
            if a.iter().any(|x| x == "xml1") {
                Do::Xml1(join_slash(&dev, tool), a)
            } else {
                Do::Exec(join_slash(&dev, tool), a)
            }
        }
        "clang" | "clang++" | "cc" | "c++" => {
            // clang on Linux needs an Apple -target: made from -arch and the -m<os>-version-min flag the tasks pass
            let (mut arch, mut target, mut has_target, mut out) = (None, None::<(&str, String, &str)>, false, vec![]);
            let mut it = rest.iter();
            while let Some(x) = it.next() {
                let (k, v) = x.split_once('=').map_or((x.as_str(), None), |(k, v)| (k, Some(v.to_string())));
                let t = match (k, v) {
                    ("-arch", None) => {
                        arch = it.next().cloned();
                        continue;
                    }
                    ("-miphonesimulator-version-min" | "-mios-simulator-version-min", Some(v)) => ("ios", v, "-simulator"),
                    ("-miphoneos-version-min" | "-mios-version-min", Some(v)) => ("ios", v, ""),
                    ("-mappletvsimulator-version-min" | "-mtvos-simulator-version-min", Some(v)) => ("tvos", v, "-simulator"),
                    ("-mappletvos-version-min" | "-mtvos-version-min", Some(v)) => ("tvos", v, ""),
                    ("-mmacosx-version-min" | "-mmacos-version-min", Some(v)) => ("macos", v, ""),
                    _ => {
                        has_target |= x == "-target" || x.starts_with("--target=");
                        out.push(x.clone());
                        continue;
                    }
                };
                target = Some(t);
            }
            if let (false, Some((os, ver, env))) = (has_target, target) {
                out.splice(0..0, ["-target".to_string(), format!("{}-apple-{os}{ver}{env}", arch.as_deref().unwrap_or("arm64"))]);
            }
            let cc = if matches!(tool.as_str(), "clang++" | "c++") { "clang++" } else { "clang" };
            let mut a = vec!["-fuse-ld=lld".to_string(), format!("--ld-path={}", join_slash(&toolset, "ld64.lld").display()), "-Wno-unused-command-line-argument".into()];
            a.extend(out);
            Do::Exec(cc.into(), a)
        }
        "install_name_tool" | "lipo" | "strip" | "otool" | "nm" | "objdump" | "size" => Do::Exec(format!("llvm-{}", tool.replace('_', "-")).into(), rest.to_vec()),
        "libtool" => Do::Exec("llvm-libtool-darwin".into(), rest.to_vec()),
        "dsymutil" => Do::Exec(join_slash(&toolset, "dsymutil"), rest.to_vec()),
        "ld" => Do::Exec(join_slash(&toolset, "ld64.lld"), rest.to_vec()),
        "codesign" | "derq" => Do::Tool(if tool == "derq" { "derq" } else { "codesign" }, rest.to_vec()),
        "mdimport" => Do::Status(0),
        "simctl" if rest.first().is_some_and(|r| r == "list") => {
            // `simctl list runtimes -j --json-output=F`: the tasks look for a simulator runtime of the SDK's version
            let Do::Out(v, _) = version("iPhoneSimulator") else { return version("iPhoneSimulator") };
            let json = format!(
                r#"{{"runtimes":[{{"identifier":"com.apple.CoreSimulator.SimRuntime.iOS-{}","version":"{v}","platform":"iOS","name":"iOS {v}","isAvailable":true,"supportedArchitectures":["arm64"]}}]}}"#,
                v.replace('.', "-")
            );
            match rest.iter().find_map(|a| a.strip_prefix("--json-output=")) {
                Some(f) => match std::fs::write(f, json + "\n") {
                    Ok(()) => Do::Status(0),
                    Err(e) => Do::Err(format!("xcrun: {f}: {e}"), 1),
                },
                None => Do::Out(json, 0),
            }
        }
        "simctl" => Do::Err(format!("xcrun (linux): simctl {}: use x86sim (install, launch)", rest.join(" ")), 72),
        "momc" | "xcstringstool" => Do::Exec(join_slash(&dev, tool), rest.to_vec()),
        t => Do::Err(format!("xcrun (linux): no {t}"), 72),
    }
}

// ------------------------------------------------------------------------------------------------ simctl

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SimDevice {
    name: String,
    udid: String,
    state: String,
    is_available: bool,
    device_type_identifier: String,
}

#[derive(Serialize)]
struct SimRuntime {
    name: String,
    version: String,
    #[serde(rename = "isAvailable")]
    is_available: bool,
    identifier: String,
}

#[derive(Serialize, Default)]
struct SimList {
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<IndexMap<String, Vec<SimDevice>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtimes: Option<Vec<SimRuntime>>,
}

fn runtime_id(os: &str, ver: &str) -> String {
    format!("com.apple.CoreSimulator.SimRuntime.{os}-{}", ver.replace('.', "-"))
}

/// `xcrun simctl list [devices|runtimes] [-j]`: x86Sim's devices as simulators (all "Booted": xcodebuild test boots
/// what it needs), each named as the device; boot / shutdown / bootstatus answer done
fn simctl(args: &[String]) -> Result<i32> {
    let j = args.iter().any(|a| a == "-j" || a == "--json");
    let args: Vec<&str> = args.iter().map(String::as_str).filter(|a| !matches!(*a, "-j" | "--json")).collect();
    if args.first() != Some(&"list") {
        if matches!(args.first(), Some(&("boot" | "shutdown" | "bootstatus"))) {
            return Ok(0);
        }
        eprintln!("xcrun simctl {}: not on Linux (use x86sim for the phones)", args.join(" "));
        return Ok(1);
    }
    let what = args.get(1).copied().unwrap_or("");
    // (name, folder, model, os, version, state): `x86sim device list`'s rows with a one-word name
    #[cfg(unix)]
    let ps: Vec<[String; 6]> = crate::devices::list()
        .into_iter()
        .filter(|[_, _, screen, _, ver, name]| !name.is_empty() && !name.contains(char::is_whitespace) && ver != "?" && screen.split_once('x').is_some_and(|(w, h)| !w.is_empty() && !h.is_empty()))
        .map(|[d, model, _, plat, ver, name]| [name, d, model, plat, ver, "Booted".to_string()])
        .collect();
    #[cfg(not(unix))]
    let ps: Vec<[String; 6]> = {
        #[cfg(windows)]
        {
            let distro = crate::sim_backend::wsl2::distro_name();
            if crate::sim_backend::wsl2::is_distro_installed().unwrap_or(false) {
                if let Ok((0, out, _)) = crate::sim_backend::wsl2::run_wsl_capture(
                    &[
                        "-d",
                        &distro,
                        "-u",
                        "darwinkit",
                        "--",
                        "/usr/local/bin/x86sim",
                        "tool",
                        "xcrun",
                        "simctl",
                        "list",
                        "devices",
                        "-j",
                    ],
                    std::time::Duration::from_secs(10),
                ) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(out.trim()) {
                        let mut rows = Vec::new();
                        if let Some(devs) = v.get("devices").and_then(|d| d.as_object()) {
                            for (rt_id, arr) in devs {
                                let suffix = rt_id
                                    .strip_prefix("com.apple.CoreSimulator.SimRuntime.")
                                    .unwrap_or(rt_id);
                                let (plat, ver_dash) =
                                    suffix.split_once('-').unwrap_or(("iOS", "27-2"));
                                let ver = ver_dash.replace('-', ".");
                                if let Some(list) = arr.as_array() {
                                    for item in list {
                                        let name = item["name"].as_str().unwrap_or("");
                                        let udid = item["udid"].as_str().unwrap_or("");
                                        let model =
                                            item["deviceTypeIdentifier"].as_str().unwrap_or("");
                                        let state = item["state"].as_str().unwrap_or("Shutdown");
                                        if !name.is_empty() && !udid.is_empty() {
                                            rows.push([
                                                name.to_string(),
                                                udid.to_string(),
                                                model.to_string(),
                                                plat.to_string(),
                                                ver.clone(),
                                                state.to_string(),
                                            ]);
                                        }
                                    }
                                }
                            }
                        }
                        rows
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    };
    let mut runtimes: Vec<(String, String)> = ps.iter().map(|p| (p[3].clone(), p[4].clone())).collect();
    runtimes.sort();
    runtimes.dedup();
    if j {
        let mut out = SimList::default();
        if matches!(what, "" | "devices") {
            out.devices = Some(
                runtimes
                    .iter()
                    .map(|(o, v)| {
                        let devs = ps
                            .iter()
                            .filter(|p| (&p[3], &p[4]) == (o, v))
                            .map(|p| SimDevice { name: p[0].clone(), udid: p[1].clone(), state: p[5].clone(), is_available: true, device_type_identifier: p[2].clone() })
                            .collect();
                        (runtime_id(o, v), devs)
                    })
                    .collect(),
            );
        }
        if matches!(what, "" | "runtimes") {
            out.runtimes = Some(runtimes.iter().map(|(o, v)| SimRuntime { name: format!("{o} {v}"), version: v.clone(), is_available: true, identifier: runtime_id(o, v) }).collect());
        }
        println!("{}", super::xcodebuild::py_json(&out, 2));
        return Ok(0);
    }
    if matches!(what, "" | "devices") {
        println!("== Devices ==");
        for (o, v) in &runtimes {
            println!("-- {o} {v} --");
            for p in ps.iter().filter(|p| (&p[3], &p[4]) == (o, v)) {
                println!("    {} ({}) ({})", p[0], p[1], p[5]);
            }
        }
    }
    if matches!(what, "" | "runtimes") {
        println!("== Runtimes ==");
        for (o, v) in &runtimes {
            println!("{o} {v} - {}", runtime_id(o, v));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a host with the Darwin SDK bundle at /b (iPhoneSimulator 27.2), llvm-strip / llvm-dwarfdump on PATH, the
    /// flutter shims' strip and clang
    struct Fake;

    impl Look for Fake {
        fn shim(&self, n: &str) -> Option<PathBuf> {
            matches!(n, "strip" | "clang-darwin.d/clang").then(|| PathBuf::from(format!("/fl/{n}")))
        }
        fn which(&self, n: &str) -> Option<PathBuf> {
            matches!(n, "llvm-strip" | "llvm-ar" | "llvm-install-name-tool" | "ar" | "swiftc" | "swift-frontend").then(|| PathBuf::from(format!("/usr/bin/{n}")))
        }
        fn version(&self, f: &Path) -> Option<String> {
            f.starts_with("/b/Developer/Platforms/iPhoneSimulator.platform").then(|| "27.2".into())
        }
        fn env(&self, k: &str) -> Option<String> {
            match k {
                "DARWIN_SDK_BUNDLE" | "DARWIN_BUNDLE" => Some("/b".into()),
                _ => None,
            }
        }
        fn home(&self) -> PathBuf {
            "/h".into()
        }
        fn is_dir(&self, p: &Path) -> bool {
            p.starts_with("/b/Developer/Platforms")
        }
    }

    struct EmptyHost;
    impl Look for EmptyHost {
        fn shim(&self, _: &str) -> Option<PathBuf> { None }
        fn which(&self, _: &str) -> Option<PathBuf> { None }
        fn version(&self, _: &Path) -> Option<String> { None }
        fn env(&self, _: &str) -> Option<String> { None }
        fn home(&self) -> PathBuf { "/empty".into() }
        fn is_dir(&self, _: &Path) -> bool { false }
    }

    fn v(x: &str) -> Vec<String> {
        x.split_whitespace().map(String::from).collect()
    }

    fn out(s: &str) -> Do {
        Do::Out(s.into(), 0)
    }

    fn exec(p: &str, a: &str) -> Do {
        Do::Exec(p.into(), v(a))
    }

    const SIM: &str = "/b/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk";

    /// the general xcrun (the fork's linux-bin/xcrun over flutter/shims/xcrun; rust/bin/xcrun was a link to it)
    #[test]
    fn general_rows() {
        let g = |a: &str| general(&v(a), &Fake);
        assert_eq!(g("simctl list -j"), Do::Simctl(v("list -j")));
        assert_eq!(g("--version"), out("xcrun version 71."));
        assert_eq!(g("--sdk iphonesimulator --show-sdk-path"), out(SIM));
        // every option is read before xcrun acts (Dart's objective_c build hook passes --sdk last)
        assert_eq!(g("--show-sdk-path --sdk iphonesimulator"), out(SIM));
        assert_eq!(g("--show-sdk-version -sdk iphonesimulator27.2"), out("27.2"));
        assert_eq!(g("--show-sdk-path"), out("/b/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk")); // (iphoneos)
        assert_eq!(g("-sdk iphonesimulator27.2 --show-sdk-version"), out("27.2"));
        assert_eq!(g("-f clang++"), out("/fl/clang-darwin.d/clang"));
        assert_eq!(g("-f strip"), out("/fl/strip"));
        assert_eq!(g("-f ar"), out("/usr/bin/llvm-ar"));
        assert_eq!(g("-f bogus"), Do::Status(1));
        assert_eq!(g(""), Do::Status(0));
        assert_eq!(g("--sdk iphonesimulator clang -arch x86_64 a.c"), exec("/fl/clang-darwin.d/clang", &format!("-target x86_64-apple-ios-simulator -isysroot {SIM} -arch x86_64 a.c")));
        assert_eq!(g("clang -target t -isysroot /s a.c"), exec("/fl/clang-darwin.d/clang", "-target t -isysroot /s a.c"));
        assert_eq!(g("--sdk macosx cc a.c"), exec("/fl/clang-darwin.d/clang", "-target arm64-apple-macos -isysroot /b/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk a.c"));
        assert_eq!(g("codesign -s - x"), Do::Status(0));
        assert_eq!(g("strip -x a"), exec("/fl/strip", "-x a"));
        assert_eq!(g("install_name_tool -id x a"), exec("/usr/bin/llvm-install-name-tool", "-id x a"));
        assert_eq!(g("swift build -c release"), exec("swift", "build -c release"));
        // #234: flags after the tool name belong to the tool, not xcrun
        assert_eq!(g("swift --version"), exec("swift", "--version"));
        assert_eq!(g("ibtool --sdk /s --version"), exec("ibtool", "--sdk /s --version"));
        // #237: swiftc / swift-frontend cross-compile for the picked SDK (preserving -frontend at argv[1])
        assert_eq!(g("--sdk iphonesimulator swiftc a.swift"), exec("/usr/bin/swiftc", &format!("-target arm64-apple-ios-simulator -sdk {SIM} a.swift")));
        assert_eq!(g("--sdk iphonesimulator swift-frontend -frontend -c a.swift"), exec("/usr/bin/swift-frontend", &format!("-frontend -target arm64-apple-ios-simulator -sdk {SIM} -c a.swift")));
        // Missing SDK and missing clang fail honestly with exit code 1 instead of printing bogus paths
        assert!(matches!(general(&v("--show-sdk-path"), &EmptyHost), Do::Err(_, 1)));
        assert!(matches!(general(&v("-f clang"), &EmptyHost), Do::Err(_, 1)));
    }

    /// Carthage's (the fork's carthage/bin/xcrun)
    #[test]
    fn carthage_rows() {
        let c = |a: &str| carthage(&v(a), &Fake).unwrap();
        assert_eq!(c("-sdk iphonesimulator xcodebuild -version"), Do::Tool("xcodebuild", v("-version")));
        assert_eq!(c("swiftc -v"), exec("swiftc", "-v"));
        assert_eq!(c("dwarfdump --uuid a"), exec("llvm-dwarfdump", "--uuid a"));
        assert_eq!(c("simctl list devices --json"), Do::SdkSimulators);
        assert!(matches!(c("simctl boot x"), Do::Err(_, 72)));
        // (anything else: .NET's)
        assert_eq!(c("-sdk iphonesimulator --show-sdk-path"), out(SIM));
        assert_eq!(c("lipo -info a"), exec("llvm-lipo", "-info a"));
        assert!(matches!(c("bogus"), Do::Err(_, 72)));
    }

    /// .NET's (the fork's dotnet/bin/xcrun)
    #[test]
    fn dotnet_rows() {
        let d = |a: &str| dotnet(&v(a), &Fake);
        assert_eq!(d("--show-sdk-path"), out("/b/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"));
        assert_eq!(d("-sdk bogus --show-sdk-platform-path"), out("/b/Developer/Platforms/MacOSX.platform"));
        assert_eq!(d("-f ar"), out("/usr/bin/ar"));
        assert_eq!(d(""), Do::Err("usage: xcrun [-sdk SDK] tool [args]".into(), 64));
        let ld = "-fuse-ld=lld --ld-path=/b/toolset/bin/ld64.lld -Wno-unused-command-line-argument";
        assert_eq!(d("clang -arch x86_64 -mios-simulator-version-min=15.0 -c a.c"), exec("clang", &format!("{ld} -target x86_64-apple-ios15.0-simulator -c a.c")));
        assert_eq!(d("clang++ -target t -mios-version-min=15.0 a.c"), exec("clang++", &format!("{ld} -target t a.c")));
        assert_eq!(d("clang a.c"), exec("clang", &format!("{ld} a.c")));
        assert_eq!(d("strip a"), exec("llvm-strip", "a"));
        assert_eq!(d("libtool -static a"), exec("llvm-libtool-darwin", "-static a"));
        assert_eq!(d("ld -v"), exec("/b/toolset/bin/ld64.lld", "-v"));
        assert_eq!(d("ibtool --sdk /s --output-format xml1 a.xib"), Do::Xml1("/b/Developer/Platforms/iPhoneOS.platform/Developer/usr/bin/ibtool".into(), v("--output-format xml1 a.xib")));
        assert_eq!(d("actool --sdk /s a"), exec("/b/Developer/Platforms/iPhoneOS.platform/Developer/usr/bin/actool", "--sdk /s a"));
        assert_eq!(d("derq query -i a -o b"), Do::Tool("derq", v("query -i a -o b")));
        assert_eq!(d("codesign -s - a"), Do::Tool("codesign", v("-s - a")));
        assert_eq!(d("mdimport a"), Do::Status(0));
        assert!(matches!(d("simctl list runtimes -j"), Do::Out(j, 0) if j.contains(r#""identifier":"com.apple.CoreSimulator.SimRuntime.iOS-27-2","version":"27.2""#)));
        assert!(matches!(d("swift --version"), Do::Err(_, 72)));
    }
}
