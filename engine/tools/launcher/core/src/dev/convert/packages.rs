//! A target's SwiftPM dependencies: the package products it names (remote with their requirement, local by path),
//! and the products its sources import through indirect dependencies (Xcode allows that, SwiftPM does not). Local
//! manifests are read with regular expressions, as a hint, never run.
use super::{nz, relpath, repr_opt, repr_str, sw_sy, walk, Generator};
use crate::dev::pbxproj;
use crate::dev::xcbuild::path::{basename, join};
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// SwiftPM's name for a package URL: its last component without .git
pub fn package_label(url: &str) -> &str {
    let b = url.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    b.strip_suffix(".git").unwrap_or(b)
}

fn bump_minor(v: &str) -> String {
    match re!(r"^(\d+)\.(\d+)").captures(v) {
        Some(m) => format!("{}.{}.0", &m[1], m[2].parse::<u64>().unwrap_or(0) + 1),
        None => v.into(),
    }
}

fn quoted(s: &str) -> Vec<String> {
    re!(r#""([^"]+)""#).captures_iter(s).map(|c| c[1].to_string()).collect()
}

/// A manifest's `.library(name:, targets: [...])` products (None: no literal target list) and `.target(name:)` targets
/// with (deps, products)
struct Manifest {
    libraries: IndexMap<String, Option<Vec<String>>>,
    targets: IndexMap<String, (Vec<String>, Vec<String>)>,
}

impl Manifest {
    /// The targets a library product names (every target when it names none literally)
    fn product_targets(&self, prod: &str) -> Vec<String> {
        match self.libraries.get(prod) {
            Some(Some(t)) => t.clone(),
            _ => self.targets.keys().cloned().collect(),
        }
    }
}

fn manifest(text: &str, strict_libraries: bool) -> Manifest {
    let mut libraries = IndexMap::new();
    if strict_libraries {
        for m in re!(r#"\.library\(\s*name:\s*"([^"]+)"(?:,\s*targets:\s*\[([^\]]*)\])?"#).captures_iter(text) {
            let inner = m.get(2).map_or("", |x| x.as_str());
            let t = quoted(inner);
            // `targets: someVariable`: every target of the manifest
            libraries.insert(m[1].to_string(), if t.is_empty() && (inner.trim().is_empty() || !inner.contains('"')) { None } else { Some(t) });
        }
    } else {
        let (name, targets) = (re!(r#"name:\s*"([^"]+)""#), re!(r"targets:\s*\[([^\]]*)\]"));
        for m in re!(r"\.library\((.*?)\)").captures_iter(text) {
            if let Some(n) = name.captures(&m[1]) {
                libraries.insert(n[1].to_string(), targets.captures(&m[1]).map(|t| quoted(&t[1])));
            }
        }
    }
    let mut out = IndexMap::new();
    let product = re!(r#"\.product\(\s*name:\s*"([^"]+)""#);
    for m in re!(r#"\.target\(\s*name:\s*"([^"]+)""#).captures_iter(text) {
        let start = m.get(0).unwrap().end();
        let rest = &text[start..];
        let end = [".target(", ".executableTarget(", ".testTarget("].iter().filter_map(|s| rest.find(s)).min().unwrap_or(rest.len());
        let body = &rest[..end];
        let products: Vec<String> = product.captures_iter(body).map(|c| c[1].to_string()).collect();
        let deps = quoted(body).into_iter().filter(|d| !products.contains(d)).collect();
        out.insert(m[1].to_string(), (deps, products));
    }
    Manifest { libraries, targets: out }
}

fn read(p: &str) -> Option<String> {
    std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// An explicit product dependency: remote (url, requirement) or local (package dir)
enum Explicit {
    Remote(String, String, String),
    Local(String, String),
}

impl Generator {
    /// Package.resolved's revision of each package identity (and of its URL's identity)
    fn resolved_revisions(&self) -> BTreeMap<String, String> {
        let p = join(&self.proj_path, "project.xcworkspace/xcshareddata/swiftpm/Package.resolved");
        let mut revs = BTreeMap::new();
        if !Path::new(&p).is_file() {
            return revs;
        }
        let data: serde_json::Value = match std::fs::read(&p).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice(&b)?)) {
            Ok(d) => d,
            Err(e) => {
                self.warn(format!("cannot read Package.resolved ({e})"));
                return revs;
            }
        };
        for pin in data["pins"].as_array().into_iter().flatten() {
            let st = &pin["state"];
            if let Some(rev) = st["revision"].as_str().or(st["checkoutRevision"].as_str()).filter(|r| !r.is_empty()) {
                revs.insert(pin["identity"].as_str().unwrap_or_default().into(), rev.into());
                if let Some(loc) = pin["location"].as_str().filter(|l| !l.is_empty()) {
                    revs.insert(package_label(loc).to_lowercase(), rev.into());
                }
            }
        }
        revs
    }

    /// The SwiftPM requirement of a remote package reference; None to skip it
    pub fn requirement(&self, r: &Dictionary, revs: &BTreeMap<String, String>) -> Option<String> {
        let empty = Dictionary::new();
        let req = r.get("requirement").and_then(Value::as_dictionary).unwrap_or(&empty);
        let url = pbxproj::str(r, "repositoryURL").unwrap_or_default();
        let kind = pbxproj::str(req, "kind");
        let rev = revs.get(&package_label(url).to_lowercase());
        let q = |k: &str| nz(req, k).map(sw_sy).unwrap_or_else(|| sw_sy(""));
        match kind {
            Some("upToNextMajorVersion") => Some(format!("from: {}", q("minimumVersion"))),
            Some("upToNextMinorVersion") => {
                let lo = pbxproj::str(req, "minimumVersion").unwrap_or_default();
                Some(format!("{}..<{}", sw_sy(lo), sw_sy(&bump_minor(lo))))
            }
            // Xcode writes the pinned version as `version`; `exactVersion` in hand-written projects
            Some("exactVersion") => match nz(req, "version").or(nz(req, "exactVersion")) {
                Some(v) => Some(format!("exact: {}", sw_sy(v))),
                None => {
                    let pinned = rev.map(|r| format!("revision: {}", sw_sy(r)));
                    self.warn(format!("exact version requirement without a version for {url}; {}", if pinned.is_some() { "pinned to Package.resolved revision" } else { "skipped" }));
                    pinned
                }
            },
            Some("versionRange") => Some(format!("{}..<{}", q("minimumVersion"), q("maximumVersion"))),
            Some("branch") => {
                let branch = pbxproj::str(req, "branch").unwrap_or_default();
                if let Some(r) = rev {
                    self.warn(format!("{url} is pinned to branch {}: the build follows the branch head, not the Package.resolved commit {} that Xcode built", repr_str(branch), &r[..r.len().min(8)]));
                }
                Some(format!("branch: {}", sw_sy(branch)))
            }
            Some("revision") if nz(req, "revision").is_some() => Some(format!("revision: {}", q("revision"))),
            _ => match rev {
                Some(r) => {
                    self.warn(format!("no requirement kind for {url}; pinned to Package.resolved revision"));
                    Some(format!("revision: {}", sw_sy(r)))
                }
                None => {
                    self.warn(format!("unsupported package requirement kind {} for {url}; skipped", repr_opt(kind)));
                    None
                }
            },
        }
    }

    /// Library product -> package dir (project-relative) of every Package.swift up to three levels below the project
    fn discover_local_packages(&self) -> IndexMap<String, String> {
        if let Some(d) = &self.st.borrow().discovered {
            return d.clone();
        }
        let mut found = IndexMap::new();
        let out_abs = super::abspath(&self.out_dir);
        let depth = |b: &str| b.matches('/').count() - self.proj_dir.trim_end_matches('/').matches('/').count();
        let lib = re!(r#"\.library\(\s*name:\s*"([^"]+)""#);
        let skip = [".git", ".build", "Pods", "DerivedData", "xtool"];
        walk(&self.proj_dir, &mut |b, d| depth(b) < 2 && super::abspath(&join(b, d)) != out_abs && !skip.contains(&d) && !d.starts_with('.'), &mut |b, _, files| {
            if files.iter().any(|f| f == "Package.swift") {
                let text = read(&join(b, "Package.swift")).unwrap_or_default();
                for m in lib.captures_iter(&text) {
                    found.entry(m[1].to_string()).or_insert_with(|| relpath(b, &self.proj_dir));
                }
            }
        });
        self.st.borrow_mut().discovered = Some(found.clone());
        found
    }

    fn has_manifest(&self, rp: &str) -> bool {
        Path::new(&self.proj(&join(rp, "Package.swift"))).is_file()
    }

    /// The dir (project-relative) of the local package that has `product`
    fn find_local_package(&self, product: &str) -> Option<String> {
        for (_, o) in self.pbx.of_isa("XCLocalSwiftPackageReference") {
            let rp = pbxproj::str(o, "relativePath").unwrap_or_default();
            if basename(rp.trim_end_matches('/')) == product && self.has_manifest(rp) {
                return Some(rp.into());
            }
        }
        // packages Xcode 16 synchronized projects name only implicitly: <Name>Dynamic is in the dir of <Name>
        for name in [Some(product), product.strip_suffix("Dynamic")].into_iter().flatten() {
            for base in ["", "Packages", "Modules", "Frameworks"] {
                let rp = if base.is_empty() { name.to_string() } else { join(base, name) };
                if self.has_manifest(&rp) {
                    return Some(rp);
                }
            }
        }
        // a second product of a package whose dir is named after its first
        self.discover_local_packages().get(product).cloned()
    }

    /// The modules product `prod` of the local package at `rp` brings already: its targets and their same-package
    /// target dependencies, every library of the manifest, and the products those targets consume (through other
    /// local packages too). Declaring them again would link their static dependencies twice.
    fn provided_module_closure(&self, rp: &str, prod: &str, stack: &mut Vec<(String, String)>) -> Vec<String> {
        let key = (rp.to_string(), prod.to_string());
        if let Some(c) = self.st.borrow().closures.get(&key) {
            return c.clone();
        }
        if stack.contains(&key) {
            return vec![];
        }
        stack.push(key.clone());
        let mut provided = BTreeSet::new();
        if let Some(text) = read(&self.proj(&join(rp, "Package.swift"))) {
            let m = manifest(&text, true);
            provided.extend(m.libraries.keys().cloned());
            let mut queue = m.product_targets(prod);
            let mut seen = BTreeSet::new();
            while let Some(t) = queue.pop() {
                if !seen.insert(t.clone()) {
                    continue;
                }
                provided.insert(t.clone());
                let Some((deps, products)) = m.targets.get(&t) else { continue };
                for p in products {
                    provided.insert(p.clone());
                    if let Some(rp2) = self.discover_local_packages().get(p) {
                        provided.extend(self.provided_module_closure(rp2, p, stack));
                    }
                }
                queue.extend(deps.iter().filter(|d| !seen.contains(*d) && m.targets.contains_key(*d)).cloned());
            }
        }
        stack.pop();
        let v: Vec<String> = provided.into_iter().collect();
        self.st.borrow_mut().closures.insert(key, v.clone());
        v
    }

    /// The same-package targets product `prod` of the local package at `rp` carries (not the manifest's other
    /// products: importing a sibling product's module needs that product)
    fn product_target_closure(&self, rp: &str, prod: &str) -> BTreeSet<String> {
        let Some(text) = read(&self.proj(&join(rp, "Package.swift"))) else { return BTreeSet::new() };
        let m = manifest(&text, false);
        let mut queue = m.product_targets(prod);
        let mut seen = BTreeSet::new();
        while let Some(t) = queue.pop() {
            if seen.insert(t.clone()) {
                queue.extend(m.targets.get(&t).into_iter().flat_map(|(d, _)| d).filter(|d| m.targets.contains_key(*d)).cloned());
            }
        }
        seen
    }

    /// product -> (url, requirement) of the remote packages local manifests declare
    fn remote_products_in_manifests(&self, local: &BTreeSet<String>) -> BTreeMap<String, (String, String)> {
        let mut found = BTreeMap::new();
        let pkg = re!(r#"\.package\(\s*url:\s*"([^"]+)"\s*,\s*([^)]+)\)"#);
        let prod = re!(r#"\.product\(\s*name:\s*"([^"]+)"\s*,\s*package:\s*"([^"]+)""#);
        for rp in local {
            let Some(text) = read(&self.proj(&join(rp, "Package.swift"))) else { continue };
            let mut urls = BTreeMap::new();
            for m in pkg.captures_iter(&text) {
                let l = package_label(&m[1]);
                for k in [l.to_string(), l.to_lowercase()] {
                    urls.insert(k, (m[1].to_string(), m[2].trim().to_string()));
                }
            }
            let products: IndexMap<String, String> = prod.captures_iter(&text).map(|c| (c[1].to_string(), c[2].to_string())).collect();
            for (p, k) in products {
                if let Some(u) = urls.get(&k).filter(|(_, r)| !r.is_empty()) {
                    found.insert(p, u.clone());
                }
            }
        }
        found
    }

    /// (package declarations, (product, package) dependencies) of a target
    pub fn plan_packages(&self, target: &Dictionary, swift: &[String]) -> (Vec<String>, Vec<(String, String)>) {
        let refs: BTreeMap<&str, &Dictionary> = self.pbx.of_isa("XCRemoteSwiftPackageReference").collect();
        let local_refs: BTreeMap<&str, &Dictionary> = self.pbx.of_isa("XCLocalSwiftPackageReference").collect();
        let revs = self.resolved_revisions();
        let mut seen_prod = BTreeSet::new();
        // 1: the explicit products (both target.packageProductDependencies and Frameworks phase PBXBuildFile.productRef)
        let (mut explicit, mut decl_local, mut local_paths) = (vec![], IndexMap::<String, String>::new(), vec![]);
        let mut dep_ids: Vec<&str> = super::ids(target, "packageProductDependencies");
        for (_, phase) in self.pbx.refs(target, "buildPhases") {
            if pbxproj::str(phase, "isa") != Some("PBXFrameworksBuildPhase") {
                continue;
            }
            for (_, bf) in self.pbx.refs(phase, "files") {
                if let Some(pref) = pbxproj::str(bf, "productRef").filter(|s| !s.is_empty()) {
                    if !dep_ids.contains(&pref) {
                        dep_ids.push(pref);
                    }
                }
            }
        }
        for dep in dep_ids.into_iter().filter_map(|i| self.pbx.object(i)) {
            let Some(name) = nz(dep, "productName").filter(|n| !seen_prod.contains(*n)) else { continue };
            seen_prod.insert(name.to_string());
            let pkg = pbxproj::str(dep, "package").unwrap_or_default();
            if let Some(r) = refs.get(pkg) {
                if let Some(req) = self.requirement(r, &revs) {
                    explicit.push(Explicit::Remote(name.into(), pbxproj::str(r, "repositoryURL").unwrap_or_default().into(), req));
                }
                continue;
            }
            let Some(rp) = self.find_local_package(name).or_else(|| local_refs.get(pkg).and_then(|o| pbxproj::str(o, "relativePath")).map(String::from)) else {
                self.warn(format!("local package for product {} not found; skipped", repr_str(name)));
                continue;
            };
            explicit.push(Explicit::Local(name.into(), rp.clone()));
            if !decl_local.contains_key(&rp) {
                decl_local.insert(rp.clone(), name.into());
                local_paths.push(rp);
            }
        }
        // 2: the modules declared local products carry
        let (mut provided, mut provider_of) = (BTreeSet::new(), BTreeMap::new());
        for (rp, prod) in &decl_local {
            for m in self.provided_module_closure(rp, prod, &mut vec![]) {
                provider_of.entry(m.clone()).or_insert_with(|| prod.clone());
                provided.insert(m);
            }
        }
        // 3: emit; a product a declared dynamic product carries already is left out (SwiftPM fails "linked as a
        // static library by X and Y")
        let (mut packages, mut products, mut seen_pkg) = (vec![], vec![], BTreeSet::new());
        let carried =
            |name: &str| self.warn(format!("product {} is already carried by {}; omitted from this target's dependencies", repr_str(name), repr_opt(provider_of.get(name).map(String::as_str))));
        for e in explicit {
            match e {
                Explicit::Remote(name, url, req) => {
                    if provided.contains(&name) {
                        carried(&name);
                        continue;
                    }
                    if seen_pkg.insert(url.clone()) {
                        packages.push(format!(".package(url: {}, {req})", sw_sy(&url)));
                    }
                    products.push((name, package_label(&url).to_string()));
                }
                Explicit::Local(name, rp) => {
                    let declared = decl_local.get(&rp);
                    let sibling = declared.is_some_and(|d| name != *d && provided.contains(&name) && !self.product_target_closure(&rp, d).contains(&name));
                    if provided.contains(&name) && declared != Some(&name) && !sibling {
                        carried(&name);
                        continue;
                    }
                    match declared {
                        Some(d) if *d != name => products.push((name, d.clone())),
                        _ => {
                            let head = format!(".package(name: {}, ", sw_sy(&name));
                            if !packages.iter().any(|p| p.starts_with(&head)) {
                                packages.push(format!("{head}path: {})", sw_sy(&self.path_from_out(&rp))));
                            }
                            products.push((name.clone(), name));
                        }
                    }
                }
            }
        }
        // 4: products the sources import through indirect dependencies
        let import = re!(r"^\s*import\s+([A-Za-z_]\w*)");
        let mut imported = BTreeSet::new();
        for rel in swift {
            for l in read(&self.proj(rel)).unwrap_or_default().lines() {
                if let Some(m) = import.captures(l) {
                    imported.insert(m[1].to_string());
                }
            }
        }
        let disc = self.discover_local_packages();
        let remote = self.remote_products_in_manifests(&disc.values().chain(&local_paths).cloned().collect());
        let (mut extra_pkgs, mut extra) = (vec![], vec![]);
        let tname = pbxproj::str(target, "name").unwrap_or_default();
        for m in imported {
            if seen_prod.contains(&m) || m == tname || provided.contains(&m) {
                continue;
            }
            if let Some(rp) = disc.get(&m) {
                if !decl_local.contains_key(rp) {
                    decl_local.insert(rp.clone(), m.clone());
                    extra_pkgs.push(format!(".package(name: {}, path: {})", sw_sy(&m), sw_sy(&self.path_from_out(rp))));
                }
                extra.push((m.clone(), decl_local[rp].clone()));
                seen_prod.insert(m);
                continue;
            }
            let Some((url, req)) = remote.get(&m) else { continue };
            seen_prod.insert(m.clone());
            if seen_pkg.insert(url.clone()) {
                extra_pkgs.push(format!(".package(url: {}, {req})", sw_sy(url)));
            }
            extra.push((m, package_label(url).to_string()));
        }
        if !extra.is_empty() {
            let names: BTreeSet<&str> = extra.iter().map(|(m, _)| m.as_str()).collect();
            self.warn(format!(
                "declared additional packages for modules the target imports through indirect dependencies (Xcode allows this, SwiftPM does not): {}",
                names.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        packages.extend(extra_pkgs);
        products.extend(extra);
        (packages, products)
    }
}
