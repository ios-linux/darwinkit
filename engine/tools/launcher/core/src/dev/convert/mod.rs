//! `x86sim dev convert APP.xcodeproj`: an Xcode project as an xtool package, written into an adapter directory
//! (default <project dir>/omarchy-xtool):
//!   Package.swift   the app target (and the app extensions it embeds) for SwiftPM
//!   xtool.yml       bundleID, product, infoPath, extensions
//!   xtool.env       the icon settings the xtool build's app icon step reads (APP_ICON, ALTERNATE_APP_ICONS, ...)
//!   Info.plist      the target's Info.plist with its $(SETTING) placeholders resolved (INFOPLIST_KEY_* merged when
//!                   GENERATE_INFOPLIST_FILE = YES); <Extension>-Info.plist for each extension
//!   Sources/<T>/    symlinks to the target's sources and resources; Generated/ holds the intent definitions' Swift
//! Reads project.pbxproj (pbxproj.rs) and the xcconfig files of one configuration (default Release). What it cannot
//! carry over (CocoaPods, ObjC sources, run-script phases, unmapped settings, Interface Builder files ibtool cannot
//! compile) is one "warning:" line each. From omarchy-apple-dev's xcodeproj2xtool.py; its files are what SwiftPM,
//! xtool and the build read, so they are the same bytes. Flutter's extension and settings readers use [`Generator`].

/// A regular expression compiled once
macro_rules! re {
    ($r:expr) => {{
        static R: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| regex_lite::Regex::new($r).unwrap());
        &*R
    }};
}

mod assets;
mod info;
mod packages;
mod plan;

use super::pbxproj::{self, Pbxproj};
use super::py::{repr_list, repr_opt, repr_str};
pub(crate) use super::xcbuild::path::relpath;
use super::xcbuild::path::{abspath, basename, dirname, join, normpath, quote};
use crate::exit::fail;
use anyhow::{Context, Result};
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::path::Path;
use std::sync::OnceLock;

/// One layer of build settings (an xcconfig file's or a configuration's buildSettings), in its order
pub type Layer = IndexMap<String, String>;

/// A line of the conversion's output: stdout (the APP_ICON / wrote lines) or stderr (warnings)
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Out(String),
    Err(String),
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Platform {
    #[default]
    Ios,
    Macos,
}

impl Platform {
    /// (deployment target setting, SwiftPM platform, default deployment target, the version from which Xcode turns
    /// SWIFT_ENABLE_BARE_SLASH_REGEX on when unset)
    fn spec(self) -> (&'static str, &'static str, &'static str, (u32, u32)) {
        match self {
            Platform::Ios => ("IPHONEOS_DEPLOYMENT_TARGET", ".iOS", "17.0", (16, 0)),
            Platform::Macos => ("MACOSX_DEPLOYMENT_TARGET", ".macOS", "14.0", (13, 0)),
        }
    }
}

#[derive(clap::Parser)]
#[command(name = "x86sim dev convert", about = "An Xcode project as an xtool package (Package.swift, xtool.yml, Info.plist, Sources/ symlinks)")]
struct Args {
    /// path/to/App.xcodeproj
    project: String,
    /// the application target, when the project has several
    #[arg(long)]
    target: Option<String>,
    /// the adapter directory (default: <project dir>/omarchy-xtool)
    #[arg(long)]
    out: Option<String>,
    /// the build configuration whose settings the adapter takes: bundle ID, Info.plist values, compilation conditions
    #[arg(long, value_name = "NAME", default_value = "Release")]
    configuration: String,
    /// the app's bundleID; each extension's is rebased (one that starts with the app's original ID keeps its suffix,
    /// the rest get "." + the product name without spaces)
    #[arg(long, value_name = "ID")]
    bundle_id: Option<String>,
}

/// `x86sim dev convert ARGS`: the output lines, and how it ended (an error keeps its exit status: 2 for usage)
pub fn main(args: &[String]) -> (Vec<Line>, Result<()>) {
    let a: Args = match crate::exit::parse("x86sim dev convert", args) {
        Ok(a) => a,
        Err(e) => return (vec![], Err(e)),
    };
    if !a.project.ends_with(".xcodeproj") || !Path::new(&a.project).join("project.pbxproj").is_file() {
        return (vec![], Err(fail(2, format!("{} is not an .xcodeproj directory", a.project))));
    }
    match Generator::new(&a.project, a.target, a.out, a.bundle_id, &a.configuration) {
        Ok(g) => {
            let r = g.run();
            (g.st.into_inner().lines, r)
        }
        Err(e) => (vec![], Err(e)),
    }
}

/// The CLI: prints the lines, returns the exit status
pub fn cli(args: &[String]) -> i32 {
    let (lines, r) = main(args);
    for l in lines {
        match l {
            Line::Out(s) => println!("{s}"),
            Line::Err(s) => eprintln!("{s}"),
        }
    }
    crate::exit::report(r.map(|_| 0))
}

#[derive(Default)]
struct State {
    warnings: Vec<String>,
    lines: Vec<Line>,
    alternate_icon_names: Vec<String>,
    extension_icons: BTreeMap<String, String>,
    closures: HashMap<(String, String), Vec<String>>,
    discovered: Option<IndexMap<String, String>>,
}

pub struct Generator {
    pub proj_path: String,
    /// the project's directory, absolute
    pub proj_dir: String,
    pub pbx: Pbxproj,
    pub out_dir: String,
    target_name: Option<String>,
    forced_bundle_id: Option<String>,
    /// the configuration whose settings every lookup reads
    pub configuration: String,
    pub platform: std::cell::Cell<Platform>,
    /// PBXGroup child -> its group
    parents: HashMap<String, String>,
    st: RefCell<State>,
}

fn empty() -> &'static Dictionary {
    static E: OnceLock<Dictionary> = OnceLock::new();
    E.get_or_init(Dictionary::new)
}

/// A string field, None when missing or empty
pub fn nz<'a>(o: &'a Dictionary, k: &str) -> Option<&'a str> {
    pbxproj::str(o, k).filter(|s| !s.is_empty())
}

/// The strings of an array field (object ids, exceptions, ...)
pub fn ids<'a>(o: &'a Dictionary, k: &str) -> Vec<&'a str> {
    o.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_string).collect()
}

/// Xcode's $(PRODUCT_NAME:c99extidentifier), PRODUCT_MODULE_NAME's default: non-C99 characters become _, a leading
/// digit gets a _ before it
pub fn c99_identifier(name: &str) -> String {
    let id: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if id.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{id}")
    } else {
        id
    }
}

/// A Swift string literal
pub fn sw_sy(v: &str) -> String {
    let mut o = String::from("\"");
    for c in v.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{{{:x}}}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub(crate) fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

pub(crate) fn is_dir(p: &str) -> bool {
    Path::new(p).is_dir()
}

fn lexists(p: &str) -> bool {
    Path::new(p).symlink_metadata().is_ok()
}

fn mkdirs(p: &str) -> Result<()> {
    std::fs::create_dir_all(p).with_context(|| format!("creating {p}"))
}

/// A directory's entries, sorted
pub(crate) fn listdir(p: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// os.walk: (dir, subdirs, files) top down in the directory's own order, symlinked dirs listed but not entered;
/// Called with each directory, its subdirectories and its files
pub(crate) type Visit<'a> = dyn FnMut(&str, &[String], &[String]) + 'a;

/// `enter` prunes the subdirs to walk into
pub(crate) fn walk(root: &str, enter: &mut dyn FnMut(&str, &str) -> bool, f: &mut Visit) {
    let (mut dirs, mut files) = (vec![], vec![]);
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.path().is_dir() {
            dirs.push((name, e.file_type().is_ok_and(|t| t.is_symlink())));
        } else {
            files.push(name);
        }
    }
    let names: Vec<String> = dirs.iter().map(|d| d.0.clone()).collect();
    f(root, &names, &files);
    for (d, link) in dirs {
        if !link && enter(root, &d) {
            walk(&join(root, &d), enter, f);
        }
    }
}

/// Every file below a directory
pub(crate) fn walk_files(root: &str) -> Vec<String> {
    let mut out = vec![];
    walk(root, &mut |_, _| true, &mut |b, _, fs| out.extend(fs.iter().map(|f| join(b, f))));
    out
}

fn load_xcconfig(path: &str, seen: &mut Vec<String>) -> Layer {
    let path = normpath(path);
    let mut out = Layer::new();
    if !Path::new(&path).is_file() || seen.contains(&path) {
        return out;
    }
    seen.push(path.clone());
    let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).into_owned();
    let include = re!(r#"^#include\??\s+"([^"]+)""#);
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if let Some(m) = include.captures(line) {
            out.extend(load_xcconfig(&join(dirname(&path), &m[1]), seen));
        } else if !line.starts_with('#') {
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let mut v = v.trim().trim_end_matches(';').trim().to_string();
                if v.contains("$(inherited)") || v.contains("${inherited}") {
                    if let Some(prev) = out.get(k) {
                        v = v.replace("$(inherited)", prev).replace("${inherited}", prev).trim().to_string();
                    }
                }
                out.insert(k.into(), v);
            }
        }
    }
    out
}

/// A configuration's buildSettings as a layer (a list setting's items joined with spaces, as Xcode reads it)
fn settings_layer(d: &Dictionary) -> Layer {
    d.iter()
        .filter_map(|(k, v)| match v {
            Value::String(s) => Some((k.clone(), s.clone())),
            Value::Array(a) => Some((k.clone(), a.iter().filter_map(Value::as_string).collect::<Vec<_>>().join(" "))),
            _ => None,
        })
        .collect()
}

fn platform_of(layers: &[Layer]) -> Platform {
    let p = setting(layers, "SUPPORTED_PLATFORMS").or_else(|| setting(layers, "SDKROOT")).unwrap_or_default();
    if p.contains("macosx") && !p.contains("iphoneos") {
        Platform::Macos
    } else {
        Platform::Ios
    }
}

/// Resolves `$(inherited)` / `${inherited}` within `val` by recursively consulting lower-precedence `lower` layers for `key`.
fn resolve_inherited(val: &str, key: &str, lower: &[Layer], depth: usize) -> String {
    if depth > 10 || (!val.contains("$(inherited)") && !val.contains("${inherited}")) {
        return val.to_string();
    }
    let inherited = setting_with_depth(lower, key, depth + 1).unwrap_or_default();
    val.replace("$(inherited)", &inherited).replace("${inherited}", &inherited).trim().to_string()
}

fn setting_with_depth(layers: &[Layer], key: &str, depth: usize) -> Option<String> {
    for (idx, l) in layers.iter().enumerate() {
        if let Some(v) = l.get(key).filter(|v| !v.is_empty()) {
            let resolved = resolve_inherited(v, key, &layers[idx + 1..], depth);
            if !resolved.is_empty() {
                return Some(resolved);
            }
        }
    }
    None
}

/// A setting from the highest-precedence layer that has it (non-empty), expanding `$(inherited)` across lower layers
pub fn setting(layers: &[Layer], key: &str) -> Option<String> {
    setting_with_depth(layers, key, 0)
}

/// $(NAME) references expanded from the layers (highest-precedence first; $(inherited) inherits from lower layers of the enclosing key, else empty; unknown ones stay)
pub fn expand(value: &str, layers: &[Layer]) -> String {
    fn go(v: &str, layers: &[Layer], ctx: Option<(&str, usize)>, depth: usize, re: &regex_lite::Regex) -> String {
        if depth > 10 || !v.contains("$(") {
            return v.to_string();
        }
        re.replace_all(v, |c: &regex_lite::Captures| match &c[1] {
            "inherited" => match ctx {
                Some((key, layer_idx)) => layers[layer_idx + 1..]
                    .iter()
                    .enumerate()
                    .find_map(|(rel, l)| l.get(key).filter(|x| !x.is_empty()).map(|x| (layer_idx + 1 + rel, x)))
                    .map_or_else(String::new, |(next_idx, x)| go(x, layers, Some((key, next_idx)), depth + 1, re)),
                None => String::new(),
            },
            n => layers
                .iter()
                .enumerate()
                .find_map(|(idx, l)| l.get(n).map(|x| (idx, x)))
                .map_or_else(|| c[0].to_string(), |(idx, x)| go(x, layers, Some((n, idx)), depth + 1, re)),
        })
        .into_owned()
    }
    go(value, layers, None, 0, placeholder())
}

fn placeholder() -> &'static regex_lite::Regex {
    re!(r"\$\(([^)]+)\)")
}

/// A $(...) reference, an empty one too
fn unresolved() -> &'static regex_lite::Regex {
    re!(r"\$\([^)]*\)")
}

impl Generator {
    pub fn new(proj_path: &str, target: Option<String>, out: Option<String>, bundle_id: Option<String>, configuration: &str) -> Result<Generator> {
        let pbx = pbxproj::read(&Path::new(proj_path).join("project.pbxproj"))?;
        let proj_dir = dirname(&abspath(proj_path)).to_string();
        let mut parents = HashMap::new();
        for (id, g) in pbx.of_isa("PBXGroup") {
            for c in ids(g, "children") {
                parents.insert(c.to_string(), id.to_string());
            }
        }
        Ok(Generator {
            proj_path: proj_path.into(),
            out_dir: out.unwrap_or_else(|| join(&proj_dir, "omarchy-xtool")),
            proj_dir,
            pbx,
            target_name: target,
            forced_bundle_id: bundle_id,
            configuration: configuration.into(),
            platform: Default::default(),
            parents,
            st: Default::default(),
        })
    }

    pub fn warn(&self, msg: impl AsRef<str>) {
        let line = format!("warning: {}", msg.as_ref());
        let w = &mut self.st.borrow_mut().warnings;
        if !w.contains(&line) {
            w.push(line);
        }
    }

    pub fn warnings(&self) -> Vec<String> {
        self.st.borrow().warnings.clone()
    }

    fn say(&self, l: Line) {
        self.st.borrow_mut().lines.push(l);
    }

    pub fn obj(&self, id: &str) -> &Dictionary {
        self.pbx.object(id).unwrap_or(empty())
    }

    /// The PBXProject
    pub fn project(&self) -> &Dictionary {
        self.pbx.root().unwrap_or(empty())
    }

    fn proj(&self, rel: &str) -> String {
        join(&self.proj_dir, rel)
    }

    /// A project-relative path as seen from the adapter directory
    fn path_from_out(&self, rel: &str) -> String {
        relpath(&self.proj(rel), &self.out_dir)
    }

    // -- settings

    /// One configuration of a configuration list, lowest-precedence first (matching `dev::flutter::settings`):
    /// its xcconfig's project-relative path (`Err`, when it has one), then its buildSettings (`Ok`).
    pub fn config_layers(&self, list_id: Option<&str>, config: Option<&str>) -> Vec<std::result::Result<&Dictionary, String>> {
        let config = config.unwrap_or(&self.configuration);
        let mut out = vec![];
        for id in ids(self.obj(list_id.unwrap_or_default()), "buildConfigurations") {
            let c = self.obj(id);
            if pbxproj::str(c, "name") != Some(config) {
                continue;
            }
            if let Some(base) = nz(c, "baseConfigurationReference") {
                out.push(Err(self.ref_path(base).unwrap_or_default()));
            } else if let (Some(anchor), Some(rel)) = (nz(c, "baseConfigurationReferenceAnchor"), nz(c, "baseConfigurationReferenceRelativePath")) {
                out.push(Err(join(pbxproj::str(self.obj(anchor), "path").unwrap_or_default(), rel)));
            }
            out.push(Ok(c.get("buildSettings").and_then(Value::as_dictionary).unwrap_or(empty())));
            break;
        }
        out.retain(|l| match l {
            Ok(d) => !d.is_empty(),
            Err(p) => !p.is_empty(),
        });
        out
    }

    /// One configuration's settings layers in highest-precedence-first order: buildSettings before xcconfig.
    fn config_settings(&self, list_id: Option<&str>) -> Vec<Layer> {
        self.config_layers(list_id, None)
            .into_iter()
            .rev()
            .map(|l| match l {
                Ok(d) => settings_layer(d),
                Err(p) => load_xcconfig(&self.proj(&p), &mut vec![]),
            })
            .collect()
    }

    /// A target's settings layers in Xcode precedence order (highest first): target buildSettings, target xcconfig,
    /// project buildSettings, project xcconfig.
    pub fn target_merged(&self, target: &Dictionary) -> Vec<Layer> {
        let mut l = self.config_settings(nz(target, "buildConfigurationList"));
        l.extend(self.config_settings(nz(self.project(), "buildConfigurationList")));
        l
    }

    pub fn configuration_names(&self, list_id: Option<&str>) -> Vec<String> {
        ids(self.obj(list_id.unwrap_or_default()), "buildConfigurations").into_iter().map(|c| pbxproj::str(self.obj(c), "name").unwrap_or_default().to_string()).collect()
    }

    // -- targets

    pub fn app_targets(&self) -> Vec<(&str, &Dictionary)> {
        self.pbx.of_isa("PBXNativeTarget").filter(|(_, o)| pbxproj::str(o, "productType") == Some("com.apple.product-type.application")).collect()
    }

    pub fn pick_target(&self) -> Result<(&str, &Dictionary)> {
        let apps = self.app_targets();
        let name = |o: &Dictionary| pbxproj::str(o, "name").unwrap_or_default().to_string();
        if let Some(t) = &self.target_name {
            let have: Vec<String> = apps.iter().map(|(_, o)| name(o)).collect();
            return apps
                .into_iter()
                .find(|(_, o)| pbxproj::str(o, "name") == Some(t))
                .ok_or_else(|| fail(1, format!("error: no application target named {} (have: {})", repr_str(t), if have.is_empty() { "none".into() } else { have.join(", ") })));
        }
        let mut ios: Vec<_> = apps.iter().copied().filter(|(_, o)| platform_of(&self.target_merged(o)) == Platform::Ios).collect();
        if ios.len() == 1 {
            return Ok(ios[0]);
        }
        if ios.is_empty() {
            ios = apps;
            self.warn("no target declares an iOS platform; pick with --target");
        }
        match ios[..] {
            [] => Err(fail(1, "error: no application target")),
            [one] => Ok(one),
            _ => Err(fail(1, format!("error: pass --target NAME; application targets: {}", ios.iter().map(|(_, o)| name(o)).collect::<Vec<_>>().join(", ")))),
        }
    }

    /// The app-extension targets the app embeds
    pub fn extension_targets(&self, app_id: &str) -> Vec<(&str, &Dictionary)> {
        let mut out: Vec<(&str, &Dictionary)> = vec![];
        for dep in ids(self.obj(app_id), "dependencies") {
            let d = self.obj(dep);
            let Some(tid) = nz(d, "target").or_else(|| nz(self.obj(nz(d, "targetProxy").unwrap_or_default()), "remoteGlobalIDString")) else { continue };
            let t = self.obj(tid);
            if pbxproj::str(t, "isa") == Some("PBXNativeTarget") && pbxproj::str(t, "productType").unwrap_or_default().ends_with("app-extension") && !out.iter().any(|(i, _)| *i == tid) {
                out.push((tid, t));
            }
        }
        out
    }

    // -- file references

    /// The project-relative path of a group-rooted file reference, through its groups; None for other references
    pub fn ref_path(&self, id: &str) -> Option<String> {
        let o = self.obj(id);
        let path = nz(o, "path")?;
        if pbxproj::str(o, "isa") != Some("PBXFileReference") || pbxproj::str(o, "sourceTree").unwrap_or("<group>") != "<group>" {
            return None;
        }
        Some(self.under_groups(path, self.parents.get(id)))
    }

    /// `path` below the group `from` and its parent groups
    fn under_groups<'a>(&'a self, path: &str, mut cur: Option<&'a String>) -> String {
        let mut parts = vec![path.to_string()];
        let mut seen = vec![];
        while let Some(g) = cur.filter(|g| !seen.contains(g)) {
            seen.push(g);
            if let Some(p) = nz(self.obj(g), "path") {
                parts.push(p.into());
            }
            cur = self.parents.get(g);
        }
        parts.iter().rev().fold(String::new(), |a, p| join(&a, p))
    }

    /// The (reference id, project-relative path) of a target's build phase files of one isa; a variant group gives
    /// its localized files. Warns about run-script phases.
    pub fn phase_files(&self, target: &Dictionary, isa: &str) -> Vec<(String, String)> {
        let mut out = vec![];
        for pid in ids(target, "buildPhases") {
            let ph = self.obj(pid);
            let pisa = pbxproj::str(ph, "isa");
            if pisa == Some("PBXShellScriptBuildPhase") {
                self.warn(format!("run-script phase {} not supported (Xcode-only codegen); check what it does", repr_str(pbxproj::str(ph, "name").unwrap_or(pid))));
            }
            if pisa != Some(isa) {
                continue;
            }
            for bf in ids(ph, "files") {
                let Some(r) = nz(self.obj(bf), "fileRef") else { continue };
                let ro = self.obj(r);
                if pbxproj::str(ro, "isa") == Some("PBXVariantGroup") {
                    if pbxproj::str(ro, "sourceTree").unwrap_or("<group>") != "<group>" {
                        continue;
                    }
                    for c in ids(ro, "children") {
                        let co = self.obj(c);
                        if let (Some(p), Some("PBXFileReference"), "<group>") = (nz(co, "path"), pbxproj::str(co, "isa"), pbxproj::str(co, "sourceTree").unwrap_or("<group>")) {
                            out.push((c.to_string(), self.under_groups(p, self.parents.get(r))));
                        }
                    }
                } else if let Some(p) = self.ref_path(r) {
                    out.push((r.to_string(), p));
                }
            }
        }
        out
    }

    /// The project-relative directory of a synchronized folder, through its groups
    pub fn synced_group_path(&self, id: &str) -> Option<String> {
        let g = self.obj(id);
        let base = nz(g, "path").or(nz(g, "name"))?;
        Some(self.under_groups(base, self.parents.get(id)))
    }

    // -- the adapter

    pub fn run(&self) -> Result<()> {
        let (target_id, target) = self.pick_target()?;
        let name = pbxproj::str(target, "name").unwrap_or_default();
        let names = self.configuration_names(nz(target, "buildConfigurationList"));
        if !names.contains(&self.configuration) {
            return Err(fail(
                1,
                format!("error: target {} has no configuration {} (have: {})", repr_str(name), repr_str(&self.configuration), if names.is_empty() { "none".into() } else { names.join(", ") }),
            ));
        }
        let layers = self.target_merged(target);
        self.platform.set(platform_of(&layers));
        let dev_region = nz(self.project(), "developmentRegion");
        let embedded = self.warn_unselected_targets(target_id, name);
        if exists(&join(&self.out_dir, "Package.swift")) || exists(&join(&self.out_dir, "xtool.yml")) {
            return Err(fail(1, format!("error: {} already holds an adapter; pass --out to write elsewhere", self.out_dir)));
        }

        let plan = self.plan_target_files(target_id, target)?;
        let resources = self.dedupe_resources(plan.resources);
        let (mut packages, products) = self.plan_packages(target, &plan.swift);
        let swift = self.swift_settings(&layers);
        mkdirs(&join(&self.out_dir, &format!("Sources/{name}")))?;
        self.materialize(&plan.symlinks)?;
        let mut symlinks = plan.symlinks.len();
        let app_info = self.target_infoplan(&layers, name, dev_region, false)?;
        let app_info_path = self.write_bundle_plist(name, app_info.as_ref(), false)?;
        if let Some(e) = setting(&layers, "CODE_SIGN_ENTITLEMENTS") {
            self.warn(format!("CODE_SIGN_ENTITLEMENTS {} not wired (xtool dev signs without entitlements; ship.sh signs with its own)", repr_str(&e)));
        }

        let mut extensions = vec![];
        let mut seen = packages.clone();
        for (id, ext) in embedded {
            if let Some((entry, n)) = self.plan_extension(id, ext, &layers, dev_region, &mut packages, &mut seen)? {
                symlinks += n;
                extensions.push(entry);
            }
        }
        let app = Ext { name: name.into(), products, excludes: plan.excludes, resources, swift, bundle_id: String::new(), info_path: String::new() };
        self.write_manifest(&app, &layers, &packages, &extensions)?;
        self.write_asset_symbol_extensions(name, &layers, &app.resources)?;
        let mut bundle = self.bundle_id(&layers);
        if let Some(forced) = &self.forced_bundle_id {
            for e in &mut extensions {
                e.bundle_id = match e.bundle_id.strip_prefix(bundle.as_str()).filter(|s| !s.is_empty()) {
                    Some(rest) => format!("{forced}{rest}"),
                    None => format!("{forced}.{}", e.name.replace(' ', "")),
                };
            }
            bundle = forced.clone();
        }
        self.write_xtool_yml(name, &bundle, app_info_path.as_deref(), &extensions)?;

        let icon = setting(&layers, "ASSETCATALOG_COMPILER_APPICON_NAME").unwrap_or_else(|| "AppIcon".into());
        // Icon Composer .icon assets: the build's app icon step compiles them from links in the adapter's root
        let icon_linked = self.link_app_icon(target, &icon)?;
        let alternates = self.link_alternate_icons(target, &layers, &icon)?;
        self.say(Line::Out(format!("APP_ICON={icon}   # pass to ship.sh")));
        self.write_xtool_env(&layers, &icon)?;
        for w in self.warnings() {
            self.say(Line::Err(w));
        }
        self.write_bsp()?;
        self.say(Line::Out(format!(
            "wrote {} (Package.swift, xtool.yml, xtool.env, {symlinks} symlinks under Sources/, {} extensions{}{})",
            self.out_dir,
            extensions.len(),
            if icon_linked { ", app icon" } else { "" },
            if alternates > 0 { format!(", {alternates} alternate icon dirs") } else { String::new() }
        )));
        Ok(())
    }

    /// Skipped targets and extensions (warnings); the extensions the app embeds
    fn warn_unselected_targets(&self, target_id: &str, name: &str) -> Vec<(&str, &Dictionary)> {
        if Path::new(&self.proj("Podfile")).is_file() {
            self.warn("Podfile found; CocoaPods dependencies are not converted");
        }
        let others: Vec<String> = self
            .app_targets()
            .into_iter()
            .filter(|(i, _)| *i != target_id)
            .map(|(_, o)| format!("{} ({})", pbxproj::str(o, "name").unwrap_or_default(), pbxproj::str(o, "productType").unwrap_or_default().rsplit('.').next().unwrap_or_default()))
            .collect();
        if !others.is_empty() {
            self.warn(format!("skipping non-selected application targets: {}", others.join(", ")));
        }
        let embedded = self.extension_targets(target_id);
        let rest: Vec<&str> = self
            .pbx
            .of_isa("PBXNativeTarget")
            .filter(|(i, o)| pbxproj::str(o, "productType").unwrap_or_default().ends_with("app-extension") && !embedded.iter().any(|(e, _)| e == i))
            .map(|(_, o)| pbxproj::str(o, "name").unwrap_or_default())
            .collect();
        if !rest.is_empty() {
            self.warn(format!("app extensions not embedded in {name} are not converted: {}", rest.join(", ")));
        }
        embedded
    }

    fn plan_extension(&self, id: &str, ext: &Dictionary, app_layers: &[Layer], dev_region: Option<&str>, packages: &mut Vec<String>, seen: &mut Vec<String>) -> Result<Option<(Ext, usize)>> {
        let name = pbxproj::str(ext, "name").unwrap_or_default();
        let layers = self.target_merged(ext);
        let plan = self.plan_target_files(id, ext)?;
        if plan.swift.is_empty() {
            self.warn(format!("extension {name} has no Swift sources; skipped"));
            return Ok(None);
        }
        let resources = self.dedupe_resources(plan.resources);
        // package declarations are the manifest's, product dependencies each target's own
        let (pkgs, products) = self.plan_packages(ext, &plan.swift);
        let new: Vec<String> = pkgs.into_iter().filter(|p| !seen.contains(p)).collect();
        seen.extend(new.iter().cloned());
        packages.extend(new);
        mkdirs(&join(&self.out_dir, &format!("Sources/{name}")))?;
        self.materialize(&plan.symlinks)?;
        let info = self.target_infoplan(&layers, name, dev_region, true)?;
        let info_path = self.write_bundle_plist(name, info.as_ref(), true)?.unwrap_or_default();
        let dt = self.platform.get().spec().0;
        if let (Some(e), Some(a)) = (setting(&layers, dt), setting(app_layers, dt)) {
            if expand(&e, &layers) != expand(&a, app_layers) {
                self.warn(format!("extension {name} deployment target {e} differs from the app's {a}; xtool applies one platform to the whole package (the app's)"));
            }
        }
        if let Some(e) = setting(&layers, "CODE_SIGN_ENTITLEMENTS") {
            self.warn(format!("{name}: CODE_SIGN_ENTITLEMENTS {} not wired (xtool dev signs without entitlements; ship.sh signs with its own)", repr_str(&e)));
        }
        if let Some(icon) = setting(&layers, "ASSETCATALOG_COMPILER_APPICON_NAME") {
            self.st.borrow_mut().extension_icons.insert(name.into(), icon);
        }
        let swift = self.swift_settings(&layers);
        let entry = Ext { name: name.into(), products, excludes: plan.excludes, resources, swift, bundle_id: self.bundle_id(&layers), info_path };
        Ok(Some((entry, plan.symlinks.len())))
    }

    pub fn bundle_id(&self, layers: &[Layer]) -> String {
        let Some(raw) = setting(layers, "PRODUCT_BUNDLE_IDENTIFIER") else {
            self.warn("no PRODUCT_BUNDLE_IDENTIFIER; using placeholder BUNDLE.ID.TO.BE.SET");
            return "BUNDLE.ID.TO.BE.SET".into();
        };
        let v = expand(&raw, layers);
        if v.contains("$(") {
            self.warn(format!("PRODUCT_BUNDLE_IDENTIFIER has unresolvable {}; set bundleID in xtool.yml by hand", repr_str(&raw)));
            return unresolved().replace_all(&v, "SET-BY-HAND").into_owned();
        }
        v
    }

    /// Makes the planned symlinks (relative), skipping ones already there
    fn materialize(&self, links: &[(String, String)]) -> Result<()> {
        for (link, dest) in links {
            let l = join(&self.out_dir, link);
            mkdirs(dirname(&l))?;
            if !lexists(&l) {
                let target = relpath(&self.proj(dest), dirname(&l));
                crate::platform::symlink_auto(Path::new(&target), Path::new(&l)).with_context(|| format!("linking {l}"))?;
            }
        }
        Ok(())
    }

    fn link(&self, src: &str, name: &str) -> Result<()> {
        let l = join(&self.out_dir, name);
        if !lexists(&l) {
            let target = relpath(src, &self.out_dir);
            crate::platform::symlink_auto(Path::new(&target), Path::new(&l)).with_context(|| format!("linking {l}"))?;
        }
        Ok(())
    }

    /// Links the app's primary <name>.icon (resources phase or a synced folder) into the adapter's root
    fn link_app_icon(&self, target: &Dictionary, icon: &str) -> Result<bool> {
        let name = format!("{icon}.icon");
        let found = self.phase_files(target, "PBXResourcesBuildPhase").into_iter().map(|(_, p)| p).find(|p| basename(p) == name).or_else(|| {
            ids(target, "fileSystemSynchronizedGroups").into_iter().find_map(|g| {
                let base = self.synced_group_path(g)?;
                let c = join(&base, &name);
                exists(&self.proj(&c)).then_some(c)
            })
        });
        let Some(src) = found.map(|r| self.proj(&r)).filter(|s| exists(s)) else { return Ok(false) };
        self.link(&src, &name)?;
        Ok(true)
    }

    /// Links every other Icon Composer asset (and resource folder) next to the primary icon; records
    /// ASSETCATALOG_COMPILER_ALTERNATE_APPICON_NAMES. Returns how many.
    fn link_alternate_icons(&self, target: &Dictionary, layers: &[Layer], primary: &str) -> Result<usize> {
        self.st.borrow_mut().alternate_icon_names = setting(layers, "ASSETCATALOG_COMPILER_ALTERNATE_APPICON_NAMES").unwrap_or_default().split_whitespace().map(String::from).collect();
        let primary = format!("{primary}.icon");
        let mut cands: Vec<String> = self.phase_files(target, "PBXResourcesBuildPhase").into_iter().map(|(_, p)| p).collect();
        for g in ids(target, "fileSystemSynchronizedGroups") {
            if let Some(base) = self.synced_group_path(g).filter(|b| is_dir(&self.proj(b))) {
                walk(&self.proj(&base), &mut |_, _| true, &mut |d, _, fs| {
                    if fs.iter().any(|f| f == "icon.json") {
                        cands.push(relpath(d, &self.proj_dir));
                    }
                });
            }
        }
        cands.sort();
        cands.dedup();
        let mut seen: Vec<&str> = vec![];
        for p in &cands {
            let b = basename(p);
            if b == primary || seen.contains(&b) || !is_dir(&self.proj(p)) {
                continue;
            }
            seen.push(b);
            self.link(&self.proj(p), b)?;
        }
        Ok(seen.len())
    }
}

/// A target of the manifest: the app or an extension
pub struct Ext {
    pub name: String,
    /// (product, package)
    pub products: Vec<(String, String)>,
    pub excludes: Vec<String>,
    /// (rule: .process / .copy, target-relative path)
    pub resources: Vec<(String, String)>,
    pub swift: Vec<String>,
    pub bundle_id: String,
    pub info_path: String,
}

impl Generator {
    pub fn swift_settings(&self, layers: &[Layer]) -> Vec<String> {
        let v = setting(layers, "SWIFT_VERSION").unwrap_or_default();
        let mode = if v.starts_with('6') {
            ".v6"
        } else if v.starts_with('5') {
            ".v5"
        } else {
            if !v.is_empty() {
                self.warn(format!("SWIFT_VERSION {} not mapped; using language mode .v6", repr_str(&v)));
            }
            ".v6"
        };
        let mut out = vec![format!(".swiftLanguageMode({mode})")];
        if setting(layers, "SWIFT_DEFAULT_ACTOR_ISOLATION").as_deref() == Some("MainActor") {
            out.push(".defaultIsolation(MainActor.self)".into());
        }
        let mut upcoming: Vec<String> = vec![];
        if setting(layers, "SWIFT_APPROACHABLE_CONCURRENCY").as_deref() == Some("YES") {
            // what Xcode's approachable concurrency turns on (PackageDescription has no enableApproachableConcurrency)
            upcoming.extend(["NonisolatedNonsendingByDefault".into(), "InferIsolatedConformances".into()]);
        }
        let mut seen_upcoming = std::collections::HashSet::new();
        for (k, _) in layers.iter().flatten() {
            let Some(f) = k.strip_prefix("SWIFT_UPCOMING_FEATURE_").filter(|_| !k.contains("[sdk=")) else { continue };
            if !seen_upcoming.insert(k.as_str()) {
                continue;
            }
            if setting(layers, k).as_deref() == Some("YES") && !upcoming.iter().any(|u| u == f) {
                upcoming.push(f.into());
            }
        }
        out.extend(upcoming.iter().map(|f| format!(".enableUpcomingFeature({})", sw_sy(f))));
        // Xcode turns SWIFT_ENABLE_BARE_SLASH_REGEX on from iOS 16 / macOS 13 when unset; below language mode 6 a
        // /regex/ literal needs the feature
        let bare = match setting(layers, "SWIFT_ENABLE_BARE_SLASH_REGEX") {
            Some(b) if b == "YES" || b == "NO" => b == "YES",
            _ => {
                let (dt, _, _, min) = self.platform.get().spec();
                setting(layers, dt).is_some_and(|d| {
                    re!(r"^(\d+)(?:\.(\d+))?").captures(&expand(&d, layers)).is_some_and(|m| (m[1].parse::<u32>().unwrap_or(0), m.get(2).map_or(0, |x| x.as_str().parse().unwrap_or(0))) >= min)
                })
            }
        };
        if bare && mode != ".v6" && !upcoming.iter().any(|u| u == "BareSlashRegexLiterals") {
            out.insert(1, ".enableUpcomingFeature(\"BareSlashRegexLiterals\")".into());
        }
        let strip = unresolved();
        if let Some(c) = setting(layers, "SWIFT_ACTIVE_COMPILATION_CONDITIONS") {
            out.extend(strip.replace_all(&c, "").replace(',', " ").split_whitespace().map(|d| format!(".define({})", sw_sy(d))));
        }
        if let Some(f) = setting(layers, "OTHER_SWIFT_FLAGS") {
            let toks: Vec<String> = strip.replace_all(&f, "").split_whitespace().map(String::from).collect();
            if !toks.is_empty() {
                self.warn(format!("OTHER_SWIFT_FLAGS not mapped (SwiftPM forbids unsafeFlags outside the root package, and xtool nests this one): {}", toks.join(" ")));
            }
        }
        out
    }

    // -- writers

    fn write(&self, name: &str, text: &str) -> Result<()> {
        let p = join(&self.out_dir, name);
        std::fs::write(&p, text).with_context(|| format!("writing {p}"))
    }

    /// Writes one adapter Info.plist (as Python's plistlib: XML, keys sorted); its file name
    fn write_bundle_plist(&self, target: &str, plist: Option<&Dictionary>, extension: bool) -> Result<Option<String>> {
        let Some(d) = plist else { return Ok(None) };
        let name = if extension { format!("{target}-Info.plist") } else { "Info.plist".into() };
        self.write(&name, &plist_xml(d)?)?;
        Ok(Some(name))
    }

    fn target_block(t: &Ext, executable: bool) -> String {
        let deps: Vec<String> = t.products.iter().map(|(n, p)| format!("                .product(name: {}, package: {}),", sw_sy(n), sw_sy(p))).collect();
        let mut s =
            format!("        {}(\n            name: {},\n            dependencies: [\n{}\n            ],\n", if executable { ".executableTarget" } else { ".target" }, sw_sy(&t.name), deps.join("\n"));
        if !t.excludes.is_empty() {
            let ex: Vec<String> = t.excludes.iter().map(|e| format!("                {}", sw_sy(e))).collect();
            let _ = write!(s, "            exclude: [\n{},\n            ],\n", ex.join(",\n"));
        }
        if !t.resources.is_empty() {
            let rs: Vec<String> = t.resources.iter().map(|(k, p)| format!("                {k}({}),", sw_sy(p))).collect();
            let _ = write!(s, "            resources: [\n{}\n            ],\n", rs.join("\n"));
        }
        if !t.swift.is_empty() {
            let _ = writeln!(s, "            swiftSettings: [{}]", t.swift.join(", "));
        }
        s + "        ),\n"
    }

    fn write_manifest(&self, app: &Ext, layers: &[Layer], packages: &[String], extensions: &[Ext]) -> Result<()> {
        let macos = self.platform.get() == Platform::Macos;
        let (dt, tok, default, _) = self.platform.get().spec();
        let plat = expand(&setting(layers, dt).unwrap_or_else(|| default.into()), layers).chars().filter(|c| c.is_ascii_digit() || *c == '.').collect::<String>();
        let plat = if plat.is_empty() { default.into() } else { plat };
        let deps = if packages.is_empty() { "        // none".into() } else { packages.iter().map(|p| format!("        {p}")).collect::<Vec<_>>().join(",\n") };
        // a Mac app is an executable target linked by plain `swift build`
        let mut libs = vec![format!("    .{}(name: {1}, targets: [{1}])", if macos { "executable" } else { "library" }, sw_sy(&app.name))];
        libs.extend(extensions.iter().map(|e| format!("    .library(name: {0}, targets: [{0}])", sw_sy(&e.name))));
        let mut blocks = Self::target_block(app, macos);
        for e in extensions {
            blocks += &Self::target_block(e, false);
        }
        let mut t = format!(
            "// swift-tools-version: 6.2\n// Generated by x86sim dev convert from {}\n// (target {}). Regenerate after changing the Xcode project.\nimport PackageDescription\n\nlet package = Package(\n    name: {},\n",
            basename(&self.proj_path),
            app.name,
            sw_sy(&app.name)
        );
        if let Some(r) = nz(self.project(), "developmentRegion") {
            let _ = writeln!(t, "    defaultLocalization: {},", sw_sy(r));
        }
        let _ = write!(t, "    platforms: [{tok}({})],\n    products: [\n{},\n    ],\n    dependencies: [\n{deps}\n    ],\n    targets: [\n{blocks}    ]\n)\n", sw_sy(&plat), libs.join(",\n"));
        self.write("Package.swift", &t)
    }

    fn write_xtool_yml(&self, name: &str, bundle: &str, info: Option<&str>, extensions: &[Ext]) -> Result<()> {
        let mut y = format!("version: 1\nbundleID: {bundle}\nproduct: {name}\n");
        if let Some(i) = info {
            let _ = writeln!(y, "infoPath: {i}");
        }
        if !extensions.is_empty() {
            y += "extensions:\n";
            for e in extensions {
                let _ = write!(y, "  - product: {}\n    bundleID: {}\n    infoPath: {}\n", e.name, e.bundle_id, e.info_path);
            }
        }
        self.write("xtool.yml", &y)
    }

    /// xtool.env, sourced by the build's app icon step: every value shell-quoted
    fn write_xtool_env(&self, layers: &[Layer], icon: &str) -> Result<()> {
        let st = self.st.borrow();
        let mut e = format!("APP_ICON={}\n", quote(icon));
        if !st.alternate_icon_names.is_empty() {
            let _ = writeln!(e, "ALTERNATE_APP_ICONS={}", quote(&st.alternate_icon_names.join(" ")));
        }
        if setting(layers, "ASSETCATALOG_COMPILER_INCLUDE_ALL_APPICON_ASSETS").unwrap_or_default().to_uppercase() == "YES" {
            e += "INCLUDE_ALL_APP_ICONS=YES\n";
        }
        if let Some(s) = setting(layers, "ASSETCATALOG_COMPILER_STANDALONE_ICON_BEHAVIOR").filter(|s| s != "default") {
            let _ = writeln!(e, "STANDALONE_ICON_BEHAVIOR={}", quote(&s));
        }
        if !st.extension_icons.is_empty() {
            // one "<product>=<icon>" a line
            let _ = writeln!(e, "EXTENSION_APP_ICONS={}", quote(&st.extension_icons.iter().map(|(n, i)| format!("{n}={i}")).collect::<Vec<_>>().join("\n")));
        }
        self.write("xtool.env", &e)
    }

    /// .bsp/xtool.json in the project's root, so an editor opens the Xcode project with xtool's build server
    fn write_bsp(&self) -> Result<()> {
        let rel = relpath(&self.out_dir, &self.proj_dir);
        let p = self.proj(".bsp/xtool.json");
        if rel.starts_with("..") {
            self.say(Line::Err(format!("adapter is outside {}; no .bsp written there", self.proj_dir)));
        } else if !exists(&p) {
            mkdirs(dirname(&p))?;
            let mut r = String::new();
            super::xcbuild::py_json(&serde_json::Value::String(rel), None, 0, &mut r);
            let t = format!("{{\n    \"name\": \"xtool\",\n    \"version\": \"1.0\",\n    \"bspVersion\": \"2.2.0\",\n    \"languages\": [\n        \"c\",\n        \"cpp\",\n        \"objective-c\",\n        \"objective-cpp\",\n        \"swift\"\n    ],\n    \"argv\": [\n        \"/usr/bin/env\",\n        \"xtool\",\n        \"dev\",\n        \"build-server\",\n        \"--package-path\",\n        {r}\n    ]\n}}\n");
            std::fs::write(&p, t).with_context(|| p.clone())?;
        }
        Ok(())
    }
}

/// A plist as Python's plistlib writes it: XML, keys sorted, only & < > escaped, a newline at the end
pub fn plist_xml(d: &Dictionary) -> Result<String> {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Dictionary(d) => {
                let mut keys: Vec<&String> = d.keys().collect();
                keys.sort();
                Value::Dictionary(keys.into_iter().map(|k| (k.clone(), sorted(&d[k]))).collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            v => v.clone(),
        }
    }
    let mut b = vec![];
    sorted(&Value::Dictionary(d.clone())).to_writer_xml(&mut b)?;
    Ok(String::from_utf8(b)?.replace("&apos;", "'").replace("&quot;", "\"") + "\n")
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod precedence_tests {
    use super::*;

    fn layer(pairs: &[(&str, &str)]) -> Layer {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    #[test]
    fn target_settings_override_project_and_expand_inherited() {
        let target_settings = layer(&[
            ("IPHONEOS_DEPLOYMENT_TARGET", "17.0"),
            ("OTHER_SWIFT_FLAGS", "$(inherited) -DTARGET"),
            ("PRODUCT_BUNDLE_IDENTIFIER", "$(PREFIX).app"),
        ]);
        let target_xcconfig = layer(&[
            ("OTHER_SWIFT_FLAGS", "$(inherited) -DTARGET_XC"),
            ("PREFIX", "com.target"),
        ]);
        let proj_settings = layer(&[
            ("IPHONEOS_DEPLOYMENT_TARGET", "15.0"),
            ("OTHER_SWIFT_FLAGS", "$(inherited) -DPROJ"),
            ("PREFIX", "com.project"),
        ]);
        let proj_xcconfig = layer(&[
            ("OTHER_SWIFT_FLAGS", "-DPROJ_XC"),
            ("ONLY_IN_PROJ", "yes"),
        ]);
        let layers = vec![target_settings, target_xcconfig, proj_settings, proj_xcconfig];

        assert_eq!(setting(&layers, "IPHONEOS_DEPLOYMENT_TARGET").as_deref(), Some("17.0"));
        assert_eq!(setting(&layers, "ONLY_IN_PROJ").as_deref(), Some("yes"));
        assert_eq!(setting(&layers, "OTHER_SWIFT_FLAGS").as_deref(), Some("-DPROJ_XC -DPROJ -DTARGET_XC -DTARGET"));
        assert_eq!(expand("$(OTHER_SWIFT_FLAGS)", &layers), "-DPROJ_XC -DPROJ -DTARGET_XC -DTARGET");
        assert_eq!(expand("$(PRODUCT_BUNDLE_IDENTIFIER)", &layers), "com.target.app");
    }

    #[test]
    fn xcconfig_include_resolves_intra_file_inherited() {
        let dir = std::env::temp_dir().join(format!("x86sim-convert-xcc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.xcconfig"), "FLAGS = -DBASE\n").unwrap();
        std::fs::write(dir.join("child.xcconfig"), "#include \"base.xcconfig\"\nFLAGS = $(inherited) -DCHILD\nEXTRA = $(inherited) -DONLY\n").unwrap();
        let loaded = load_xcconfig(dir.join("child.xcconfig").to_str().unwrap(), &mut vec![]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded.get("FLAGS").map(String::as_str), Some("-DBASE -DCHILD"));
        assert_eq!(loaded.get("EXTRA").map(String::as_str), Some("$(inherited) -DONLY"));
        let lower = layer(&[("EXTRA", "-DFROM_PROJ")]);
        assert_eq!(setting(&[loaded, lower], "EXTRA").as_deref(), Some("-DFROM_PROJ -DONLY"));
    }

    #[test]
    fn target_merged_orders_target_before_project_and_build_settings_before_xcconfig() {
        let dir = std::env::temp_dir().join(format!("x86sim-convert-prec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("Prec.xcodeproj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(dir.join("proj.xcconfig"), "FOO = proj_xc\nBAR = proj_xc\nBAZ = proj_xc\nQUX = proj_xc\n").unwrap();
        std::fs::write(dir.join("target.xcconfig"), "FOO = target_xc\nBAR = target_xc\n").unwrap();
        std::fs::write(
            proj.join("project.pbxproj"),
            r#"// !$*UTF8*$!
{
    archiveVersion = 1;
    objects = {
        PROJ_XC = { isa = PBXFileReference; path = proj.xcconfig; sourceTree = "<group>"; };
        TGT_XC = { isa = PBXFileReference; path = target.xcconfig; sourceTree = "<group>"; };
        PROJ_CFG = {
            isa = XCBuildConfiguration;
            baseConfigurationReference = PROJ_XC;
            buildSettings = {
                FOO = proj_bs;
                BAR = proj_bs;
                BAZ = proj_bs;
                INFOPLIST_KEY_CFBundleDisplayName = "Proj Name";
                INFOPLIST_KEY_UILaunchScreen_Generation = YES;
                INFOPLIST_KEY_UISupportedInterfaceOrientations = "UIInterfaceOrientationPortrait";
                SWIFT_UPCOMING_FEATURE_ExistentialAny = YES;
                SWIFT_UPCOMING_FEATURE_ConciseMagicFile = YES;
                GENERATE_INFOPLIST_FILE = YES;
            };
            name = Release;
        };
        TGT_CFG = {
            isa = XCBuildConfiguration;
            baseConfigurationReference = TGT_XC;
            buildSettings = {
                FOO = target_bs;
                INFOPLIST_KEY_CFBundleDisplayName = "Target Name";
                INFOPLIST_KEY_UILaunchScreen_Generation = NO;
                INFOPLIST_KEY_UISupportedInterfaceOrientations = "$(inherited) UIInterfaceOrientationLandscapeLeft";
                SWIFT_UPCOMING_FEATURE_ExistentialAny = NO;
                PRODUCT_NAME = "CustomProd";
            };
            name = Release;
        };
        PROJ_LIST = { isa = XCConfigurationList; buildConfigurations = ( PROJ_CFG, ); };
        TGT_LIST = { isa = XCConfigurationList; buildConfigurations = ( TGT_CFG, ); };
        TGT = {
            isa = PBXNativeTarget;
            buildConfigurationList = TGT_LIST;
            name = PrecApp;
            productType = "com.apple.product-type.application";
        };
        ROOT = {
            isa = PBXProject;
            buildConfigurationList = PROJ_LIST;
            targets = ( TGT, );
        };
    };
    rootObject = ROOT;
}
"#,
        )
        .unwrap();
        let g = Generator::new(proj.to_str().unwrap(), None, None, None, "Release").unwrap();
        let (_, target) = g.pick_target().unwrap();
        let layers = g.target_merged(target);
        assert_eq!(setting(&layers, "FOO").as_deref(), Some("target_bs"));
        assert_eq!(setting(&layers, "BAR").as_deref(), Some("target_xc"));
        assert_eq!(setting(&layers, "BAZ").as_deref(), Some("proj_bs"));
        assert_eq!(setting(&layers, "QUX").as_deref(), Some("proj_xc"));
        let info = g.target_infoplan(&layers, "PrecApp", Some("en"), false).unwrap().unwrap();
        assert_eq!(info.get("CFBundleDisplayName").and_then(Value::as_string), Some("Target Name"));
        assert!(info.get("UILaunchScreen_Generation").is_none());
        assert!(info.get("UILaunchScreen").is_none(), "Target UILaunchScreen_Generation=NO must override Project YES");
        assert_eq!(
            info.get("UISupportedInterfaceOrientations"),
            Some(&Value::Array(vec!["UIInterfaceOrientationPortrait".into(), "UIInterfaceOrientationLandscapeLeft".into()])),
            "INFOPLIST_KEY_* must expand $(inherited) from lower layers"
        );
        let swift = g.swift_settings(&layers);
        assert!(swift.iter().any(|s| s == ".enableUpcomingFeature(\"ConciseMagicFile\")"), "expected inherited upcoming feature: {swift:?}");
        assert!(!swift.iter().any(|s| s.contains("ExistentialAny")), "Target SWIFT_UPCOMING_FEATURE_*=NO must override Project YES: {swift:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
