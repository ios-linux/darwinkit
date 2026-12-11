//! Rust iOS apps: cargo for aarch64-apple-ios-sim (aarch64-apple-ios for a device) with the Darwin SDK and its
//! ld64.lld, then the .app around the binary as Xcode lays one out: <target dir>/ios-sim/<Name>.app (ios/ for a
//! device). Settings come from Cargo.toml's [package.metadata.ios] (bundle-id, display-name, version, min-os, entry,
//! scene-adapter, resources, features, info-plist), else from what the framework has (tauri.conf.json, Dioxus.toml).
//!
//! The linker and C compiler cargo and cc-rs use is `x86sim tool aarch64-apple-ios{-sim,}-cc` (`cc`): clang with the
//! SDK as sysroot, the target triple when the caller gave none, and a current ld64 version (without one clang drives
//! ld64 with 2011's flags, which ld64.lld refuses). An xcrun on PATH answers SDK queries as on a Mac.
//!
//! iOS 27 launches apps built with its SDK only with the scene life cycle: an app names its scene delegate in
//! info-plist; tao 0.37+ (Tauri 2.12) has TaoSceneDelegate to name; older tao (Dioxus 0.7) and winit before 0.31 (Bevy)
//! make windows the old way, so RustSceneAdapter (tools/dev/rust/scene-adapter.m) attaches them to the scene, and
//! holds the library's launch handling until the scene connects (a window sized without a scene is sized 0x0).
//!
//! Tauri 2 apps (what `tauri ios build` and its Xcode project do): the crate's staticlib linked with a main() that
//! calls start_app, tauri's Swift half (mobile/ios-api) built with Linux Swift for the iOS triple, the frontend built
//! in (tauri/custom-protocol; TAURI_DEV=1 leaves it off for a devUrl server).
use super::super::project::{entries, RustApp};
use super::super::{assets, command, sdk_bundle, which};
use super::{path_first, shim_dir, Say};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The Darwin SDK for one Rust target
pub struct IosSdk {
    pub sdk: PathBuf,
    pub ld: PathBuf,
    /// clang's
    pub triple: String,
    /// rustc's
    pub target: &'static str,
}

fn min_os() -> String {
    std::env::var("IPHONEOS_DEPLOYMENT_TARGET").ok().filter(|v| !v.is_empty()).unwrap_or("17.0".into())
}

/// DARWIN_SDK_BUNDLE, IOS_SIM_SDK / IOS_DEVICE_SDK and IPHONEOS_DEPLOYMENT_TARGET override
pub fn ios_sdk(device: bool) -> Result<IosSdk> {
    let bundle = std::env::var_os("DARWIN_SDK_BUNDLE").map(PathBuf::from).unwrap_or_else(sdk_bundle);
    anyhow::ensure!(bundle.is_dir(), "no Darwin SDK ({}): x86sim dev setup sdk", bundle.display());
    let (plat, var, target, suffix) = if device { ("iPhoneOS", "IOS_DEVICE_SDK", "aarch64-apple-ios", "") } else { ("iPhoneSimulator", "IOS_SIM_SDK", "aarch64-apple-ios-sim", "-simulator") };
    let sdk = std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| bundle.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs/{plat}.sdk")));
    anyhow::ensure!(sdk.is_dir(), "{} is missing: x86sim dev setup sdk", sdk.display());
    let ld = Some(bundle.join("toolset/bin/ld64.lld")).filter(|p| p.is_file()).or_else(|| which("ld64.lld")).context("no ld64.lld")?;
    Ok(IosSdk { sdk, ld, triple: format!("arm64-apple-ios{}{suffix}", min_os()), target })
}

fn cc(device: bool, args: Vec<OsString>) -> Result<i32> {
    let s = ios_sdk(device)?;
    let mut c = Command::new(std::env::var_os("IOS_CLANG").unwrap_or("clang".into()));
    if !args.iter().any(|a| a.to_str().is_some_and(|a| a.starts_with("--target=") || a == "-target" || a.starts_with("-mtargetos="))) {
        c.arg(format!("--target={}", s.triple));
    }
    c.arg("-isysroot").arg(&s.sdk).arg(format!("--ld-path={}", s.ld.display()));
    c.arg(format!("-mlinker-version={}", std::env::var("IOS_LINKER_VERSION").unwrap_or("1167".into()))).arg("-Wno-unused-command-line-argument").args(args);
    // ld64.lld warns on every simulator link that it "does not support" the platform; it links it as Xcode's ld does
    let mut child = c.stderr(Stdio::piped()).spawn().context("running clang")?;
    use std::io::{BufRead, Write};
    let mut err = std::io::stderr().lock();
    for l in std::io::BufReader::new(child.stderr.take().unwrap()).split(b'\n').map_while(Result::ok) {
        if !String::from_utf8_lossy(&l).contains("does not support linking for platform") {
            let _ = err.write_all(&l).and_then(|_| err.write_all(b"\n"));
        }
    }
    Ok(child.wait()?.code().unwrap_or(1))
}

/// `x86sim tool aarch64-apple-ios-sim-cc`
pub fn cc_sim(args: Vec<OsString>) -> Result<i32> {
    cc(false, args)
}

/// `x86sim tool aarch64-apple-ios-cc`
pub fn cc_device(args: Vec<OsString>) -> Result<i32> {
    cc(true, args)
}

const CC: [&str; 2] = ["aarch64-apple-ios-sim-cc", "aarch64-apple-ios-cc"];

/// The shim dir with the cc wrappers and xcrun
pub fn shims() -> Result<PathBuf> {
    shim_dir("rust", &CC)
}

/// What cargo and the build scripts it runs need for both targets (linker, CC / CXX / AR / CFLAGS for cc-rs and
/// cmake, bindgen's clang arguments), SDKROOT for one, the shims first on PATH
fn ios_env(c: &mut Command, device: bool, min: &str) -> Result<IosSdk> {
    let dir = shims()?;
    c.env("IPHONEOS_DEPLOYMENT_TARGET", min);
    let ar = which("llvm-ar").unwrap_or("ar".into());
    for (dev, name) in [(true, CC[1]), (false, CC[0])] {
        let s = ios_sdk(dev)?;
        let u = s.target.replace('-', "_");
        let cc = dir.join(name);
        c.env(format!("CARGO_TARGET_{}_LINKER", u.to_uppercase()), &cc).env(format!("CC_{u}"), &cc).env(format!("CXX_{u}"), &cc).env(format!("AR_{u}"), &ar);
        let sysroot = format!("-isysroot {}", s.sdk.display());
        c.env(format!("CFLAGS_{u}"), &sysroot).env(format!("CXXFLAGS_{u}"), &sysroot);
        // bindgen (objc / C bindings generated at build time) parses the SDK's headers with libclang
        c.env(format!("BINDGEN_EXTRA_CLANG_ARGS_{u}"), format!("--target=arm64-apple-ios{min}{} {sysroot}", if dev { "" } else { "-simulator" }));
    }
    let s = ios_sdk(device)?;
    c.env("SDKROOT", &s.sdk);
    path_first(c, &[dir]);
    Ok(s)
}

/// A command with the iOS build environment
fn ios_command(prog: impl AsRef<std::ffi::OsStr>, device: bool, min: &str) -> Result<(Command, IosSdk)> {
    let mut c = command(prog);
    let s = ios_env(&mut c, device, min)?;
    Ok((c, s))
}

fn run(mut c: Command, cwd: &Path, say: Say) -> Result<()> {
    let line: Vec<String> = std::iter::once(c.get_program()).chain(c.get_args()).map(|a| a.to_string_lossy().into_owned()).collect();
    say(&format!("+ {}", line.join(" ")));
    c.current_dir(cwd);
    super::step(c, &line[..line.len().min(2)].join(" "), say)
}

/// A value as Python's str() wrote it
fn s(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Float(f) => format!("{f:?}"),
        toml::Value::Boolean(b) => if *b { "True" } else { "False" }.into(),
        toml::Value::Datetime(d) => d.to_string(),
        _ => String::new(),
    }
}

fn to_plist(v: &toml::Value) -> plist::Value {
    match v {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Array(a) => plist::Value::Array(a.iter().map(to_plist).collect()),
        toml::Value::Table(t) => plist::Value::Dictionary(t.iter().map(|(k, v)| (k.clone(), to_plist(v))).collect()),
        toml::Value::Datetime(d) => d.to_string().into(),
    }
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    manifest_path: PathBuf,
}

/// cargo metadata's packages for the target: name -> (version, dir)
fn packages(crate_dir: &Path, target: &str, min: &str) -> Result<BTreeMap<String, Vec<(String, PathBuf)>>> {
    let (mut c, _) = ios_command("cargo", target.ends_with("-ios"), min)?;
    let o = c.args(["metadata", "--format-version", "1", "--filter-platform", target]).current_dir(crate_dir).stdin(Stdio::null()).output()?;
    if !o.status.success() {
        let e = String::from_utf8_lossy(&o.stderr);
        bail!("cargo metadata failed: {}", &e.trim()[e.trim().len().saturating_sub(800)..]);
    }
    let m: Metadata = serde_json::from_slice(&o.stdout)?;
    let mut d: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
    for p in m.packages {
        d.entry(p.name).or_default().push((p.version, p.manifest_path.parent().unwrap().to_path_buf()));
    }
    Ok(d)
}

fn scene_manifest(delegate: &str) -> plist::Value {
    let conf: plist::Dictionary =
        [("UISceneConfigurationName", "Default Configuration"), ("UISceneDelegateClassName", delegate)].into_iter().map(|(k, v)| (k.to_string(), plist::Value::from(v))).collect();
    let roles: plist::Dictionary = [("UIWindowSceneSessionRoleApplication".to_string(), plist::Value::Array(vec![conf.into()]))].into_iter().collect();
    plist::Value::Dictionary([("UIApplicationSupportsMultipleScenes".to_string(), plist::Value::from(false)), ("UISceneConfigurations".to_string(), plist::Value::from(roles))].into_iter().collect())
}

/// What the build makes of the crate
struct App {
    r: RustApp,
    package: String,
    version: String,
    min_os: String,
    entry: Option<String>,
    features: Vec<String>,
    info: plist::Dictionary,
    resources: Vec<String>,
    tauri: bool,
    scene_adapter: Option<bool>,
}

impl App {
    fn new(d: &Path) -> Result<App> {
        let r = RustApp::find(d).with_context(|| format!("{}: no Cargo.toml with a [package] (nor src-tauri/Cargo.toml)", d.display()))?;
        let p = r.manifest["package"].as_table().context("Cargo.toml has no [package]")?;
        let meta = p.get("metadata").and_then(|m| m.get("ios")).and_then(|m| m.as_table()).cloned().unwrap_or_default();
        let mut deps: Vec<&String> = r.manifest.get("dependencies").and_then(|t| t.as_table()).map(|t| t.keys().collect()).unwrap_or_default();
        if let Some(t) = r.manifest.get("target").and_then(|t| t.get("cfg(target_os = \"ios\")")).and_then(|t| t.get("dependencies")).and_then(|t| t.as_table()) {
            deps.extend(t.keys());
        }
        let tauri_conf: Option<serde_json::Value> = std::fs::read(r.crate_dir.join("tauri.conf.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let tauri = deps.iter().any(|d| *d == "tauri") || tauri_conf.is_some();
        let mut version = p.get("version").map(s).unwrap_or("1.0".into());
        if let Some(v) = tauri_conf.as_ref().and_then(|c| c["version"].as_str()).filter(|v| tauri && !v.is_empty()) {
            version = v.into();
        }
        let get = |k: &str| meta.get(k).filter(|v| v.as_str() != Some(""));
        let resources = match meta.get("resources").and_then(|v| v.as_array()) {
            Some(a) => a.iter().map(s).collect(),
            None => ["assets"].into_iter().filter(|x| r.crate_dir.join(x).is_dir()).map(String::from).collect(),
        };
        Ok(App {
            package: p.get("name").map(s).unwrap_or_default(),
            version: get("version").map(s).unwrap_or(version),
            min_os: get("min-os").map(s).unwrap_or_else(min_os),
            entry: get("entry").map(s),
            features: meta.get("features").and_then(|v| v.as_array()).map(|a| a.iter().map(s).collect()).unwrap_or_default(),
            info: meta.get("info-plist").map(to_plist).and_then(|v| v.into_dictionary()).unwrap_or_default(),
            scene_adapter: meta.get("scene-adapter").and_then(|v| v.as_bool()),
            resources,
            tauri,
            r,
        })
    }
}

/// Returns objects to link into the app (the scene adapter), setting the scene manifest in `a.info`
fn scenes(a: &mut App, deps: &BTreeMap<String, Vec<(String, PathBuf)>>, target: &str, out_dir: &Path, say: Say) -> Result<Vec<PathBuf>> {
    if a.info.contains_key("UIApplicationSceneManifest") {
        return Ok(vec![]);
    }
    let tao = deps.get("tao").map_or(&[][..], Vec::as_slice);
    let has_scenes = |d: &Path| std::fs::read_to_string(d.join("src/platform_impl/ios/scene.rs")).is_ok_and(|t| t.contains("TaoSceneDelegate"));
    if a.scene_adapter.is_none() && !tao.is_empty() && tao.iter().all(|(_, d)| has_scenes(d)) {
        a.info.insert("UIApplicationSceneManifest".into(), scene_manifest("TaoSceneDelegate"));
        return Ok(vec![]);
    }
    let old_winit = deps.get("winit").into_iter().flatten().any(|(v, _)| {
        let n: Vec<u64> = v.split('-').next().unwrap_or("").split('.').take(2).filter_map(|x| x.parse().ok()).collect();
        n < vec![0, 31]
    });
    if !a.scene_adapter.unwrap_or(old_winit || !tao.is_empty()) {
        say("warning: no scene delegate (UIApplicationSceneManifest): iOS 27 refuses to launch an app built with its SDK without the scene life cycle; name yours in [package.metadata.ios.info-plist] or set scene-adapter = true");
        return Ok(vec![]);
    }
    // named by its source's hash: cargo relinks only when its own arguments change, not when an object they name does
    use sha2::Digest;
    let src = assets().join("rust/scene-adapter.m");
    let tag = format!("{:x}", sha2::Sha256::digest(std::fs::read(&src).with_context(|| format!("reading {}", src.display()))?));
    let obj = out_dir.join(format!("rust-scene-adapter-{}.o", &tag[..12]));
    std::fs::create_dir_all(out_dir)?;
    let (mut c, _) = ios_command(shims()?.join(if target.ends_with("-sim") { CC[0] } else { CC[1] }), !target.ends_with("-sim"), &a.min_os)?;
    c.arg("-fobjc-arc").arg("-c").arg(&src).arg("-o").arg(&obj);
    run(c, &a.r.crate_dir, say)?;
    a.info.insert("UIApplicationSceneManifest".into(), scene_manifest("RustSceneAdapter"));
    Ok(vec![obj])
}

/// libTauri.a: the Tauri Swift package (tauri's mobile/ios-api), built with Linux Swift for the iOS triple; the link
/// arguments that take it in
fn tauri_swift(a: &App, deps: &BTreeMap<String, Vec<(String, PathBuf)>>, sdk: &Path, sim: bool, release: bool, say: Say) -> Result<Vec<String>> {
    let tauri = deps.get("tauri").and_then(|v| v.first()).map(|(_, d)| d.clone()).context("the crate does not depend on tauri")?;
    let api = tauri.join("mobile/ios-api");
    anyhow::ensure!(api.join("Package.swift").is_file(), "{}: no Package.swift (a tauri without its iOS API?)", api.display());
    let triple = if sim { "arm64-apple-ios-simulator" } else { "arm64-apple-ios" };
    let conf = if release { "release" } else { "debug" };
    let work = a.r.target_dir().join("tauri-ios-api").join(tauri.file_name().unwrap());
    let src = work.join("src");
    // a writable copy: SwiftPM writes Package.resolved next to the manifest, the cargo registry is not ours to change
    if !src.is_dir() {
        std::fs::create_dir_all(&work)?;
        super::super::setup::pods::sh(Command::new("cp").arg("-RL").arg(&api).arg(&src))?;
    }
    let mut c = command("swift");
    c.args(["build", "--build-system", "native", "--swift-sdk", "darwin", "--triple", triple, "-c", conf, "--target", "Tauri", "--scratch-path"]).arg(work.join("build"));
    c.args(["-j", &std::env::var("CARGO_BUILD_JOBS").unwrap_or("2".into())]).current_dir(&src);
    run(c, &src, say).context("building the Tauri Swift package failed")?;
    let b = work.join("build").join(triple).join(conf);
    let mut objs: Vec<PathBuf> = ["Tauri.build", "SwiftRs.build"].iter().flat_map(|d| entries(&b.join(d))).filter(|p| p.extension().is_some_and(|e| e == "o")).collect();
    objs.sort();
    anyhow::ensure!(!objs.is_empty(), "the Tauri Swift package built no objects");
    let lib = work.join(format!("libTauri-{triple}-{conf}.a"));
    let _ = std::fs::remove_file(&lib);
    super::super::setup::pods::sh(Command::new(which("llvm-ar").unwrap_or("ar".into())).arg("rcs").arg(&lib).args(&objs))?;
    let plat = if sim { "iphonesimulator" } else { "iphoneos" };
    // <bundle>/Developer/Platforms/<P>.platform/Developer/SDKs/<P>.sdk -> <bundle>/Developer/Toolchains/...
    let dev = sdk.ancestors().nth(5).context("SDKROOT is not in an SDK bundle")?;
    let tc = dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift").join(plat);
    Ok(vec![
        format!("-Wl,-force_load,{}", lib.display()),
        format!("-L{}", tc.display()),
        format!("-L{}", sdk.join("usr/lib/swift").display()),
        "-Wl,-rpath,/usr/lib/swift".into(),
        "-framework".into(),
        "WebKit".into(),
    ])
}

fn info_plist(a: &App, exe: &str, sim: bool, sdk: &Path) -> Result<plist::Dictionary> {
    let sdk_ver = plist::Value::from_file(sdk.join("SDKSettings.plist")).ok().and_then(|v| v.as_dictionary()?.get("Version")?.as_string().map(String::from)).unwrap_or_default();
    let plat = if sim { "iPhoneSimulator" } else { "iPhoneOS" };
    let display = a.r.name.clone();
    let bundle = a.r.bundle_id.clone().unwrap_or_else(|| format!("com.example.{}", a.package.replace('_', "-")));
    let mut d = plist::Dictionary::new();
    let strs = |v: &[&str]| plist::Value::Array(v.iter().map(|s| (*s).into()).collect());
    for (k, v) in [
        ("CFBundleDevelopmentRegion", "en".into()),
        ("CFBundleExecutable", exe.into()),
        ("CFBundleIdentifier", bundle.into()),
        ("CFBundleInfoDictionaryVersion", "6.0".into()),
        ("CFBundleName", display.clone().into()),
        ("CFBundleDisplayName", display.into()),
        ("CFBundlePackageType", "APPL".into()),
        ("CFBundleShortVersionString", a.version.clone().into()),
        ("CFBundleVersion", a.version.clone().into()),
        ("CFBundleSupportedPlatforms", strs(&[plat])),
        ("DTPlatformName", plat.to_lowercase().into()),
        ("DTPlatformVersion", sdk_ver.clone().into()),
        ("DTSDKName", format!("{}{sdk_ver}", plat.to_lowercase()).into()),
        ("LSRequiresIPhoneOS", true.into()),
        ("MinimumOSVersion", a.min_os.clone().into()),
        ("UIDeviceFamily", plist::Value::Array(vec![1.into(), 2.into()])),
        // a launch screen, or iOS runs the app letterboxed at an old phone's size
        ("UILaunchScreen", plist::Dictionary::new().into()),
        ("UIRequiredDeviceCapabilities", strs(&["arm64"])),
        ("UISupportedInterfaceOrientations", strs(&["UIInterfaceOrientationPortrait", "UIInterfaceOrientationLandscapeLeft", "UIInterfaceOrientationLandscapeRight"])),
    ] {
        d.insert(k.into(), v);
    }
    d.extend(a.info.clone());
    Ok(d)
}

/// Builds the Rust app in D; the .app
pub fn build(d: &Path, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    let sim = !device;
    let release = release || std::env::var("CONFIGURATION").is_ok_and(|c| c.eq_ignore_ascii_case("release"));
    let target = if sim { "aarch64-apple-ios-sim" } else { "aarch64-apple-ios" };
    let mut a = App::new(d)?;
    let crate_dir = a.r.crate_dir.clone();
    let target_dir = a.r.target_dir();
    let profile = if release { "release" } else { "debug" };
    say(&format!("== {} ({}, {}) for {target}, {profile}", a.r.name, if a.tauri { "tauri" } else { "rust" }, a.r.bundle_id.as_deref().unwrap_or("-")));
    if a.tauri {
        a.entry.get_or_insert("start_app".into());
        if std::env::var("TAURI_DEV").map_or(true, |v| v.is_empty()) && !a.features.iter().any(|f| f == "tauri/custom-protocol") {
            a.features.push("tauri/custom-protocol".into());
        }
    }
    let deps = packages(&crate_dir, target, &a.min_os)?;
    let out_dir = target_dir.join(target).join(profile);
    let scene_objs = scenes(&mut a, &deps, target, &target_dir.join(target), say)?;
    let (mut c, sdk) = ios_command("cargo", device, &a.min_os)?;
    c.env("CARGO_TARGET_DIR", &target_dir);
    match (&a.entry, scene_objs.is_empty()) {
        // only the staticlib: a cdylib in the crate-type would be linked too, and fail without the app's other parts
        (Some(_), _) => c.args(["rustc", "--lib", "--crate-type", "staticlib", "--target", target]),
        (None, false) => c.args(["rustc", "--bin", &a.package, "--target", target]),
        (None, true) => c.args(["build", "--target", target]),
    };
    if release {
        c.arg("--release");
    }
    if !a.features.is_empty() {
        c.args(["--features", &a.features.join(",")]);
    }
    if a.entry.is_none() && !scene_objs.is_empty() {
        c.arg("--");
        for o in &scene_objs {
            c.arg("-C").arg(format!("link-arg={}", o.display()));
        }
    }
    run(c, &crate_dir, say)?;

    let app = a.r.app(device);
    let _ = std::fs::remove_dir_all(&app);
    std::fs::create_dir_all(&app)?;
    let exe = a.package.replace('/', "_");
    if let Some(entry) = &a.entry {
        // a library app (Bevy's #[bevy_main], Tauri's mobile_entry_point): main() calls the crate's entry function
        let lib_name = a.r.manifest.get("lib").and_then(|l| l.get("name")).map(s).unwrap_or(a.package.clone());
        let lib = out_dir.join(format!("lib{}.a", lib_name.replace('-', "_")));
        anyhow::ensure!(lib.is_file(), "{} is missing: the crate needs crate-type = [\"staticlib\", ...] in [lib]", lib.display());
        let mut extra: Vec<String> = scene_objs.iter().map(|o| o.display().to_string()).collect();
        if a.tauri {
            extra.extend(tauri_swift(&a, &deps, &sdk.sdk, sim, release, say)?);
        }
        let main_c = out_dir.join(format!("ios-main-{entry}.c"));
        std::fs::write(&main_c, format!("extern void {entry}(void);\nint main(int argc, char **argv) {{ (void)argc; (void)argv; {entry}(); return 0; }}\n"))?;
        let (mut c, _) = ios_command(shims()?.join(if sim { CC[0] } else { CC[1] }), device, &a.min_os)?;
        c.arg(&main_c).arg(&lib).arg("-o").arg(app.join(&exe)).args(["-lobjc", "-lc++", "-Wl,-dead_strip", "-framework", "Foundation", "-framework", "UIKit"]).args(&extra);
        run(c, &out_dir, say)?;
    } else {
        let built = out_dir.join(&a.package);
        anyhow::ensure!(built.is_file(), "{} is missing: the package has no binary of that name (set entry for a library app)", built.display());
        std::fs::copy(&built, app.join(&exe))?;
    }
    for r in &a.resources {
        let src = crate_dir.join(r);
        anyhow::ensure!(src.exists(), "resource {r} not found in {}", crate_dir.display());
        let name = Path::new(r.trim_end_matches('/')).file_name().context("a resource names no file")?;
        super::super::setup::pods::sh(Command::new("cp").arg("-RL").arg("--preserve=mode,timestamps").arg(&src).arg(app.join(name)))?;
    }
    let info = info_plist(&a, &exe, sim, &sdk.sdk)?;
    std::fs::write(app.join("Info.plist"), super::xtool::xml(info.into())?)?;
    std::fs::write(app.join("PkgInfo"), "APPL????")?;
    Ok(app)
}

/// Links a C program for both targets through the cc wrappers (`x86sim dev setup rust`'s check); the SDK's version
pub fn link_check(say: Say) -> Result<String> {
    let dir = shims()?;
    let work = super::super::work_dir().join(format!("rust-ios-check.{}", std::process::id()));
    std::fs::create_dir_all(&work)?;
    std::fs::write(work.join("t.c"), "int main(void){return 0;}\n")?;
    let r = (|| {
        for (dev, cc) in [(false, CC[0]), (true, CC[1])] {
            let mut c = command(dir.join(cc));
            c.arg(work.join("t.c")).arg("-o").arg(work.join(format!("t-{cc}")));
            super::step(c, &format!("linking for {}", ios_sdk(dev)?.target), say)?;
        }
        let j: serde_json::Value = serde_json::from_slice(&std::fs::read(ios_sdk(false)?.sdk.join("SDKSettings.json"))?)?;
        Ok(j["Version"].as_str().unwrap_or("?").to_string())
    })();
    let _ = std::fs::remove_dir_all(&work);
    r
}
