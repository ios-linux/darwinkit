//! xcbuild: an Xcode workspace or project built on Linux the way xcodebuild builds it, with the Swift toolchain's
//! clang and swiftc, the Darwin SDK bundle's ld64.lld and the SDK's actool / ibtool. Made for what CocoaPods generates
//! (Pods.xcodeproj and the app's project in an .xcworkspace: React Native, Expo, Flutter plugins with a Podfile):
//! static libraries, frameworks, resource bundles, ObjC / ObjC++ / C / C++ / Swift sources (mixed too), settings
//! from xcconfigs, header maps, module maps, the Swift compatibility header, shell script phases (the settings in
//! their environment, as Xcode runs them), xcframeworks (through CocoaPods' copy scripts), resources, asset catalogs,
//! storyboards, Info.plist. The engine behind CocoaPods builds, `XCODEBUILD_ENGINE=xcbuild` and Swift package
//! directories (Swift Build is the other).
//!
//! ```text
//! x86sim tool xcbuild -workspace App.xcworkspace -scheme App [-configuration Debug] [-sdk iphonesimulator]
//!                     [-derivedDataPath DIR] [-jobs N] [SETTING=VALUE ...] [build | clean | -showBuildSettings]
//! x86sim tool xcbuild -project App.xcodeproj -target App ...
//! x86sim tool xcbuild -scheme PRODUCT          (in a Swift package's directory)
//! ```
//!
//! It writes DIR/xcbuild/build.ninja (one step file per action, run by `x86sim tool xcbuild step FILE`) and runs
//! ninja, so rebuilds redo only what changed. The last line is `app: PATH` (or `product: PATH`); CocoaPods prepare
//! and the xcodebuild stand-in read it. Default: Debug, iphonesimulator, DIR = build/xcbuild next to the workspace.
pub mod cas;
mod flags;
mod gen;
pub(crate) use gen::py_json;
pub mod path;
mod project;
mod settings;
pub(crate) mod steps;
mod xcconfig;

use crate::dev::pbxproj::str as pbxproj_str;
use crate::exit::Exit;
use anyhow::{Context, Result};
use project::{s, Kind, Workspace};
use settings::{Layer, Settings};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

fn die<T>(msg: impl std::fmt::Display) -> Result<T> {
    Err(Exit(1, format!("error: {msg}")).into())
}

/// The Darwin SDK bundle ($DARWIN_SDK_BUNDLE, else SwiftPM's)
fn sdk_bundle() -> Result<String> {
    let b = super::shims::bundle();
    if !b.is_dir() {
        return die("no darwin SDK bundle (x86sim dev setup registers it in ~/.config/swiftpm/swift-sdks)");
    }
    Ok(b.to_string_lossy().into_owned())
}

/// sdk name -> (platform dir name, triple os, triple environment, deployment target setting)
const SDKS: &[(&str, &str, &str, &str, &str)] = &[
    ("iphonesimulator", "iPhoneSimulator", "ios", "simulator", "IPHONEOS_DEPLOYMENT_TARGET"),
    ("iphoneos", "iPhoneOS", "ios", "", "IPHONEOS_DEPLOYMENT_TARGET"),
    ("appletvsimulator", "AppleTVSimulator", "tvos", "simulator", "TVOS_DEPLOYMENT_TARGET"),
    ("appletvos", "AppleTVOS", "tvos", "", "TVOS_DEPLOYMENT_TARGET"),
    ("watchsimulator", "WatchSimulator", "watchos", "simulator", "WATCHOS_DEPLOYMENT_TARGET"),
    ("watchos", "WatchOS", "watchos", "", "WATCHOS_DEPLOYMENT_TARGET"),
    ("xrsimulator", "XRSimulator", "xros", "simulator", "XROS_DEPLOYMENT_TARGET"),
    ("xros", "XROS", "xros", "", "XROS_DEPLOYMENT_TARGET"),
];

/// -destination platform= -> sdk
const DESTINATIONS: &[(&str, &str)] = &[
    ("iOS Simulator", "iphonesimulator"),
    ("tvOS Simulator", "appletvsimulator"),
    ("watchOS Simulator", "watchsimulator"),
    ("visionOS Simulator", "xrsimulator"),
    ("iOS", "iphoneos"),
    ("tvOS", "appletvos"),
    ("watchOS", "watchos"),
    ("visionOS", "xros"),
];

fn default_dt(os: &str) -> &'static str {
    match os {
        "watchos" => "8.0",
        "xros" => "1.0",
        _ => "15.0",
    }
}

#[derive(Default)]
struct Args {
    workspace: Option<String>,
    project: Option<String>,
    scheme: Option<String>,
    target: Option<String>,
    configuration: String,
    sdk: String,
    dd: String,
    jobs: Option<String>,
    settings: Vec<String>,
    clean: bool,
    show: bool,
    quiet: bool,
    package: bool,
}

fn parse_args(argv: &[String]) -> Result<Args> {
    let mut a = Args { configuration: "Debug".into(), sdk: "iphonesimulator".into(), ..Default::default() };
    let mut dd = None;
    let setting = regex_lite::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(\[[^\]]*\])*=").unwrap();
    let mut it = argv.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-workspace" | "-project" | "-scheme" | "-target" | "-configuration" | "-sdk" | "-derivedDataPath" | "-jobs" | "-destination" | "-arch" => {
                let Some(v) = it.next().cloned() else { return die(format!("{x} needs a value")) };
                match x.as_str() {
                    "-workspace" => a.workspace = Some(v),
                    "-project" => a.project = Some(v),
                    "-scheme" => a.scheme = Some(v),
                    "-target" => a.target = Some(v),
                    "-configuration" => a.configuration = v,
                    "-sdk" => a.sdk = v,
                    "-derivedDataPath" => dd = Some(v),
                    "-jobs" => a.jobs = Some(v),
                    "-destination" => {
                        let plat = v.find("platform=").map(|i| v[i + 9..].split(',').next().unwrap_or(""));
                        if let Some(sdk) = plat.and_then(|p| DESTINATIONS.iter().find(|d| d.0 == p)) {
                            a.sdk = sdk.1.into();
                        }
                    }
                    _ => {} // -arch: arm64 always
                }
            }
            "build" => a.clean = false,
            "clean" => a.clean = true,
            "-showBuildSettings" => a.show = true,
            "-quiet" | "-q" => a.quiet = true,
            s if setting.is_match(s) => a.settings.push(s.into()),
            // options xcodebuild has and this does not need (-allowProvisioningUpdates, ...)
            s if s.starts_with('-') => {}
            s => return die(format!("unexpected argument {s}")),
        }
    }
    if a.workspace.is_none() && a.project.is_none() {
        let names: Vec<String> = std::fs::read_dir(".")?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        if let Some(w) = names.iter().find(|n| n.ends_with(".xcworkspace")) {
            a.workspace = Some(w.clone());
        } else if let Some(p) = names.iter().find(|n| n.ends_with(".xcodeproj")) {
            a.project = Some(p.clone());
        } else if Path::new("Package.swift").exists() {
            a.package = true;
        } else {
            return die("no -workspace or -project, and none in the current directory");
        }
    }
    a.dd = dd.unwrap_or_else(|| {
        let cwd = path::abspath(".");
        let base = if a.package { cwd } else { path::dirname(&path::abspath(a.workspace.as_deref().or(a.project.as_deref()).unwrap_or("."))).to_string() };
        path::join(&path::join(&base, if a.package { ".build" } else { "build" }), "xcbuild")
    });
    Ok(a)
}

pub(crate) struct Build {
    sdk: String,
    platform: &'static str,
    os: &'static str,
    env: &'static str,
    dt_key: &'static str,
    bundle: String,
    platform_dir: String,
    sdkroot: String,
    sdk_version: String,
    toolchain: String,
    /// the Swift toolchain's bin dir, its clang and swiftc
    tc: String,
    clang: String,
    swiftc: String,
    ld: String,
    ar: String,
    dd: String,
    cfg: String,
    arch: &'static str,
    /// first on the script phases' PATH
    shims: Vec<String>,
    ws: Workspace,
    overrides: Layer,
    ctx: Vec<(&'static str, String)>,
    /// FULL_PRODUCT_NAME -> the target that makes it
    product_owner: HashMap<String, usize>,
}

impl Build {
    fn new(a: &Args) -> Result<Build> {
        let Some(&(_, platform, os, env, dt_key)) = SDKS.iter().find(|x| x.0 == a.sdk) else {
            return die(format!("unknown sdk {} ({})", a.sdk, SDKS.iter().map(|x| x.0).collect::<Vec<_>>().join(", ")));
        };
        let bundle = sdk_bundle()?;
        #[cfg(windows)]
        let bundle = bundle.replace('\\', "/");
        let platform_dir = path::join(&bundle, &format!("Developer/Platforms/{platform}.platform"));
        let sdkroot = path::join(&platform_dir, &format!("Developer/SDKs/{platform}.sdk"));
        if !Path::new(&sdkroot).is_dir() {
            return die(format!("the darwin SDK has no {platform} SDK ({sdkroot})"));
        }
        let sdk_version = std::fs::read(path::join(&sdkroot, "SDKSettings.json"))
            .ok()
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .and_then(|v| v["Version"].as_str().map(String::from))
            .unwrap_or_else(|| "27.0".into());
        let toolchain = path::join(&bundle, "Developer/Toolchains/XcodeDefault.xctoolchain");
        let tc_raw = super::shims::toolchain().to_string_lossy().into_owned();
        #[cfg(windows)]
        let tc = tc_raw.replace('\\', "/");
        #[cfg(not(windows))]
        let tc = tc_raw;
        let ar = [Path::new(&tc).join(format!("llvm-ar{}", crate::platform::EXE_SUFFIX))]
            .into_iter()
            .find(|p| p.is_file())
            .or_else(|| super::shims::on_path("llvm-ar"))
            .map_or("ar".into(), |p| {
                let s = p.to_string_lossy().into_owned();
                #[cfg(windows)]
                { s.replace('\\', "/") }
                #[cfg(not(windows))]
                { s }
            });
        let mut shims: Vec<String> = super::shims::path_dirs()
            .iter()
            .map(|d| {
                let s = d.to_string_lossy().into_owned();
                #[cfg(windows)]
                { s.replace('\\', "/") }
                #[cfg(not(windows))]
                { s }
            })
            .collect();
        shims.push(path::join(&platform_dir, "Developer/usr/bin"));
        let clang_bin = {
            let tc_clang = path::join(&tc, &format!("clang{}", crate::platform::EXE_SUFFIX));
            if Path::new(&tc_clang).is_file() {
                tc_clang
            } else if let Some(p) = super::shims::on_path("clang") {
                let s = p.to_string_lossy().into_owned();
                #[cfg(windows)]
                { s.replace('\\', "/") }
                #[cfg(not(windows))]
                { s }
            } else {
                tc_clang
            }
        };
        let swiftc_bin = path::join(&tc, &format!("swiftc{}", crate::platform::EXE_SUFFIX));
        let ld_bin = {
            let bundle_ld = path::join(&bundle, &format!("toolset/bin/ld64.lld{}", crate::platform::EXE_SUFFIX));
            if Path::new(&bundle_ld).is_file() {
                bundle_ld
            } else if let Some(p) = super::shims::on_path("ld64.lld") {
                let s = p.to_string_lossy().into_owned();
                #[cfg(windows)]
                { s.replace('\\', "/") }
                #[cfg(not(windows))]
                { s }
            } else {
                bundle_ld
            }
        };
        let mut b = Build {
            sdk: a.sdk.clone(),
            platform,
            os,
            env,
            dt_key,
            clang: clang_bin,
            swiftc: swiftc_bin,
            ld: ld_bin,
            bundle,
            platform_dir,
            ctx: vec![("sdk", format!("{}{sdk_version}", a.sdk)), ("arch", "arm64".into()), ("config", a.configuration.clone()), ("variant", "normal".into())],
            sdkroot,
            sdk_version,
            toolchain,
            tc,
            ar,
            dd: path::abspath(&a.dd),
            cfg: a.configuration.clone(),
            arch: "arm64",
            shims,
            ws: Workspace::default(),
            overrides: Layer::new(),
            product_owner: HashMap::new(),
        };
        if a.package {
            return Ok(b);
        }
        b.ws = Workspace::open(a.workspace.as_deref(), a.project.as_deref())?;
        b.overrides = a.settings.iter().filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        // one build location for every project, as Xcode's workspace builds (CocoaPods sets SYMROOT in Pods.xcodeproj)
        b.overrides.entry("SYMROOT".into()).or_insert_with(|| path::join(&b.dd, "Build/Products"));
        b.overrides.entry("OBJROOT".into()).or_insert_with(|| path::join(&b.dd, "Build/Intermediates.noindex"));
        // projects name the SDK (SDKROOT = iphoneos); the build uses the one -sdk picked, by its path
        b.overrides.insert("SDKROOT".into(), b.sdkroot.clone());
        for t in 0..b.ws.targets.len() {
            b.ws.targets[t].s = b.settings_for(t);
            if b.ws.targets[t].kind.makes() {
                b.product_owner.insert(b.ws.targets[t].s.get("FULL_PRODUCT_NAME"), t);
            }
        }
        for t in 0..b.ws.targets.len() {
            b.ws.targets[t].deps = b.deps(t);
        }
        Ok(b)
    }

    /// Xcode's own settings for a target (the lowest level)
    fn defaults(&self, t: usize) -> Layer {
        let tg = &self.ws.targets[t];
        let p = &self.ws.projects[tg.proj];
        let var = |n: &str| -> String {
            match n {
                "arch" => self.arch.into(),
                "cfg" => self.cfg.clone(),
                "sdk" => self.sdk.clone(),
                "ver" => self.sdk_version.clone(),
                "major" => self.sdk_version.split('.').next().unwrap_or("").into(),
                "sdkroot" => self.sdkroot.clone(),
                "platdir" => self.platform_dir.clone(),
                "display" => match self.sdk.as_str() {
                    "iphonesimulator" => "iOS Simulator",
                    "iphoneos" => "iOS",
                    _ => self.platform,
                }
                .into(),
                "os" => self.os.into(),
                "bundle" => self.bundle.clone(),
                "toolchain" => self.toolchain.clone(),
                "envsuffix" => self.env_suffix(),
                "dtkey" => self.dt_key.into(),
                "dt" => default_dt(self.os).into(),
                "src" => p.src_root.clone(),
                "proj" => p.name.clone(),
                "projpath" => p.path.clone(),
                "target" => tg.name.clone(),
                "dd" => self.dd.clone(),
                "user" => std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into()),
                "home" => crate::platform::home_dir().to_string_lossy().replace('\\', "/"),
                "pkgtype" => package_type(tg.kind).into(),
                "signing" => if self.env.is_empty() { "YES" } else { "NO" }.into(),
                "ext" => if tg.kind == Kind::App { "app" } else { "appex" }.into(),
                "producttype" => s(self.ws.obj(t), "productType").into(),
                "suf" => if tg.kind == Kind::Static { ".a" } else { ".dylib" }.into(),
                "mach" => if tg.kind == Kind::Static { "staticlib" } else { "mh_dylib" }.into(),
                _ => format!("{{{n}}}"),
            }
        };
        // "{name}" in a table: var(name)
        let fill = |tpl: &str| -> String {
            let mut out = String::new();
            let mut rest = tpl;
            while let Some((pre, after)) = rest.split_once('{') {
                let (name, tail) = after.split_once('}').unwrap_or((after, ""));
                out += pre;
                out += &var(name);
                rest = tail;
            }
            out + rest
        };
        let kind = match tg.kind {
            Kind::App | Kind::Appex => APP,
            Kind::Framework => FRAMEWORK,
            Kind::Static | Kind::Dylib => LIBRARY,
            Kind::Bundle => BUNDLE,
            _ => "",
        };
        [COMMON, kind].iter().flat_map(|t| t.split(';')).filter_map(|kv| kv.split_once('=')).map(|(k, v)| (fill(k), fill(v))).collect()
    }

    /// defaults, the project's xcconfig and settings, the target's, the command line
    fn settings_for(&self, t: usize) -> Settings {
        let p = &self.ws.projects[self.ws.targets[t].proj];
        let mut layers = vec![self.defaults(t)];
        for c in [p.config(s(p.root(), "buildConfigurationList"), &self.cfg), p.config(s(self.ws.obj(t), "buildConfigurationList"), &self.cfg)] {
            if let Some(base) = pbxproj_str(c, "baseConfigurationReference") {
                match p.ref_path(base, None, None) {
                    Some(f) => layers.extend(xcconfig::layers(&xcconfig::load(&f), &self.ctx)),
                    None => layers.push(Layer::new()),
                }
            }
            layers.push(c.get("buildSettings").and_then(plist::Value::as_dictionary).map(|d| settings::layer(d, &self.ctx)).unwrap_or_default());
        }
        layers.push(self.overrides.clone());
        Settings::new(layers)
    }

    /// The targets a target needs built first: its dependencies (in its project, or another project's by its proxy),
    /// and the owners of built products its Frameworks phase links (libPods-App.a, a framework another target makes)
    fn deps(&self, t: usize) -> Vec<usize> {
        let tg = &self.ws.targets[t];
        let p = &self.ws.projects[tg.proj];
        let mut deps = vec![];
        let here = |id: &str| self.ws.by_id.get(&(p.path.clone(), id.to_string())).copied();
        for did in project::ids(self.ws.obj(t), "dependencies") {
            let d = p.obj(did);
            if let Some(x) = pbxproj_str(d, "target").and_then(here) {
                deps.push(x);
                continue;
            }
            let proxy = p.obj(s(d, "targetProxy"));
            let remote = pbxproj_str(proxy, "remoteGlobalIDString").filter(|r| !r.is_empty());
            let portal = s(proxy, "containerPortal");
            if let (Some(r), true) = (remote, s(p.obj(portal), "isa") == "PBXFileReference") {
                deps.extend(p.ref_path(portal, None, None).and_then(|pp| self.ws.by_id.get(&(path::abspath(&pp), r.to_string())).copied()));
            } else if let Some(x) = remote.and_then(here) {
                deps.push(x);
            } else if let Some(n) = pbxproj_str(d, "name").filter(|n| !n.is_empty()) {
                deps.extend(self.ws.targets.iter().position(|x| x.name == n));
            }
        }
        for ph in self.ws.phases(t).into_iter().filter(|ph| s(ph, "isa") == "PBXFrameworksBuildPhase") {
            for bf in project::ids(ph, "files") {
                let r = p.obj(s(p.obj(bf), "fileRef"));
                if let Some(&owner) = self.product_owner.get(path::basename(s(r, "path"))) {
                    if owner != t && !deps.contains(&owner) {
                        deps.push(owner);
                    }
                }
            }
        }
        deps
    }

    /// The targets to build for ROOT, dependencies first
    fn closure(&self, root: usize) -> Vec<usize> {
        fn visit(b: &Build, t: usize, stack: &mut Vec<usize>, seen: &mut Vec<bool>, order: &mut Vec<usize>) {
            if std::mem::replace(&mut seen[t], true) {
                return;
            }
            stack.push(t);
            for &d in &b.ws.targets[t].deps {
                if !stack.contains(&d) {
                    visit(b, d, stack, seen, order);
                }
            }
            stack.pop();
            order.push(t);
        }
        let mut order = vec![];
        visit(self, root, &mut vec![], &mut vec![false; self.ws.targets.len()], &mut order);
        order
    }

    /// (path, build file settings, file reference, lproj) for each file of a phase; variant groups expanded (lproj:
    /// the localization a variant group's child is for)
    fn phase_files<'a>(&'a self, t: usize, ph: &'a plist::Dictionary) -> Vec<(String, Option<&'a plist::Dictionary>, &'a plist::Dictionary, String)> {
        let p = &self.ws.projects[self.ws.targets[t].proj];
        let bp = self.ws.targets[t].s.get("BUILT_PRODUCTS_DIR");
        let mut out = vec![];
        for bf in project::ids(ph, "files") {
            let b = p.obj(bf);
            let settings = b.get("settings").and_then(plist::Value::as_dictionary);
            let rid = pbxproj_str(b, "fileRef").filter(|x| !x.is_empty()).or(pbxproj_str(b, "productRef")).unwrap_or("");
            let r = p.obj(rid);
            match s(r, "isa") {
                "PBXVariantGroup" => {
                    for c in project::ids(r, "children") {
                        if let Some(path) = p.ref_path(c, Some(&bp), Some(&self.sdkroot)) {
                            let lproj = path.rsplit('/').nth(1).and_then(|d| d.strip_suffix(".lproj")).filter(|d| !d.is_empty()).map(String::from).unwrap_or_else(|| s(p.obj(c), "name").to_string());
                            out.push((path, settings, p.obj(c), lproj));
                        }
                    }
                }
                "PBXReferenceProxy" => out.push((path::join(&bp, s(r, "path")), settings, r, String::new())),
                _ => out.extend(p.ref_path(rid, Some(&bp), Some(&self.sdkroot)).map(|path| (path, settings, r, String::new()))),
            }
        }
        out
    }

    /// "-simulator" for a simulator SDK
    fn env_suffix(&self) -> String {
        if self.env.is_empty() {
            String::new()
        } else {
            format!("-{}", self.env)
        }
    }

    fn triple(&self, s: &Settings) -> String {
        let dt = Some(s.get(self.dt_key)).filter(|v| !v.is_empty()).unwrap_or_else(|| default_dt(self.os).into());
        format!("{}-apple-{}{dt}{}", self.arch, self.os, self.env_suffix())
    }

    /// The triple without a version (arm64-apple-ios-simulator)
    fn module_triple(&self) -> String {
        format!("{}-apple-{}{}", self.arch, self.os, self.env_suffix())
    }

    /// <swift/bridging> (C++ interop annotations): Xcode's clang finds it in its toolchain, the Linux clang does not; a
    /// directory with just that, for -isystem
    fn toolchain_include(&self) -> String {
        let d = path::join(&self.dd, "xcbuild/toolchain-include");
        let src = path::normpath(&path::join(&self.tc, "../include/swift"));
        let sw = Path::new(&d).join("swift");
        if Path::new(&src).is_dir() && !sw.join("bridging").exists() {
            let _ = std::fs::create_dir_all(&sw);
            for n in ["bridging", "bridging.modulemap"] {
                if Path::new(&src).join(n).exists() {
                    let _ = crate::platform::symlink_auto(&Path::new(&src).join(n), &sw.join(n));
                }
            }
        }
        d
    }
}

// Xcode's own settings: KEY=VALUE;... with {name}s filled in by defaults()
const COMMON: &str = "ACTION=build;ARCHS={arch};ARCHS_STANDARD={arch};CURRENT_ARCH={arch};NATIVE_ARCH={arch};NATIVE_ARCH_ACTUAL=x86_64;arch={arch};\
    VALID_ARCHS=arm64 arm64e x86_64;ONLY_ACTIVE_ARCH=YES;CONFIGURATION={cfg};PLATFORM_NAME={sdk};EFFECTIVE_PLATFORM_NAME=-{sdk};SDK_NAME={sdk}{ver};\
    SDKROOT={sdkroot};SDK_DIR={sdkroot};SDK_VERSION={ver};SDK_VERSION_MAJOR={major};SDK_NAMES={sdk}{ver};PLATFORM_DIR={platdir};\
    PLATFORM_DEVELOPER_DIR={platdir}/Developer;PLATFORM_DISPLAY_NAME={display};PLATFORM_FAMILY_NAME={os};DEVELOPER_DIR={bundle}/Developer;\
    TOOLCHAIN_DIR={toolchain};DT_TOOLCHAIN_DIR={toolchain};TOOLCHAINS=com.apple.dt.toolchain.XcodeDefault;SWIFT_PLATFORM_TARGET_PREFIX={os};\
    LLVM_TARGET_TRIPLE_SUFFIX={envsuffix};LLVM_TARGET_TRIPLE_OS_VERSION={os}$({dtkey});DEPLOYMENT_TARGET_SETTING_NAME={dtkey};{dtkey}={dt};\
    PROJECT_DIR={src};SRCROOT={src};SOURCE_ROOT={src};PROJECT_NAME={proj};PROJECT={proj};PROJECT_FILE_PATH={projpath};TARGET_NAME={target};\
    TARGETNAME={target};PRODUCT_NAME=$(TARGET_NAME);PRODUCT_MODULE_NAME=$(PRODUCT_NAME:c99extidentifier);SWIFT_MODULE_NAME=$(PRODUCT_MODULE_NAME);\
    SYMROOT={dd}/Build/Products;BUILD_DIR=$(SYMROOT);BUILD_ROOT=$(SYMROOT);OBJROOT={dd}/Build/Intermediates.noindex;PROJECT_TEMP_ROOT=$(OBJROOT);\
    PROJECT_TEMP_DIR=$(OBJROOT)/$(PROJECT_NAME).build;CONFIGURATION_BUILD_DIR=$(BUILD_DIR)/$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME);\
    BUILT_PRODUCTS_DIR=$(CONFIGURATION_BUILD_DIR);TARGET_BUILD_DIR=$(CONFIGURATION_BUILD_DIR);\
    CONFIGURATION_TEMP_DIR=$(PROJECT_TEMP_DIR)/$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME);TARGET_TEMP_DIR=$(CONFIGURATION_TEMP_DIR)/$(TARGET_NAME).build;\
    TEMP_DIR=$(TARGET_TEMP_DIR);TEMP_FILES_DIR=$(TARGET_TEMP_DIR);TEMP_FILE_DIR=$(TARGET_TEMP_DIR);DERIVED_FILE_DIR=$(TARGET_TEMP_DIR)/DerivedSources;\
    DERIVED_FILES_DIR=$(DERIVED_FILE_DIR);DERIVED_SOURCES_DIR=$(DERIVED_FILE_DIR);OBJECT_FILE_DIR=$(TARGET_TEMP_DIR)/Objects;\
    OBJECT_FILE_DIR_normal=$(OBJECT_FILE_DIR)-normal;MODULE_CACHE_DIR={dd}/ModuleCache.noindex;SHARED_DERIVED_FILE_DIR=$(BUILT_PRODUCTS_DIR)/DerivedSources;\
    DWARF_DSYM_FOLDER_PATH=$(CONFIGURATION_BUILD_DIR);DWARF_DSYM_FILE_NAME=$(FULL_PRODUCT_NAME).dSYM;\
    SWIFT_OBJC_INTERFACE_HEADER_NAME=$(SWIFT_MODULE_NAME)-Swift.h;OTHER_CPLUSPLUSFLAGS=$(OTHER_CFLAGS);USE_HEADERMAP=YES;CLANG_CXX_LIBRARY=libc++;\
    ENABLE_BITCODE=NO;TARGETED_DEVICE_FAMILY=1;CODE_SIGNING_ALLOWED={signing};CODE_SIGNING_REQUIRED=NO;CODE_SIGN_IDENTITY=;EXPANDED_CODE_SIGN_IDENTITY=;\
    INSTALL_PATH=;SKIP_INSTALL=NO;PODS_PARALLEL_CODE_SIGN=NO;DEBUG_INFORMATION_FORMAT=dwarf;GCC_GENERATE_DEBUGGING_SYMBOLS=YES;XCODE_VERSION_MAJOR=2700;\
    XCODE_VERSION_ACTUAL=2700;XCODE_PRODUCT_BUILD_VERSION=27A0;MAC_OS_X_VERSION_MAJOR=260000;USER={user};HOME={home};\
    SWIFT_RESPONSE_FILE_PATH_normal_arm64=;CORRESPONDING_SIMULATOR_SDK_NAME=;BUILD_STYLE={cfg};SCRIPT_OUTPUT_STREAM_FILE=/dev/stdout;\
    INFOPLIST_OUTPUT_FORMAT=binary;PLIST_FILE_OUTPUT_FORMAT=binary;BUNDLE_FORMAT=shallow;SHALLOW_BUNDLE=YES;DEVELOPMENT_LANGUAGE=en;\
    PRODUCT_BUNDLE_PACKAGE_TYPE={pkgtype};TARGET_DEVICE_OS_VERSION=;ENABLE_PREVIEWS=NO;ENABLE_USER_SCRIPT_SANDBOXING=NO;VALIDATE_PRODUCT=NO;\
    STRIP_INSTALLED_PRODUCT=NO;DEPLOYMENT_POSTPROCESSING=NO;COPY_PHASE_STRIP=NO;\
    LOCALIZED_RESOURCES_FOLDER_PATH=$(UNLOCALIZED_RESOURCES_FOLDER_PATH)/Base.lproj;JAVA_FOLDER_PATH=";
// the product's layout, per kind
const APP: &str = "WRAPPER_EXTENSION={ext};WRAPPER_SUFFIX=.{ext};WRAPPER_NAME=$(PRODUCT_NAME).$(WRAPPER_EXTENSION);FULL_PRODUCT_NAME=$(WRAPPER_NAME);\
    CONTENTS_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_NAME=$(PRODUCT_NAME);\
    EXECUTABLE_PATH=$(EXECUTABLE_FOLDER_PATH)/$(EXECUTABLE_NAME);UNLOCALIZED_RESOURCES_FOLDER_PATH=$(WRAPPER_NAME);\
    FRAMEWORKS_FOLDER_PATH=$(WRAPPER_NAME)/Frameworks;PLUGINS_FOLDER_PATH=$(WRAPPER_NAME)/PlugIns;INFOPLIST_PATH=$(WRAPPER_NAME)/Info.plist;\
    PKGINFO_PATH=$(WRAPPER_NAME)/PkgInfo;MACH_O_TYPE=mh_execute;PRODUCT_TYPE={producttype};SHARED_FRAMEWORKS_FOLDER_PATH=$(WRAPPER_NAME)/SharedFrameworks";
const FRAMEWORK: &str = "WRAPPER_EXTENSION=framework;WRAPPER_NAME=$(PRODUCT_NAME).framework;FULL_PRODUCT_NAME=$(WRAPPER_NAME);\
    CONTENTS_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_NAME=$(PRODUCT_NAME);\
    EXECUTABLE_PATH=$(EXECUTABLE_FOLDER_PATH)/$(EXECUTABLE_NAME);PUBLIC_HEADERS_FOLDER_PATH=$(WRAPPER_NAME)/Headers;\
    PRIVATE_HEADERS_FOLDER_PATH=$(WRAPPER_NAME)/PrivateHeaders;MODULES_FOLDER_PATH=$(WRAPPER_NAME)/Modules;UNLOCALIZED_RESOURCES_FOLDER_PATH=$(WRAPPER_NAME);\
    INFOPLIST_PATH=$(WRAPPER_NAME)/Info.plist;MACH_O_TYPE=mh_dylib;DYLIB_INSTALL_NAME_BASE=@rpath;\
    LD_DYLIB_INSTALL_NAME=$(DYLIB_INSTALL_NAME_BASE:standardizepath)/$(EXECUTABLE_PATH);DEFINES_MODULE=NO;FRAMEWORKS_FOLDER_PATH=$(WRAPPER_NAME)/Frameworks";
const LIBRARY: &str = "EXECUTABLE_PREFIX=lib;EXECUTABLE_SUFFIX={suf};EXECUTABLE_NAME=lib$(PRODUCT_NAME){suf};FULL_PRODUCT_NAME=$(EXECUTABLE_NAME);\
    EXECUTABLE_PATH=$(EXECUTABLE_NAME);PUBLIC_HEADERS_FOLDER_PATH=/usr/local/include;PRIVATE_HEADERS_FOLDER_PATH=/usr/local/include;MACH_O_TYPE={mach};\
    LD_DYLIB_INSTALL_NAME=@rpath/$(EXECUTABLE_PATH)";
const BUNDLE: &str = "WRAPPER_EXTENSION=bundle;WRAPPER_NAME=$(PRODUCT_NAME).bundle;FULL_PRODUCT_NAME=$(WRAPPER_NAME);CONTENTS_FOLDER_PATH=$(WRAPPER_NAME);\
    UNLOCALIZED_RESOURCES_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_FOLDER_PATH=$(WRAPPER_NAME);EXECUTABLE_NAME=$(PRODUCT_NAME);\
    INFOPLIST_PATH=$(WRAPPER_NAME)/Info.plist;MACH_O_TYPE=mh_bundle";

fn package_type(k: Kind) -> &'static str {
    match k {
        Kind::App => "APPL",
        Kind::Appex => "XPC!",
        Kind::Framework => "FMWK",
        _ => "BNDL",
    }
}

/// `xcodebuild build -scheme PRODUCT` in a Swift package's directory (Expo builds ExpoModulesJSI.xcframework so):
/// swift build for the SDK, laid out as Xcode lays out a package's dynamic library product:
/// <products>/PackageFrameworks/<P>.framework, <products>/<P>.swiftmodule/<triple>.*, and the generated ObjC header
/// in <OBJROOT>/GeneratedModuleMaps-<platform>/<P>-Swift.h
fn build_package(a: &Args) -> Result<i32> {
    let b = Build::new(a)?;
    let Some(name) = a.scheme.as_deref().or(a.target.as_deref()) else { return die("say -scheme PRODUCT") };
    let st: HashMap<&str, &str> = a.settings.iter().filter_map(|kv| kv.split_once('=')).collect();
    let effective = format!("-{}", b.sdk);
    let symroot = st.get("SYMROOT").map_or_else(|| path::join(&b.dd, "Build/Products"), |v| v.to_string());
    let objroot = st.get("OBJROOT").map_or_else(|| path::join(&b.dd, "Build/Intermediates.noindex"), |v| v.to_string());
    let products = Path::new(&symroot).join(format!("{}{effective}", a.configuration));
    let triple = b.module_triple();
    let scratch = path::join(&b.dd, "SourcePackages/swiftpm-build");
    let cfg = if a.configuration.to_lowercase().starts_with("release") { "release" } else { "debug" };
    let inc = b.toolchain_include();
    let jobs = a.jobs.clone().or_else(|| std::env::var("XCBUILD_JOBS").ok()).unwrap_or_else(|| "4".into());
    let mut c = Command::new(path::join(&b.tc, "swift"));
    c.args(["build", "--build-system", "native", "--swift-sdks-path", path::dirname(&b.bundle), "--swift-sdk", &triple, "-c", cfg, "--product", name, "--scratch-path", &scratch, "-j", &jobs]);
    c.args(["-Xcxx", "-isystem", "-Xcxx", &inc, "-Xcc", "-isystem", "-Xcc", &inc, "-Xlinker", "-install_name", "-Xlinker", &format!("@rpath/{name}.framework/{name}")]);
    if st.get("BUILD_LIBRARY_FOR_DISTRIBUTION").is_some_and(|v| v.eq_ignore_ascii_case("yes")) {
        // Apple's Swift 6.4 lets a library-evolution module extend C++ types from an implementation-only import;
        // swift.org's needs the feature that says so
        c.args(["-Xswiftc", "-enable-library-evolution", "-Xswiftc", "-emit-module-interface", "-Xswiftc", "-enable-experimental-feature", "-Xswiftc", "AssumeResilientCxxTypes"]);
    }
    let ld = st.get("OTHER_LDFLAGS").map_or(String::new(), |v| v.replace("$(inherited)", ""));
    for x in path::split(&ld).context("OTHER_LDFLAGS: an open quote")?.into_iter().filter(|x| x != "-Xlinker") {
        c.args(["-Xlinker", &x]);
    }
    println!("== swift build {name} for {triple}");
    if !c.status().context("running swift build")?.success() {
        println!("** BUILD FAILED **");
        return Ok(1);
    }
    let bin = Path::new(&scratch).join(&triple).join(cfg);
    let dylib = bin.join(format!("lib{name}.dylib"));
    if !dylib.exists() {
        return die(format!("swift build made no lib{name}.dylib (is {name} a .dynamic library product?)"));
    }
    let fw = products.join(format!("PackageFrameworks/{name}.framework"));
    let _ = std::fs::remove_dir_all(&fw);
    std::fs::create_dir_all(&fw)?;
    steps::copy2(&dylib, &fw.join(name))?;
    let info: plist::Dictionary = [
        ("CFBundleExecutable", name.into()),
        ("CFBundleIdentifier", name.into()),
        ("CFBundleName", name.into()),
        ("CFBundlePackageType", "FMWK".into()),
        ("CFBundleShortVersionString", "1.0".into()),
        ("CFBundleVersion", "1".into()),
        ("CFBundleSupportedPlatforms", plist::Value::Array(vec![b.platform.into()])),
        ("MinimumOSVersion", default_dt(b.os).into()),
        ("CFBundleInfoDictionaryVersion", "6.0".into()),
    ]
    .into_iter()
    .map(|(k, v): (&str, plist::Value)| (k.to_string(), v))
    .collect();
    steps::write_plist(&fw.join("Info.plist"), info)?;
    let dsym = bin.join(format!("lib{name}.dylib.dSYM"));
    if dsym.is_dir() {
        steps::copy_tree(&dsym, &products.join(format!("{name}.framework.dSYM")))?;
    }
    let sm = products.join(format!("{name}.swiftmodule"));
    let _ = std::fs::remove_dir_all(&sm);
    std::fs::create_dir_all(&sm)?;
    for e in std::fs::read_dir(bin.join("Modules"))?.flatten() {
        let f = e.file_name().to_string_lossy().into_owned();
        // .swiftmodule, .swiftinterface, .private.swiftinterface, ...
        if let Some(ext) = f.strip_prefix(name).filter(|x| x.starts_with('.')) {
            steps::copy2(&e.path(), &sm.join(format!("{triple}{ext}")))?;
        }
    }
    let hdr = bin.join(format!("{name}.build/include/{name}-Swift.h"));
    let gm = Path::new(&objroot).join(format!("GeneratedModuleMaps{effective}"));
    std::fs::create_dir_all(&gm)?;
    if hdr.exists() {
        steps::copy2(&hdr, &gm.join(format!("{name}-Swift.h")))?;
        std::fs::write(gm.join(format!("{name}.modulemap")), format!("module {name} {{\n  header \"{name}-Swift.h\"\n  export *\n}}\n"))?;
    }
    println!("** BUILD SUCCEEDED **");
    println!("product: {}", fw.display());
    Ok(0)
}

/// `x86sim tool xcbuild ARGS` (`step FILE`: one action of the ninja file)
pub fn run(argv: Vec<OsString>) -> Result<i32> {
    let argv = crate::dev::tools::strings(argv);
    if argv.first().map(String::as_str) == Some("step") {
        return steps::run(Path::new(argv.get(1).context("step FILE")?));
    }
    if argv.first().map(String::as_str) == Some("touch") {
        steps::touch(argv.get(1).context("touch FILE")?)?;
        return Ok(0);
    }
    if argv.is_empty() || matches!(argv[0].as_str(), "-h" | "--help" | "-help") {
        println!("{}", USAGE);
        return Ok(0);
    }
    let a = parse_args(&argv)?;
    if a.package {
        return build_package(&a);
    }
    let mut b = Build::new(&a)?;
    let name = match a.scheme.as_deref().or(a.target.as_deref()) {
        Some(n) => n.to_string(),
        None => {
            let apps: Vec<&str> = b.ws.targets.iter().filter(|t| t.kind == Kind::App).map(|t| t.name.as_str()).collect();
            if apps.len() != 1 {
                return die(format!("say -scheme NAME (apps: {})", apps.join(", ")));
            }
            apps[0].to_string()
        }
    };
    let root = match b.ws.find(&name) {
        Ok(r) => r,
        Err(e) => return die(e),
    };
    if a.scheme.is_some() && b.ws.targets[root].kind == Kind::Other {
        return die(format!("{name} builds nothing here"));
    }
    if a.show {
        let s = &b.ws.targets[root].s;
        let mut keys = s.keys();
        keys.extend(["BUILT_PRODUCTS_DIR", "TARGET_BUILD_DIR", "FULL_PRODUCT_NAME", "PRODUCT_NAME", "EXECUTABLE_PATH"].map(String::from));
        for k in keys {
            println!("    {k} = {}", s.get(&k));
        }
        return Ok(0);
    }
    if a.clean {
        let _ = std::fs::remove_dir_all(path::join(&b.dd, "Build"));
        let _ = std::fs::remove_dir_all(path::join(&b.dd, "xcbuild"));
        println!("** CLEAN SUCCEEDED **");
        return Ok(0);
    }
    let order = b.closure(root);
    let mut g = gen::Gen::new(&b)?;
    steps::touch(&path::join(&g.out, "session"))?;
    let nf = g.write(&mut b, &order)?;
    let Some(ninja) = find_ninja() else {
        #[cfg(windows)]
        return die("ninja.exe is not installed (install via `winget install Ninja-build.Ninja`, or install Visual Studio CMake tools)");
        #[cfg(not(windows))]
        return die("ninja is not installed (Arch: pacman -S ninja; Debian/Ubuntu/Fedora: ninja-build)");
    };
    let jobs = a.jobs.clone().or_else(|| std::env::var("XCBUILD_JOBS").ok()).unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 8).to_string());
    let rt = &b.ws.targets[root];
    println!("== {name}: {} targets, {}, {} ({})", order.len(), b.cfg, b.sdk, b.triple(&rt.s));
    let mut c = Command::new(ninja);
    c.args(["-f", &nf, "-j", &jobs]);
    if a.quiet {
        c.arg("--quiet");
    }
    if !c.arg(&g.done[&root]).status().context("running ninja")?.success() {
        println!("** BUILD FAILED **");
        return Ok(1);
    }
    println!("** BUILD SUCCEEDED **");
    if let Some(p) = &rt.product_path {
        println!("{}: {p}", if rt.kind == Kind::App { "app" } else { "product" });
    }
    Ok(0)
}

/// Locates `ninja` / `samu`, including well-known Windows installation paths (DARWINKIT_HOME,
/// Visual Studio CMake Ninja via `vswhere.exe` or standard editions, WinGet, Scoop, Chocolatey).
pub(crate) fn find_ninja() -> Option<String> {
    if let Some(p) = super::shims::on_path("ninja").or_else(|| super::shims::on_path("samu")) {
        return Some(p.to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    {
        let mut cands: Vec<std::path::PathBuf> = Vec::new();
        let home = crate::sim_backend::workstation::darwinkit_home();
        cands.push(home.join("bin").join("ninja.exe"));
        cands.push(home.join("toolchains").join("ninja").join("ninja.exe"));
        cands.push(home.join("toolchains").join("bin").join("ninja.exe"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            cands.push(
                std::path::PathBuf::from(&local)
                    .join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join("ninja.exe"),
            );
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            cands.push(
                std::path::PathBuf::from(&profile)
                    .join("scoop")
                    .join("shims")
                    .join("ninja.exe"),
            );
        }
        cands.push(std::path::PathBuf::from(r"C:\ProgramData\chocolatey\bin\ninja.exe"));
        for c in &cands {
            if c.is_file() {
                return Some(c.to_string_lossy().into_owned());
            }
        }
        cands.clear();

        // Query Visual Studio CMake Ninja via vswhere.exe if local tool paths did not match
        let vswhere = std::path::Path::new(
            r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
        );
        if vswhere.is_file() {
            if let Ok(out) = Command::new(vswhere)
                .args(["-all", "-products", "*", "-property", "installationPath"])
                .stdin(std::process::Stdio::null())
                .output()
            {
                if out.status.success() {
                    for line in String::from_utf8_lossy(&out.stdout).lines() {
                        let root = line.trim();
                        if !root.is_empty() {
                            cands.push(
                                std::path::Path::new(root)
                                    .join(r"Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe"),
                            );
                        }
                    }
                }
            }
        }
        for pf in [r"C:\Program Files\Microsoft Visual Studio", r"C:\Program Files (x86)\Microsoft Visual Studio"] {
            for year in ["2026", "2022", "18"] {
                for ed in ["BuildTools", "Community", "Professional", "Enterprise", "Preview"] {
                    cands.push(
                        std::path::Path::new(pf)
                            .join(year)
                            .join(ed)
                            .join(r"Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe"),
                    );
                }
            }
        }
        for c in cands {
            if c.is_file() {
                return Some(c.to_string_lossy().into_owned());
            }
        }
    }
    None
}

const USAGE: &str = "usage: x86sim tool xcbuild -workspace App.xcworkspace -scheme App [-configuration Debug] [-sdk iphonesimulator]
                        [-derivedDataPath DIR] [-jobs N] [SETTING=VALUE ...] [build | clean | -showBuildSettings]
       x86sim tool xcbuild -project App.xcodeproj -target App ...
       x86sim tool xcbuild -scheme PRODUCT    (in a Swift package's directory)
Builds an Xcode workspace or project (what CocoaPods generates) with ninja; the last line is `app: PATH`.";
