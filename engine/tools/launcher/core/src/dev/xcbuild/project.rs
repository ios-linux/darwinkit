//! A workspace's projects and their targets, read from project.pbxproj (dev/pbxproj.rs)
use super::path;
use super::settings::Settings;
use crate::dev::pbxproj::{self, Pbxproj};
use anyhow::{Context, Result};
use plist::{Dictionary, Value};
use regex_lite::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

static EMPTY: LazyLock<Dictionary> = LazyLock::new(Dictionary::new);

/// A string field ("" when missing)
pub fn s<'a>(o: &'a Dictionary, k: &str) -> &'a str {
    pbxproj::str(o, k).unwrap_or("")
}

/// An id list field
pub fn ids<'a>(o: &'a Dictionary, k: &str) -> impl Iterator<Item = &'a str> {
    o.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_string)
}

/// "1" (or 1): a flag a phase sets
pub fn flag(o: &Dictionary, k: &str) -> bool {
    s(o, k) == "1"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    App,
    Appex,
    Framework,
    Static,
    Dylib,
    Bundle,
    Tool,
    Aggregate,
    Other,
}

impl Kind {
    fn of(product_type: &str, isa: &str) -> Kind {
        match product_type {
            "com.apple.product-type.application" => Kind::App,
            "com.apple.product-type.framework" => Kind::Framework,
            "com.apple.product-type.library.static" => Kind::Static,
            "com.apple.product-type.library.dynamic" => Kind::Dylib,
            "com.apple.product-type.bundle" => Kind::Bundle,
            "com.apple.product-type.app-extension" => Kind::Appex,
            "com.apple.product-type.tool" => Kind::Tool,
            _ if isa == "PBXAggregateTarget" => Kind::Aggregate,
            _ => Kind::Other,
        }
    }

    /// the name in step files
    pub fn name(self) -> &'static str {
        match self {
            Kind::App => "app",
            Kind::Appex => "appex",
            Kind::Framework => "framework",
            Kind::Static => "static",
            Kind::Dylib => "dylib",
            Kind::Bundle => "bundle",
            Kind::Tool => "tool",
            Kind::Aggregate => "aggregate",
            Kind::Other => "other",
        }
    }

    /// builds a product
    pub fn makes(self) -> bool {
        !matches!(self, Kind::Aggregate | Kind::Other)
    }
}

pub struct Project {
    /// the .xcodeproj, absolute
    pub path: String,
    pub name: String,
    pub doc: Pbxproj,
    root: String,
    /// object id -> the group it is a child of
    parent: HashMap<String, String>,
    pub src_root: String,
}

impl Project {
    fn open(p: &str) -> Result<Project> {
        let path = path::abspath(p.trim_end_matches('/'));
        let doc = pbxproj::read(std::path::Path::new(&path::join(&path, "project.pbxproj")))?;
        let root = s(&doc.doc, "rootObject").to_string();
        let mut parent = HashMap::new();
        for (k, v) in doc.objects().into_iter().flatten() {
            for c in v.as_dictionary().into_iter().flat_map(|d| ids(d, "children")) {
                parent.insert(c.to_string(), k.clone());
            }
        }
        let dir = path::dirname(&path).to_string();
        let mut pr = Project { name: path::splitext(path::basename(&path)).0.to_string(), path, doc, root, parent, src_root: String::new() };
        pr.src_root = path::normpath(&path::join(&dir, s(pr.root(), "projectDirPath")));
        Ok(pr)
    }

    pub fn obj(&self, id: &str) -> &Dictionary {
        self.doc.object(id).unwrap_or(&EMPTY)
    }

    pub fn root(&self) -> &Dictionary {
        self.obj(&self.root)
    }

    /// A file reference's or group's absolute path (None for a sourceTree this can't place)
    pub fn ref_path(&self, id: &str, built_products: Option<&str>, sdkroot: Option<&str>) -> Option<String> {
        let r = self.obj(id);
        let p = s(r, "path");
        match pbxproj::str(r, "sourceTree").unwrap_or("<group>") {
            "<absolute>" => Some(p.to_string()),
            "SOURCE_ROOT" => Some(path::normpath(&path::join(&self.src_root, p))),
            "BUILT_PRODUCTS_DIR" => built_products.map(|b| path::join(b, p)),
            "SDKROOT" => sdkroot.map(|b| path::join(b, p)),
            "DEVELOPER_DIR" => Some(path::join(&path::join(&super::sdk_bundle().ok()?, "Developer"), p)),
            "<group>" => {
                let main = s(self.root(), "mainGroup");
                let base = match self.parent.get(id) {
                    None => self.src_root.clone(),
                    Some(par) if par == main => path::normpath(&path::join(&self.src_root, s(self.obj(par), "path"))),
                    Some(par) => self.ref_path(par, built_products, sdkroot)?,
                };
                Some(if p.is_empty() { base } else { path::normpath(&path::join(&base, p)) })
            }
            // a setting name (rare in CocoaPods projects)
            _ => None,
        }
    }

    /// A configuration list's configuration NAME (else its default, else the first)
    pub fn config(&self, list: &str, name: &str) -> &Dictionary {
        let cl = self.obj(list);
        let cs: Vec<&Dictionary> = ids(cl, "buildConfigurations").map(|c| self.obj(c)).collect();
        let dflt = s(cl, "defaultConfigurationName");
        cs.iter().find(|c| s(c, "name") == name).or_else(|| cs.iter().find(|c| s(c, "name") == dflt)).or(cs.first()).copied().unwrap_or(&EMPTY)
    }
}

pub struct Target {
    pub proj: usize,
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub deps: Vec<usize>,
    pub s: Settings,
    /// set when its build lines are made: the .swiftmodule it emits, its product
    pub swiftmodule: Option<String>,
    pub product_path: Option<String>,
}

#[derive(Default)]
pub struct Workspace {
    pub projects: Vec<Project>,
    pub targets: Vec<Target>,
    /// (project path, target id) -> target
    pub by_id: HashMap<(String, String), usize>,
}

static LOCATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"location\s*=\s*"([^"]+)""#).unwrap());

impl Workspace {
    /// The projects of an .xcworkspace (and/or one .xcodeproj)
    pub fn open(ws: Option<&str>, proj: Option<&str>) -> Result<Workspace> {
        let mut paths = vec![];
        if let Some(ws) = ws {
            let ws = path::abspath(ws.trim_end_matches('/'));
            let f = path::join(&ws, "contents.xcworkspacedata");
            let text = std::fs::read_to_string(&f).with_context(|| f.clone())?;
            for c in LOCATION.captures_iter(&text) {
                let (kind, rel) = c[1].split_once(':').unwrap_or((&c[1], ""));
                let p = match kind {
                    "absolute" => rel.to_string(),
                    "group" | "container" => path::normpath(&path::join(path::dirname(&ws), rel)),
                    _ => path::normpath(rel),
                };
                if p.ends_with(".xcodeproj") && std::path::Path::new(&p).is_dir() {
                    paths.push(p);
                }
            }
        }
        paths.extend(proj.map(String::from));
        let mut w = Workspace::default();
        for p in paths {
            let pr = Project::open(&p)?;
            let pi = w.projects.len();
            for tid in ids(pr.root(), "targets") {
                let t = pr.obj(tid);
                w.by_id.insert((pr.path.clone(), tid.to_string()), w.targets.len());
                w.targets.push(Target {
                    proj: pi,
                    id: tid.to_string(),
                    name: pbxproj::str(t, "name").unwrap_or(tid).to_string(),
                    kind: Kind::of(s(t, "productType"), s(t, "isa")),
                    deps: vec![],
                    s: Settings::default(),
                    swiftmodule: None,
                    product_path: None,
                });
            }
            w.projects.push(pr);
        }
        Ok(w)
    }

    pub fn obj(&self, t: usize) -> &Dictionary {
        let t = &self.targets[t];
        self.projects[t.proj].obj(&t.id)
    }

    /// A target's build phases, in order
    pub fn phases(&self, t: usize) -> Vec<&Dictionary> {
        let p = &self.projects[self.targets[t].proj];
        ids(self.obj(t), "buildPhases").map(|id| p.obj(id)).collect()
    }

    /// The first target named NAME
    pub fn find(&self, name: &str) -> Result<usize> {
        self.targets.iter().position(|t| t.name == name).with_context(|| {
            let mut apps: Vec<&str> = self.targets.iter().filter(|t| t.kind == Kind::App).map(|t| t.name.as_str()).collect();
            apps.sort();
            format!("no target {name:?} (targets: {})", if apps.is_empty() { "none".into() } else { apps.join(", ") })
        })
    }
}
