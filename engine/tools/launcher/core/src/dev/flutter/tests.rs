//! The fork's Flutter tool tests (test_xcode_settings, test_gen_info_plist, gen-extensions --self-test,
//! test_shell_package, test_weaklink, test_strip_frameworks) as Rust tests, on the fixtures in
//! tests/dev/fixtures/flutter (Flutter 3.47.6's template, and the same with flavors).
use super::{extensions, macho, package, settings};
use plist::Value;
use std::path::{Path, PathBuf};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/dev/fixtures/flutter")
}

/// A fresh temp dir (unique: tests run in parallel)
fn tmp(name: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("x86sim-flutter-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn copy(from: &Path, to: &Path) {
    assert!(std::process::Command::new("cp").arg("-a").arg(from).arg(to).status().unwrap().success());
}

// XCBuildConfiguration ids in the stock project.pbxproj
const PROJECT_RELEASE: &str = "97C147041CF9000F007C117D";
const TARGET_DEBUG: &str = "97C147061CF9000F007C117D";
const TARGET_RELEASE: &str = "97C147071CF9000F007C117D";
const TESTS_RELEASE: &str = "331C8089294A63A400263BE5";
const DEBUG_XCCONFIG: &str = "9740EEB21CF90195004384FC";

/// The stock ios/ dir at DEST, SETTINGS' lines added to configurations' buildSettings ("baseConfigurationReference =
/// ID;" before them), XCCONFIG files written under Flutter/
fn stock_ios(dest: &Path, settings: &[(&str, &[&str])], xcconfig: &[(&str, &[u8])]) -> PathBuf {
    copy(&fixtures().join("stock"), dest);
    let pbx = dest.join("Runner.xcodeproj/project.pbxproj");
    let mut text = std::fs::read_to_string(&pbx).unwrap();
    for (cfg, lines) in settings {
        let start = text.find(&format!("\n\t\t{cfg} /* ")).unwrap();
        let at = text[start..].find("buildSettings = {\n").unwrap() + start + "buildSettings = {\n".len();
        let body: String = lines.iter().filter(|l| !l.starts_with("baseConfigurationReference")).map(|l| format!("\t\t\t\t{l}\n")).collect();
        text.insert_str(at, &body);
        for l in lines.iter().filter(|l| l.starts_with("baseConfigurationReference")) {
            let at = text[start..].find("isa = XCBuildConfiguration;\n").unwrap() + start + "isa = XCBuildConfiguration;\n".len();
            text.insert_str(at, &format!("\t\t\t{l}\n"));
        }
    }
    std::fs::write(&pbx, text).unwrap();
    for (name, content) in xcconfig {
        std::fs::write(dest.join("Flutter").join(name), content).unwrap();
    }
    dest.to_path_buf()
}

fn values(ios: &Path, conf: &str, names: &[&str]) -> Vec<String> {
    let s = settings::Settings::new(ios, conf, "Runner").unwrap();
    names.iter().map(|n| s.value(n)).collect()
}

fn err<T>(r: anyhow::Result<T>) -> String {
    format!("{:#}", r.err().expect("an error"))
}

#[test]
fn settings_levels_inherited_configurations() {
    let stock = fixtures().join("stock");
    assert_eq!(values(&stock, "Release", &["PRODUCT_BUNDLE_IDENTIFIER", "IPHONEOS_DEPLOYMENT_TARGET", "TARGETED_DEVICE_FAMILY"]), ["ly.example.stockApp", "15.0", "1,2"]);
    let t1 = tmp("levels");
    let t = t1.clone();
    let levels = format!("baseConfigurationReference = {DEBUG_XCCONFIG};");
    let ios = stock_ios(
        &t.join("ios"),
        &[(PROJECT_RELEASE, &[&levels, "B = project;", "C = project;", "D = project;"]), (TARGET_RELEASE, &["D = target;"])],
        &[("Debug.xcconfig", b"A = project-xcconfig\nB = project-xcconfig\nC = project-xcconfig\nD = project-xcconfig\n"), ("Release.xcconfig", b"C = target-xcconfig\nD = target-xcconfig\n")],
    );
    assert_eq!(values(&ios, "Release", &["A", "B", "C", "D"]), ["project-xcconfig", "project", "target-xcconfig", "target"]);
    let t2 = tmp("inherited");
    let t = t2.clone();
    let ios = stock_ios(&t.join("ios"), &[(PROJECT_RELEASE, &[r#"FLAGS = "-a";"#]), (TARGET_RELEASE, &[r#"FLAGS = "$(inherited) -b";"#, "A = release;"]), (TARGET_DEBUG, &["A = debug;"])], &[]);
    assert_eq!(values(&ios, "Release", &["FLAGS"]), ["-a -b"]);
    assert_eq!(values(&ios, "Debug", &["A"]), ["debug"]);
    assert_eq!(values(&ios, "release", &["A", "CONFIGURATION"]), ["release", "Release"]);
    let e = err(settings::Settings::new(&stock, "Release-dev", "Runner"));
    assert!(e.contains("'Release-dev'") && e.contains("Debug, Release, Profile"), "{e}");
    let t = tmp("expand");
    let ios =
        stock_ios(&t.join("ios"), &[(TARGET_RELEASE, &[r#"APP_ID = "com.example.$(SUFFIX)";"#])], &[("Release.xcconfig", b"#include \"Suffix.xcconfig\"\n"), ("Suffix.xcconfig", b"SUFFIX = app\n")]);
    assert_eq!(values(&ios, "Release", &["APP_ID"]), ["com.example.app"]);
    for d in [t1, t2, t] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// The device build's CocoaPods target
const DEVICE: package::PodTarget = package::PodTarget { sdk: "iphoneos", configuration: "Release" };

#[test]
fn flavors_pick_scheme_and_configuration() {
    let (fl, stock) = (fixtures().join("flavors"), fixtures().join("stock"));
    let pick = |ios: &Path, f: &str| settings::flavor_configuration(ios, f, "Release");
    assert_eq!(pick(&fl, "dev").unwrap(), ("Release-dev".into(), "dev".into()));
    assert_eq!(
        values(&fl, "Release-dev", &["PRODUCT_BUNDLE_IDENTIFIER", "ASSETCATALOG_COMPILER_APPICON_NAME", "FLUTTER_TARGET", "BUNDLE_DISPLAY_NAME"]),
        ["ly.example.stockApp.dev", "devAppIcon", "lib/main_dev.dart", "Dev App"]
    );
    assert_eq!(pick(&fl, "prod").unwrap(), ("Release-Prod".into(), "Prod".into()));
    assert_eq!(pick(&fl, "STAGING").unwrap(), ("Release staging".into(), "staging".into()));
    let e = err(pick(&fl, "qa"));
    assert!(e.contains("more than one") && e.contains("Release-qa-a, Release-qa-b"), "{e}");
    assert!(err(pick(&fl, "nocfg")).contains("no Release build configuration for scheme nocfg"));
    assert!(err(pick(&fl, "missing")).contains("schemes: Prod, Runner, dev, nocfg, qa, staging"));
    assert!(err(pick(&stock, "dev")).contains("schemes: Runner"));
    let mut r = settings::resources(&stock).unwrap();
    r.sort();
    assert_eq!(r, ["Flutter/AppFrameworkInfo.plist", "Runner/Assets.xcassets", "Runner/Base.lproj/LaunchScreen.storyboard", "Runner/Base.lproj/Main.storyboard"]);
}

/// The Info.plist of an app whose ios/ has SETTINGS and XCCONFIG, built from INFO in CONF
fn info(name: &str, settings: &[(&str, &[&str])], xcconfig: &[(&str, &[u8])], info: Value, conf: &str) -> anyhow::Result<plist::Dictionary> {
    info_for(name, settings, xcconfig, info, conf, false)
}

#[test]
fn info_plist_for_the_simulator() {
    let d = info_for("infosim", &[], &[], Value::Dictionary(Default::default()), "Debug", true).unwrap();
    let s = |k: &str| d.get(k).and_then(Value::as_string).unwrap_or_default().to_string();
    assert_eq!((s("DTPlatformName"), s("DTSDKName")), ("iphonesimulator".into(), "iphonesimulator27.0".into()));
    assert_eq!(d.get("CFBundleSupportedPlatforms"), Some(&Value::Array(vec![Value::from("iPhoneSimulator")])));
    assert!(d.get("UIRequiredDeviceCapabilities").is_none());
    let dev = info_for("infodev", &[], &[], Value::Dictionary(Default::default()), "Release", false).unwrap();
    assert_eq!(dev.get("UIRequiredDeviceCapabilities"), Some(&Value::Array(vec![Value::from("arm64")])));
}

fn info_for(name: &str, settings: &[(&str, &[&str])], xcconfig: &[(&str, &[u8])], info: Value, conf: &str, simulator: bool) -> anyhow::Result<plist::Dictionary> {
    let t = tmp(name);
    let ios = stock_ios(&t.join("ios"), settings, xcconfig);
    info.to_file_xml(ios.join("Runner/Info.plist"))?;
    Value::Dictionary(Default::default()).to_file_xml(t.join("icon.plist"))?;
    let sdk = t.join("iPhoneOS.sdk");
    std::fs::create_dir_all(sdk.join("System/Library/CoreServices"))?;
    std::fs::write(sdk.join("SDKSettings.json"), r#"{"Version": "27.0"}"#)?;
    Value::Dictionary([("ProductBuildVersion".to_string(), Value::from("24A1"))].into_iter().collect()).to_file_xml(sdk.join("System/Library/CoreServices/SystemVersion.plist"))?;
    let k = settings::InfoKeys { bundle_id: "ly.example.app", build_name: "1.0.0", build_number: "7", min_ios: "15.0", sdk: &sdk, families: "1,2", configuration: conf, simulator };
    let r = settings::info_plist(&ios, &ios.join("Runner/Info.plist"), &t.join("icon.plist"), &t.join("out.plist"), &k).and_then(|_| crate::dev::ship::dict(&t.join("out.plist")));
    std::fs::remove_dir_all(&t).ok();
    r
}

fn strings(pairs: &[(&str, &str)]) -> Value {
    Value::Dictionary(pairs.iter().map(|(k, v)| (k.to_string(), Value::from(*v))).collect())
}

fn get<'a>(d: &'a plist::Dictionary, k: &str) -> &'a str {
    d.get(k).and_then(Value::as_string).unwrap_or("<none>")
}

#[test]
fn info_plist_expands_settings_and_xcconfigs() {
    let x = |text: &'static [u8]| vec![("Release.xcconfig", text)];
    // included xcconfigs (a missing #include? skipped); the build's number wins over Generated.xcconfig's
    let d = info(
        "inc",
        &[],
        &[
            ("Release.xcconfig", b"#include \"Generated.xcconfig\"\n#include? \"Pods/missing.xcconfig\"\n#include \"Google.xcconfig\"\n"),
            ("Generated.xcconfig", b"FLUTTER_BUILD_NUMBER=1\n"),
            ("Google.xcconfig", b"// the ids\nGOOGLE_IOS_CLIENT_ID = 123-abc.apps.googleusercontent.com\nGOOGLE_REVERSED_CLIENT_ID = com.googleusercontent.apps.123-abc // reversed\n"),
        ],
        Value::Dictionary(
            [
                ("GIDClientID".to_string(), Value::from("$(GOOGLE_IOS_CLIENT_ID)")),
                (
                    "CFBundleURLTypes".into(),
                    Value::Array(vec![Value::Dictionary([("CFBundleURLSchemes".to_string(), Value::Array(vec![Value::from("$(GOOGLE_REVERSED_CLIENT_ID)")]))].into_iter().collect())]),
                ),
                ("CFBundleVersion".into(), Value::from("$(FLUTTER_BUILD_NUMBER)")),
            ]
            .into_iter()
            .collect(),
        ),
        "Release",
    )
    .unwrap();
    assert_eq!(get(&d, "GIDClientID"), "123-abc.apps.googleusercontent.com");
    assert_eq!(d["CFBundleURLTypes"].as_array().unwrap()[0].as_dictionary().unwrap()["CFBundleURLSchemes"].as_array().unwrap()[0].as_string(), Some("com.googleusercontent.apps.123-abc"));
    assert_eq!(get(&d, "CFBundleVersion"), "7");
    assert_eq!(get(&d, "DTSDKName"), "iphoneos27.0");
    assert_eq!(get(&d, "DTPlatformBuild"), "24A1");
    // a later assignment wins; $(inherited) in an xcconfig is empty; the project's setting beats the xcconfig
    let d = info(
        "later",
        &[(TARGET_RELEASE, &["C = project;"])],
        &x(b"A = first\nA = second\nB = $(inherited) from-xcconfig\nC = xc\n"),
        strings(&[("A", "$(A)"), ("B", "$(B)"), ("C", "$(C)")]),
        "Release",
    )
    .unwrap();
    assert_eq!([get(&d, "A"), get(&d, "B"), get(&d, "C")], ["second", "from-xcconfig", "project"]);
    let d = info("empty", &[(TARGET_RELEASE, &[r#"C = "";"#])], &x(b"C = xc\n"), strings(&[("C", "$(C)")]), "Release").unwrap();
    assert_eq!(get(&d, "C"), "");
    // self references are cut
    let d = info("self", &[], &x(b"A = x$(A)\nB = $(C)\nC = $(B)\n"), strings(&[("A", "$(A)"), ("B", "$(B)")]), "Release").unwrap();
    assert_eq!([get(&d, "A"), get(&d, "B")], ["x", ""]);
    let d = info("self2", &[], &x(b"A = $(A) x\n"), strings(&[("A", "$(A)")]), "Release").unwrap();
    assert_eq!(get(&d, "A").trim(), "x");
    // $() is empty (a URL in an xcconfig); not UTF-8; a conditional setting is skipped
    let d = info("url", &[], &x(b"API = https:/$()/api.example.com/v1 // the API\n"), strings(&[("API", "$(API)")]), "Release").unwrap();
    assert_eq!(get(&d, "API"), "https://api.example.com/v1");
    let d = info("latin1", &[], &x(b"// caf\xe9\nA = ok\n"), strings(&[("A", "$(A)")]), "Release").unwrap();
    assert_eq!(get(&d, "A"), "ok");
    let d = info("cond", &[], &x(b"A = plain\nA[sdk=iphoneos*] = conditional\n"), strings(&[("A", "$(A)")]), "Release").unwrap();
    assert_eq!(get(&d, "A"), "plain");
    // include cycles are cut by file (however spelled); the same file included twice is read twice
    let d = info(
        "cycle",
        &[],
        &[("Release.xcconfig", b"#include \"./Other.xcconfig\"\nA = release\n"), ("Other.xcconfig", b"#include \"./Release.xcconfig\"\nB = other\n")],
        strings(&[("A", "$(A)"), ("B", "$(B)")]),
        "Release",
    )
    .unwrap();
    assert_eq!([get(&d, "A"), get(&d, "B")], ["release", "other"]);
    let d = info("twice", &[], &[("Release.xcconfig", b"#include \"A.xcconfig\"\nA = middle\n#include \"./A.xcconfig\"\n"), ("A.xcconfig", b"A = from-a\n")], strings(&[("A", "$(A)")]), "Release")
        .unwrap();
    assert_eq!(get(&d, "A"), "from-a");
    let d = info("unset", &[], &[("Release.xcconfig", b"#include \"Other.xcconfig\"\n"), ("Other.xcconfig", b"#include \"Release.xcconfig\"\n")], strings(&[("X", "$(NOT_SET)")]), "Release").unwrap();
    assert_eq!(get(&d, "X"), "");
    // the Runner target's settings in the configuration built: target over project, not RunnerTests', Debug's
    let d = info("target", &[(PROJECT_RELEASE, &["A = project;"]), (TARGET_RELEASE, &["A = target;"])], &x(b""), strings(&[("A", "$(A)")]), "Release").unwrap();
    assert_eq!(get(&d, "A"), "target");
    let d = info("tests", &[(TESTS_RELEASE, &["A = tests;"])], &x(b""), strings(&[("A", "$(A)")]), "Release").unwrap();
    assert_eq!(get(&d, "A"), "");
    let d = info(
        "debug",
        &[(TARGET_RELEASE, &["A = release;"]), (TARGET_DEBUG, &["A = debug;"])],
        &[("Release.xcconfig", b"X = release\n"), ("Debug.xcconfig", b"X = debug\n")],
        strings(&[("A", "$(A)"), ("X", "$(X)")]),
        "Debug",
    )
    .unwrap();
    assert_eq!([get(&d, "A"), get(&d, "X")], ["debug", "debug"]);
    assert!(err(info("noconf", &[], &[], strings(&[]), "Release-dev")).contains("Debug, Release, Profile"));
}

/// gen-extensions' self-test: a synchronized folder with an Info.plist exception, one extension, one without Swift
#[test]
fn extensions_plan() {
    let t = tmp("ext");
    let ios = t.join("App/ios");
    let pbx = std::fs::read_to_string(fixtures().join("extensions/project.pbxproj")).unwrap();
    let widget = ios.join("Widget");
    for d in [ios.join("Runner.xcodeproj"), ios.join("Runner"), widget.join("Assets.xcassets/Color.colorset"), ios.join("Bare")] {
        std::fs::create_dir_all(d).unwrap();
    }
    let w = |p: &Path, s: &str| std::fs::write(p, s).unwrap();
    w(&ios.join("Runner.xcodeproj/project.pbxproj"), &pbx);
    w(&widget.join("W.swift"), "import WidgetKit\nimport SwiftUI\n");
    let ns = |extra: &[(&str, Value)]| {
        let mut d: plist::Dictionary =
            [("NSExtension".to_string(), Value::Dictionary([("NSExtensionPointIdentifier".to_string(), Value::from("com.apple.widgetkit-extension"))].into_iter().collect()))].into_iter().collect();
        d.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        Value::Dictionary(d).to_file_xml(widget.join("Info.plist")).unwrap();
    };
    ns(&[]);
    w(&widget.join("Localizable.xcstrings"), r#"{"sourceLanguage" : "en","strings" : {}}"#);
    w(&widget.join("Assets.xcassets/Contents.json"), r#"{"info":{"author":"xcode","version":1}}"#);
    w(&widget.join("Assets.xcassets/Color.colorset/Contents.json"), r#"{"colors":[],"info":{"author":"xcode","version":1}}"#);
    strings(&[("CFBundleIdentifier", "$(PRODUCT_BUNDLE_IDENTIFIER)")]).to_file_xml(ios.join("Runner/Info.plist")).unwrap();
    w(&ios.join("Bare/Notes.md"), "nothing buildable here");
    let run = |out: &str| {
        let o = t.join(out);
        std::fs::create_dir_all(&o).unwrap();
        extensions::plan(&t.join("App"), &o, "Release")
    };
    let p = run("out").unwrap();
    assert_eq!(p.platform, "15.4");
    let [x] = &p.exts[..] else { panic!("{:?}", p.exts) };
    assert_eq!(x.name, "WidgetExt");
    assert!(x.assets.len() == 1 && x.assets[0].ends_with("Widget/Assets.xcassets"));
    assert!(x.strings.len() == 1 && x.strings[0].ends_with("Localizable.xcstrings"));
    assert!(x.resources.is_empty(), "{:?}", x.resources);
    let d = crate::dev::ship::dict(&x.info_plist).unwrap();
    for (k, v) in [
        ("CFBundlePackageType", "XPC!"),
        ("CFBundleIdentifier", "com.example.App.Widget"),
        ("CFBundleShortVersionString", "2.5"),
        ("CFBundleVersion", "7"),
        ("MinimumOSVersion", "15.4"),
        ("CFBundleDisplayName", "Widget"),
    ] {
        assert_eq!(get(&d, k), v, "{k}");
    }
    assert_eq!(d["UIDeviceFamily"], Value::Array(vec![1.into(), 2.into()]));
    let link = t.join("out/Sources/WidgetExt/Widget");
    assert!(link.symlink_metadata().unwrap().is_symlink() && link.is_dir());
    let m = std::fs::read_to_string(t.join("out/Package.swift")).unwrap();
    assert!(m.contains(r#""WidgetExt""#) && m.contains("_NSExtensionMain") && !m.contains("BareExt"));
    assert!(p.warnings.iter().any(|w| w.contains("no Swift sources")), "{:?}", p.warnings);

    // a static Info.plist: its $(VAR)s expanded (nested too), the team prefixes kept for ship
    w(&ios.join("Runner.xcodeproj/project.pbxproj"), &pbx.replace("GENERATE_INFOPLIST_FILE = YES;", "GENERATE_INFOPLIST_FILE = NO;"));
    let s = |v: &str| Value::from(v);
    let mut stat = vec![
        ("CFBundleIdentifier", s("$(PRODUCT_BUNDLE_IDENTIFIER)")),
        ("CFBundleExecutable", s("$(EXECUTABLE_NAME)")),
        ("CFBundleVersion", s("$(CURRENT_PROJECT_VERSION)")),
        (
            "NSExtension",
            Value::Dictionary(
                [("NSExtensionPointIdentifier".to_string(), s("com.apple.widgetkit-extension")), ("NSExtensionPrincipalClass".into(), s("$(PRODUCT_MODULE_NAME).Provider"))].into_iter().collect(),
            ),
        ),
        ("KeychainGroups", Value::Array(vec![s("$(AppIdentifierPrefix)com.example.App")])),
        ("CFBundleDevelopmentRegion", s("$(DEVELOPMENT_LANGUAGE)")),
        ("CFBundlePackageType", s("$(PRODUCT_BUNDLE_PACKAGE_TYPE)")),
        ("CFBundleName", s("$(PRODUCT_NAME)")),
        ("CFBundleShortVersionString", s("$(MARKETING_VERSION)")),
    ];
    let write_static = |v: &[(&str, Value)]| Value::Dictionary(v.iter().map(|(k, x)| (k.to_string(), x.clone())).collect()).to_file_xml(widget.join("Info.plist")).unwrap();
    write_static(&stat);
    let p = run("out2").unwrap();
    let d = crate::dev::ship::dict(&p.exts[0].info_plist).unwrap();
    for (k, v) in [
        ("CFBundleIdentifier", "com.example.App.Widget"),
        ("CFBundleExecutable", "WidgetExt"),
        ("CFBundleVersion", "7"),
        ("CFBundleDevelopmentRegion", "en"),
        ("CFBundlePackageType", "XPC!"),
        ("CFBundleName", "WidgetExt"),
        ("CFBundleShortVersionString", "2.5"),
    ] {
        assert_eq!(get(&d, k), v, "{k}");
    }
    assert_eq!(d["NSExtension"].as_dictionary().unwrap()["NSExtensionPrincipalClass"].as_string(), Some("WidgetExt.Provider"));
    assert_eq!(d["KeychainGroups"], Value::Array(vec![s("$(AppIdentifierPrefix)com.example.App")]));
    // DEVELOPMENT_LANGUAGE is the project's developmentRegion
    w(&ios.join("Runner.xcodeproj/project.pbxproj"), &pbx.replace("GENERATE_INFOPLIST_FILE = YES;", "GENERATE_INFOPLIST_FILE = NO;").replace("developmentRegion = en;", "developmentRegion = de;"));
    assert_eq!(get(&crate::dev::ship::dict(&run("out_de").unwrap().exts[0].info_plist).unwrap(), "CFBundleDevelopmentRegion"), "de");
    // a name no setting defines, or a form expand leaves, stops the build
    stat.push(("CFBundleDisplayName", s("$(NO_SUCH_SETTING)")));
    write_static(&stat);
    assert!(err(run("out3")).contains("NO_SUCH_SETTING"));
    stat.pop();
    stat.push(("CFBundleDisplayName", s("$(PRODUCT_NAME:rfc1034identifier)")));
    write_static(&stat);
    assert!(err(run("out4")).contains("still has"));
    std::fs::remove_dir_all(&t).ok();
}

/// An app with KEEP, DEV and POD plugins in .flutter-plugins-dependencies; a SwiftPM plugin's root
fn shell_app(t: &Path, plugins: serde_json::Value) -> PathBuf {
    let app = t.join("App");
    let runner = app.join("ios/Runner");
    std::fs::create_dir_all(&runner).unwrap();
    std::fs::write(runner.join("AppDelegate.swift"), "import UIKit\n@main class AppDelegate { /* GeneratedPluginRegistrant.register */ }\n").unwrap();
    std::fs::write(runner.join("Plain.swift"), "struct Plain {}\n").unwrap();
    std::fs::write(runner.join("GeneratedPluginRegistrant.h"), "// reg header\n").unwrap();
    std::fs::write(
        runner.join("GeneratedPluginRegistrant.m"),
        "#import \"GeneratedPluginRegistrant.h\"\n#if __has_include(<keep_plug/KeepPlugPlugin.h>)\n#import <keep_plug/KeepPlugPlugin.h>\n#endif\n#if __has_include(<dev_plug/DevPlugPlugin.h>)\n#import <dev_plug/DevPlugPlugin.h>\n#endif\n@implementation GeneratedPluginRegistrant\n+ (void)registerWithRegistry {\n  [KeepPlugPlugin registerWithRegistrar:reg];\n  [DevPlugPlugin registerWithRegistrar:reg];\n}\n@end\n",
    )
    .unwrap();
    std::fs::write(app.join(".flutter-plugins-dependencies"), serde_json::json!({"plugins": {"ios": plugins}}).to_string()).unwrap();
    app
}

fn plugin(t: &Path, name: &str, manifest: Option<&str>) -> String {
    let pkg = t.join(format!("pkgsrc/{name}/darwin/{name}"));
    std::fs::create_dir_all(&pkg).unwrap();
    let body = format!(
        "// swift-tools-version: 5.9\nimport PackageDescription\nlet package = Package(\n  name: \"{name}\",\n  dependencies: [.package(name: \"FlutterFramework\", path: \"../FlutterFramework\")],\n  products: [.library(name: \"{name}Lib\", targets: [\"{name}\"])],\n  targets: [.target(name: \"{name}\", dependencies: [.product(name: \"FlutterFramework\", package: \"FlutterFramework\")])]\n)\n"
    );
    std::fs::write(pkg.join("Package.swift"), manifest.unwrap_or(&body)).unwrap();
    t.join(format!("pkgsrc/{name}")).display().to_string()
}

#[test]
fn shell_package() {
    let t = tmp("shell");
    let (keep, dev) = (plugin(&t, "keep_plug", None), plugin(&t, "dev_plug", None));
    let app = shell_app(
        &t,
        serde_json::json!([{"name": "keep_plug", "path": keep}, {"name": "dev_plug", "path": dev, "dev_dependency": true}, {"name": "pod_plug", "path": "/nonexistent", "native_build": false}]),
    );
    let out = t.join("Out");
    let (line, pods) = package::shell(&app, &out, "16.0", &DEVICE).unwrap();
    assert!(pods.is_empty() && line == "shell package: 1 plugins: keep_plug", "{line}");
    let reg = std::fs::read_to_string(out.join("Sources/PluginRegistrant/GeneratedPluginRegistrant.m")).unwrap();
    assert!(reg.contains("<keep_plug/KeepPlugPlugin.h>") && reg.contains("[KeepPlugPlugin registerWithRegistrar"));
    assert!(!reg.contains("dev_plug") && !reg.contains("DevPlugPlugin register"));
    assert!(std::fs::read_to_string(out.join("Sources/Runner/AppDelegate.swift")).unwrap().starts_with("import PluginRegistrant\n"));
    assert!(!std::fs::read_to_string(out.join("Sources/Runner/Plain.swift")).unwrap().starts_with("import PluginRegistrant"));
    assert!(out.join("Sources/PluginRegistrant/include/GeneratedPluginRegistrant.h").is_file());
    let scrubbed = std::fs::read_to_string(out.join("Packages/keep_plug/Package.swift")).unwrap();
    assert!(!scrubbed.contains("FlutterFramework") && scrubbed.contains(r#".target(name: "keep_plug""#), "{scrubbed}");
    assert!(out.join("Packages/FlutterFramework/Package.swift").is_file());
    let m = std::fs::read_to_string(out.join("Package.swift")).unwrap();
    assert!(m.contains(r#".iOS("16.0")"#) && m.contains(r#".package(path: "Packages/keep_plug")"#) && m.contains(r#".product(name: "keep_plugLib", package: "keep_plug")"#), "{m}");
    // a plugin with neither a package nor a podspec; a manifest without a library; an unsupported reference
    let bare = t.join("pkgsrc/bare").display().to_string();
    assert!(err(package::shell(&shell_app(&t.join("b"), serde_json::json!([{"name": "bare", "path": bare}])), &t.join("Out2"), "15.0", &DEVICE)).contains("no ios/ or darwin/ Package.swift or bare.podspec"));
    let nolib = plugin(&t, "nolib", Some("let package = Package(name: \"nolib\")\n"));
    assert!(err(package::shell(&shell_app(&t.join("c"), serde_json::json!([{"name": "nolib", "path": nolib}])), &t.join("Out3"), "15.0", &DEVICE)).contains("no .library product"));
    let split = plugin(
        &t,
        "split",
        Some("let package = Package(\n  dependencies: [.product(name:\n    \"FlutterFramework\", package: \"FF\")],\n  products: [.library(name: \"splitLib\", targets: [\"split\"])],\n)\n"),
    );
    assert!(err(package::shell(&shell_app(&t.join("d"), serde_json::json!([{"name": "split", "path": split}])), &t.join("Out4"), "15.0", &DEVICE)).contains("unsupported FlutterFramework reference"));
    // a podspec-only plugin goes to CocoaPods, its headers into the registrant's flags
    let pod = t.join("podsrc/pod_plug/ios");
    std::fs::create_dir_all(&pod).unwrap();
    std::fs::write(pod.join("pod_plug.podspec"), "").unwrap();
    let (line, pods) = package::shell(&shell_app(&t.join("e"), serde_json::json!([{"name": "pod_plug", "path": t.join("podsrc/pod_plug")}])), &t.join("Out5"), "15.0", &DEVICE).unwrap();
    assert!(line.ends_with("; CocoaPods plugins: pod_plug") && pods[0].dir == pod, "{line}");
    assert!(std::fs::read_to_string(t.join("Out5/Package.swift")).unwrap().contains(r#"cSettings: [.unsafeFlags(["-I", ""#));
    // a simulator build reads the pods' headers from its own products
    let sim = package::PodTarget { sdk: "iphonesimulator", configuration: "Debug" };
    package::shell(&shell_app(&t.join("f"), serde_json::json!([{"name": "pod_plug", "path": t.join("podsrc/pod_plug")}])), &t.join("Out6"), "15.0", &sim).unwrap();
    let m = std::fs::read_to_string(t.join("Out6/Package.swift")).unwrap();
    assert!(m.contains("Products/Debug-iphonesimulator/pod_plug") && !m.contains("Release-iphoneos"), "{m}");
    // Flutter 3.50 writes no .flutter-plugins-dependencies for an app without plugins: no plugins, not an error
    let bare = shell_app(&t.join("g"), serde_json::json!([]));
    std::fs::remove_file(bare.join(".flutter-plugins-dependencies")).unwrap();
    let (line, pods) = package::shell(&bare, &t.join("Out7"), "15.0", &DEVICE).unwrap();
    assert!(line.starts_with("shell package: 0 plugins") && pods.is_empty(), "{line}");
    std::fs::remove_dir_all(&t).ok();
}

#[test]
fn manifest_scrub() {
    let ok = |s: &str| package::scrub_manifest(s).unwrap();
    assert_eq!(ok("  dependencies: [.package(name: \"FlutterFramework\", path: \"../FlutterFramework\")],"), "  dependencies: [],");
    // (the fork's rule leaves the comma: the lookahead keeps the next delimiter)
    assert_eq!(ok("deps: [\"FlutterFramework\", \"Other\"]"), "deps: [, \"Other\"]");
    assert_eq!(ok("deps: [\"Other\", \"FlutterFramework\"]"), "deps: [\"Other\", ]");
    assert_eq!(ok("deps: [\n  \"FlutterFramework\",\n]"), "deps: [\n\n]");
    assert!(package::scrub_manifest(".product(name:\n  \"FlutterFramework\", package: \"FF\")").is_err());
}

// ------------------------------------------------------------------------------------------------- Mach-O builders

fn le(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn dylib(name: &str, cmd: u32) -> Vec<u8> {
    let mut path = format!("/System/Library/Frameworks/{name}.framework/{name}").into_bytes();
    path.push(0);
    let size = (24 + path.len() + 7) & !7;
    let mut c = le(&[cmd, size as u32, 24, 0, 0, 0]);
    c.extend(path);
    c.resize(size, 0);
    c
}

fn fixups_cmd(before: &[Vec<u8>], blob: &[u8]) -> Vec<u8> {
    le(&[0x8000_0034, 16, (32 + before.iter().map(Vec::len).sum::<usize>() + 16) as u32, blob.len() as u32])
}

/// A dyld_chained_fixups blob: header, empty starts, the imports (ordinal, weak, name offset, addend), names
fn blob(imports: &[(u64, u64, u64, i64)], format: u32, version: u32) -> Vec<u8> {
    let mut e = vec![];
    for &(ord, weak, name, add) in imports {
        match format {
            1 => e.extend((((name << 9) | (weak << 8) | ord) as u32).to_le_bytes()),
            2 => {
                e.extend((((name << 9) | (weak << 8) | ord) as u32).to_le_bytes());
                e.extend((add as i32).to_le_bytes());
            }
            _ => {
                e.extend(((name << 32) | (weak << 16) | ord).to_le_bytes());
                e.extend((add as u64).to_le_bytes());
            }
        }
    }
    let mut b = le(&[version, 28, 32, 32 + e.len() as u32, imports.len() as u32, format, 0, 0]);
    b.extend(e);
    b.extend(b"_$ss5NeverO7SwiftUI4ViewACWP\0_$s8symbol02D\0");
    b
}

fn exe(cmds: &[Vec<u8>]) -> Vec<u8> {
    let mut d = le(&[0xFEED_FACF, 0x0100_000C, 0, 2, cmds.len() as u32, cmds.iter().map(Vec::len).sum::<usize>() as u32, 0, 0]);
    cmds.iter().for_each(|c| d.extend(c));
    d
}

/// A thin executable linking LIBS, with a fixups blob of IMPORTS; where its imports table starts
fn with_fixups(libs: &[&str], imports: &[(u64, u64, u64, i64)], format: u32) -> (Vec<u8>, usize) {
    let cmds: Vec<Vec<u8>> = libs.iter().map(|l| dylib(l, 0xC)).collect();
    let b = blob(imports, format, 0);
    let mut all = cmds.clone();
    all.push(fixups_cmd(&cmds, &b));
    let mut d = exe(&all);
    let at = d.len() + 32;
    d.extend(b);
    (d, at)
}

fn fat(slices: &[Vec<u8>], cpu: u32) -> Vec<u8> {
    let mut d = [0xCAFE_BABEu32, slices.len() as u32].iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<_>>();
    let mut off = 8 + 20 * slices.len();
    for s in slices {
        d.extend([cpu, 0, off as u32, s.len() as u32, 12].iter().flat_map(|x| x.to_be_bytes()));
        off += s.len();
    }
    slices.iter().for_each(|s| d.extend(s));
    d
}

fn weak(data: &[u8], frameworks: &[&str], imports: &[&str]) -> (anyhow::Result<macho::Weakened>, Vec<u8>) {
    let t = tmp(&format!("weak{}", data.len()));
    let p = t.join("Runner");
    std::fs::write(&p, data).unwrap();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let r = macho::weaklink(&p, &s(frameworks), &s(imports));
    let after = std::fs::read(&p).unwrap();
    std::fs::remove_dir_all(&t).ok();
    (r, after)
}

fn set32(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn or64(d: &mut [u8], at: usize, bit: u64) {
    let v = u64::from_le_bytes(d[at..at + 8].try_into().unwrap()) | bit;
    d[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[test]
fn weaklink_loads_and_imports() {
    const WEAK: u32 = 0x8000_0018;
    // only the requested load command changes; a second run changes nothing
    let data = exe(&[dylib("SwiftUICore", 0xC), dylib("UIKit", 0xC)]);
    let (r, after) = weak(&data, &["SwiftUICore"], &[]);
    let mut want = data.clone();
    set32(&mut want, 32, WEAK);
    assert_eq!((after.clone(), r.unwrap().loads.len()), (want.clone(), 1));
    let (r, again) = weak(&after, &["SwiftUICore"], &[]);
    assert_eq!((again, r.unwrap()), (want, macho::Weakened::default()));
    // a strong import into the framework goes weak; UIKit's, an already weak one and a special ordinal stay
    let (data, at) = with_fixups(&["SwiftUICore", "UIKit"], &[(1, 0, 0, 0), (2, 0, 8, 0), (1, 1, 0, 0), (255, 0, 8, 0)], 1);
    let (r, after) = weak(&data, &["SwiftUICore"], &[]);
    let mut want = data.clone();
    set32(&mut want, 32, WEAK);
    set32(&mut want, at, 0x101);
    assert_eq!(after, want);
    assert_eq!(r.unwrap().imports["SwiftUICore"], 1);
    // --weak-imports alone: the load command stays strong
    let (data, at) = with_fixups(&["SwiftUI", "UIKit"], &[(1, 0, 0, 0)], 1);
    let (r, after) = weak(&data, &[], &["SwiftUI"]);
    let mut want = data.clone();
    set32(&mut want, at, 0x101);
    assert_eq!(after, want);
    let r = r.unwrap();
    assert!(r.loads.is_empty());
    assert_eq!(macho::weaklink_lines(Path::new("R"), &[], &["SwiftUI".into()], &r), ["weaklink: R: SwiftUI: 1 strong import -> weak"]);
    // each import format flips exactly its own weak bit (addends untouched)
    for (fmt, add) in [(1, 0), (2, -8), (3, 1i64 << 40)] {
        let (data, at) = with_fixups(&["SwiftUICore"], &[(1, 0, 0, add)], fmt);
        let mut want = data.clone();
        set32(&mut want, 32, WEAK);
        if fmt == 3 {
            or64(&mut want, at, 1 << 16);
        } else {
            set32(&mut want, at, 0x101);
        }
        assert_eq!(weak(&data, &["SwiftUICore"], &[]).1, want, "format {fmt}");
    }
    // format 2: bit 8 above an 8-bit ordinal, whatever the name offset
    let (data, at) = with_fixups(&["SwiftUICore", "UIKit"], &[(2, 0, 300, -8)], 2);
    let mut want = data.clone();
    want[at + 1] |= 1;
    assert_eq!(weak(&data, &[], &["UIKit"]).1, want);
    // special ordinals pass (0, and above 0xF0 / 0xFFF0)
    for (fmt, specials) in [(1, [0u64, 253, 254, 255]), (3, [0, 0xFFFD, 0xFFFE, 0xFFFF])] {
        let imports: Vec<_> = specials.iter().map(|&o| (o, 0, 0, 0)).collect();
        let (data, _) = with_fixups(&["SwiftUICore"], &imports, fmt);
        let (r, after) = weak(&data, &[], &["SwiftUICore"]);
        assert_eq!((after, r.unwrap()), (data, macho::Weakened::default()), "format {fmt}");
    }
    // ordinals 130 and 0xF0 are libraries (not the sign bit); 0xF1 is special
    let mut libs: Vec<String> = (0..239).map(|i| format!("L{i}")).collect();
    libs.push("SwiftUICore".into());
    let names: Vec<&str> = libs.iter().map(String::as_str).collect();
    let (data, at) = with_fixups(&names, &[(240, 0, 0, 0), (241, 0, 8, 0), (0, 0, 16, 0), (255, 0, 24, 0)], 1);
    let mut want = data.clone();
    want[at + 1] |= 1;
    assert_eq!(weak(&data, &[], &["SwiftUICore"]).1, want);
    let mut names: Vec<&str> = names[..129].to_vec();
    names.push("SwiftUICore");
    let (data, at) = with_fixups(&names, &[(130, 0, 0, 0)], 1);
    let mut want = data.clone();
    want[at + 1] |= 1;
    assert_eq!(weak(&data, &[], &["SwiftUICore"]).1, want);
    // in format 3 the ordinal is 16 bits: 0x8000 and 0xFFF0 are libraries, 0xFFF1 is special; 241 past the list fails
    for n in [0x8000usize, 0xFFF0] {
        let mut libs: Vec<String> = (0..n - 1).map(|i| format!("L{i}")).collect();
        libs.push("SwiftUICore".into());
        let names: Vec<&str> = libs.iter().map(String::as_str).collect();
        let (data, at) = with_fixups(&names, &[(n as u64, 0, 0, 0), (0xFFF1, 0, 8, 0)], 3);
        let mut want = data.clone();
        or64(&mut want, at, 1 << 16);
        assert_eq!(weak(&data, &[], &["SwiftUICore"]).1, want, "{n}");
    }
    let (data, _) = with_fixups(&["SwiftUICore", "UIKit"], &[(0xF1, 0, 0, 0)], 3);
    let (r, after) = weak(&data, &["SwiftUICore"], &[]);
    assert!(err(r).contains("dylib ordinal 241") && after == data);
    // every arm64 slice of a fat file
    let body = exe(&[dylib("SwiftUICore", 0xC)]);
    let data = fat(&vec![body.clone(); 9], 0x0100_000C);
    let (r, after) = weak(&data, &["SwiftUICore"], &[]);
    assert_eq!(r.unwrap().loads.len(), 9);
    assert!((0..9).all(|i| after[8 + 20 * 9 + i * body.len() + 32..][..4] == WEAK.to_le_bytes()));
}

#[test]
fn weaklink_refuses_what_it_cannot_check() {
    let refused = |data: Vec<u8>, msg: &str| {
        let (r, after) = weak(&data, &["SwiftUICore"], &[]);
        let e = err(r);
        assert!(e.contains(msg), "{e} / {msg}");
        assert_eq!(after, data, "a refused file must stay unchanged ({msg})");
    };
    let dyld_info = |bind: u32, lazy: u32| le(&[0x8000_0022, 48, 0, 0, 0, bind, 0, 0, 0, lazy, 0, 0]);
    refused(exe(&[dylib("SwiftUICore", 0xC), dyld_info(0, 16)]), "classic dyld bind opcodes");
    refused(exe(&[dylib("SwiftUICore", 0xC), dyld_info(16, 0)]), "classic dyld bind opcodes");
    // classic binds in a binary that loads no framework to weaken (a debug simulator Runner): nothing to check
    let plain = exe(&[dylib("Foundation", 0xC), dyld_info(16, 0)]);
    let (r, after) = weak(&plain, &["SwiftUICore"], &[]);
    assert!(r.unwrap().loads.is_empty() && after == plain);
    let first = dylib("SwiftUICore", 0xC);
    let mut trunc = le(&[0xFEED_FACF, 0x0100_000C, 0, 2, 2, first.len() as u32 + 8, 0, 0]);
    trunc.extend(&first);
    trunc.extend([0; 4]);
    refused(trunc, "truncated");
    let mut x86 = exe(&[dylib("SwiftUICore", 0xC)]);
    set32(&mut x86, 4, 0x0100_0007);
    refused(vec![0; 64], "no arm64 Mach-O slice found");
    refused(fat(&[x86], 0x0100_0007), "no arm64 Mach-O slice found");
    refused([0xCAFE_BABEu32, 0].iter().flat_map(|x| x.to_be_bytes()).collect(), "no arm64 Mach-O slice found");
    refused([0xCAFE_BABEu32, 3, 0x0100_000C, 0, 0, 0, 12].iter().flat_map(|x| x.to_be_bytes()).collect(), "too short for its arch table");
    // malformed fixups
    let b = blob(&[(1, 0, 0, 0)], 1, 0);
    let libs = vec![dylib("SwiftUICore", 0xC)];
    let build = |b: &[u8], size: Option<usize>| {
        let mut c = fixups_cmd(&libs, b);
        if let Some(s) = size {
            set32(&mut c, 12, s as u32);
        }
        let mut d = exe(&[libs[0].clone(), c]);
        d.extend(b);
        d
    };
    refused(build(&b, Some(b.len() + 64)), "outside the slice");
    let patch = |at: usize, v: u32| {
        let mut x = b.clone();
        set32(&mut x, at, v);
        x
    };
    refused(build(&patch(16, 1000), None), "outside the fixups blob");
    refused(build(&patch(20, 9), None), "imports format 9");
    refused(build(&patch(0, 7), None), "version 7");
    refused(build(&blob(&[(1, 0, 0, 0)], 1, 1), None), "fixups version 1");
    let mut short = build(&b, None);
    short.truncate(short.len() - 4);
    refused(short, "outside the slice");
    // LC_LAZY_LOAD_DYLIB holds no ordinal: refused (in any slice of a fat file too)
    let lazy = dylib("LegacyLib", 0x20);
    let bb = blob(&[(1, 0, 0, 0)], 1, 0);
    let mut d = exe(&[lazy.clone(), libs[0].clone(), fixups_cmd(&[lazy, libs[0].clone()], &bb)]);
    d.extend(&bb);
    refused(d.clone(), "LC_LAZY_LOAD_DYLIB present");
    refused(fat(&[with_fixups(&["SwiftUICore"], &[(1, 0, 0, 0)], 1).0, d], 0x0100_000C), "LC_LAZY_LOAD_DYLIB present");
}

/// A thin arm64 image with one dylib command per (cmd, install name)
fn thin(loads: &[(u32, &str)]) -> Vec<u8> {
    let mut cmds = vec![];
    for (cmd, name) in loads {
        let mut raw = name.as_bytes().to_vec();
        raw.push(0);
        let size = (24 + raw.len()).div_ceil(8) * 8;
        cmds.extend(le(&[*cmd, size as u32, 24, 2, 0x10000, 0x10000]));
        raw.resize(size - 24, 0);
        cmds.extend(raw);
    }
    let mut d = le(&[0xFEED_FACF, 0x0100_000C, 0, 6, loads.len() as u32, cmds.len() as u32, 0, 0]);
    d.extend(cmds);
    d
}

fn rp(n: &str) -> String {
    format!("@rpath/{n}.framework/{n}")
}

#[test]
fn strip_frameworks() {
    const LOAD: u32 = 0xC;
    let t = tmp("strip");
    let mk = |case: &str, runner: Vec<u8>, fws: &[(&str, Vec<u8>)]| {
        let app = t.join(case).join("Runner.app");
        std::fs::create_dir_all(app.join("Frameworks")).unwrap();
        std::fs::write(app.join("Info.plist"), "not a Mach-O").unwrap();
        std::fs::write(app.join("Runner"), runner).unwrap();
        for (n, img) in fws {
            let d = app.join(format!("Frameworks/{n}.framework"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(n), img).unwrap();
            std::fs::write(d.join("Info.plist"), [b'x'; 2048]).unwrap();
        }
        app
    };
    let strip = |app: &Path, names: &[&str]| macho::strip_frameworks(app, &names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
    let has = |app: &Path, n: &str| app.join(format!("Frameworks/{n}.framework")).exists();
    let app = mk("unused", thin(&[(LOAD, &rp("Flutter"))]), &[("Flutter", thin(&[])), ("Unused", thin(&[]))]);
    assert_eq!(strip(&app, &["Unused"]).unwrap(), ["removed Unused.framework (2 KiB)"]);
    assert!(!has(&app, "Unused") && has(&app, "Flutter"));
    for (case, runner, fws, name, user) in [
        ("hard", thin(&[(LOAD, &rp("Agora"))]), vec![("Agora", thin(&[]))], "Agora", "Runner"),
        ("exe", thin(&[(LOAD, "@executable_path/Frameworks/Required.framework/Required")]), vec![("Required", thin(&[]))], "Required", "Runner"),
        ("loader", thin(&[]), vec![("Required", thin(&[])), ("Plugin", thin(&[(LOAD, "@loader_path/../Required.framework/Required")]))], "Required", "Frameworks/Plugin.framework/Plugin"),
        ("reexport", thin(&[]), vec![("Base", thin(&[])), ("Plugin", thin(&[(0x8000_001F, &rp("Base"))]))], "Base", "Frameworks/Plugin.framework/Plugin"),
        ("fat", fat(&[thin(&[]), thin(&[(LOAD, &rp("Agora"))])], 0x0100_000C), vec![("Agora", thin(&[]))], "Agora", "Runner"),
    ] {
        let app = mk(case, runner, &fws);
        let e = err(strip(&app, &[name]));
        assert!(e.contains(&format!("loaded by {user}")), "{case}: {e}");
        assert!(has(&app, name), "{case}");
    }
    // an extension's @executable_path is its own bundle; an app framework's is every bundle
    let app = mk("ext-own", thin(&[]), &[("Required", thin(&[]))]);
    let ext = app.join("PlugIns/Share.appex");
    std::fs::create_dir_all(ext.join("Frameworks/Required.framework")).unwrap();
    std::fs::write(ext.join("Frameworks/Required.framework/Required"), thin(&[])).unwrap();
    std::fs::write(ext.join("Share"), thin(&[(LOAD, "@executable_path/Frameworks/Required.framework/Required")])).unwrap();
    assert!(strip(&app, &["Required"]).is_ok() && ext.join("Frameworks/Required.framework").exists());
    let app = mk("ext-app", thin(&[]), &[("Required", thin(&[]))]);
    std::fs::create_dir_all(app.join("PlugIns/Share.appex")).unwrap();
    std::fs::write(app.join("PlugIns/Share.appex/Share"), thin(&[(LOAD, "@executable_path/../../Frameworks/Required.framework/Required")])).unwrap();
    assert!(err(strip(&app, &["Required"])).contains("PlugIns/Share.appex/Share"));
    let app = mk("shared", thin(&[]), &[("Required", thin(&[])), ("Plugin", thin(&[(LOAD, "@executable_path/../../Frameworks/Required.framework/Required")]))]);
    std::fs::create_dir_all(app.join("PlugIns/Share.appex")).unwrap();
    std::fs::write(app.join("PlugIns/Share.appex/Share"), thin(&[(LOAD, "@executable_path/../../Frameworks/Plugin.framework/Plugin")])).unwrap();
    assert!(err(strip(&app, &["Required"])).contains("Frameworks/Plugin.framework/Plugin"));
    // a weak load, loads among the removed ones, an absent name, a read-only framework
    let app = mk("weak", thin(&[(0x8000_0018, &rp("Optional"))]), &[("Optional", thin(&[]))]);
    assert!(strip(&app, &["Optional"]).is_ok() && !has(&app, "Optional"));
    let app = mk("among", thin(&[]), &[("Base", thin(&[])), ("Ext", thin(&[(LOAD, &rp("Base"))]))]);
    assert_eq!(strip(&app, &["Base", "Ext"]).unwrap(), ["removed Base.framework, Ext.framework (4 KiB)"]);
    let app = mk("absent", thin(&[]), &[]);
    assert_eq!(strip(&app, &["Missing"]).unwrap(), ["Missing.framework is not in the app; skipped"]);
    let app = mk("bad", thin(&[]), &[("Keep", thin(&[]))]);
    for bad in ["", "../x", ".hidden", "A/B"] {
        assert!(strip(&app, &["Keep", bad]).is_err() && has(&app, "Keep"), "{bad:?}");
    }
    let app = mk("ro", thin(&[]), &[("ReadOnly", thin(&[]))]);
    let d = app.join("Frameworks/ReadOnly.framework");
    assert!(std::process::Command::new("chmod").args(["-R", "a-w"]).arg(&d).status().unwrap().success());
    assert!(strip(&app, &["ReadOnly"]).is_ok() && !d.exists());
    std::fs::remove_dir_all(&t).ok();
}

#[test]
fn rpath_names_and_lists() {
    let t = tmp("rpath");
    let p = t.join("Runner");
    std::fs::write(&p, thin(&[(0xC, &rp("A")), (0xD, "@rpath/libme.dylib"), (0x20, "@rpath/libz.dylib"), (0xC, "/usr/lib/libSystem.B.dylib")])).unwrap();
    assert_eq!(macho::rpath_names(&p), ["A.framework/A", "libme.dylib", "libz.dylib"]);
    std::fs::remove_dir_all(&t).ok();
    let split = crate::dev::build::flutter::split_list;
    for (v, want) in [("A B", vec!["A", "B"]), ("A,B", vec!["A", "B"]), ("A,,B", vec!["A", "B"]), ("A B,", vec!["A", "B"]), (",A", vec!["A"]), (" ", vec![]), ("", vec![])] {
        assert_eq!(split(v), want, "{v:?}");
    }
    assert_eq!(crate::dev::setup::flutter::dart_revision("vars = {\n  'dart_revision': 'abc123',\n}").as_deref(), Some("abc123"));
}
