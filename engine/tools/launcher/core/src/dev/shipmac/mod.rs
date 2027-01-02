//! `x86sim dev ship-mac`: a macOS .app from the SwiftPM package in a directory, laid out as Xcode does (executable,
//! local dylibs and frameworks in Contents/Frameworks, the app target's resources also flat in Contents/Resources,
//! xibs compiled as nibs, the app icon recompiled by actool, Info.plist from the package root else a minimal one),
//! each xtool.yml extension as PlugIns/<name>.appex (a stub executable with Foundation`_NSExtensionMain as entry),
//! signed inside-out with Developer ID (else ad hoc), optionally notarized and stapled, and zipped.
//! `x86sim dev ship-mac provision` makes the Developer ID profiles (provision.rs).
//!
//! Env: PRODUCT (default: the package's only executable), BUNDLE_ID (default: xtool.yml bundleID, else
//! com.example.<PRODUCT>), VERSION, BUILD_NUMBER (default UTC yyyymmddHHMM), MACOS_MIN (default: the Info.plist's
//! LSMinimumSystemVersion, else 14.0), ENTITLEMENTS, DEVELOPER_ID_DIR (key.pem + cert.pem of a "Developer ID
//! Application" certificate, default ~/.config/omarchy-apple-dev/developer-id; only the Account Holder can make it,
//! in the developer portal), APPICON, ACTOOL; for --notarize ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH or
//! ASC_API_KEY_FILE (an rcodesign-encoded key JSON).
mod provision;

use super::ship::{self, sign};
use crate::dev::var as env;
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Parser, Debug)]
#[command(name = "x86sim dev ship-mac", args_conflicts_with_subcommands = true)]
/// Build the SwiftPM package's macOS .app, sign it with Developer ID (ad hoc without one) and zip it
struct Args {
    /// also notarize and staple the ticket (needs a Developer ID identity and ASC_KEY_ID, ASC_ISSUER_ID,
    /// ASC_KEY_PATH, or ASC_API_KEY_FILE)
    #[arg(long)]
    notarize: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// Developer ID provisioning through the API: the capabilities each bundle's entitlements claim, a MAC_APP_DIRECT
    /// profile per bundle id into DIR/build/provision/
    Provision(provision::Opts),
}

/// `swift package describe --type json`
#[derive(Deserialize)]
struct Package {
    products: Vec<Product>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Product {
    name: String,
    #[serde(rename = "type")]
    kind: serde_json::Value,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    path: Option<String>,
}

impl Package {
    fn read(d: &Path) -> Result<Package> {
        let o = super::command("swift").args(["package", "describe", "--type", "json"]).current_dir(d).stderr(Stdio::inherit()).output().context("swift package describe")?;
        ensure!(o.status.success(), "swift package describe failed");
        serde_json::from_slice(&o.stdout).context("swift package describe: not JSON")
    }

    fn target_path(&self, name: &str) -> Option<String> {
        self.targets.iter().find(|t| t.name == name).map(|t| t.path.clone().unwrap_or_else(|| format!("Sources/{name}")))
    }
}

/// A key of the package's Info.plist (the generator writes it, build settings expanded)
fn info_value(d: &Path, k: &str) -> Option<plist::Value> {
    ship::dict(&d.join("Info.plist")).ok()?.get(k).cloned()
}

fn placeholder() -> &'static regex_lite::Regex {
    static RE: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex_lite::Regex::new(r"\$\((\w+)\)").unwrap())
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// $(VAR) placeholders replaced from VALS (unknown ones: empty), XML-escaped for plist substitution
fn expand(text: &str, vals: &[(&str, String)]) -> String {
    placeholder()
        .replace_all(text, |c: &regex_lite::Captures| vals.iter().find(|v| v.0 == &c[1]).map(|v| xml_escape(&v.1)).unwrap_or_default())
        .into_owned()
}

/// Xcode's PRODUCT_MODULE_NAME characters
fn module(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

/// The first file under ROOT (links followed, directory order, as find -L ... -print -quit) that passes KEEP
fn find_first(root: &Path, keep: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    for e in std::fs::read_dir(root).ok()?.flatten() {
        let p = e.path();
        if keep(&p) && p.is_file() {
            return Some(p);
        }
        if p.is_dir() {
            if let Some(f) = find_first(&p, keep) {
                return Some(f);
            }
        }
    }
    None
}

/// Every path under ROOT named *.EXT (links followed), sorted
fn find_all(root: &Path, ext: &str) -> Vec<PathBuf> {
    fn walk(d: &Path, ext: &str, out: &mut Vec<PathBuf>) {
        for p in std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()) {
            if p.extension().is_some_and(|x| x == ext) {
                out.push(p.clone());
            }
            if p.is_dir() {
                walk(&p, ext, out);
            }
        }
    }
    let mut out = vec![];
    walk(root, ext, &mut out);
    out.sort();
    out
}

/// P relative to the package directory D (the tools run there, with the paths the original gave them)
fn rel<'p>(d: &Path, p: &'p Path) -> &'p Path {
    p.strip_prefix(d).unwrap_or(p)
}

fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// cp / cp -R as the original ran them (modes from the umask, links in trees kept)
fn cp(args: &[&std::ffi::OsStr]) -> Result<()> {
    let s = Command::new("cp").args(args).status().context("cp")?;
    ensure!(s.success(), "cp {:?} failed", args.last().unwrap_or(&"".as_ref()));
    Ok(())
}

/// The team id of the Developer ID certificate (its subject's OU), else empty
fn team(idir: &Path) -> String {
    let pem = std::fs::read_to_string(idir.join("cert.pem")).unwrap_or_default();
    // the first certificate, as openssl x509 -in reads it
    let block = pem.find("-----BEGIN CERTIFICATE-----").and_then(|i| pem[i..].find("-----END CERTIFICATE-----").map(|j| &pem[i..i + j + 25]));
    let Some((_, der)) = block.and_then(|b| x509_cert::der::pem::decode_vec(b.as_bytes()).ok()) else { return String::new() };
    ship::crypto::subject_ou(&der).map(|ou| ou.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit()).collect()).unwrap_or_default()
}

/// `swift build` for macOS through the SDK bundle's platform folders and toolset (Swift Build finds macOS only there)
fn swift_build(dir: &Path, args: &[String], show_bin: bool) -> Command {
    let sdk = super::sdk_bundle();
    let mut c = super::command("swift");
    let path = format!("{}:{}", sdk.join("toolset/bin").display(), super::env().into_iter().find(|(k, _)| k == "PATH").map(|v| v.1).unwrap_or_default());
    c.current_dir(dir).env("XCODE_EXTRA_PLATFORM_FOLDERS", sdk.join("Developer/Platforms")).env("PATH", path).arg("build").args(args);
    if show_bin {
        c.arg("--show-bin-path");
    }
    c
}

fn bin_path(mut c: Command) -> Result<PathBuf> {
    let o = c.stderr(Stdio::inherit()).output().context("swift build --show-bin-path")?;
    ensure!(o.status.success(), "swift build --show-bin-path failed");
    Ok(PathBuf::from(String::from_utf8_lossy(&o.stdout).lines().last().unwrap_or("").trim()))
}

/// An extension or app Info.plist written as plistlib does (XML, keys sorted)
fn write_info(p: &Path, d: plist::Dictionary) -> Result<()> {
    std::fs::write(p, ship::xml(plist::Value::Dictionary(d))?).with_context(|| p.display().to_string())
}

fn sign_args(d: &Path, bundle: &Path, idir: &Path, ident: &str, ents: Option<&Path>, shallow: bool) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["sign".into()];
    if shallow {
        args.push("--shallow".into());
    }
    let dev_id = idir.join("key.pem").is_file() && idir.join("cert.pem").is_file();
    if dev_id {
        args.push("--pem-file".into());
        args.push(idir.join("key.pem").into_os_string());
        args.push("--pem-file".into());
        args.push(idir.join("cert.pem").into_os_string());
        args.push("--binary-identifier".into());
        args.push(ident.into());
    }
    if let Some(e) = ents {
        let mut scoped = std::ffi::OsString::from("@main:");
        scoped.push(rel(d, e).as_os_str());
        args.push("--entitlements-xml-file".into());
        args.push(scoped);
    }
    if dev_id {
        args.push("--for-notarization".into());
    }
    args.push(rel(d, bundle).as_os_str().to_os_string());
    args
}

/// rcodesign sign with the Developer ID identity (--for-notarization: hardened runtime, secure timestamp) or ad hoc;
/// the main executable's identifier is its CFBundleExecutable (Apple's notary wants that, not the bundle id).
/// Pass `shallow = true` when signing an outer bundle whose nested frameworks/extensions are already signed inside-out.
fn sign(d: &Path, bundle: &Path, idir: &Path, ident: &str, ents: Option<&Path>, quiet: bool, shallow: bool) -> Result<()> {
    let mut c = Command::new(sign::rcodesign()?);
    c.current_dir(d).args(sign_args(d, bundle, idir, ident, ents, shallow));
    let ok = if quiet {
        // its last line only
        let o = c.stderr(Stdio::piped()).stdout(Stdio::piped()).output().context("rcodesign")?;
        let all = [o.stdout, o.stderr].concat();
        if let Some(l) = String::from_utf8_lossy(&all).lines().last() {
            println!("{l}");
        }
        o.status.success()
    } else {
        c.status().context("rcodesign")?.success()
    };
    ensure!(ok, "rcodesign sign {} failed", bundle.display());
    Ok(())
}

/// (product, bundle id, Info.plist path) of each xtool.yml extension
fn extensions(d: &Path) -> Vec<[String; 3]> {
    let item = regex_lite::Regex::new(r"^\s*-\s*product:\s*(.+?)\s*$").unwrap();
    let field = regex_lite::Regex::new(r"^\s*(bundleID|infoPath):\s*(.+?)\s*$").unwrap();
    let mut rows: Vec<[String; 3]> = vec![];
    for line in std::fs::read_to_string(d.join("xtool.yml")).unwrap_or_default().lines() {
        if let Some(m) = item.captures(line) {
            rows.push([m[1].to_string(), String::new(), String::new()]);
        } else if let (Some(m), Some(row)) = (field.captures(line), rows.last_mut()) {
            row[if &m[1] == "bundleID" { 1 } else { 2 }] = m[2].to_string();
        }
    }
    rows
}

/// The adapter package an extension builds through: a stub executable linked against the extension product
fn extension_package(ext: &str, min: &str) -> String {
    let j = crate::xctest::json_ascii;
    format!(
        r#"// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: {},
    platforms: [.macOS({})],
    dependencies: [.package(name: "Adapter", path: "../../..")],
    targets: [
        .executableTarget(
            name: {},
            dependencies: [.product(name: {}, package: "Adapter")],
            linkerSettings: [
                .linkedFramework("Foundation"),
                .unsafeFlags([
                    "-Xlinker", "-e", "-Xlinker", "_NSExtensionMain",
                    "-Xlinker", "-rpath", "-Xlinker", "@executable_path/../Frameworks",
                    "-Xlinker", "-rpath", "-Xlinker", "@executable_path/../../Frameworks",
                ]),
            ]
        )
    ]
)
"#,
        j(&format!("{ext}-Builder")),
        j(min),
        j(&format!("{ext}-Extension")),
        j(ext)
    )
}

/// String values with $(PRODUCT_MODULE_NAME) etc. filled, other placeholders dropped (keys untouched)
fn fill(v: plist::Value, vals: &[(&str, String)]) -> plist::Value {
    use plist::Value as V;
    match v {
        V::String(mut s) => {
            for (k, val) in vals {
                s = s.replace(&format!("$({k})"), val);
            }
            V::String(placeholder().replace_all(&s, "").into_owned())
        }
        V::Array(a) => V::Array(a.into_iter().map(|x| fill(x, vals)).collect()),
        V::Dictionary(d) => V::Dictionary(d.into_iter().map(|(k, x)| (k, fill(x, vals))).collect()),
        v => v,
    }
}

/// The macOS .app in D/build (and its .zip)
fn ship_mac(d: &Path, notarize: bool) -> Result<i32> {
    let d = &std::path::absolute(d)?;
    raise_nofile();
    let idir = env("DEVELOPER_ID_DIR").map(PathBuf::from).unwrap_or_else(|| sign::config_dir("developer-id"));
    let pkg = Package::read(d)?;
    let product = match env("PRODUCT") {
        Some(p) => p,
        None => {
            let exe: Vec<&str> = pkg.products.iter().filter(|p| p.kind.get("executable").is_some() || p.kind == "executable").map(|p| p.name.as_str()).collect();
            let [one] = exe.as_slice() else { bail!("set PRODUCT: no single executable product") };
            one.to_string()
        }
    };
    let yml = std::fs::read_to_string(d.join("xtool.yml")).unwrap_or_default();
    let bundle_id = env("BUNDLE_ID")
        .or_else(|| yml.lines().find_map(|l| l.strip_prefix("bundleID:")).map(|v| v.trim_start().to_string()).filter(|v| !v.is_empty()))
        .unwrap_or_else(|| format!("com.example.{product}"));
    let target_path = pkg.target_path(&product).with_context(|| format!("no target {product}"))?;
    let target = d.join(&target_path);
    let text = |v: Option<plist::Value>| v.map(|v| v.as_string().map(str::to_string).unwrap_or_else(|| format!("{v:?}")));
    let min = env("MACOS_MIN").or_else(|| text(info_value(d, "LSMinimumSystemVersion"))).unwrap_or_else(|| "14.0".into());
    let version = env("VERSION").or_else(|| text(info_value(d, "CFBundleShortVersionString")).filter(|v| !v.is_empty())).unwrap_or_else(|| "1.0".into());
    let build = env("BUILD_NUMBER").unwrap_or_else(ship::utc_stamp);
    let toolset = super::sdk_bundle().join("toolset-swb.json").to_string_lossy().into_owned();
    let triple = format!("arm64-apple-macosx{min}");
    let base = |extra: &[&str]| -> Vec<String> { ["-c", "release", "--build-system", "swiftbuild", "--toolset", &toolset].iter().chain(extra).map(|s| s.to_string()).collect() };

    println!("== 1. Release build ({triple}) ==");
    let flags = base(&["--product", &product, "-Xlinker", "-rpath", "-Xlinker", "@executable_path/../Frameworks", "--triple", &triple]);
    ensure!(swift_build(d, &flags, false).status()?.success(), "swift build failed");
    let bin = bin_path(swift_build(d, &flags, true))?;

    println!("== 2. App bundle ==");
    let build_dir = d.join("build");
    let app = build_dir.join(format!("{product}.app"));
    let contents = app.join("Contents");
    if app.exists() {
        ship::remove_tree(&app)?;
    }
    for sub in ["MacOS", "Resources", "Frameworks"] {
        std::fs::create_dir_all(contents.join(sub))?;
    }
    std::fs::write(contents.join("PkgInfo"), "APPL????")?;
    cp(&[bin.join(&product).as_os_str(), contents.join("MacOS").join(&product).as_os_str()])?;
    // local dynamic products and vendored frameworks: Frameworks (the executable's @executable_path/../Frameworks
    // rpath resolves their @rpath install names), resource bundles: Resources
    for (suffix, sub, dirs) in [(".dylib", "Frameworks", false), (".framework", "Frameworks", true), (".bundle", "Resources", true)] {
        for f in ship::glob_dir(&bin, "", suffix).into_iter().filter(|f| if dirs { f.is_dir() } else { f.is_file() }) {
            cp(&[if dirs { "-R" } else { "--" }.as_ref(), f.as_os_str(), contents.join(sub).as_os_str()])?;
        }
    }
    // the app target's own resources serve both lookups: Bundle.module the bundle copy, Bundle.main (AppKit nib
    // localization) the flat copy
    let res = bin.join(format!("{product}_{product}.bundle/Contents/Resources"));
    if res.is_dir() {
        cp(&["-R".as_ref(), res.join(".").as_os_str(), contents.join("Resources").as_os_str()])?;
    }

    println!("== 3. Nibs ==");
    let lproj = regex_lite::Regex::new(r"[A-Za-z_-]*\.lproj$").unwrap();
    let mut failed = vec![];
    for xib in find_all(&target, "xib") {
        let in_target = xib.strip_prefix(&target).unwrap_or(&xib);
        let rel_s = in_target.to_string_lossy().into_owned();
        let parent = in_target.parent().map(|p| p.to_string_lossy().into_owned()).filter(|p| !p.is_empty()).unwrap_or_else(|| ".".into());
        let mut out = contents.join("Resources");
        if let Some(m) = lproj.find(&parent) {
            out.push(m.as_str());
        }
        out.push(format!("{}.nib", xib.file_stem().unwrap().to_string_lossy()));
        std::fs::create_dir_all(out.parent().unwrap())?;
        let ok = Command::new(crate::aot::bin())
            .current_dir(d)
            .args(["tool", "ibtool", "--module", &product, "--compile"])
            .arg(rel(d, &out))
            .arg(rel(d, &xib))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("compiled {rel_s}");
        } else {
            let _ = std::fs::remove_file(&out);
            println!("warning: ibtool cannot compile {rel_s}; leaving it out");
            failed.push(rel_s);
        }
    }
    if !failed.is_empty() {
        println!("nibs not compiled:\n  {}", failed.join("\n  "));
    }

    println!("== 4. App icon ==");
    // `swift build` passes no --app-icon: the app target's catalogs compile again, as Xcode's asset step runs actool
    // (AppIcon.icns + icon renditions in Assets.car + CFBundleIconFile / CFBundleIconName)
    let actool = match env("ACTOOL") {
        Some(a) => PathBuf::from(a),
        None => {
            let a = super::setup::sdk::actool_bin();
            if a.is_file() {
                a
            } else {
                super::setup::sdk::build_actool(&mut |l| eprintln!("{l}"))?
            }
        }
    };
    let catalogs = find_all(&target, "xcassets");
    let icon_dir = super::setup::pods::tempdir(&std::env::temp_dir(), &format!("x86sim-shipmac.{}", sign::uuid4()))?;
    let icon = env("APPICON").unwrap_or_else(|| "AppIcon".into());
    if catalogs.is_empty() {
        println!("no asset catalogs under {target_path}");
    } else {
        let ok = Command::new(&actool)
            .current_dir(d)
            .args(catalogs.iter().map(|c| rel(d, c)))
            .arg("--compile")
            .arg(&icon_dir.0)
            .args(["--platform", "macosx", "--target-device", "mac", "--minimum-deployment-target", &min, "--app-icon", &icon, "--output-partial-info-plist"])
            .arg(icon_dir.0.join("partial.plist"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            if icon_dir.0.join("Assets.car").is_file() {
                std::fs::copy(icon_dir.0.join("Assets.car"), contents.join("Resources/Assets.car"))?;
            }
            for icns in ship::glob_dir(&icon_dir.0, "", ".icns") {
                std::fs::copy(&icns, contents.join("Resources").join(icns.file_name().unwrap()))?;
            }
            std::fs::copy(icon_dir.0.join("partial.plist"), build_dir.join("icon-partial.plist"))?;
            let made: String = super::project::entries(&icon_dir.0).iter().map(|p| name_of(p) + " ").collect();
            println!("app icon: {made}");
        } else {
            println!("warning: actool could not compile the {icon} icon set; bundle keeps the build's Assets.car");
        }
    }

    println!("== 5. Info.plist ==");
    let mut info = match ship::dict(&d.join("Info.plist")) {
        Ok(mut i) => {
            i.remove("OrganizationIdentifier");
            i
        }
        Err(_) => [("NSPrincipalClass".to_string(), plist::Value::from("NSApplication"))].into_iter().collect(),
    };
    let fixed = |name: &str, ident: &str, pkg_type: &str| -> Vec<(&'static str, plist::Value)> {
        vec![
            ("CFBundleExecutable", name.into()),
            ("CFBundleIdentifier", ident.into()),
            ("CFBundlePackageType", pkg_type.into()),
            ("CFBundleShortVersionString", version.as_str().into()),
            ("CFBundleVersion", build.as_str().into()),
            ("CFBundleSupportedPlatforms", plist::Value::Array(vec!["MacOSX".into()])),
            ("LSMinimumSystemVersion", min.as_str().into()),
        ]
    };
    info.insert("CFBundleName".into(), product.as_str().into());
    for (k, v) in fixed(&product, &bundle_id, "APPL") {
        info.insert(k.into(), v);
    }
    // Xcode merges actool's partial plist into the app's
    if let Ok(partial) = ship::dict(&build_dir.join("icon-partial.plist")) {
        for (k, v) in partial {
            if !info.contains_key(&k) {
                info.insert(k, v);
            }
        }
    }
    write_info(&contents.join("Info.plist"), info)?;

    println!("== 6. Extensions ==");
    let exts = extensions(d);
    std::fs::write(build_dir.join("extensions.tsv"), exts.iter().map(|r| r.join("\t") + "\n").collect::<String>())?;
    let team = team(&idir);
    // each row as bash's `read` split it at tabs (empty fields collapse)
    let rows = exts.iter().map(|r| {
        let mut f = r.iter().filter(|x| !x.is_empty()).cloned();
        [f.next().unwrap_or_default(), f.next().unwrap_or_default(), f.next().unwrap_or_default()]
    });
    for [ext, ext_bundle, ext_info] in rows.filter(|r| !r[0].is_empty()) {
        let (ext, ext_bundle, ext_info) = (&ext, &ext_bundle, &ext_info);
        println!("-- extension {ext} ({ext_bundle})");
        let ext_path = d.join(pkg.target_path(ext).with_context(|| format!("no target {ext}"))?);
        let ext_dir = build_dir.join("ext").join(ext);
        let src = ext_dir.join(format!("Sources/{ext}-Extension"));
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("stub.c"), "")?;
        std::fs::write(ext_dir.join("Package.swift"), extension_package(ext, &min))?;
        let flags = base(&["--triple", &triple]);
        let o = swift_build(&ext_dir, &flags, false).output().context("swift build")?;
        if let Some(l) = String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).lines().last() {
            println!("{l}");
        }
        ensure!(o.status.success(), "swift build of {ext} failed");
        let ext_bin = bin_path(swift_build(&ext_dir, &flags, true))?;
        let appex = contents.join(format!("PlugIns/{ext}.appex/Contents"));
        std::fs::create_dir_all(appex.join("MacOS"))?;
        std::fs::create_dir_all(appex.join("Resources"))?;
        cp(&[ext_bin.join(format!("{ext}-Extension")).as_os_str(), appex.join("MacOS").join(ext).as_os_str()])?;
        for b in ship::glob_dir(&ext_bin, "", ".bundle").into_iter().filter(|b| b.is_dir()) {
            cp(&["-R".as_ref(), b.as_os_str(), appex.join("Resources").as_os_str()])?;
            let _ = cp(&["-R".as_ref(), b.join("Contents/Resources/.").as_os_str(), appex.join("Resources").as_os_str()]);
        }
        let vals = [("PRODUCT_MODULE_NAME", module(ext)), ("PRODUCT_NAME", ext.clone()), ("EXECUTABLE_NAME", ext.clone()), ("PRODUCT_BUNDLE_IDENTIFIER", ext_bundle.clone())];
        let mut info = match ship::dict(&d.join(ext_info)) {
            Ok(i) => fill(plist::Value::Dictionary(i), &vals).into_dictionary().unwrap_or_default(),
            Err(_) => [("NSExtension".to_string(), plist::Value::Dictionary(Default::default()))].into_iter().collect(),
        };
        for (k, v) in fixed(ext, ext_bundle, "XPC!") {
            info.insert(k.into(), v);
        }
        write_info(&appex.join("Info.plist"), info)?;
        let ent = find_first(&ext_path, &|p| p.extension().is_some_and(|x| x == "entitlements") && !name_of(p).contains("-dev"));
        let ent_out = match &ent {
            Some(e) => {
                let custom = ship::dict(&d.join(ext_info)).unwrap_or_default();
                let group = custom.get("AppGroup").and_then(|v| v.as_string()).unwrap_or_default().to_string();
                let vals = [("PRODUCT_NAME", ext.clone()), ("EXECUTABLE_NAME", ext.clone()), ("PRODUCT_MODULE_NAME", module(ext)), ("APP_GROUP_ID", group), ("TeamIdentifierPrefix", prefix(&team))];
                let out = build_dir.join(format!("{ext}-entitlements.plist"));
                std::fs::write(&out, expand(&std::fs::read_to_string(e)?, &vals))?;
                println!("signing {ext} with entitlements from {}", e.strip_prefix(d).unwrap_or(e).display());
                Some(out)
            }
            None => None,
        };
        let prov = build_dir.join(format!("provision/{ext}.provisionprofile"));
        if prov.is_file() {
            std::fs::copy(&prov, appex.join("embedded.provisionprofile"))?;
        }
        sign(d, appex.parent().unwrap(), &idir, ext, ent_out.as_deref(), true, false)?;
    }

    println!("== 7. Sign ==");
    // Developer ID restricted entitlements run only with the profile embedded before the bundle is sealed
    // (`provision` writes build/provision/)
    let prov = build_dir.join("provision/app.provisionprofile");
    if prov.is_file() {
        std::fs::copy(&prov, contents.join("embedded.provisionprofile"))?;
    }
    let mut skipped = false;
    let ent = match env("ENTITLEMENTS") {
        Some(e) => Some(PathBuf::from(e)),
        None => {
            let own = format!("{product}.entitlements");
            let found = find_first(&target, &|p| name_of(p) == own).or_else(|| {
                find_first(&target, &|p| {
                    let s = p.to_string_lossy();
                    p.extension().is_some_and(|x| x == "entitlements") && !name_of(p).contains("-dev") && !s.contains("ShareExtension") && !s.contains("SafariExtension")
                })
            });
            // restricted entitlements (com.apple.developer.*) are honored only with an embedded profile; without one
            // macOS kills the process at launch, and a profile for another team cannot ship: sign without them
            match found {
                Some(e) if !contents.join("embedded.provisionprofile").is_file() && std::fs::read_to_string(&e).unwrap_or_default().contains("com.apple.developer.") => {
                    println!(
                        "warning: {} has restricted entitlements but the bundle has no embedded.provisionprofile; signing without entitlements (set ENTITLEMENTS to override)",
                        e.strip_prefix(d).unwrap_or(&e).display()
                    );
                    skipped = true;
                    None
                }
                f => f,
            }
        }
    };
    let ent_out = match &ent {
        Some(e) => {
            // the product, bundle id, the Info.plist's project keys and the certificate's team prefix
            let s = |k: &str| info_value(d, k).and_then(|v| v.as_string().map(str::to_string)).unwrap_or_default();
            let vals = [
                ("PRODUCT_NAME", product.clone()),
                ("EXECUTABLE_NAME", product.clone()),
                ("PRODUCT_BUNDLE_IDENTIFIER", bundle_id.clone()),
                ("PRODUCT_MODULE_NAME", product.clone()),
                ("ORGANIZATION_IDENTIFIER", s("OrganizationIdentifier")),
                ("APP_GROUP_ID", s("AppGroup")),
                ("TeamIdentifierPrefix", prefix(&team)),
            ];
            let out = build_dir.join(format!("{product}.entitlements"));
            let src = if e.is_absolute() { e.clone() } else { d.join(e) };
            std::fs::write(&out, expand(&std::fs::read_to_string(&src).with_context(|| src.display().to_string())?, &vals))?;
            println!("signing with entitlements from {}", e.strip_prefix(d).unwrap_or(e).display());
            Some(out)
        }
        None => {
            if !skipped {
                println!("no entitlements file under {target_path}; signing without");
            }
            None
        }
    };
    if !(idir.join("key.pem").is_file() && idir.join("cert.pem").is_file()) {
        if notarize {
            return Err(crate::exit::fail(1, format!("--notarize needs a Developer ID identity in {} (key.pem, cert.pem)", idir.display())));
        }
        println!("no Developer ID identity in {}: signing ad hoc (runs on your own Macs only)", idir.display());
    }
    // Sign nested Contents/Frameworks and Contents/XPCServices inside-out before shallow-signing the outer .app
    // so PlugIns/*.appex entitlements and binary identifiers are never wiped by a deep outer rcodesign pass.
    for fw in ship::glob_dir(&contents.join("Frameworks"), "", ".framework")
        .into_iter()
        .chain(ship::glob_dir(&contents.join("Frameworks"), "", ".dylib"))
        .chain(ship::glob_dir(&contents.join("XPCServices"), "", ".xpc"))
    {
        let fw_ident = fw.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| name_of(&fw));
        sign(d, &fw, &idir, &fw_ident, None, true, false)?;
    }
    sign(d, &app, &idir, &product, ent_out.as_deref(), false, true)?;

    if notarize {
        println!("== 8. Notarize ==");
        notarize_app(&app)?;
    }
    let zip = build_dir.join(format!("{product}.zip"));
    ship::zip_tree(&build_dir, &format!("{product}.app"), &zip)?;
    println!("wrote build/{product}.app and build/{product}.zip");
    Ok(0)
}

fn prefix(team: &str) -> String {
    if team.is_empty() {
        String::new()
    } else {
        format!("{team}.")
    }
}

/// rcodesign notary-submit (waits up to an hour, staples the ticket) with the App Store Connect API key
fn notarize_app(app: &Path) -> Result<()> {
    let rc = sign::rcodesign()?;
    let mut tmp = None;
    let key_json = match env("ASC_API_KEY_FILE") {
        Some(k) => PathBuf::from(k),
        None => {
            let need = |k: &str| env(k).ok_or_else(|| crate::exit::fail(1, format!("--notarize needs {k}{}", if k == "ASC_KEY_PATH" { " (the .p8 file)" } else { "" })));
            let (id, issuer, key) = (need("ASC_KEY_ID")?, need("ASC_ISSUER_ID")?, need("ASC_KEY_PATH")?);
            let dir = super::setup::pods::tempdir(&std::env::temp_dir(), &format!("x86sim-notary.{}", sign::uuid4()))?;
            let p = dir.0.join("key.json");
            let s = Command::new(&rc).args(["encode-app-store-connect-api-key", "-o"]).arg(&p).args([&issuer, &id, &key]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
            ensure!(s.success(), "rcodesign encode-app-store-connect-api-key failed");
            tmp = Some(dir);
            p
        }
    };
    let s = Command::new(&rc).args(["notary-submit", "--api-key-file"]).arg(&key_json).args(["--max-wait-seconds", "3600", "--staple"]).arg(app).status()?;
    drop(tmp);
    ensure!(s.success(), "notarization failed");
    Ok(())
}

/// The soft open-files limit up to 65536 (large packages open many files in one swift build)
fn raise_nofile() {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain libc calls on a local struct
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 && r.rlim_cur < r.rlim_max.min(65536) {
            r.rlim_cur = r.rlim_max.min(65536);
            libc::setrlimit(libc::RLIMIT_NOFILE, &r);
        }
    }
}

/// `x86sim dev ship-mac [DIR] ARGS`
pub fn main(dir: &Path, args: &[String]) -> Result<i32> {
    let a: Args = crate::exit::parse("x86sim dev ship-mac", args)?;
    match a.cmd {
        None => ship_mac(dir, a.notarize),
        Some(Cmd::Provision(o)) => provision::run(dir, &o).map(|_| 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces() {
        let code = |args: &[&str]| crate::exit::parse::<Args>("x", &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()).map(|_| 0).unwrap_or_else(|e| crate::exit::code(&e));
        assert_eq!(code(&[]), 0);
        assert_eq!(code(&["--notarize"]), 0);
        assert_eq!(code(&["--bogus"]), 2);
        assert_eq!(code(&["provision", "App.entitlements", "--force"]), 0);
        let v = [("PRODUCT_NAME", "Foo".to_string())];
        assert_eq!(expand("$(PRODUCT_NAME).$(TeamIdentifierPrefix)x", &v), "Foo.x");
        assert_eq!(expand("<string>$(PRODUCT_NAME)</string>", &[("PRODUCT_NAME", "A & B <1>".into())]), "<string>A &amp; B &lt;1&gt;</string>");
        let tmp = std::env::temp_dir().join(format!("x86sim-shipmac-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("xtool.yml"), "bundleID: com.a\nextensions:\n  - product: Share\n    bundleID: com.a.share\n    infoPath: Share-Info.plist\n").unwrap();
        assert_eq!(extensions(&tmp), vec![["Share".to_string(), "com.a.share".into(), "Share-Info.plist".into()]]);
        let app_args: Vec<String> = sign_args(&tmp, &tmp.join("build/App.app"), &tmp.join("missing-id"), "App", Some(&tmp.join("build/App.entitlements")), true)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(app_args, vec!["sign", "--shallow", "--entitlements-xml-file", "@main:build/App.entitlements", "build/App.app"]);
        let ext_args: Vec<String> = sign_args(&tmp, &tmp.join("build/App.app/Contents/PlugIns/Share.appex"), &tmp.join("missing-id"), "Share", Some(&tmp.join("build/Share-entitlements.plist")), false)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(!ext_args.contains(&"--shallow".to_string()));
        assert!(ext_args.contains(&"@main:build/Share-entitlements.plist".to_string()));
        std::fs::remove_dir_all(&tmp).unwrap();
        assert!(extension_package("Ext", "14.0").contains("name: \"Ext-Builder\",\n    platforms: [.macOS(\"14.0\")]"));
    }
}
