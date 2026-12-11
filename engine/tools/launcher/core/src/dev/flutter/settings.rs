//! A Flutter app's build settings, read as Xcode reads them: the target's settings win over the target's xcconfig,
//! then the project's settings, then the project's xcconfig; $(inherited) is the value one level down. project.pbxproj
//! comes through convert's [`Generator`]. xcconfig files: `//` starts a comment, `$()` is empty, a later assignment
//! wins, a missing `#include?` file is skipped, an include cycle is cut by file, conditional settings (`A[sdk=*]`) are
//! skipped. Also the flavor's scheme and configuration (`flutter build ios --flavor`), the Runner's resources, and the
//! app's Info.plist as an Xcode device build writes it.
use crate::dev::convert::Generator;
use crate::dev::pbxproj;
use crate::exit::Exit;
use anyhow::{bail, Result};
use plist::{Dictionary, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

type Layer = HashMap<String, String>;

pub fn generator(ios: &Path, target: Option<&str>) -> Result<Generator> {
    Generator::new(&ios.join("Runner.xcodeproj").to_string_lossy(), target.map(String::from), None, None, "Release")
}

fn re(p: &str) -> regex_lite::Regex {
    regex_lite::Regex::new(p).unwrap()
}

/// An xcconfig's assignments into `out`, its includes first where they stand; `chain` cuts include cycles
fn read_xcconfig(path: &Path, out: &mut Layer, chain: &[PathBuf]) {
    let path = crate::devlife::realpath(path);
    if chain.contains(&path) || !path.is_file() {
        return;
    }
    let chain = [chain, std::slice::from_ref(&path)].concat();
    static RES: std::sync::OnceLock<(regex_lite::Regex, regex_lite::Regex)> = std::sync::OnceLock::new();
    let (inc, assign) = RES.get_or_init(|| (re(r#"^#include\??\s+"([^"]+)""#), re(r"^(\w+)\s*=\s*(.*)")));
    for line in String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if let Some(m) = inc.captures(line) {
            read_xcconfig(&path.parent().unwrap_or(Path::new("/")).join(&m[1]), out, &chain);
        } else if let Some(m) = assign.captures(line) {
            out.insert(m[1].into(), m[2].replace("$(inherited)", "").replace("$()", "").trim().into());
        }
    }
}

/// $(NAME)s in TEXT, each replaced by LOOKUP(NAME), recursively; a name that refers to itself is empty
pub fn expand(text: &str, lookup: &mut dyn FnMut(&str) -> Result<String>) -> Result<String> {
    fn go(text: &str, lookup: &mut dyn FnMut(&str) -> Result<String>, resolving: &mut Vec<String>) -> Result<String> {
        let (mut out, mut last) = (String::new(), 0);
        static VAR: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
        for c in VAR.get_or_init(|| re(r"\$\((\w+)\)")).captures_iter(text) {
            let (m, name) = (c.get(0).unwrap(), &c[1]);
            out.push_str(&text[last..m.start()]);
            last = m.end();
            if resolving.iter().any(|r| r == name) {
                eprintln!("warning: $({name}) refers to itself; substituting empty");
                continue;
            }
            let v = lookup(name)?;
            resolving.push(name.into());
            out.push_str(&go(&v, lookup, resolving)?);
            resolving.pop();
        }
        out.push_str(&text[last..]);
        Ok(out)
    }
    go(text, lookup, &mut vec![])
}

fn err(msg: String) -> anyhow::Error {
    Exit(1, msg).into()
}

/// The build configuration names of a configuration list
fn configurations(gen: &Generator, owner: &Dictionary) -> Vec<String> {
    gen.configuration_names(pbxproj::str(owner, "buildConfigurationList"))
}

/// A native target by name: application targets first, then extension and test targets
fn find_target<'a>(gen: &'a Generator, name: &str) -> Result<&'a Dictionary> {
    let named = |o: &&Dictionary| pbxproj::str(o, "name") == Some(name);
    if let Some((_, t)) = gen.app_targets().into_iter().find(|(_, o)| named(o)) {
        return Ok(t);
    }
    let all: Vec<&Dictionary> = gen.pbx.of_isa("PBXNativeTarget").map(|(_, o)| o).collect();
    if let Some(t) = all.iter().copied().find(named) {
        return Ok(t);
    }
    let mut have: Vec<&str> = all.iter().map(|o| pbxproj::str(o, "name").unwrap_or("?")).collect();
    have.sort();
    have.dedup();
    Err(err(format!("error: no target named '{name}' (have: {})", if have.is_empty() { "none".into() } else { have.join(", ") })))
}

/// One target's settings in one configuration
pub struct Settings {
    pub builtin: Layer,
    /// lowest precedence first
    layers: Vec<Layer>,
}

impl Settings {
    /// TARGET's settings in CONFIGURATION (matched ignoring case, as Flutter does)
    pub fn new(ios: &Path, configuration: &str, target: &str) -> Result<Settings> {
        let gen = generator(ios, None)?;
        let t = find_target(&gen, target)?;
        let names = configurations(&gen, t);
        let Some(conf) = names.iter().find(|n| n.to_lowercase() == configuration.to_lowercase()).cloned() else {
            bail!(err(format!("error: the {target} target has no '{configuration}' build configuration (it has: {})", if names.is_empty() { "none".into() } else { names.join(", ") })));
        };
        let dir = std::path::absolute(ios)?.to_string_lossy().into_owned();
        let builtin = [("CONFIGURATION", conf.as_str()), ("TARGET_NAME", target), ("PROJECT_DIR", &dir), ("SRCROOT", &dir)].map(|(k, v)| (k.to_string(), v.to_string())).into();
        let mut layers = vec![];
        for owner in [gen.project(), t] {
            for l in gen.config_layers(pbxproj::str(owner, "buildConfigurationList"), Some(&conf)) {
                layers.push(match l {
                    Err(xcconfig) => {
                        let mut out = Layer::new();
                        read_xcconfig(&Path::new(&gen.proj_dir).join(xcconfig), &mut out, &[]);
                        out
                    }
                    Ok(d) => d
                        .iter()
                        .filter_map(|(k, v)| match v {
                            Value::String(s) => Some((k.clone(), s.clone())),
                            Value::Array(a) => Some((k.clone(), a.iter().filter_map(Value::as_string).collect::<Vec<_>>().join(" "))),
                            _ => None,
                        })
                        .collect(),
                });
            }
        }
        Ok(Settings { builtin, layers })
    }

    /// The setting as the highest level that sets it writes it, $(inherited) filled in; None when nothing sets it
    pub fn raw(&self, name: &str) -> Option<String> {
        self.raw_below(name, self.layers.len())
    }

    fn raw_below(&self, name: &str, below: usize) -> Option<String> {
        for i in (0..below).rev() {
            if let Some(v) = self.layers[i].get(name) {
                return Some(if v.contains("$(inherited)") { v.replace("$(inherited)", &self.raw_below(name, i).unwrap_or_default()).trim().to_string() } else { v.clone() });
            }
        }
        self.builtin.get(name).cloned()
    }

    /// The setting with its $(VAR)s expanded ("" when unset; an unset reference is empty, with a warning)
    pub fn value(&self, name: &str) -> String {
        let raw = self.raw(name).unwrap_or_default();
        expand(&raw, &mut |r| {
            if r == name {
                eprintln!("warning: $({r}) refers to itself; substituting empty");
                return Ok(String::new());
            }
            Ok(self.raw(r).unwrap_or_else(|| {
                eprintln!("warning: no value for $({r}) in {name}; substituting empty");
                String::new()
            }))
        })
        .unwrap_or_default()
    }
}

/// The schemes `xcodebuild -list` shows: shared and user ones, or Runner when there are none
pub fn schemes(ios: &Path) -> Vec<String> {
    let proj = ios.join("Runner.xcodeproj");
    let mut dirs = vec![proj.join("xcshareddata/xcschemes")];
    dirs.extend(crate::dev::ship::glob_dir(&proj.join("xcuserdata"), "", ".xcuserdatad").into_iter().map(|d| d.join("xcschemes")));
    let mut v: Vec<String> = dirs.iter().flat_map(|d| crate::dev::ship::glob_dir(d, "", ".xcscheme")).map(|f| f.file_stem().unwrap().to_string_lossy().into_owned()).collect();
    v.sort();
    v.dedup();
    if v.is_empty() {
        v.push("Runner".into());
    }
    v
}

/// (configuration, scheme) as flutter_tools picks them for a build in MODE (Release, Debug) with --flavor: the scheme is
/// the flavor in sentence case, else the one scheme equal to it ignoring case; the configuration is <MODE>-<scheme>
/// ignoring case, else the one whose name holds both the mode and the scheme. Where Flutter falls back to the plain
/// configuration with a warning, this stops: the flavor's settings would be lost.
pub fn flavor_configuration(ios: &Path, flavor: &str, mode: &str) -> Result<(String, String)> {
    let names = schemes(ios);
    let mut c = flavor.chars();
    let expected: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
    let found: Vec<&String> =
        if names.contains(&expected) { names.iter().filter(|n| **n == expected).collect() } else { names.iter().filter(|n| n.to_lowercase() == expected.to_lowercase()).collect() };
    let [scheme] = found[..] else {
        bail!(err(format!("error: no scheme for FLAVOR={flavor} (Flutter looks for '{expected}', ignoring case); the Xcode project defines schemes: {}", names.join(", "))));
    };
    let gen = generator(ios, Some("Runner"))?;
    let configs = configurations(&gen, gen.project());
    let (s, m) = (scheme.to_lowercase(), mode.to_lowercase());
    let want = format!("{m}-{s}");
    let mut found: Vec<&String> = configs.iter().filter(|c| c.to_lowercase() == want).collect();
    if found.is_empty() {
        found = configs.iter().filter(|c| c.to_lowercase().contains(&m) && c.to_lowercase().contains(&s)).collect();
    }
    match found[..] {
        [one] => Ok((one.clone(), scheme.clone())),
        _ => bail!(err(format!(
            "error: {} {mode} build configuration for scheme {scheme} (Flutter looks for {mode}-{scheme}, then one name with both '{m}' and '{scheme}' in it, ignoring case): {}; the Xcode project defines schemes: {}",
            if found.is_empty() { "no" } else { "more than one" },
            if found.is_empty() { configs.join(", ") } else { found.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ") },
            names.join(", ")
        ))),
    }
}

/// Every file the Runner target's Copy Bundle Resources phase lists, relative to the ios dir (a localized one under
/// its X.lproj), storyboards and asset catalogs included
pub fn resources(ios: &Path) -> Result<Vec<String>> {
    let gen = generator(ios, Some("Runner"))?;
    let (_, t) = gen.pick_target()?;
    Ok(gen.phase_files(t, "PBXResourcesBuildPhase").into_iter().map(|(_, p)| p).collect())
}

/// What the build stamps into the app's Info.plist
pub struct InfoKeys<'a> {
    pub bundle_id: &'a str,
    pub build_name: &'a str,
    pub build_number: &'a str,
    pub min_ios: &'a str,
    pub sdk: &'a Path,
    /// device families, e.g. "1,2"
    pub families: &'a str,
    pub configuration: &'a str,
    /// a simulator build (iPhoneSimulator platform keys) rather than a device one
    pub simulator: bool,
}

/// The app's final Info.plist as an Xcode device (or, with `simulator`, simulator) build writes it: SRC with Flutter's $(VAR)s and the Runner's build
/// settings (IOS's project, the configuration's xcconfig and its includes) expanded, ICON's keys (actool's partial
/// plist) merged, the platform and toolchain keys added; written binary to OUT
pub fn info_plist(ios: &Path, src: &Path, icon: &Path, out: &Path, k: &InfoKeys) -> Result<()> {
    let fixed: HashMap<&str, &str> = [
        ("DEVELOPMENT_LANGUAGE", "en"),
        ("EXECUTABLE_NAME", "Runner"),
        ("PRODUCT_NAME", "Runner"),
        ("PRODUCT_MODULE_NAME", "Runner"),
        ("PRODUCT_BUNDLE_IDENTIFIER", k.bundle_id),
        ("FLUTTER_BUILD_NAME", k.build_name),
        ("FLUTTER_BUILD_NUMBER", k.build_number),
        ("MARKETING_VERSION", k.build_name),
        ("CURRENT_PROJECT_VERSION", k.build_number),
    ]
    .into();
    let settings = Settings::new(ios, k.configuration, "Runner")?;
    let mut lookup = |name: &str| -> Result<String> {
        Ok(fixed.get(name).map(|v| v.to_string()).unwrap_or_else(|| {
            let v = settings.raw(name).unwrap_or_default();
            if v.is_empty() {
                eprintln!("warning: no value for $({name}); substituting empty");
            }
            v
        }))
    };
    let mut info = expand_value(Value::from_file(src)?, &mut |s| expand(s, &mut lookup))?.into_dictionary().unwrap_or_default();
    info.extend(crate::dev::ship::dict(icon)?);
    let sdk_version = sdk_version(k.sdk)?;
    let sdk_build = crate::dev::ship::dict(&k.sdk.join("System/Library/CoreServices/SystemVersion.plist"))?.get("ProductBuildVersion").cloned().unwrap_or(Value::from(""));
    let s = |v: &str| Value::from(v);
    let (platform, plat) = if k.simulator { ("iPhoneSimulator", "iphonesimulator") } else { ("iPhoneOS", "iphoneos") };
    for (key, v) in [
        ("CFBundleSupportedPlatforms", Value::Array(vec![s(platform)])),
        ("DTCompiler", s("com.apple.compilers.llvm.clang.1_0")),
        ("DTPlatformName", s(plat)),
        ("DTPlatformVersion", s(&sdk_version)),
        ("DTPlatformBuild", sdk_build.clone()),
        ("DTSDKName", s(&format!("{plat}{sdk_version}"))),
        ("DTSDKBuild", sdk_build),
        ("MinimumOSVersion", s(k.min_ios)),
        ("UIDeviceFamily", Value::Array(k.families.split(',').map(|f| f.trim().parse::<i64>().map(Value::from)).collect::<Result<_, _>>()?)),
    ] {
        info.insert(key.into(), v);
    }
    // a device build requires arm64 (Xcode adds it for the device SDK only)
    if !k.simulator {
        info.insert("UIRequiredDeviceCapabilities".into(), Value::Array(vec![s("arm64")]));
    }
    // DTXcode / DTXcodeBuild: the Xcode the SDK was built from (setup keeps its version.plist beside the SDK cache)
    if let Some(p) = crate::dev::ship::glob_dir(&crate::dev::home().join(".cache/xtool"), "darwin-", ".xtoolsdk.version.plist").last() {
        let v = crate::dev::ship::dict(p)?;
        let get = |k: &str| v.get(k).and_then(Value::as_string).unwrap_or_default().to_string();
        let mut parts: Vec<String> = get("CFBundleShortVersionString").split('.').map(String::from).collect();
        parts.resize(3.max(parts.len()), "0".into());
        info.insert("DTXcode".into(), s(&format!("{:02}{}{}", parts[0].parse::<u32>()?, parts[1], parts[2])));
        info.insert("DTXcodeBuild".into(), s(&get("ProductBuildVersion")));
    }
    crate::dev::ship::write_binary(out, info)
}

/// The Version an SDK's SDKSettings.json names
pub fn sdk_version(sdk: &Path) -> Result<String> {
    let p = sdk.join("SDKSettings.json");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?)?;
    Ok(v["Version"].as_str().ok_or_else(|| anyhow::anyhow!("{} has no Version", p.display()))?.to_string())
}

/// Every string in V (nested ones too) through F
pub fn expand_value(v: Value, f: &mut dyn FnMut(&str) -> Result<String>) -> Result<Value> {
    Ok(match v {
        Value::String(s) => Value::String(f(&s)?),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| expand_value(x, f)).collect::<Result<_>>()?),
        Value::Dictionary(d) => Value::Dictionary(d.into_iter().map(|(k, x)| Ok((k, expand_value(x, f)?))).collect::<Result<_>>()?),
        v => v,
    })
}
