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
/// a relative link would point nowhere once the package has moved), with a canonical-dir cycle guard.
fn copy_followed(from: &Path, to: &Path) -> Result<()> {
    fn go(from: &Path, to: &Path, active: &mut std::collections::HashSet<PathBuf>) -> Result<()> {
        if from.metadata()?.is_dir() {
            let canon = std::fs::canonicalize(from).unwrap_or_else(|_| from.to_path_buf());
            if !active.insert(canon.clone()) {
                return Ok(());
            }
            std::fs::create_dir_all(to)?;
            for e in entries(from) {
                let n = e.file_name().unwrap();
                if n != ".build" && n != ".swiftpm" {
                    go(&e, &to.join(n), active)?;
                }
            }
            active.remove(&canon);
        } else {
            std::fs::copy(from, to)?;
        }
        Ok(())
    }
    go(from, to, &mut std::collections::HashSet::new())
}

/// Extracts the iOS/Darwin `pluginClass` from a Flutter plugin's `pubspec.yaml`, if present.
fn pubspec_ios_plugin_class(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("pubspec.yaml")).ok()?;
    let (mut in_platforms, mut plat_indent, mut cur_plat, mut cur_indent) = (false, 0usize, String::new(), 0usize);
    let (mut ios_cls, mut darwin_cls, mut fallback_cls) = (None, None, None);
    for raw in text.lines() {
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

/// Filters `GeneratedPluginRegistrant.m` to only the plugins in `kept`, preserving Swift Flutter plugins
/// (which use `#import <pkg/pkg-Swift.h>` or `@import pkg;`) and normalizing CRLF line endings.
fn filter_registrant(registrant: &str, kept: &[&str], dropped_plugin_classes: &[String]) -> String {
    let normalized = registrant.replace("\r\n", "\n");
    let mut dropped_classes: std::collections::HashSet<String> = dropped_plugin_classes.iter().cloned().collect();
    let mut dropped_any_block = false;
    let objc_hdr = re(r"#import\s+<[^/]+/([A-Za-z0-9_]+)\.h>");
    let swift_hdr = re(r"#import\s+<[^/]+/[A-Za-z0-9_]+-Swift\.h>|@import\s+[A-Za-z0-9_]+\s*;");

    let filtered = re(r"(?s)#if __has_include\(<([^/]+)/[^>]+>\)\n.*?#endif\n?").replace_all(&normalized, |c: &regex_lite::Captures| {
        if kept.contains(&&c[1]) {
            c[0].to_string()
        } else {
            dropped_any_block = true;
            for h in objc_hdr.captures_iter(&c[0]) {
                dropped_classes.insert(h[1].to_string());
            }
            String::new()
        }
    });

    // Also drop any standalone `#import <pkg/...>` or `@import pkg;` for excluded plugins.
    let standalone_import = re(r"^\s*(?:#import\s+<([^/]+)/([^>]+)>|@import\s+([A-Za-z0-9_]+)\s*;)");
    let mut kept_lines: Vec<&str> = Vec::new();
    for line in filtered.split('\n') {
        if let Some(c) = standalone_import.captures(line) {
            let pkg = c.get(1).or_else(|| c.get(3)).map(|m| m.as_str()).unwrap_or("");
            if !pkg.is_empty() && pkg != "Flutter" && !kept.contains(&pkg) {
                dropped_any_block = true;
                if let Some(hdr) = c.get(2).and_then(|m| m.as_str().strip_suffix(".h")) {
                    if !hdr.ends_with("-Swift") && hdr.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                        dropped_classes.insert(hdr.to_string());
                    }
                }
                continue;
            }
        }
        kept_lines.push(line);
    }
    let after_imports = kept_lines.join("\n");

    let kept_objc_headers: std::collections::HashSet<String> = objc_hdr.captures_iter(&after_imports).map(|c| c[1].to_string()).collect();
    let has_swift_imports = swift_hdr.is_match(&after_imports);
    let call = re(r"^\s*\[([A-Za-z0-9_]+)\s+registerWithRegistrar");
    let out: Vec<&str> = after_imports
        .split('\n')
        .filter(|l| {
            let Some(c) = call.captures(l) else { return true };
            let cls = &c[1];
            if dropped_classes.contains(cls) {
                return false;
            }
            if !dropped_any_block && dropped_classes.is_empty() {
                return true;
            }
            if has_swift_imports {
                true
            } else {
                kept_objc_headers.contains(cls)
            }
        })
        .collect();
    out.join("\n")
}

/// Returns true when `bin` is a dynamic Mach-O framework binary (thin MH_MAGIC/MH_MAGIC_64 or universal/fat
/// FAT_MAGIC/FAT_MAGIC_64 containing at least one `MH_DYLIB` slice), and false for static archives (`!<arch>\n`).
fn is_dynamic_macho_framework(bin: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const MH_DYLIB: u32 = 6;
    const MH_MAGIC: u32 = 0xFEED_FACE;
    const MH_MAGIC_64: u32 = 0xFEED_FACF;
    const FAT_MAGIC: u32 = 0xCAFE_BABE;
    const FAT_MAGIC_64: u32 = 0xCAFE_BABF;
    const FAT_CIGAM: u32 = 0xBEBA_FECA;
    const FAT_CIGAM_64: u32 = 0xBFBA_FECA;

    let check_macho_hdr = |hdr: &[u8; 16]| -> bool {
        let le_magic = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        if le_magic == MH_MAGIC_64 || le_magic == MH_MAGIC {
            let filetype = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
            return filetype == MH_DYLIB;
        }
        false
    };

    let Ok(mut f) = std::fs::File::open(bin) else { return false };
    let mut head = [0u8; 16];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    if check_macho_hdr(&head) {
        return true;
    }
    let be_magic = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let is_fat32 = be_magic == FAT_MAGIC || be_magic == FAT_CIGAM;
    let is_fat64 = be_magic == FAT_MAGIC_64 || be_magic == FAT_CIGAM_64;
    if !is_fat32 && !is_fat64 {
        return false;
    }
    let nfat = if be_magic == FAT_MAGIC || be_magic == FAT_MAGIC_64 {
        u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize
    } else {
        u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize
    };
    if nfat == 0 || nfat > 32 {
        return false;
    }
    let entry_sz = if is_fat64 { 32usize } else { 20usize };
    let mut table = vec![0u8; nfat * entry_sz];
    if f.seek(SeekFrom::Start(8)).is_err() || f.read_exact(&mut table).is_err() {
        return false;
    }
    let big = be_magic == FAT_MAGIC || be_magic == FAT_MAGIC_64;
    for i in 0..nfat {
        let e = &table[i * entry_sz..(i + 1) * entry_sz];
        let off: u64 = if is_fat64 {
            let b: [u8; 8] = e[8..16].try_into().unwrap();
            if big { u64::from_be_bytes(b) } else { u64::from_le_bytes(b) }
        } else {
            let b: [u8; 4] = e[8..12].try_into().unwrap();
            (if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }) as u64
        };
        let mut shdr = [0u8; 16];
        if f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(&mut shdr).is_ok() && check_macho_hdr(&shdr) {
            return true;
        }
    }
    false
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
    let (mut plugins, mut pods, mut dropped_classes) = (vec![], vec![], vec![]);
    for p in deps.plugins.ios {
        if !p.native_build || p.dev_dependency {
            if let Some(cls) = pubspec_ios_plugin_class(Path::new(&p.path)) {
                dropped_classes.push(cls);
            }
            continue;
        }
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
    let registrant = filter_registrant(&registrant, &kept, &dropped_classes);
    std::fs::write(src_reg.join("GeneratedPluginRegistrant.m"), registrant)?;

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
                    if is_dynamic_macho_framework(&e.join(stem)) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_registrant_preserves_swift_plugins_and_drops_dev_deps_with_crlf() {
        let src = concat!(
            "#import \"GeneratedPluginRegistrant.h\"\r\n",
            "#if __has_include(<shared_preferences_foundation/shared_preferences_foundation-Swift.h>)\r\n",
            "#import <shared_preferences_foundation/shared_preferences_foundation-Swift.h>\r\n",
            "#else\r\n",
            "@import shared_preferences_foundation;\r\n",
            "#endif\r\n",
            "#if __has_include(<url_launcher_ios/URLLauncherPlugin.h>)\r\n",
            "#import <url_launcher_ios/URLLauncherPlugin.h>\r\n",
            "#else\r\n",
            "@import url_launcher_ios;\r\n",
            "#endif\r\n",
            "#if __has_include(<integration_test/IntegrationTestPlugin.h>)\r\n",
            "#import <integration_test/IntegrationTestPlugin.h>\r\n",
            "#else\r\n",
            "@import integration_test;\r\n",
            "#endif\r\n",
            "@implementation GeneratedPluginRegistrant\r\n",
            "+ (void)registerWithRegistry:(NSObject<FlutterPluginRegistry>*)registry {\r\n",
            "  [SharedPreferencesPlugin registerWithRegistrar:[registry registrarForPlugin:@\"SharedPreferencesPlugin\"]];\r\n",
            "  [URLLauncherPlugin registerWithRegistrar:[registry registrarForPlugin:@\"URLLauncherPlugin\"]];\r\n",
            "  [IntegrationTestPlugin registerWithRegistrar:[registry registrarForPlugin:@\"IntegrationTestPlugin\"]];\r\n",
            "}\r\n",
            "@end\r\n"
        );
        let out = filter_registrant(src, &["shared_preferences_foundation", "url_launcher_ios"], &[]);
        assert!(out.contains("shared_preferences_foundation-Swift.h"));
        assert!(out.contains("[SharedPreferencesPlugin registerWithRegistrar:"));
        assert!(out.contains("[URLLauncherPlugin registerWithRegistrar:"));
        assert!(!out.contains("integration_test"));
        assert!(!out.contains("IntegrationTestPlugin"));
    }

    #[test]
    fn dynamic_macho_framework_accepts_fat_dylib_and_rejects_static_archive() {
        let dir = std::env::temp_dir().join(format!("x86sim-flutter-fw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let make_dylib = || {
            let mut m = vec![0u8; 32];
            m[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
            m[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
            m
        };
        let thin_path = dir.join("Thin");
        std::fs::write(&thin_path, make_dylib()).unwrap();
        assert!(is_dynamic_macho_framework(&thin_path));

        // Universal FAT_MAGIC containing a 64-bit MH_DYLIB slice at offset 40.
        let slice = make_dylib();
        let mut fat = vec![0u8; 40];
        fat[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        fat[4..8].copy_from_slice(&1u32.to_be_bytes());
        fat[8..12].copy_from_slice(&0x0100_000Cu32.to_be_bytes());
        fat[16..20].copy_from_slice(&40u32.to_be_bytes());
        fat[20..24].copy_from_slice(&(slice.len() as u32).to_be_bytes());
        fat.extend_from_slice(&slice);
        let fat_path = dir.join("FatDylib");
        std::fs::write(&fat_path, &fat).unwrap();
        assert!(is_dynamic_macho_framework(&fat_path));

        // Universal FAT_MAGIC containing a static archive (`!<arch>\n`) must NOT be embedded.
        let mut fat_ar = vec![0u8; 40];
        fat_ar[0..4].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        fat_ar[4..8].copy_from_slice(&1u32.to_be_bytes());
        fat_ar[16..20].copy_from_slice(&40u32.to_be_bytes());
        fat_ar[20..24].copy_from_slice(&16u32.to_be_bytes());
        fat_ar.extend_from_slice(b"!<arch>\n01234567");
        let fat_ar_path = dir.join("FatArchive");
        std::fs::write(&fat_ar_path, &fat_ar).unwrap();
        assert!(!is_dynamic_macho_framework(&fat_ar_path));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
