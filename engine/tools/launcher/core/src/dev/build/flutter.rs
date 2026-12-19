//! A Flutter app built on Linux, for a real iPhone or for the simulator:
//! - device ([`build`]: release, arm64): `flutter assemble` (Dart AOT with the Linux-hosted iOS gen_snapshot `x86sim
//!   dev setup flutter` builds, assets, the engine framework, native assets) with the flutter shims first on PATH; the
//!   Runner and its plugins as one SwiftPM package built by Swift Build (CocoaPods-only plugins through xcbuild), the
//!   app extensions as a second; actool, ibtool, the Info.plist; the bundle assembled, then
//!   <app>/build/ios-linux/Runner.ipa (unsigned: `xtool install` signs it; `x86sim dev flutter ship` for the App
//!   Store) and build/ios-linux/dSYMs.
//! - simulator ([`build_sim`]: debug, arm64 simulator), as `flutter run` / `flutter build ios --simulator` makes it on
//!   a Mac: the same steps against the simulator SDK, in Debug: the engine's simulator slice (Flutter.xcframework's
//!   ios-arm64_x86_64-simulator, the JIT engine) and the app's kernel snapshot (`flutter_assets/kernel_blob.bin`) run by
//!   the Dart VM; no gen_snapshot. Flutter runs on simulators in debug mode only. The bundle is
//!   <app>/build/ios-linux-sim/Runner.app, ad-hoc signed. A release device build's engine (Impeller over
//!   wide-gamut BGRA10_XR drawables) draws nothing on the simulator's Metal here: that is what this build is for.
//!
//! Env: FLUTTER, BUNDLE_ID, BUILD_NAME, BUILD_NUMBER, MIN_IOS (defaults: the Runner target's settings in the
//! configuration, pubspec.yaml); FLAVOR / TARGET (`flutter build ios --flavor` / `-t`); STRIP_FRAMEWORKS (frameworks left
//! out); SPLIT_DEBUG_INFO, DART_OBFUSCATION; WEAK_FRAMEWORKS (default SwiftUICore; empty: none), WEAK_IMPORTS; XTOOL.
use super::Say;
use crate::dev::flutter::{extensions, macho, package, settings};
use crate::dev::project::entries;
use crate::dev::ship::{glob_dir, remove_tree, write_binary, zip_tree};
use crate::dev::var as env;
use crate::exit::Exit;
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn fail(msg: impl Into<String>) -> anyhow::Error {
    Exit(1, msg.into()).into()
}

/// The last N lines of a log, or its lines matching "error" (the first N)
fn tail(log: &Path, n: usize, errors: bool) -> String {
    let t = String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default()).into_owned();
    let l: Vec<&str> = t.lines().collect();
    if errors {
        l.iter().filter(|x| x.contains("error")).take(n).copied().collect::<Vec<_>>().join("\n")
    } else {
        l[l.len().saturating_sub(n)..].join("\n")
    }
}

pub(crate) fn split_list(v: &str) -> Vec<String> {
    v.split([' ', ',', '\t', '\n']).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// The children's environment: the flutter shims, the SDK's toolset and the Swift toolchain first on PATH; the shim
/// log; no SDKROOT
struct Env {
    path: std::ffi::OsString,
    log: PathBuf,
    platforms: PathBuf,
}

impl Env {
    fn cmd(&self, prog: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(prog);
        c.env("PATH", &self.path).env("XCRUN_SHIM_LOG", &self.log).env("XCODE_EXTRA_PLATFORM_FOLDERS", &self.platforms).env_remove("SDKROOT");
        c
    }

    /// Runs C with its output to LOG (appended when APPEND); on failure the error carries WHAT
    fn run(&self, c: &mut Command, log: &Path, append: bool, what: impl FnOnce() -> String) -> Result<()> {
        let f = std::fs::OpenOptions::new().create(true).append(append).write(true).truncate(!append).open(log)?;
        let ok = c.stdout(f.try_clone()?).stderr(f).status().with_context(|| format!("{:?}", c.get_program()))?.success();
        ensure!(ok, fail(what()));
        Ok(())
    }

    fn quiet(&self, c: &mut Command) -> Result<()> {
        let ok = c.status().with_context(|| format!("{:?}", c.get_program()))?.success();
        ensure!(ok, "{:?} failed", c.get_program());
        Ok(())
    }
}

fn cp(args: &[&OsStr]) -> Result<()> {
    let s = Command::new("cp").args(args).status()?;
    ensure!(s.success(), "cp {:?} failed", args);
    Ok(())
}

/// Builds the Flutter app in DIR for a real iPhone (KEY=VALUE DEFINES become --dart-defines); INSTALL: then `xtool
/// install --usb`. Returns build/ios-linux/Payload/Runner.app.
pub fn build(dir: &Path, defines: &[String], install: bool, say: Say) -> Result<PathBuf> {
    build_for(dir, defines, false, install, say)
}

/// Builds the Flutter app in DIR for the simulator (debug, JIT; KEY=VALUE DEFINES become --dart-defines). Returns
/// build/ios-linux-sim/Runner.app.
pub fn build_sim(dir: &Path, defines: &[String], say: Say) -> Result<PathBuf> {
    build_for(dir, defines, true, false, say)
}

/// Where a build's bundle lands: build/ios-linux/Payload/Runner.app (device), build/ios-linux-sim/Runner.app (simulator)
pub fn app_path(dir: &Path, sim: bool) -> PathBuf {
    if sim {
        dir.join("build/ios-linux-sim/Runner.app")
    } else {
        dir.join("build/ios-linux/Payload/Runner.app")
    }
}

fn build_for(dir: &Path, defines: &[String], sim: bool, install: bool, say: Say) -> Result<PathBuf> {
    let app = std::fs::canonicalize(dir).with_context(|| dir.display().to_string())?;
    let ios = app.join("ios");
    let flutter = env("FLUTTER").map(PathBuf::from).or_else(|| crate::dev::which("flutter")).ok_or_else(|| fail("flutter is not on PATH; set FLUTTER"))?;
    let flutter_root = std::fs::canonicalize(&flutter)?.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    let sdkb = crate::dev::shims::bundle();
    ensure!(sdkb.is_dir(), fail("no Darwin SDK bundle: x86sim dev setup sdk"));
    // the SDK, Swift Build's configuration and products, the CocoaPods target, the Mach-O platform, Flutter's mode
    let (plat, sdk_name, mode, conf_dir, ld_platform) =
        if sim { ("iPhoneSimulator", "iphonesimulator", "Debug", "Debug-iphonesimulator", "ios-simulator") } else { ("iPhoneOS", "iphoneos", "Release", "Release-iphoneos", "ios") };
    let ios_sdk = sdkb.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs/{plat}.sdk"));
    ensure!(ios_sdk.is_dir(), fail(format!("no {plat} SDK in {}: x86sim dev setup sdk", sdkb.display())));
    let actool = sdkb.join("Developer/Platforms/iPhoneOS.platform/Developer/usr/bin/actool");
    let swift = crate::dev::which("swift").ok_or_else(|| fail("swift is not installed: x86sim dev setup swift"))?;
    let tc = std::fs::canonicalize(&swift)?.parent().unwrap().to_path_buf();
    // the shims forward to LLVM's binutils, which neither the Swift toolchain nor the SDK bundle ships; flutter
    // assemble runs rsync
    let missing: Vec<&str> = ["llvm-strip", "llvm-lipo", "llvm-otool", "llvm-install-name-tool", "llvm-ar", "rsync"].into_iter().filter(|t| crate::dev::which(t).is_none()).collect();
    ensure!(missing.is_empty(), fail(format!("missing: {} (the llvm and rsync packages; docs/BUILDING-APPS.md lists them per distribution)", missing.join(" "))));
    // a release build compiles Dart ahead of time with gen_snapshot; a debug (simulator) one ships the kernel snapshot
    if !sim {
        let gs = std::fs::read(flutter_root.join("bin/cache/artifacts/engine/ios-release/gen_snapshot_arm64")).unwrap_or_default();
        ensure!(gs.starts_with(b"\x7fELF"), fail("Flutter's iOS gen_snapshot is not the Linux build: x86sim dev setup flutter"));
    }

    // the configuration and scheme (flutter build ios --flavor), then the Runner's settings in it
    let (configuration, flavor_opts) = match env("FLAVOR") {
        Some(flavor) => {
            let (conf, scheme) = settings::flavor_configuration(&ios, &flavor, mode)?;
            if scheme != flavor {
                say(&format!("warning: FLAVOR={flavor} builds scheme {scheme}; appFlavor and flavor-scoped assets get '{scheme}'"));
            }
            let opts = vec![format!("-dFlavor={scheme}"), format!("-dConfiguration={conf}")];
            (conf, opts)
        }
        None => (mode.to_string(), vec![]),
    };
    let st = settings::Settings::new(&ios, &configuration, "Runner")?;
    let bundle_id = env("BUNDLE_ID").unwrap_or_else(|| st.value("PRODUCT_BUNDLE_IDENTIFIER"));
    let min_ios = env("MIN_IOS").unwrap_or_else(|| st.value("IPHONEOS_DEPLOYMENT_TARGET"));
    let families = Some(st.value("TARGETED_DEVICE_FAMILY")).filter(|v| !v.is_empty()).unwrap_or_else(|| "1,2".into());
    let info_file = Some(st.value("INFOPLIST_FILE")).filter(|v| !v.is_empty()).unwrap_or_else(|| "Runner/Info.plist".into());
    ensure!(
        crate::devlife::realpath(&ios.join(&info_file)) == ios.join("Runner/Info.plist"),
        fail(format!("the {configuration} configuration's INFOPLIST_FILE is {info_file}; the build reads Runner/Info.plist only"))
    );
    let target = env("TARGET").or_else(|| Some(st.value("FLUTTER_TARGET")).filter(|v| !v.is_empty())).unwrap_or_else(|| "lib/main.dart".into());
    ensure!(app.join(&target).is_file(), fail(format!("no Dart entry point {target} in {} (TARGET, else the {configuration} configuration's FLUTTER_TARGET, else lib/main.dart)", app.display())));
    // the app icon set the configuration names (flutter_flavorizr names one per flavor)
    let appicon = st.value("ASSETCATALOG_COMPILER_APPICON_NAME");
    if appicon.is_empty() {
        say(&format!("warning: the {configuration} configuration names no app icon set (ASSETCATALOG_COMPILER_APPICON_NAME); the app gets no icon"));
    } else {
        let set = ios.join(format!("Runner/Assets.xcassets/{appicon}.appiconset/Contents.json"));
        let c: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&set).map_err(|_| fail(format!("no app icon set {appicon} in ios/Runner/Assets.xcassets (the {configuration} configuration's ASSETCATALOG_COMPILER_APPICON_NAME)")))?,
        )
        .unwrap_or_default();
        let images = c["images"].as_array().map_or(&[][..], Vec::as_slice);
        // App Store processing has hung, with no error, on a set listing every size (Flutter's template does)
        if images.is_empty() || !images.iter().all(|i| i["idiom"] == "universal" && i.get("scale").is_none() && i["size"] == "1024x1024") {
            say(&format!("warning: app icon set {appicon} lists several sizes; App Store processing has hung on such a set with no error. One 1024x1024 universal image avoids it."));
        }
    }
    let pubspec = std::fs::read_to_string(app.join("pubspec.yaml")).unwrap_or_default();
    let version = pubspec.lines().find_map(|l| l.strip_prefix("version:")).map(|v| v.trim_start().to_string()).unwrap_or_default();
    let build_name = env("BUILD_NAME").unwrap_or_else(|| version.split('+').next().unwrap_or("").to_string());
    let build_number = env("BUILD_NUMBER").unwrap_or_else(|| version.split_once('+').map_or("1".into(), |(_, n)| n.to_string()));
    // Dart symbols as `flutter build --split-debug-info=DIR --obfuscate` passes them (a relative DIR is taken from
    // where the build runs)
    let mut dart_opts = vec![];
    // (release options: a debug build keeps its Dart symbols)
    let split_dir = env("SPLIT_DEBUG_INFO").filter(|_| !sim).map(|d| crate::devlife::realpath(Path::new(&d)));
    if let Some(d) = &split_dir {
        dart_opts.push(format!("-dSplitDebugInfo={}", d.display()));
    }
    match env("DART_OBFUSCATION").filter(|_| !sim).as_deref().unwrap_or("false") {
        "true" if split_dir.is_none() => bail!(fail("DART_OBFUSCATION=true needs SPLIT_DEBUG_INFO, as --obfuscate needs --split-debug-info")),
        "true" => dart_opts.push("-dDartObfuscation=true".into()),
        "false" => {}
        v => bail!(fail(format!("DART_OBFUSCATION must be true or false, not '{v}'"))),
    }
    let sdk_version = settings::sdk_version(&ios_sdk)?;

    let out = app.join(if sim { "build/ios-linux-sim" } else { "build/ios-linux" });
    let (asm, shell_pkg, stage, payload) = (out.join("assemble"), out.join("shell"), out.join("stage"), out.join("Payload"));
    let bundle = if sim { out.join("Runner.app") } else { payload.join("Runner.app") };
    // everything but the Swift build directories is rebuilt from scratch
    for d in [&asm, &stage, &payload, &out.join("Runner.app")] {
        if d.is_dir() {
            remove_tree(d)?;
        }
    }
    for d in [asm.clone(), shell_pkg.clone(), stage.join("sbc"), bundle.join("Frameworks")] {
        std::fs::create_dir_all(d)?;
    }
    // ship signs with this configuration's entitlements
    std::fs::write(out.join("configuration"), format!("{configuration}\n"))?;
    let base = crate::dev::env().into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v).unwrap_or_default();
    let shims = crate::dev::shims::shim_dir("flutter")?;
    let e = Env {
        path: std::env::join_paths([shims, sdkb.join("toolset/bin"), tc].into_iter().chain(std::env::split_paths(&base)))?,
        log: out.join("shims.log"),
        platforms: sdkb.join("Developer/Platforms"),
    };
    // flutter assemble and Swift Build open many files
    let lim = libc::rlimit { rlim_cur: 65536, rlim_max: 65536 };
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };

    say(if sim { "== 1. Flutter (debug, simulator): kernel snapshot, assets, the JIT engine framework, native assets" } else { "== 1. Flutter: Dart AOT, assets, engine framework, native assets" });
    let alog = out.join("assemble.log");
    let pub_get = e.cmd(&flutter).args(["pub", "get"]).current_dir(&app).stdout(Stdio::null()).stderr(std::fs::File::create(&alog)?).status()?;
    ensure!(pub_get.success(), fail(tail(&alog, 40, false)));
    let mut a = e.cmd(&flutter);
    a.current_dir(&app).arg("assemble").arg("--no-version-check").arg(format!("--output={}", asm.display()));
    let m = mode.to_lowercase();
    a.args(["-dTargetPlatform=ios", &format!("-dTargetFile={target}"), &format!("-dBuildMode={m}"), "-dIosArchs=arm64", &format!("-dSdkRoot={}", ios_sdk.display())]);
    // as flutter_tools' Xcode build passes them: widget creation tracked (the inspector) and icons kept in debug
    a.args([format!("-dTrackWidgetCreation={sim}"), format!("-dTreeShakeIcons={}", !sim), "-dCodesignIdentity=-".into()]).args(&dart_opts).args(&flavor_opts);
    // inside an Xcode build SDKROOT is the target's SDK, which `xcrun clang` (the App.framework stub) follows
    if sim {
        a.env("SDKROOT", &ios_sdk);
    }
    if !defines.is_empty() {
        use base64::Engine;
        a.arg(format!("--DartDefines={}", defines.iter().map(|d| base64::engine::general_purpose::STANDARD.encode(d)).collect::<Vec<_>>().join(",")));
    }
    a.arg(format!("{m}_ios_bundle_flutter_assets"));
    e.run(&mut a, &alog, true, || tail(&alog, 40, false))?;

    say("== 2. Native: Runner and plugins as one Swift package");
    let pod_target = package::PodTarget { sdk: sdk_name, configuration: mode };
    let (line, pod_plugins) = package::shell(&app, &shell_pkg, &min_ios, &pod_target)?;
    say(&line);
    let pods = package::pods(&app, &shell_pkg, &asm, &pod_plugins, &min_ios, &pod_target, &out.join("pod-plugins.log"))
        .map_err(|err| fail(format!("{err:#}\n{}", tail(&out.join("pod-plugins.log"), 40, false))))?;
    let toolset = sdkb.join("toolset-swb.json");
    let swift_build = |dir: &Path, min: &str| {
        let mut c = e.cmd(&swift);
        let triple = format!("arm64-apple-ios{min}{}", if sim { "-simulator" } else { "" });
        c.current_dir(dir).args(["build", "--configuration", &m, "--build-system", "swiftbuild", "--triple", &triple, "--toolset"]).arg(&toolset);
        c
    };
    let xl = |c: &mut Command, args: &[&str]| {
        for a in args {
            c.args(["-Xlinker", a]);
        }
    };
    let mut c = swift_build(&shell_pkg, &min_ios);
    c.args(["--product", "Runner", "-Xswiftc", &format!("-F{}", asm.display()), "-Xcc", &format!("-F{}", asm.display()), "-Xlinker", &format!("-F{}", asm.display())]);
    xl(&mut c, &["-framework", "Flutter"]);
    // native-asset frameworks (flutter_soloud, sqlite3, ...) are dlopen'ed by the Dart runtime on demand, but plugins
    // linked with -undefined dynamic_lookup against their exports need them in the initial link closure: Runner
    // loads each (what Xcode's native-assets phase does)
    let native = asm.join("native_assets");
    if native.is_dir() {
        xl(&mut c, &["-F", &native.to_string_lossy()]);
        for f in glob_dir(&native, "", ".framework").into_iter().filter(|f| f.is_dir()) {
            xl(&mut c, &["-framework", &f.file_stem().unwrap().to_string_lossy()]);
        }
    }
    c.args(&pods.swift_args);
    xl(&mut c, &["-rpath", "@executable_path/Frameworks", "-platform_version", ld_platform, &min_ios, &sdk_version]);
    let slog = out.join("shell-build.log");
    e.run(&mut c, &slog, false, || {
        // a transitive package that gates its target on `#if canImport(Darwin)` picks its Linux branch on this host
        let t = std::fs::read_to_string(&slog).unwrap_or_default();
        let hint = regex_lite::Regex::new(r"was built for platform|targets? .*Linux|canImport").unwrap().is_match(&t);
        let hint = if hint {
            "a transitive package likely picked its Linux manifest on this host (#if canImport(Darwin)): take an editable copy of it at its pinned revision with the Darwin branch kept\n"
        } else {
            ""
        };
        format!("{hint}{}", tail(&slog, 40, true))
    })?;
    let products = shell_pkg.join(".build/out/Products").join(conf_dir);

    say("== 2b. Extensions: the app extensions the Runner embeds (widgets and friends)");
    let ext_pkg = out.join("extensions");
    std::fs::create_dir_all(&ext_pkg)?;
    let plan = extensions::plan(&app, &ext_pkg, &configuration)?;
    let names: Vec<&str> = plan.exts.iter().map(|x| x.name.as_str()).collect();
    say(&if names.is_empty() { "no embedded app extensions; nothing to build".into() } else { format!("extensions: {} (iOS {}+)", names.join(", "), plan.platform) });
    plan.warnings.iter().for_each(|w| say(w));
    let ext_products = ext_pkg.join(".build/out/Products").join(conf_dir);
    if !names.is_empty() {
        let mut c = swift_build(&ext_pkg, &plan.platform);
        xl(&mut c, &["-platform_version", ld_platform, &plan.platform, &sdk_version]);
        let log = out.join("extensions-build.log");
        e.run(&mut c, &log, false, || tail(&log, 40, true))?;
    }

    say("== 3. Wrapper: icons, storyboards, Info.plist");
    let actool_log = out.join("actool.log");
    let catalog = |dirs: &[PathBuf], to: &Path, min: &str, partial: &Path, icon: bool| {
        let mut c = e.cmd(&actool);
        c.args(dirs).arg("--compile").arg(to).args(["--platform", sdk_name]);
        if icon && !appicon.is_empty() {
            c.args(["--app-icon", &appicon]);
        }
        c.args(["--minimum-deployment-target", min, "--target-device", "iphone", "--target-device", "ipad", "--output-partial-info-plist"])
            .arg(partial)
            .args(["--output-format", "human-readable-text"]);
        c
    };
    e.run(&mut catalog(&[ios.join("Runner/Assets.xcassets")], &bundle, &min_ios, &stage.join("icon.plist"), true), &actool_log, false, || tail(&actool_log, 1000, false))?;
    // the storyboards the Runner target's Copy Bundle Resources phase lists, as Xcode builds them: each into its
    // X.lproj (which makes its strings localizable) or, not localized, into a plain directory whose files the link
    // puts at the bundle root
    let resources = settings::resources(&ios)?;
    let ibtool = |c: &mut Command| {
        c.arg("tool").arg("ibtool").args(["--module", "Runner"]);
    };
    let iblog = out.join("ibtool.log");
    for rel in resources.iter().filter(|r| r.to_lowercase().ends_with(".storyboard")) {
        let parent = Path::new(rel).parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let lproj = if parent.ends_with(".lproj") { parent } else { "root".into() };
        std::fs::create_dir_all(stage.join("sbc").join(&lproj))?;
        let mut c = e.cmd(crate::dev::tools::exe());
        ibtool(&mut c);
        c.args(["--minimum-deployment-target", &min_ios, "--target-device", "iphone", "--target-device", "ipad", "--output-partial-info-plist"]);
        c.arg(stage.join(format!("{}.plist", Path::new(rel).file_name().unwrap().to_string_lossy()))).arg(ios.join(rel)).arg("--compilation-directory").arg(stage.join("sbc").join(&lproj));
        e.run(c.stdout(Stdio::null()), &iblog, false, || tail(&iblog, 1000, false))?;
    }
    let compiled: Vec<PathBuf> = entries(&stage.join("sbc")).iter().flat_map(|d| glob_dir(d, "", ".storyboardc")).collect();
    if !compiled.is_empty() {
        let mut c = e.cmd(crate::dev::tools::exe());
        ibtool(&mut c);
        c.args(["--target-device", "iphone", "--target-device", "ipad", "--link"]).arg(&bundle).args(&compiled);
        e.run(&mut c, &iblog, false, || tail(&iblog, 1000, false))?;
    }
    let keys = settings::InfoKeys {
        bundle_id: &bundle_id,
        build_name: &build_name,
        build_number: &build_number,
        min_ios: &min_ios,
        sdk: &ios_sdk,
        families: &families,
        configuration: &configuration,
        simulator: sim,
    };
    settings::info_plist(&ios, &ios.join("Runner/Info.plist"), &stage.join("icon.plist"), &bundle.join("Info.plist"), &keys)?;
    // #226: Copy Bundle Resources land flat at the bundle root (preserving only an `*.lproj` parent
    // directory), matching Xcode and avoiding `Runner.app/Runner/` directory collisions with the binary.
    for rel in resources.iter().filter(|r| !r.ends_with(".storyboard") && !r.ends_with(".xcassets")) {
        let src = ios.join(rel);
        if src.is_file() {
            let rel_path = Path::new(rel);
            let file_name = rel_path.file_name().unwrap();
            let dst = match rel_path.parent().and_then(|p| p.file_name()).filter(|d| d.to_string_lossy().ends_with(".lproj")) {
                Some(lproj) => bundle.join(lproj).join(file_name),
                None => bundle.join(file_name),
            };
            std::fs::create_dir_all(dst.parent().unwrap())?;
            std::fs::copy(&src, &dst)?;
        }
    }
    // the launch screen Info.plist names must be one of them, or the app launches to a black screen
    let info = crate::dev::ship::dict(&bundle.join("Info.plist"))?;
    let mut launch: Vec<&str> = info.iter().filter(|(k, _)| k.split('~').next() == Some("UILaunchStoryboardName")).filter_map(|(_, v)| v.as_string()).filter(|v| !v.is_empty()).collect();
    launch.sort();
    launch.dedup();
    for name in launch {
        let sbc = format!("{name}.storyboardc");
        ensure!(
            bundle.join(&sbc).is_dir() || glob_dir(&bundle, "", ".lproj").iter().any(|l| l.join(&sbc).exists()),
            fail(format!("launch screen {name} (Info.plist, {configuration} configuration) is not a storyboard the Runner target's resources list"))
        );
    }

    say("== 4. Assemble");
    let fws = bundle.join("Frameworks");
    cp(&[products.join("Runner").as_os_str(), bundle.join("Runner").as_os_str()])?;
    if !sim {
        e.quiet(e.cmd("strip").arg("-x").arg(bundle.join("Runner")))?;
    }
    for b in glob_dir(&products, "", ".bundle").into_iter().filter(|b| b.is_dir()) {
        cp(&["-R".as_ref(), b.as_os_str(), bundle.as_os_str()])?;
    }
    // dynamic SwiftPM products (a .dylib product, a dynamic framework) under @rpath; Swift Build also stages
    // unreferenced binary targets, so only what is loaded is embedded: the scan repeats until nothing new comes in
    for d in glob_dir(&products, "", ".dylib").into_iter().filter(|d| !d.is_dir()) {
        cp(&[d.as_os_str(), fws.as_os_str()])?;
    }
    let mut fw_src = vec![asm.join("App.framework"), asm.join("Flutter.framework")];
    fw_src.extend(glob_dir(&native, "", ".framework").into_iter().filter(|f| f.is_dir()));
    for f in fw_src {
        cp(&["-R".as_ref(), f.as_os_str(), fws.as_os_str()])?;
    }
    // what the CocoaPods plugins bring: vendored dynamic frameworks and resource bundles
    for f in &pods.embed {
        cp(&["-RL".as_ref(), f.as_os_str(), fws.as_os_str()])?;
    }
    for b in &pods.bundles {
        cp(&["-RL".as_ref(), b.as_os_str(), bundle.as_os_str()])?;
    }
    for _ in 0..64 {
        let mut images = vec![bundle.join("Runner")];
        images.extend(glob_dir(&fws, "", ".dylib"));
        images.extend(glob_dir(&fws, "", ".framework").into_iter().map(|f| f.join(f.file_stem().unwrap())));
        let mut names: Vec<String> = images.iter().flat_map(|i| macho::rpath_names(i)).map(|n| n.split(' ').next().unwrap_or("").to_string()).collect();
        names.sort();
        names.dedup();
        let mut added = false;
        for n in names {
            let rel = n.find(".framework/").map_or(n.clone(), |i| n[..i + ".framework".len()].to_string());
            if products.join(&rel).exists() && !fws.join(&rel).exists() {
                say(&format!("embedding {rel}"));
                cp(&["-R".as_ref(), products.join(&rel).as_os_str(), fws.as_os_str()])?;
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    // each extension: PlugIns/<name>.appex with its executable, Info.plist, catalogs as Assets.car, string catalogs
    // as X.lproj and the rest of its resources, as Xcode assembles one
    for x in &plan.exts {
        let appex = bundle.join(format!("PlugIns/{}.appex", x.name));
        std::fs::create_dir_all(&appex)?;
        cp(&[ext_products.join(&x.name).as_os_str(), appex.join(&x.name).as_os_str()])?;
        if !sim {
            e.quiet(e.cmd("strip").arg("-x").arg(appex.join(&x.name)))?;
        }
        cp(&[x.info_plist.as_os_str(), appex.join("Info.plist").as_os_str()])?;
        if sim {
            let mut d = crate::dev::ship::dict(&appex.join("Info.plist"))?;
            d.insert("CFBundleSupportedPlatforms".into(), plist::Value::Array(vec![plist::Value::from("iPhoneSimulator")]));
            write_binary(&appex.join("Info.plist"), d)?;
        }
        if !x.assets.is_empty() {
            let partial = stage.join(format!("{}-assets.plist", x.name));
            e.run(&mut catalog(&x.assets, &appex, &plan.platform, &partial, false), &actool_log, true, || tail(&actool_log, 20, false))?;
            let mut d = crate::dev::ship::dict(&appex.join("Info.plist"))?;
            d.extend(crate::dev::ship::dict(&partial)?);
            write_binary(&appex.join("Info.plist"), d)?;
        }
        let xlog = out.join("xcstringstool.log");
        for s in &x.strings {
            let mut c = e.cmd(crate::dev::tools::exe());
            c.args(["tool", "xcstringstool", "compile"]).arg(s).arg("--output-dir").arg(&appex).args(["--serialization-format", "binary"]);
            e.run(&mut c, &xlog, true, || tail(&xlog, 10, false))?;
        }
        for (src, dst) in &x.resources {
            std::fs::create_dir_all(appex.join(dst).parent().unwrap())?;
            cp(&["-R".as_ref(), src.as_os_str(), appex.join(dst).as_os_str()])?;
        }
        std::fs::write(appex.join("PkgInfo"), "BNDL????")?;
    }
    std::fs::copy(ios.join("Flutter/AppFrameworkInfo.plist"), bundle.join("AppFrameworkInfo.plist"))?;
    std::fs::write(bundle.join("PkgInfo"), "APPL????")?;
    // STRIP_FRAMEWORKS: frameworks left out, as a Mac build strips the archive and exports it again
    let strip = split_list(&env("STRIP_FRAMEWORKS").unwrap_or_default());
    if !strip.is_empty() {
        macho::strip_frameworks(&bundle, &strip)?.iter().for_each(|l| say(l));
    }
    // weak-linking last: strip and the @rpath scan read the plain load commands. WEAK_IMPORTS (Runner only): the
    // frameworks whose imports alone go weak; extensions keep their imports
    let weak: Vec<String> = std::env::var("WEAK_FRAMEWORKS").unwrap_or_else(|_| "SwiftUICore".into()).split_whitespace().map(String::from).collect();
    let weak_imports = split_list(&env("WEAK_IMPORTS").unwrap_or_default());
    let mut weaken = |exe: &Path, imports: &[String]| -> Result<()> {
        let w = macho::weaklink(exe, &weak, imports).map_err(|err| fail(format!("weaklink: {}: {err:#}", exe.display())))?;
        macho::weaklink_lines(exe, &weak, imports, &w).iter().for_each(|l| say(l));
        Ok(())
    };
    if !weak.is_empty() || !weak_imports.is_empty() {
        weaken(&bundle.join("Runner"), &weak_imports)?;
    }
    if !weak.is_empty() {
        for x in &plan.exts {
            weaken(&bundle.join(format!("PlugIns/{0}.appex/{0}", x.name)), &[])?;
        }
    }
    if sim {
        // as Xcode signs a simulator build: ad hoc, the configuration's entitlements on the app (the weak-linking above
        // changed the binaries after the linker signed them)
        let ents: Vec<(String, PathBuf)> =
            Some(st.value("CODE_SIGN_ENTITLEMENTS")).filter(|v| !v.is_empty()).map(|v| ios.join(v)).filter(|p| p.is_file()).map(|p| ("Runner".to_string(), p)).into_iter().collect();
        crate::devapp::sign(&bundle, &ents).map_err(|err| fail(format!("signing {}: {err:#}", bundle.display())))?;
        say(&format!("Built {} ({bundle_id} {build_name}+{build_number}, debug, iOS Simulator {min_ios}+{})", bundle.display(), env("FLAVOR").map(|_| format!(", {configuration}")).unwrap_or_default()));
        return Ok(bundle);
    }
    let ipa = out.join("Runner.ipa");
    zip_tree(&out, "Payload", &ipa)?;

    say("== 5. Debug symbols");
    // one dSYM per Mach-O image, as an Xcode archive's dSYMs folder: App.framework's from flutter assemble,
    // Flutter.framework's from the engine artifacts, a native asset's from its build, Runner's and the SwiftPM
    // products' from Swift Build, else dsymutil on the unstripped product
    let dsyms = out.join("dSYMs");
    if dsyms.is_dir() {
        remove_tree(&dsyms)?;
    }
    std::fs::create_dir_all(&dsyms)?;
    let dlog = out.join("dsymutil.log");
    std::fs::write(&dlog, "")?;
    let engine = flutter_root.join("bin/cache/artifacts/engine/ios-release/Flutter.xcframework/ios-arm64/dSYMs/Flutter.framework.dSYM");
    let mut missing = vec![];
    let mut add = |name: &str, binary: PathBuf| -> Result<()> {
        let to = dsyms.join(format!("{name}.dSYM"));
        let stem = name.strip_suffix(".app").unwrap_or(name);
        if let Some(src) = [asm.join(format!("{name}.dSYM")), native.join(format!("{name}.dSYM")), products.join(format!("{stem}.dSYM"))].into_iter().find(|s| s.is_dir()) {
            return cp(&["-R".as_ref(), src.as_os_str(), to.as_os_str()]);
        }
        if name == "Flutter.framework" && engine.is_dir() {
            return cp(&["-R".as_ref(), engine.as_os_str(), dsyms.as_os_str()]);
        }
        // dsymutil succeeds on a binary without a debug map (a prebuilt one) but writes no DWARF file: missing
        if binary.is_file() {
            let f = std::fs::OpenOptions::new().append(true).open(&dlog)?;
            let ok = e.cmd("dsymutil").arg(&binary).arg("-o").arg(&to).stdout(f.try_clone()?).stderr(f).status()?.success();
            if ok && glob_dir(&to.join("Contents/Resources/DWARF"), "", "").iter().any(|p| p.is_file()) {
                return Ok(());
            }
        }
        if to.symlink_metadata().is_ok() {
            remove_tree(&to)?;
        }
        missing.push(name.to_string());
        Ok(())
    };
    add("Runner.app", products.join("Runner"))?;
    for f in entries(&fws) {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".framework") {
            add(&name, products.join(&name).join(stem))?;
        } else if name.ends_with(".dylib") {
            add(&name, products.join(&name))?;
        }
    }
    for x in &names {
        add(&format!("{x}.appex"), ext_products.join(x))?;
    }
    say(&format!("dSYMs: {} in {}", glob_dir(&dsyms, "", ".dSYM").len(), dsyms.display()));
    if !missing.is_empty() {
        say(&format!("warning: no dSYM for {} (see {})", missing.join(" "), dlog.display()));
    }
    if let Some(d) = &split_dir {
        say(&format!("Dart symbols in {}", d.display()));
    }
    say(&format!("Built {} ({bundle_id} {build_name}+{build_number}, iOS {min_ios}+{})", ipa.display(), env("FLAVOR").map(|_| format!(", {configuration}")).unwrap_or_default()));
    if install {
        let xt = env("XTOOL").map(PathBuf::from).filter(|p| p.is_file()).or_else(|| crate::dev::which("xtool")).unwrap_or_else(|| crate::dev::home().join(".local/bin/xtool"));
        let mut c = crate::dev::command(xt);
        c.args(["install", "--usb"]).arg(&ipa);
        super::step(c, "xtool install", say)?;
    }
    Ok(bundle)
}
