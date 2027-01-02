//! What kind of app project a directory is, what it is called and where its last simulator build is
//! (`x86sim dev projects`, and every build's first step). The first rule that matches wins:
//!   xtool        Package.swift + xtool.yml (a Kotlin Multiplatform app when its xtool.env names KMP_GRADLE_ROOT)
//!   flutter      pubspec.yaml
//!   godot, unity, capacitor, cordova, nativescript   the shells and engines (project.godot, ProjectSettings/, package.json)
//!   expo, reactnative                                package.json naming expo / react-native
//!   rust         Cargo.toml (or src-tauri/Cargo.toml) with a [package] name
//!   bazel        MODULE.bazel / WORKSPACE naming rules_apple (does not build on Linux yet)
//!   tuist, xcodegen, carthage                        Project.swift, project.yml, Cartfile next to an .xcodeproj
//!   dotnet       a .csproj whose target frameworks include net*-ios
//!   xcodeproj    an .xcodeproj / .xcworkspace
//!   swiftpm      Package.swift without xtool.yml (not buildable as an app)
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Xtool,
    Flutter,
    Godot,
    Unity,
    Capacitor,
    Cordova,
    Nativescript,
    Expo,
    Reactnative,
    Rust,
    Bazel,
    Tuist,
    Xcodegen,
    Carthage,
    Dotnet,
    Xcodeproj,
    Swiftpm,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        use Kind::*;
        match self {
            Xtool => "xtool",
            Flutter => "flutter",
            Godot => "godot",
            Unity => "unity",
            Capacitor => "capacitor",
            Cordova => "cordova",
            Nativescript => "nativescript",
            Expo => "expo",
            Reactnative => "reactnative",
            Rust => "rust",
            Bazel => "bazel",
            Tuist => "tuist",
            Xcodegen => "xcodegen",
            Carthage => "carthage",
            Dotnet => "dotnet",
            Xcodeproj => "xcodeproj",
            Swiftpm => "swiftpm",
        }
    }
    /// Built as an Xcode project (generated first for the generators)
    pub fn is_xcode(self) -> bool {
        matches!(self, Kind::Xcodeproj | Kind::Carthage | Kind::Xcodegen | Kind::Tuist)
    }
    /// A shell or engine that writes an Xcode project
    pub fn is_shell(self) -> bool {
        matches!(self, Kind::Capacitor | Kind::Cordova | Kind::Nativescript | Kind::Godot | Kind::Unity)
    }
    pub fn is_js(self) -> bool {
        matches!(self, Kind::Expo | Kind::Reactnative)
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}

/// `x86sim dev projects --json`: one project
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Project {
    pub dir: PathBuf,
    pub name: String,
    /// What x86sim dev builds it as (the first rule that matches wins): xtool (Package.swift + xtool.yml), flutter,
    /// godot, unity, capacitor, cordova, nativescript (shell apps and engine exports), expo / reactnative, rust (a
    /// cargo package), bazel, tuist / xcodegen / carthage, dotnet (a net*-ios .csproj), xcodeproj (an .xcodeproj /
    /// .xcworkspace), swiftpm (no xtool.yml)
    pub kind: Kind,
    pub bundle_id: String,
    /// the last simulator build's .app, if any
    pub app: Option<PathBuf>,
}

fn read(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// A directory's entries, sorted
pub(crate) fn entries(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    v.sort();
    v
}

fn ext_is(p: &Path, e: &str) -> bool {
    p.extension().is_some_and(|x| x == e)
}

/// The newest of some paths (by mtime)
fn newest(v: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    v.into_iter().max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

pub(crate) fn package_json(d: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&read(&d.join("package.json"))?).ok()
}

pub(crate) fn has_dep(pj: &serde_json::Value, name: &str) -> bool {
    ["dependencies", "devDependencies"].iter().any(|k| pj[k].as_object().is_some_and(|o| o.contains_key(name)))
}

fn any_file(d: &Path, names: &[&str]) -> bool {
    names.iter().any(|f| d.join(f).exists())
}

fn shell_or_js_kind(d: &Path) -> Option<Kind> {
    if d.join("project.godot").is_file() {
        return Some(Kind::Godot);
    }
    if d.join("ProjectSettings/ProjectVersion.txt").is_file() && d.join("Assets").is_dir() {
        return Some(Kind::Unity);
    }
    let pj = package_json(d)?;
    let dep = |n| has_dep(&pj, n);
    if dep("@capacitor/ios") || (dep("@capacitor/core") && any_file(d, &["capacitor.config.ts", "capacitor.config.js", "capacitor.config.json"])) {
        return Some(Kind::Capacitor);
    }
    if dep("cordova-ios") && d.join("config.xml").exists() {
        return Some(Kind::Cordova);
    }
    if dep("@nativescript/ios") || (dep("@nativescript/core") && any_file(d, &["nativescript.config.ts", "nativescript.config.js"])) {
        return Some(Kind::Nativescript);
    }
    if dep("expo") {
        return Some(Kind::Expo);
    }
    dep("react-native").then_some(Kind::Reactnative)
}

// --- Rust ---------------------------------------------------------------------------------------------------------

/// A table's string value at a dotted path
fn tstr<'a>(t: &'a toml::Table, path: &[&str]) -> Option<&'a str> {
    let (last, head) = path.split_last()?;
    let mut cur = t;
    for k in head {
        cur = cur.get(*k)?.as_table()?;
    }
    cur.get(*last)?.as_str().filter(|s| !s.is_empty())
}

/// A Rust app: its crate dir, Cargo.toml, and the name and bundle id the app gets (Cargo.toml's
/// [package.metadata.ios] display-name / bundle-id, else tauri.conf.json's productName / identifier, else
/// Dioxus.toml's application.name / bundle.identifier, else the package name)
pub struct RustApp {
    pub crate_dir: PathBuf,
    pub manifest: toml::Table,
    pub name: String,
    pub bundle_id: Option<String>,
}

impl RustApp {
    pub fn find(d: &Path) -> Option<RustApp> {
        let crate_dir = [d.to_path_buf(), d.join("src-tauri")].into_iter().find(|c| c.join("Cargo.toml").is_file())?;
        let manifest: toml::Table = read(&crate_dir.join("Cargo.toml"))?.parse().ok()?;
        let mut name = tstr(&manifest, &["package", "name"])?.to_string();
        let mut bundle = None;
        if let Some(j) = read(&crate_dir.join("tauri.conf.json")).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
            bundle = j["identifier"].as_str().map(String::from);
            name = j["productName"].as_str().map(String::from).unwrap_or(name);
        }
        for dd in [&crate_dir, d] {
            if let Some(dx) = read(&dd.join("Dioxus.toml")).and_then(|t| t.parse::<toml::Table>().ok()) {
                name = tstr(&dx, &["application", "name"]).map(String::from).unwrap_or(name);
                bundle = tstr(&dx, &["bundle", "identifier"]).map(String::from).or(bundle);
            }
        }
        name = tstr(&manifest, &["package", "metadata", "ios", "display-name"]).map(String::from).unwrap_or(name);
        bundle = tstr(&manifest, &["package", "metadata", "ios", "bundle-id"]).map(String::from).or(bundle);
        Some(RustApp { crate_dir, manifest, name, bundle_id: bundle })
    }

    /// cargo's target dir (CARGO_TARGET_DIR, else the crate's target/)
    pub fn target_dir(&self) -> PathBuf {
        std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| self.crate_dir.join("target"))
    }

    /// The .app a build makes: <target>/ios-sim/<Name>.app (ios/ for a device build)
    pub fn app(&self, device: bool) -> PathBuf {
        self.target_dir().join(if device { "ios" } else { "ios-sim" }).join(format!("{}.app", self.name.replace('/', "_")))
    }
}

// --- generators, .NET ---------------------------------------------------------------------------------------------

fn gen_kind(d: &Path) -> Option<Kind> {
    if ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"].iter().any(|f| read(&d.join(f)).is_some_and(|t| t.contains("rules_apple"))) {
        return Some(Kind::Bazel);
    }
    if read(&d.join("Project.swift")).is_some_and(|t| t.contains("import ProjectDescription")) {
        return Some(Kind::Tuist);
    }
    if read(&d.join("project.yml")).is_some_and(|y| y.lines().any(|l| l.starts_with("targets:") || l.starts_with("include:"))) {
        return Some(Kind::Xcodegen);
    }
    (d.join("Cartfile").is_file() && has_xcode(d)).then_some(Kind::Carthage)
}

fn has_xcode(d: &Path) -> bool {
    entries(d).iter().any(|e| ext_is(e, "xcodeproj") || ext_is(e, "xcworkspace"))
}

/// The text of the first <KEY>...</KEY> (MSBuild properties: no nesting)
fn msbuild_tag<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let s = text.find(&format!("<{key}>"))? + key.len() + 2;
    let e = text[s..].find(&format!("</{key}>"))?;
    Some(text[s..s + e].trim()).filter(|v| !v.is_empty())
}

fn targets_ios(text: &str) -> bool {
    ["TargetFramework", "TargetFrameworks"].iter().any(|k| msbuild_tag(text, k).is_some_and(|v| v.split(';').any(|f| f.trim().starts_with("net") && f.contains("-ios"))))
}

/// The .csproj of a .NET for iOS app in D (one whose target frameworks include net*-ios)
pub fn csproj(d: &Path) -> Option<PathBuf> {
    entries(d).into_iter().find(|p| ext_is(p, "csproj") && targets_ios(&read(p).unwrap_or_default()))
}

/// A .NET app's (assembly name, bundle id)
pub fn dotnet_names(d: &Path, csproj: &Path) -> (String, String) {
    let text = read(csproj).unwrap_or_default();
    let name = msbuild_tag(&text, "AssemblyName").map(String::from).unwrap_or_else(|| csproj.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let bundle = msbuild_tag(&text, "ApplicationId")
        .map(String::from)
        .or_else(|| plist::Value::from_file(d.join("Info.plist")).ok()?.as_dictionary()?.get("CFBundleIdentifier")?.as_string().map(String::from))
        .unwrap_or_default();
    (name, bundle)
}

// --- kind and last build ------------------------------------------------------------------------------------------

/// The project kind of D
pub fn kind(d: &Path) -> Option<Kind> {
    if d.join("xtool.yml").is_file() && d.join("Package.swift").exists() {
        return Some(Kind::Xtool);
    }
    if d.join("pubspec.yaml").exists() {
        return Some(Kind::Flutter);
    }
    if let Some(k) = shell_or_js_kind(d) {
        return Some(k);
    }
    if RustApp::find(d).is_some() {
        return Some(Kind::Rust);
    }
    if let Some(k) = gen_kind(d) {
        return Some(k);
    }
    if csproj(d).is_some() {
        return Some(Kind::Dotnet);
    }
    // before a bare Package.swift: libraries ship one next to the Xcode project of their demo app
    if has_xcode(d) {
        return Some(Kind::Xcodeproj);
    }
    d.join("Package.swift").exists().then_some(Kind::Swiftpm)
}

/// The newest .app in PRODUCTS/*SUFFIX/
fn newest_app(products: &Path, suffix: &str) -> Option<PathBuf> {
    newest(entries(products).into_iter().filter(|e| e.to_string_lossy().ends_with(suffix)).flat_map(|e| entries(&e)).filter(|a| ext_is(a, "app")))
}

/// The last simulator build of the Xcode project in D (derived data in D/build/x86sim)
pub fn xcode_last_app(d: &Path) -> Option<PathBuf> {
    newest_app(&d.join("build/x86sim/Build/Products"), "simulator")
}

/// The Xcode project a shell / engine writes
pub fn shell_native_dir(d: &Path, k: Kind) -> PathBuf {
    match k {
        Kind::Godot => d.join("build/godot-ios"),
        Kind::Unity => d.join("build/unity-ios"),
        Kind::Cordova | Kind::Nativescript => d.join("platforms/ios"),
        // capacitor.config.json's ios.path moves ios/ (capacitor.config.ts: the default)
        _ => {
            let cfg: Option<serde_json::Value> = read(&d.join("capacitor.config.json")).and_then(|t| serde_json::from_str(&t).ok());
            d.join(cfg.as_ref().and_then(|c| c["ios"]["path"].as_str()).unwrap_or("ios")).join("App")
        }
    }
}

fn last_app(d: &Path, k: Kind) -> Option<PathBuf> {
    match k {
        Kind::Rust => RustApp::find(d).map(|r| r.app(false)).filter(|a| a.is_dir()),
        Kind::Dotnet => {
            let (name, _) = dotnet_names(d, &csproj(d)?);
            // bin/<Configuration>/<tfm>/iossimulator-arm64/<Name>.app, the newest
            newest(entries(&d.join("bin")).iter().flat_map(|c| entries(c)).map(|t| t.join("iossimulator-arm64").join(format!("{name}.app"))).filter(|a| a.is_dir()))
        }
        Kind::Expo | Kind::Reactnative => newest_app(&d.join("ios/build/xcbuild/Build/Products"), "-iphonesimulator"),
        #[cfg(unix)]
        Kind::Flutter => Some(super::build::flutter::app_path(d, true)).filter(|a| a.is_dir()),
        #[cfg(not(unix))]
        Kind::Flutter => Some(d.join("build/ios/iphonesimulator/Runner.app")).filter(|a| a.is_dir()),
        // an iOS device build (converted for the simulator at install)
        Kind::Godot => {
            entries(&shell_native_dir(d, k).join("build/x86sim/Build/Products")).into_iter().filter(|e| e.to_string_lossy().ends_with("-iphoneos")).flat_map(|e| entries(&e)).find(|a| ext_is(a, "app"))
        }
        _ if k.is_shell() => xcode_last_app(&shell_native_dir(d, k)),
        _ if k.is_xcode() => xcode_last_app(d),
        _ => entries(&d.join("xtool")).into_iter().find(|a| ext_is(a, "app")),
    }
}

/// A `key: value` line of xtool.yml
fn yml_value(text: &str, key: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    Some(v.trim().trim_matches('"').trim_matches('\'').to_string()).filter(|v| !v.is_empty())
}

/// The assignments of an xtool.env (shell: KEY=value, quoted, comments, `export`), later ones winning
pub fn env_file(d: &Path) -> std::collections::HashMap<String, String> {
    let text = read(&d.join("xtool.env")).unwrap_or_default();
    shlex::split(&text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|w| {
            let (k, v) = w.split_once('=')?;
            (!k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// An xtool.env setting: the file's (it is sourced after the environment), else the environment's; empty is unset
pub fn env_setting(file: &std::collections::HashMap<String, String>, key: &str) -> Option<String> {
    file.get(key).cloned().or_else(|| std::env::var(key).ok()).filter(|v| !v.is_empty())
}

/// {dir, kind, name, bundle_id, app} of the project in D
pub fn describe(d: &Path) -> Result<Project> {
    let d = crate::strip_win_verbatim_prefix(&d.canonicalize().unwrap_or_else(|_| d.to_path_buf()));
    let Some(k) = kind(&d) else {
        bail!("{}: not an app project (no xtool.yml + Package.swift, pubspec.yaml, net*-ios .csproj, Cargo.toml, Cartfile, project.yml, Project.swift or .xcodeproj)", d.display())
    };
    let (name, bundle_id) = match k {
        Kind::Rust => RustApp::find(&d).map(|r| (r.name, r.bundle_id.unwrap_or_default())).unwrap_or_default(),
        Kind::Dotnet => dotnet_names(&d, &csproj(&d).unwrap_or_default()),
        _ => {
            let y = read(&d.join("xtool.yml")).unwrap_or_default();
            (yml_value(&y, "product").unwrap_or_else(|| d.file_name().unwrap_or_default().to_string_lossy().into_owned()), yml_value(&y, "bundleID").unwrap_or_default())
        }
    };
    let app = last_app(&d, k);
    Ok(Project { dir: d, name, kind: k, bundle_id, app })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("x86sim-project-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn kinds_in_order() {
        let d = tmp("kinds");
        let w = |f: &str, s: &str| std::fs::write(d.join(f), s).unwrap();
        w("Package.swift", "");
        assert_eq!(kind(&d), Some(Kind::Swiftpm));
        std::fs::create_dir(d.join("App.xcodeproj")).unwrap();
        assert_eq!(kind(&d), Some(Kind::Xcodeproj));
        w("Cartfile", "");
        assert_eq!(kind(&d), Some(Kind::Carthage));
        w("Cargo.toml", "[package]\nname = \"hello-rs\"\n[package.metadata.ios]\nbundle-id = \"com.x.h\"\n");
        assert_eq!(kind(&d), Some(Kind::Rust));
        w("package.json", r#"{"dependencies": {"react-native": "1"}}"#);
        assert_eq!(kind(&d), Some(Kind::Reactnative));
        w("xtool.yml", "version: 1\nbundleID: \"com.x.app\"\n");
        let p = describe(&d).unwrap();
        assert_eq!((p.kind, p.name.as_str(), p.bundle_id.as_str()), (Kind::Xtool, d.file_name().unwrap().to_str().unwrap(), "com.x.app"));
        assert_eq!(serde_json::to_string(&Kind::Reactnative).unwrap(), "\"reactnative\"");
        assert_eq!(format!("{:<6}|", Kind::Rust), "rust  |");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rust_names_and_dotnet_tags() {
        let d = tmp("rust");
        std::fs::write(d.join("Cargo.toml"), "[package]\nname = \"dx\"\n").unwrap();
        std::fs::write(d.join("Dioxus.toml"), "[application]\nname = \"Dx App\"\n[bundle]\nidentifier = \"com.dx\"\n").unwrap();
        let r = RustApp::find(&d).unwrap();
        assert_eq!((r.name.as_str(), r.bundle_id.as_deref()), ("Dx App", Some("com.dx")));
        let cs = "<Project><PropertyGroup><TargetFrameworks>net10.0-android;net10.0-ios</TargetFrameworks><AssemblyName> Hi </AssemblyName></PropertyGroup></Project>";
        assert!(targets_ios(cs));
        assert!(!targets_ios("<TargetFramework>net10.0</TargetFramework>"));
        assert_eq!(msbuild_tag(cs, "AssemblyName"), Some("Hi"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn xtool_env() {
        let d = tmp("env");
        std::fs::write(d.join("xtool.env"), "# icons\nexport APP_ICON='My Icon' # x\nEXTENSION_APP_ICONS='W=WIcon\nX=XIcon'\nAPP_ICON=Other\n").unwrap();
        let e = env_file(&d);
        assert_eq!(e["APP_ICON"], "Other");
        assert_eq!(e["EXTENSION_APP_ICONS"], "W=WIcon\nX=XIcon");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The old-vs-new describe oracle: X86SIM_DESCRIBE_CORPUS names a file of dirs, the answers go to its .new
    #[test]
    #[ignore]
    fn describe_corpus() {
        let f = PathBuf::from(std::env::var_os("X86SIM_DESCRIBE_CORPUS").unwrap());
        let out: Vec<String> = std::fs::read_to_string(&f)
            .unwrap()
            .lines()
            .map(|d| match describe(Path::new(d)) {
                Ok(p) => serde_json::to_string(&p).unwrap(),
                Err(e) => serde_json::json!({"dir": d, "error": e.to_string()}).to_string(),
            })
            .collect();
        std::fs::write(f.with_extension("new"), out.join("\n") + "\n").unwrap();
    }
}
