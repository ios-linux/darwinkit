//! The Runner and its plugins as one SwiftPM package (from .flutter-plugins-dependencies and each plugin's own
//! Package.swift; the app's Swift sources and plugin registrant copied in, the bridging header become an `import
//! PluginRegistrant`), and the plugins with only a podspec built with CocoaPods and `x86sim tool xcbuild`, linked into
//! the same Runner.
use crate::dev::project::entries;
use crate::dev::ship::glob_dir;
use crate::exit::Exit;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(serde::Deserialize)]
struct Deps {
    plugins: Platforms,
}

#[derive(serde::Deserialize)]
struct Platforms {
    #[serde(default)]
    ios: Vec<Plugin>,
}

#[derive(serde::Deserialize)]
struct Plugin {
    name: String,
    path: String,
    #[serde(default = "yes")]
    native_build: bool,
    #[serde(default)]
    dev_dependency: bool,
}

fn yes() -> bool {
    true
}

/// A CocoaPods-only plugin: its name and the directory holding its podspec
pub struct PodPlugin {
    pub name: String,
    pub dir: PathBuf,
}

fn re(p: &str) -> regex_lite::Regex {
    regex_lite::Regex::new(p).unwrap()
}

fn fail(msg: String) -> anyhow::Error {
    Exit(1, msg).into()
}

/// `cp -RL` without .build / .swiftpm at any level (a package may link its sources from the plugin's parent directory:
/// a relative link would point nowhere once the package has moved)
fn copy_followed(from: &Path, to: &Path) -> Result<()> {
    if from.metadata()?.is_dir() {
        std::fs::create_dir_all(to)?;
        for e in entries(from) {
            let n = e.file_name().unwrap();
            if n != ".build" && n != ".swiftpm" {
                copy_followed(&e, &to.join(n))?;
            }
        }
    } else {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

/// `([\[,]\s*)"FlutterFramework"\s*,?(?=\s*[\],])` -> `$1`: an array element removed, its delimiter kept
fn drop_elements(line: &str) -> String {
    let r = re(r#"([\[,]\s*)"FlutterFramework"\s*,?(\s*[\],])"#);
    let mut s = line.to_string();
    let mut at = 0;
    while let Some(c) = r.captures_at(&s, at) {
        let (start, keep) = (c.get(0).unwrap().start(), c.get(1).unwrap().len());
        s.replace_range(start + keep..c.get(2).unwrap().start(), "");
        at = start + keep;
    }
    s
}

/// A plugin's Package.swift without its FlutterFramework dependency (on a Mac that product vends Flutter.xcframework;
/// here Flutter comes from the framework search path, and the placeholder in the graph makes Swift Build abort
/// "linked as a static library by ... and ..."). Only the dependency goes: a whole single-line .package / .product
/// call, an inline array element, or an element on its own line after array context; anything else fails closed.
pub fn scrub_manifest(text: &str) -> std::result::Result<String, String> {
    let call = re(r#"\.(package|product)\([^()]*"FlutterFramework"[^()]*\)\s*,?\s*"#);
    let alone = re(r#"^\s*"FlutterFramework"\s*,?\s*$"#);
    let mut kept: Vec<String> = vec![];
    for line in text.split('\n') {
        if !line.contains("FlutterFramework") {
            kept.push(line.into());
            continue;
        }
        let prev = kept.iter().rev().map(|k| k.trim()).find(|k| !k.is_empty()).unwrap_or("").to_string();
        let mut l = drop_elements(&call.replace_all(line, ""));
        let standalone = alone.is_match(&l);
        if standalone && (prev.ends_with('[') || prev.ends_with(',')) {
            l.clear();
        }
        if l.contains("FlutterFramework") {
            return Err(l.trim().to_string());
        }
        if !l.trim().is_empty() || standalone {
            kept.push(l);
        }
    }
    Ok(kept.join("\n"))
}

/// Writes the RunnerShell package into OUT; the CocoaPods-only plugins (for [`pods`], built for T)
pub fn shell(app: &Path, out: &Path, min_ios: &str, t: &PodTarget) -> Result<(String, Vec<PodPlugin>)> {
    let runner = app.join("ios/Runner");
    // Flutter (3.50 and later) writes no .flutter-plugins-dependencies for an app without plugins
    let deps_file = app.join(".flutter-plugins-dependencies");
    let deps: Deps = match std::fs::read(&deps_file) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| deps_file.display().to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Deps { plugins: Platforms { ios: vec![] } },
        Err(e) => return Err(anyhow::Error::new(e).context(deps_file.display().to_string())),
    };
    let (mut plugins, mut pods) = (vec![], vec![]);
    for p in deps.plugins.ios.into_iter().filter(|p| p.native_build && !p.dev_dependency) {
        let root = Path::new(&p.path);
        let in_platform = |file: &str| ["ios", "darwin"].iter().map(|d| root.join(d)).find(|d| d.join(file).is_file());
        let Some(pkg) = in_platform(&format!("{}/Package.swift", p.name)).map(|d| d.join(&p.name)) else {
            let dir = in_platform(&format!("{}.podspec", p.name)).ok_or_else(|| fail(format!("{}: no ios/ or darwin/ Package.swift or {}.podspec", p.name, p.name)))?;
            pods.push(PodPlugin { name: p.name, dir });
            continue;
        };
        let manifest = std::fs::read_to_string(pkg.join("Package.swift"))?;
        let product = re(r#"\.library\(\s*name:\s*"([^"]+)""#).captures(&manifest).map(|c| c[1].to_string());
        let product = product.ok_or_else(|| fail(format!("{}: {}/Package.swift declares no .library product to link", p.name, pkg.display())))?;
        plugins.push((p.name, pkg, product));
    }
    let (src_runner, src_reg) = (out.join("Sources/Runner"), out.join("Sources/PluginRegistrant"));
    std::fs::create_dir_all(&src_runner)?;
    std::fs::create_dir_all(src_reg.join("include"))?;
    for f in glob_dir(&runner, "", ".swift") {
        let body = std::fs::read_to_string(&f)?;
        let body = if body.contains("GeneratedPluginRegistrant") { format!("import PluginRegistrant\n{body}") } else { body };
        std::fs::write(src_runner.join(f.file_name().unwrap()), body)?;
    }
    std::fs::copy(runner.join("GeneratedPluginRegistrant.h"), src_reg.join("include/GeneratedPluginRegistrant.h"))?;

    // only the plugins this build links: dev dependencies are registered in the generated file but are not part of a
    // release app
    let kept: Vec<&str> = plugins.iter().map(|(n, _, _)| n.as_str()).chain(pods.iter().map(|p| p.name.as_str())).collect();
    let registrant = std::fs::read_to_string(runner.join("GeneratedPluginRegistrant.m"))?;
    let registrant =
        re(r"(?s)#if __has_include\(<([^/]+)/[^>]+>\)\n.*?#endif\n").replace_all(&registrant, |c: &regex_lite::Captures| if kept.contains(&&c[1]) { c[0].to_string() } else { String::new() });
    let imported: Vec<String> = re(r"#import <[^/]+/([A-Za-z0-9_]+)\.h>").captures_iter(&registrant).map(|c| c[1].to_string()).collect();
    let call = re(r"^\s*\[([A-Za-z0-9_]+) registerWithRegistrar");
    let registrant: Vec<&str> = registrant.split('\n').filter(|l| call.captures(l).is_none_or(|c| imported.iter().any(|i| *i == c[1]))).collect();
    std::fs::write(src_reg.join("GeneratedPluginRegistrant.m"), registrant.join("\n"))?;

    // plugins under Packages/ beside a FlutterFramework package, the layout Flutter generates on a Mac: a newer plugin
    // manifest depends on `.package(name: "FlutterFramework", path: "../FlutterFramework")`, which only resolves from
    // there (a placeholder: the Flutter module comes from the framework search path)
    let packages = out.join("Packages");
    if packages.is_dir() {
        crate::dev::ship::remove_tree(&packages)?;
    }
    let fw = packages.join("FlutterFramework");
    std::fs::create_dir_all(fw.join("Sources/FlutterFramework"))?;
    std::fs::write(
        fw.join("Package.swift"),
        "// swift-tools-version: 5.9\n// Generated by x86sim dev flutter. Do not edit.\nimport PackageDescription\n\nlet package = Package(\n  name: \"FlutterFramework\",\n  products: [.library(name: \"FlutterFramework\", targets: [\"FlutterFramework\"])],\n  targets: [.target(name: \"FlutterFramework\")]\n)\n",
    )?;
    std::fs::write(fw.join("Sources/FlutterFramework/FlutterFramework.swift"), "// Placeholder: plugins that declare a FlutterFramework dependency link this.\n")?;
    let base = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
    for (name, pkg, _) in &plugins {
        let dest = packages.join(base(pkg));
        copy_followed(pkg, &dest).map_err(|e| fail(format!("{name}: cannot copy {} into the shell package: {e}", pkg.display())))?;
        let m = dest.join("Package.swift");
        let text = scrub_manifest(&std::fs::read_to_string(&m)?).map_err(|l| fail(format!("{name}: unsupported FlutterFramework reference in {}: {l}", m.display())))?;
        std::fs::write(&m, text)?;
    }

    // the registrant reads the CocoaPods plugins' headers from the pods build (pods())
    let mut reg_flags: Vec<String> = vec![];
    if !pods.is_empty() {
        let (pods_dir, products) = (out.join("pods"), out.join(format!("pods/build/xcbuild/Build/Products/{}-{}", t.configuration, t.sdk)));
        let public = pods_dir.join("Pods/Headers/Public");
        reg_flags.extend(["-I".into(), public.display().to_string(), "-fmodules".into()]);
        for p in &pods {
            let prod = products.join(&p.name);
            reg_flags.extend(["-I".into(), public.join(&p.name).display().to_string(), "-I".into(), prod.join("Swift Compatibility Header").display().to_string()]);
            reg_flags.push(format!("-fmodule-map-file={}", prod.join(format!("{}.modulemap", p.name)).display()));
        }
    }
    let reg_settings = if reg_flags.is_empty() {
        String::new()
    } else {
        let flags: Vec<String> = reg_flags.iter().map(|f| serde_json::to_string(f).unwrap()).collect();
        format!("\n      cSettings: [.unsafeFlags([{}])],", flags.join(", "))
    };
    let deps: String = plugins.iter().map(|(_, pkg, _)| format!("    .package(path: \"Packages/{}\"),\n", base(pkg))).collect();
    let prods: String = plugins.iter().map(|(_, pkg, product)| format!("        .product(name: \"{product}\", package: \"{}\"),\n", base(pkg))).collect();
    std::fs::write(
        out.join("Package.swift"),
        format!(
            "// swift-tools-version: 5.9\n// Generated by x86sim dev flutter. Do not edit.\nimport PackageDescription\n\nlet package = Package(\n  name: \"RunnerShell\",\n  platforms: [.iOS(\"{min_ios}\")],\n  dependencies: [\n{deps}  ],\n  targets: [\n    .target(\n      name: \"PluginRegistrant\",\n      dependencies: [\n{prods}      ],{reg_settings}\n    ),\n    .executableTarget(\n      name: \"Runner\",\n      dependencies: [\"PluginRegistrant\"],\n      swiftSettings: [.unsafeFlags([\"-parse-as-library\"])]\n    ),\n  ]\n)\n"
        ),
    )?;
    let mut line = format!("shell package: {} plugins: {}", plugins.len(), plugins.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>().join(", "));
    if !pods.is_empty() {
        line += &format!("; CocoaPods plugins: {}", pods.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", "));
    }
    Ok((line, pods))
}

/// What the CocoaPods plugins bring to the app
#[derive(Default, Debug)]
pub struct Pods {
    /// `swift build` arguments that link them into Runner
    pub swift_args: Vec<String>,
    /// dynamic frameworks for Frameworks/ (vendored by a pod; Flutter's excluded)
    pub embed: Vec<PathBuf>,
    /// resource bundles for the app's root
    pub bundles: Vec<PathBuf>,
}

fn split(v: &str) -> Vec<String> {
    crate::dev::xcbuild::path::split(v).unwrap_or_else(|| v.split_whitespace().map(String::from).collect())
}

/// Where and how the CocoaPods plugins are built: the SDK (iphoneos, iphonesimulator) and configuration (Release, Debug)
pub struct PodTarget<'a> {
    pub sdk: &'a str,
    pub configuration: &'a str,
}

/// Builds the CocoaPods-only plugins in SHELL/pods: a Podfile with them and a local Flutter pod vendoring ASM's engine
/// framework, `pod install` (without integrating into the app's project), Pods-Runner built for T's SDK in T's
/// configuration by xcbuild. Output of pod and xcbuild goes to LOG.
pub fn pods(app: &Path, shell: &Path, asm: &Path, plugins: &[PodPlugin], min_ios: &str, t: &PodTarget, log: &Path) -> Result<Pods> {
    if plugins.is_empty() {
        return Ok(Pods::default());
    }
    std::fs::write(log, "")?;
    let logf = || -> Result<Stdio> { Ok(std::fs::OpenOptions::new().append(true).open(log)?.into()) };
    let say = |l: &str| -> Result<()> { Ok(std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(log)?, format!("{l}\n").as_bytes())?) };
    let pods = shell.join("pods");
    std::fs::create_dir_all(pods.join("Flutter"))?;
    let fw = pods.join("Flutter/Flutter.framework");
    if fw.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        std::fs::remove_dir_all(&fw)?;
    } else {
        let _ = std::fs::remove_file(&fw);
    }
    std::os::unix::fs::symlink(asm.join("Flutter.framework"), &fw)?;
    std::fs::write(
        pods.join("Flutter/Flutter.podspec"),
        "# Generated by x86sim dev flutter: the engine framework the build links, for the plugins' `dependency 'Flutter'`
Pod::Spec.new do |s|
  s.name = 'Flutter'
  s.version = '1.0.0'
  s.summary = 'Flutter engine'
  s.homepage = 'https://flutter.dev'
  s.license = { :type => 'BSD' }
  s.author = { 'Flutter Dev Team' => 'flutter-dev@googlegroups.com' }
  s.source = { :git => 'https://github.com/flutter/engine.git' }
  s.ios.deployment_target = '13.0'
  s.vendored_frameworks = 'Flutter.framework'
end
",
    )?;
    let mut podfile = format!(
        "platform :ios, '{min_ios}'\ninstall! 'cocoapods', :integrate_targets => false, :warn_for_unused_master_specs_repo => false\nproject '{}'\ntarget 'Runner' do\n  pod 'Flutter', :path => 'Flutter'\n",
        app.join("ios/Runner.xcodeproj").display()
    );
    for p in plugins {
        podfile += &format!("  pod '{}', :path => '{}'\n", p.name, p.dir.display());
    }
    podfile += &format!("end\npost_install do |installer|\n  installer.pods_project.targets.each do |t|\n    t.build_configurations.each {{ |c| c.build_settings['IPHONEOS_DEPLOYMENT_TARGET'] = '{min_ios}' }}\n  end\nend\n");
    let pf = pods.join("Podfile");
    if std::fs::read_to_string(&pf).ok().as_deref() != Some(&podfile) {
        std::fs::write(&pf, &podfile)?;
    }
    let pod = crate::dev::which("pod").or_else(crate::dev::setup::pods::pod).ok_or_else(|| fail("CocoaPods-only plugins need CocoaPods: x86sim dev setup cocoapods".into()))?;
    let (lock, manifest) = (std::fs::read(pods.join("Podfile.lock")).ok(), std::fs::read(pods.join("Pods/Manifest.lock")).ok());
    let mtime = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
    if lock.is_none() || lock != manifest || mtime(&pf) > mtime(&pods.join("Pods/Manifest.lock")) {
        let names: Vec<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
        say(&format!("== pod install ({})", names.join(", ")))?;
        if !Command::new(&pod).arg("install").current_dir(&pods).stdout(logf()?).stderr(logf()?).status()?.success() {
            bail!("pod install failed (log: {})", log.display());
        }
    }
    let xcbuild = |extra: &[&str]| {
        let mut c = Command::new(crate::dev::tools::exe());
        c.args(["tool", "xcbuild", "-project"]).arg(pods.join("Pods/Pods.xcodeproj"));
        c.args(["-target", "Pods-Runner", "-sdk", t.sdk, "-configuration", t.configuration, "-derivedDataPath"]).arg(pods.join("build/xcbuild")).args(extra).current_dir(&pods);
        c
    };
    say("== xcbuild Pods-Runner")?;
    if !xcbuild(&[]).stdout(logf()?).stderr(logf()?).status()?.success() {
        bail!("building the CocoaPods plugins failed (log: {})", log.display());
    }
    let show = String::from_utf8_lossy(&xcbuild(&["-showBuildSettings"]).stderr(Stdio::null()).output()?.stdout).into_owned();
    let st: std::collections::HashMap<&str, &str> = show.lines().filter_map(|l| l.trim().split_once(" = ")).collect();
    let products =
        st.get("PODS_CONFIGURATION_BUILD_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| pods.join(format!("build/xcbuild/Build/Products/{}-{}", t.configuration, t.sdk)));
    let xci = products.join("XCFrameworkIntermediates");
    let mut r = Pods::default();
    let mut add = |a: &[&str]| r.swift_args.extend(a.iter().map(|s| s.to_string()));
    for d in split(st.get("LIBRARY_SEARCH_PATHS").unwrap_or(&"")) {
        if d.starts_with('/') && Path::new(&d).is_dir() {
            add(&["-Xlinker", "-L", "-Xlinker", &d]);
        }
    }
    for d in split(st.get("FRAMEWORK_SEARCH_PATHS").unwrap_or(&"")).into_iter().chain([xci.display().to_string()]) {
        if d.starts_with('/') && Path::new(&d).is_dir() {
            add(&["-Xlinker", "-F", "-Xlinker", &d]);
        }
    }
    // the aggregate target clears OTHER_LDFLAGS for itself; the app's flags are in its xcconfig
    let xcc = std::fs::read_to_string(pods.join(format!("Pods/Target Support Files/Pods-Runner/Pods-Runner.{}.xcconfig", t.configuration.to_lowercase()))).unwrap_or_default();
    let ld = xcc.lines().rev().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == "OTHER_LDFLAGS").map(|(_, v)| split(&v.replace("$(inherited)", ""))).unwrap_or_default();
    let mut i = 0;
    while i < ld.len() {
        let (x, next) = (ld[i].as_str(), ld.get(i + 1).map(String::as_str));
        match (x, next) {
            ("-framework", Some(n)) => {
                if n != "Flutter" {
                    add(&["-Xlinker", "-framework", "-Xlinker", n]); // the build links Flutter itself
                }
                i += 1;
            }
            ("-weak_framework", Some(n)) => {
                add(&["-Xlinker", x, "-Xlinker", n]);
                i += 1;
            }
            _ if x.starts_with("-l") || x == "-ObjC" => add(&["-Xlinker", x]),
            _ => {}
        }
        i += 1;
    }
    // vendored dynamic frameworks: a Mach-O image, not an ar archive
    let mut stack = vec![xci];
    while let Some(d) = stack.pop() {
        for e in entries(&d).into_iter().filter(|e| e.is_dir()) {
            let n = e.file_name().unwrap().to_string_lossy().into_owned();
            match n.strip_suffix(".framework") {
                Some(stem) if n != "Flutter.framework" => {
                    let mut magic = [0u8; 4];
                    if std::fs::File::open(e.join(stem)).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic)).is_ok() && magic == *b"\xcf\xfa\xed\xfe" {
                        r.embed.push(e);
                    }
                }
                Some(_) => {}
                None => stack.push(e),
            }
        }
    }
    r.embed.sort();
    for d in entries(&products) {
        r.bundles.extend(glob_dir(&d, "", ".bundle"));
    }
    Ok(r)
}
