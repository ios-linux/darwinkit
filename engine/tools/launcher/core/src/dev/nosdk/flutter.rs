//! flutter-build: a Flutter app for an iPhone without Xcode.xip. `flutter assemble` (with the shims first on PATH)
//! makes App.framework and Flutter.framework; the Objective-C Runner (tools/dev/nosdk/runner), the plugins (Objective-C
//! from PLUGIN_SRC, Swift from .flutter-plugins-dependencies) are compiled here and linked with the toolset's
//! ld64.lld; actool, ibtool and the Info.plist make the bundle: <APP>/build/ios-sdkfree/<mode>/Runner.app and
//! Runner-unsigned.ipa (sign it with `x86sim dev device`'s signing, or `xtool install`).
use super::{assets_dir, cat, clang_cmd, env_or, fixplist, home, link, os, run_cmd, setmin, shims_dir, swift_tc, write_wrappers};
use crate::dev::flutter::settings::{info_plist, InfoKeys};
use crate::exit::Exit;
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

const MIN: &str = "15.0";

#[derive(serde::Deserialize, Default)]
struct Deps {
    #[serde(default)]
    plugins: std::collections::BTreeMap<String, Vec<Plugin>>,
}

#[derive(serde::Deserialize)]
struct Plugin {
    name: String,
    path: String,
}

/// A plugin from .flutter-plugins-dependencies with its pluginClass: Swift when it has Swift sources
pub(super) struct Found {
    pub swift: bool,
    pub name: String,
    pub path: PathBuf,
    pub class: String,
}

/// The Swift sources of a plugin under `dir`: excludes `Package.swift` and files inside `example`, `test`, `Tests`,
/// or `*Tests` relative path components (never checking ancestor paths outside `dir` or substrings of plugin names).
fn swift_files(dir: &Path) -> Vec<PathBuf> {
    crate::dev::ship::files(dir)
        .into_iter()
        .filter(|p| {
            if p.extension().and_then(|e| e.to_str()) != Some("swift") {
                return false;
            }
            if p.file_name().and_then(|n| n.to_str()) == Some("Package.swift") {
                return false;
            }
            let rel = p.strip_prefix(dir).unwrap_or(p);
            !rel.components().any(|c| {
                if let std::path::Component::Normal(s) = c {
                    let s = s.to_string_lossy();
                    matches!(s.as_ref(), "example" | "Tests" | "test") || s.ends_with("Tests")
                } else {
                    false
                }
            })
        })
        .collect()
}

/// Parses `flutter.plugin.platforms.{ios,darwin}.pluginClass` from `pubspec.yaml` (preferring `ios`, then `darwin`,
/// ignoring `#` comments; falls back to legacy top-level `pluginClass:` only when no `platforms:` section exists).
fn parse_ios_plugin_class(pubspec: &str) -> Option<String> {
    let (mut in_platforms, mut plat_indent, mut cur_plat, mut cur_indent) = (false, 0usize, String::new(), 0usize);
    let (mut ios_cls, mut darwin_cls, mut fallback_cls) = (None, None, None);
    for raw in pubspec.lines() {
        let line = raw.split('#').next().unwrap_or("").trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if in_platforms && indent <= plat_indent {
            in_platforms = false;
            cur_plat.clear();
        }
        if !in_platforms && trimmed == "platforms:" {
            in_platforms = true;
            plat_indent = indent;
            cur_plat.clear();
            continue;
        }
        if in_platforms {
            if let Some(k) = trimmed.strip_suffix(':') {
                if cur_plat.is_empty() || indent <= cur_indent {
                    cur_plat = k.trim().to_string();
                    cur_indent = indent;
                    continue;
                }
            }
            if let Some(val) = trimmed.strip_prefix("pluginClass:") {
                let cls = val.trim().trim_matches('"').trim_matches('\'').to_string();
                if !cls.is_empty() {
                    if cur_plat == "ios" {
                        ios_cls = Some(cls);
                    } else if cur_plat == "darwin" {
                        darwin_cls = Some(cls);
                    }
                }
            }
        } else if let Some(val) = trimmed.strip_prefix("pluginClass:") {
            let cls = val.trim().trim_matches('"').trim_matches('\'').to_string();
            if !cls.is_empty() && fallback_cls.is_none() {
                fallback_cls = Some(cls);
            }
        }
    }
    ios_cls.or(darwin_cls).or(fallback_cls)
}

fn plugins(app: &Path) -> Result<Vec<Found>> {
    let deps = app.join(".flutter-plugins-dependencies");
    if !deps.is_file() || super::super::shims::on_path("swiftc").is_none() || !home().join("swift/res/iphoneos/Foundation.swiftmodule/arm64-apple-ios.swiftmodule").is_file() {
        return Ok(vec![]);
    }
    let d: Deps = serde_json::from_slice(&std::fs::read(&deps)?).with_context(|| deps.display().to_string())?;
    let mut seen = std::collections::HashSet::new();
    let mut out = vec![];
    for p in ["darwin", "ios"].iter().flat_map(|k| d.plugins.get(*k).into_iter().flatten()) {
        if !seen.insert(p.name.clone()) {
            continue;
        }
        let path = PathBuf::from(p.path.trim_end_matches('/'));
        if p.name.is_empty() || !path.is_dir() {
            continue;
        }
        let pubspec = std::fs::read_to_string(path.join("pubspec.yaml")).unwrap_or_default();
        let Some(class) = parse_ios_plugin_class(&pubspec) else { continue };
        out.push(Found { swift: !swift_files(&path).is_empty(), name: p.name.clone(), path, class });
    }
    Ok(out)
}

/// The registrant when a plugin is Swift: every plugin class looked up by its runtime name (module-qualified for Swift)
pub(super) fn registrant(ps: &[Found]) -> String {
    let regs: String = ps.iter().map(|p| format!("  reg(registry, @\"{}\", @\"{}\");\n", if p.swift { format!("{}.{}", p.name, p.class) } else { p.class.clone() }, p.class)).collect();
    format!(
        "// Generated by sdk-free/flutter-build.sh: the plugin classes are looked up by their runtime names
// (module-qualified for Swift plugins), so no generated Swift header is needed.
#import \"GeneratedPluginRegistrant.h\"
#import <Flutter/Flutter.h>

static void reg(NSObject<FlutterPluginRegistry> *registry, NSString *cls, NSString *key) {{
  Class c = NSClassFromString(cls);
  if (c != Nil) {{ [(id)c registerWithRegistrar:[registry registrarForPlugin:key]]; }}
  else {{ NSLog(@\"nosdk: plugin class not found: %@\", cls); }}
}}

@implementation GeneratedPluginRegistrant

+ (void)registerWithRegistry:(NSObject<FlutterPluginRegistry> *)registry {{
{regs}}}

@end
"
    )
}

/// The app's bundle id: BUNDLE_ID, else the first PRODUCT_BUNDLE_IDENTIFIER of Runner.xcodeproj that is not RunnerTests'
fn bundle_id(app: &Path) -> String {
    if let Some(b) = std::env::var("BUNDLE_ID").ok().filter(|b| !b.is_empty()) {
        return b;
    }
    let pbx = std::fs::read_to_string(app.join("ios/Runner.xcodeproj/project.pbxproj")).unwrap_or_default();
    pbx.lines().filter_map(|l| l.trim_start().strip_prefix("PRODUCT_BUNDLE_IDENTIFIER = ")?.split_once(';').map(|(v, _)| v.to_string())).find(|v| !v.contains("RunnerTests")).unwrap_or_default()
}

fn ibtool() -> Command {
    let mut c = Command::new(crate::aot::bin());
    c.args(["tool", "ibtool"]);
    c
}

fn quiet(c: &mut Command) -> Result<()> {
    run_cmd(c.stdout(std::process::Stdio::null()))
}

pub fn build(app: &Path, debug: bool) -> Result<i32> {
    let app = std::fs::canonicalize(app).with_context(|| app.display().to_string())?;
    let (h, sr) = (home(), home().join("iPhoneOS.sdk"));
    let mode = if debug { "debug" } else { "release" };
    let out = app.join("build/ios-sdkfree").join(mode);
    let asm = out.join("assemble");
    let actool = std::env::var_os("SDKFREE_ACTOOL").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| h.join("bin/actool"));
    let clang_dir = super::super::shims::toolchain();
    let plugin_src: Vec<PathBuf> = env_or("PLUGIN_SRC", "").split_whitespace().map(PathBuf::from).collect();
    let plugin_libs = env_or("PLUGIN_LIBS", "");
    ensure!(sr.is_dir(), Exit(1, format!("no sysroot at {}: x86sim dev setup toolchain --mode no-xcode", sr.display())));
    for t in ["flutter", "zip", "rsync"] {
        ensure!(super::on_path(t).is_some(), Exit(1, format!("missing: {t}")));
    }
    let flutter = super::on_path("flutter").unwrap();
    let root = std::fs::canonicalize(&flutter)?.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    if !debug {
        let gs = std::fs::read(root.join("bin/cache/artifacts/engine/ios-release/gen_snapshot_arm64")).unwrap_or_default();
        ensure!(gs.starts_with(b"\x7fELF"), Exit(1, "Flutter's iOS gen_snapshot is not the Linux build: x86sim dev setup flutter".into()));
    }
    let bid = bundle_id(&app);
    ensure!(!bid.is_empty(), Exit(1, "no bundle id found; set BUNDLE_ID".into()));
    for stale in ["obj", "sbc", "Runner.app", "ipa"] {
        let p = out.join(stale);
        if p.exists() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
    let _ = std::fs::remove_file(out.join("Runner-unsigned.ipa"));
    for d in ["obj", "inc", "sbc", "icons", "assemble"] {
        std::fs::create_dir_all(out.join(d))?;
    }
    write_wrappers()?;
    let path = std::env::join_paths([shims_dir(), clang_dir.clone()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())))?;
    // every child: the shims and the toolchain first on PATH, the sysroot, the shim log; no SDKROOT
    for (k, v) in [("PATH", path.clone()), ("SDKFREE_HOME", h.clone().into()), ("NOSDK_SYSROOT", sr.clone().into()), ("XCRUN_SHIM_LOG", out.join("shims.log").into())] {
        std::env::set_var(k, v);
    }
    std::env::remove_var("SDKROOT");

    println!("== 1. flutter assemble ({mode})");
    let log = out.join("assemble.log");
    let lf = || std::fs::File::create(&log);
    let mut pub_get = Command::new(&flutter);
    pub_get.args(["pub", "get"]).current_dir(&app).stdout(std::process::Stdio::null()).stderr(lf()?);
    let ok = pub_get.status().context("flutter")?.success() && {
        let f = std::fs::OpenOptions::new().append(true).open(&log)?;
        Command::new(&flutter)
            .current_dir(&app)
            .arg("assemble")
            .arg("--no-version-check")
            .arg(cat("--output=", &asm))
            .args(["-dTargetPlatform=ios", "-dTargetFile=lib/main.dart", &format!("-dBuildMode={mode}"), "-dIosArchs=arm64"])
            .arg(cat("-dSdkRoot=", &sr))
            .args([format!("-dTrackWidgetCreation={debug}"), "-dCodesignIdentity=-".into(), format!("{mode}_ios_bundle_flutter_assets")])
            .stdout(f.try_clone()?)
            .stderr(f)
            .status()?
            .success()
    };
    if !ok {
        let t = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = t.lines().collect();
        eprintln!("{}", lines[lines.len().saturating_sub(30)..].join("\n"));
        bail!(Exit(1, String::new()));
    }

    println!("== 2. Objective-C Runner and plugins");
    let runner = app.join("ios/Runner");
    for f in ["GeneratedPluginRegistrant.h", "GeneratedPluginRegistrant.m"] {
        std::fs::copy(runner.join(f), out.join("inc").join(f)).with_context(|| runner.join(f).display().to_string())?;
    }
    let ps = plugins(&app)?;
    let swift = ps.iter().any(|p| p.swift);
    if swift {
        std::fs::write(out.join("inc/GeneratedPluginRegistrant.m"), registrant(&ps))?;
    }
    let rdir = assets_dir().join("runner");
    let mut incs = vec![cat("-I", out.join("inc")), cat("-I", &rdir)];
    for d in &plugin_src {
        incs.push(cat("-I", d));
        if d.join("include").is_dir() {
            incs.push(cat("-I", d.join("include")));
        }
        let name = d.file_name().unwrap_or_default();
        std::fs::create_dir_all(out.join("inc").join(name))?;
        for p in super::glob(&d.join("include").join(name), "", "Public.h") {
            let n = p.file_name().unwrap().to_string_lossy();
            std::fs::write(out.join("inc").join(name).join(format!("{}.h", n.trim_end_matches("Public.h"))), format!("#import \"{}\"\n", p.display()))?;
        }
    }
    let compile = |flags: &[&str], src: &Path, obj: PathBuf| -> Result<()> {
        let mut c = clang_cmd(false, Some((MIN, &asm)));
        c.args(["-g", "-O0"]).args(flags).arg("-c").args(&incs).arg(src).arg("-o").arg(obj);
        run_cmd(&mut c)
    };
    for f in [rdir.join("main.m"), rdir.join("AppDelegate.m"), rdir.join("SceneDelegate.m"), out.join("inc/GeneratedPluginRegistrant.m")] {
        compile(&["-Wall", "-Wno-unused-variable", "-Wno-deprecated"], &f, out.join("obj").join(format!("{}.o", f.file_stem().unwrap().to_string_lossy())))?;
    }
    for (idx, d) in plugin_src.iter().enumerate() {
        for f in super::glob(d, "", ".m") {
            compile(&["-w", "-include", "Foundation/Foundation.h"], &f, out.join("obj").join(format!("plugin-{idx}-{}.o", f.file_stem().unwrap().to_string_lossy())))?;
        }
    }

    println!("== 2b. Swift plugin objects");
    if swift {
        let (swiftc, tc) = swift_tc()?;
        let (ovl, darwin, sdkm) = (h.join("swift/ovl"), h.join("swift/darwin/usr/include"), h.join("swift/sdkm"));
        for p in ps.iter().filter(|p| p.swift) {
            let files = swift_files(&p.path);
            let slog = out.join(format!("swift-{}.log", p.name));
            let f = std::fs::File::create(&slog)?;
            let mut c = Command::new(&swiftc);
            c.args(["-O", "-wmo", "-swift-version", "5", "-enable-bare-slash-regex", "-target", &format!("arm64-apple-ios{}", env_or("NOSDK_SWIFT_MIN", "17.0"))]);
            c.arg("-sdk").arg(&sr).arg("-resource-dir").arg(h.join("swift/res")).arg("-I").arg(&ovl).arg("-F").arg(&asm);
            c.arg("-I").arg(&darwin).args(["-Xcc", "-isystem", "-Xcc"]).arg(&darwin);
            c.arg("-I").arg(sdkm.join("ovlshims")).arg("-F").arg(sdkm.join("Frameworks")).args(["-Xcc", "-F", "-Xcc"]).arg(sdkm.join("Frameworks"));
            c.args(["-Xcc", "-fapinotes-modules", "-Xcc", "-fapinotes", "-Xcc", "-D__unused=__attribute__((unused))", "-Xcc"]);
            c.arg(format!("-fmodule-map-file={}/lib/swift/shims/module.modulemap", tc.display())).arg("-Xcc").arg(format!("-I{}/lib/swift/shims", tc.display()));
            c.args(["-module-name", &p.name, "-parse-as-library", "-emit-object", "-o"]).arg(out.join(format!("obj/swiftplugin-{}.o", p.name))).args(&files);
            if !c.stdout(f.try_clone()?).stderr(f).status()?.success() {
                let t = std::fs::read_to_string(&slog).unwrap_or_default();
                let lines: Vec<&str> = t.lines().collect();
                eprintln!("{}", lines[lines.len().saturating_sub(40)..].join("\n"));
                bail!(Exit(1, String::new()));
            }
            println!("{} ok ({} files)", p.name, files.len());
        }
    }

    println!("== 3. link");
    let exe = out.join("Runner");
    let mut l = os(&["-arch", "arm64", "-platform_version", "ios", MIN, "26.0", "-syslibroot"]);
    l.push(sr.clone().into());
    l.extend([cat("-F", &asm), cat("-F", sr.join("System/Library/Frameworks")), cat("-L", sr.join("usr/lib")), cat("-L", sr.join("usr/lib/swift"))]);
    l.extend(os(&["-lSystem", "-lobjc"]));
    l.extend(plugin_libs.split_whitespace().map(|x| format!("-l{x}").into()));
    if swift {
        l.extend(os(&["-lswiftCore", "-lswift_Concurrency"]));
    }
    l.extend(super::w("-framework Flutter -framework UIKit -framework Foundation -rpath @executable_path/Frameworks -ObjC -o"));
    l.push(exe.clone().into());
    l.extend(super::glob(&out.join("obj"), "", ".o").into_iter().map(OsString::from));
    link(&l, &exe)?;

    println!("== 4. icons, storyboards, Info.plist");
    let icons = out.join("icons");
    let mut a = Command::new(&actool);
    a.env("PATH", std::env::join_paths(std::iter::once(clang_dir.clone()).chain(std::env::split_paths(&path)))?);
    a.arg(runner.join("Assets.xcassets")).arg("--compile").arg(&icons).args(["--platform", "iphoneos", "--app-icon", "AppIcon", "--minimum-deployment-target", MIN]);
    a.args(["--target-device", "iphone", "--target-device", "ipad", "--output-partial-info-plist"]).arg(icons.join("icon.plist")).args(["--output-format", "human-readable-text"]);
    quiet(&mut a)?;
    let bundle = out.join("Runner.app");
    std::fs::create_dir_all(bundle.join("Base.lproj"))?;
    let sbc = out.join("sbc");
    let sbs = super::glob(&runner.join("Base.lproj"), "", ".storyboard");
    ensure!(!sbs.is_empty(), "no storyboards in {}", runner.join("Base.lproj").display());
    for sb in &sbs {
        let mut c = ibtool();
        c.args(["--module", "Runner", "--minimum-deployment-target", MIN, "--target-device", "iphone", "--target-device", "ipad", "--output-partial-info-plist"]);
        c.arg(sbc.join(format!("{}.plist", sb.file_name().unwrap().to_string_lossy()))).arg(sb).arg("--compilation-directory").arg(&sbc);
        quiet(&mut c)?;
    }
    let mut c = ibtool();
    c.args(["--module", "Runner", "--target-device", "iphone", "--target-device", "ipad", "--link"]).arg(bundle.join("Base.lproj")).args(super::glob(&sbc, "", ".storyboardc"));
    quiet(&mut c)?;
    fixplist(&runner.join("Info.plist"), &out.join("Info.src.plist"))?;
    let keys = InfoKeys { bundle_id: &bid, build_name: "1.0.0", build_number: "1", min_ios: MIN, sdk: &sr, families: "1,2", configuration: if debug { "Debug" } else { "Release" }, simulator: false };
    info_plist(&app.join("ios"), &out.join("Info.src.plist"), &icons.join("icon.plist"), &bundle.join("Info.plist"), &keys)?;

    println!("== 5. bundle and ipa");
    let cp = |args: &[&std::ffi::OsStr]| run_cmd(Command::new("cp").args(args));
    cp(&[exe.as_os_str(), bundle.join("Runner").as_os_str()])?;
    let mut res: Vec<PathBuf> = vec![icons.join("Assets.car")];
    res.extend(super::glob(&icons, "AppIcon", ".png"));
    run_cmd(Command::new("cp").args(&res).arg(bundle.join("")))?;
    let fws = bundle.join("Frameworks");
    std::fs::create_dir_all(&fws)?;
    let mut f = vec![asm.join("App.framework"), asm.join("Flutter.framework")];
    f.extend(super::glob(&asm.join("native_assets"), "", ".framework").into_iter().filter(|p| p.is_dir()));
    run_cmd(Command::new("cp").arg("-a").args(&f).arg(fws.join("")))?;
    setmin(&fws, MIN)?;
    let _ = std::fs::copy(app.join("ios/Flutter/AppFrameworkInfo.plist"), bundle.join("AppFrameworkInfo.plist"));
    std::fs::write(bundle.join("PkgInfo"), "APPL????")?;
    std::fs::create_dir_all(out.join("ipa/Payload"))?;
    cp(&["-a".as_ref(), bundle.as_os_str(), out.join("ipa/Payload/").as_os_str()])?;
    run_cmd(Command::new("zip").arg("-qry").arg(out.join("Runner-unsigned.ipa")).arg("Payload").current_dir(out.join("ipa")))?;
    println!("built {} ({bid}, {mode}, iOS {MIN}+)", out.join("Runner-unsigned.ipa").display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swift_files_ignores_test_substring_in_ancestor_dir_and_plugin_name() {
        let base = std::env::temp_dir().join(format!("x86sim-test-example-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let plugin = base.join("attest_plugin");
        std::fs::create_dir_all(plugin.join("ios/Classes")).unwrap();
        std::fs::create_dir_all(plugin.join("example/ios")).unwrap();
        std::fs::create_dir_all(plugin.join("ios/AttestTests")).unwrap();
        std::fs::create_dir_all(plugin.join("test")).unwrap();
        let kept = plugin.join("ios/Classes/AttestPlugin.swift");
        std::fs::write(&kept, "public class AttestPlugin {}").unwrap();
        std::fs::write(plugin.join("ios/Package.swift"), "// manifest").unwrap();
        std::fs::write(plugin.join("example/ios/Runner.swift"), "// example").unwrap();
        std::fs::write(plugin.join("ios/AttestTests/T.swift"), "// unit test").unwrap();
        std::fs::write(plugin.join("test/Foo.swift"), "// test").unwrap();

        let got = swift_files(&plugin);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(got, vec![kept]);
    }

    #[test]
    fn parse_ios_plugin_class_prefers_ios_over_android_and_ignores_comments() {
        let yaml = r#"
name: shared_preferences
flutter:
  plugin:
    platforms:
      android:
        package: io.flutter.plugins.sharedpreferences
        pluginClass: SharedPreferencesPlugin
      # ios:
      #   pluginClass: CommentedOutPlugin
      ios:
        pluginClass: FLTSharedPreferencesPlugin
"#;
        assert_eq!(parse_ios_plugin_class(yaml).as_deref(), Some("FLTSharedPreferencesPlugin"));

        let darwin_only = r#"
flutter:
  plugin:
    platforms:
      android:
        pluginClass: AndroidOnlyPlugin
      darwin:
        pluginClass: "DarwinSharedPlugin"
"#;
        assert_eq!(parse_ios_plugin_class(darwin_only).as_deref(), Some("DarwinSharedPlugin"));
    }
}
