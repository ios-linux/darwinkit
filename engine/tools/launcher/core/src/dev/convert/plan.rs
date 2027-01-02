//! Which files a target's SwiftPM target gets: symlinks into Sources/<Target>, excludes, resources, and the Swift
//! sources the package scan reads
use super::{exists, ids, is_dir, listdir, nz, relpath, repr_opt, repr_str, setting, walk_files, Generator, Line};
use crate::dev::pbxproj;
use crate::dev::xcbuild::path::{basename, dirname, join, normpath, splitext};
use anyhow::Result;
use plist::Dictionary;
use std::collections::BTreeSet;

/// A build phase file: (reference id, project-relative path)
type Pair = (String, String);

/// Resources SwiftPM runs a tool on (`.process`: actool, momc, xcstringstool); the rest are copied
const PROCESSABLE: &[&str] = &[".xcassets", ".xcstrings", ".strings", ".stringsdict", ".lproj", ".xcdatamodeld", ".scnassets", ".appiconset", ".imageset", ".colorset"];
/// Interface Builder files: the ones ibtool compiles ship as resources, the rest are excluded
const IB_EXTS: &[&str] = &[".storyboard", ".storyboardc", ".xib", ".nib"];
const OBJC_EXTS: &[&str] = &[".m", ".mm", ".h", ".hpp", ".c", ".cpp"];
/// Info.plist keys naming the storyboard a launch / the main UI needs
const STORYBOARD_KEYS: &[&str] = &["UIMainStoryboardFile", "NSMainStoryboardFile", "UILaunchStoryboardName", "UILaunchStoryboardName~ipad", "UILaunchStoryboardName~iphone"];

fn ext(p: &str) -> String {
    splitext(p).1.to_lowercase()
}

fn processable(p: &str) -> bool {
    PROCESSABLE.contains(&ext(p).as_str())
}

/// `.process` when the folder holds resources SwiftPM processes, else `.copy`
fn dir_resource_kind(root: &str) -> &'static str {
    if walk_files(root).iter().any(|f| PROCESSABLE.iter().any(|e| f.ends_with(e))) {
        ".process"
    } else {
        ".copy"
    }
}

fn kind_of(path: &str, abs: &str) -> &'static str {
    if processable(path) || (is_dir(abs) && dir_resource_kind(abs) == ".process") {
        ".process"
    } else {
        ".copy"
    }
}

/// Whether ibtool compiles an Interface Builder file (then Swift Build can, and it ships as a resource)
fn ibtool_compiles(path: &str) -> bool {
    let e = ext(path);
    if e != ".storyboard" && e != ".xib" {
        return false;
    }
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let tmp = std::env::temp_dir().join(format!("x86sim-convert-ibtool-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    if std::fs::create_dir_all(&tmp).is_err() {
        return false;
    }
    let t = tmp.to_string_lossy().into_owned();
    let args: Vec<String> = if path.to_lowercase().ends_with(".xib") { vec!["--compile".into(), join(&t, "probe.nib"), path.into()] } else { vec![path.into(), "--compilation-directory".into(), t] };
    let mut c = std::process::Command::new(crate::dev::current_bin());
    c.args(["tool", "ibtool"]);
    let ok = c.args(&args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().is_ok_and(|mut ch| {
        let t0 = std::time::Instant::now();
        loop {
            match ch.try_wait() {
                Ok(Some(s)) => break s.success(),
                Ok(None) if t0.elapsed().as_secs() < 60 => std::thread::sleep(std::time::Duration::from_millis(20)),
                _ => {
                    let _ = ch.kill();
                    let _ = ch.wait();
                    break false;
                }
            }
        }
    });
    let _ = std::fs::remove_dir_all(&tmp);
    ok
}

/// A target's files (paths: links and excludes / resources relative to the adapter and to Sources/<Target>; link
/// destinations and swift relative to the project)
#[derive(Default)]
pub struct Plan {
    /// (link, destination)
    pub symlinks: Vec<(String, String)>,
    pub excludes: Vec<String>,
    pub resources: Vec<(String, String)>,
    pub swift: Vec<String>,
}

/// A synchronized folder's files: Swift count, resources, excludes and IB files (folder-relative)
struct Synced {
    swift: usize,
    resources: Vec<(String, String)>,
    excludes: Vec<String>,
    ib: Vec<String>,
}

impl Generator {
    pub fn plan_target_files(&self, target_id: &str, target: &Dictionary) -> Result<Plan> {
        let name = pbxproj::str(target, "name").unwrap_or_default();
        let dir = format!("Sources/{name}");
        let layers = self.target_merged(target);
        let infoplist = setting(&layers, "INFOPLIST_FILE").map(|p| normpath(&p));
        let mut p = Plan::default();
        let (mut ib_all, synced_ib) = self.plan_synced_groups(target_id, target, &dir, infoplist.as_deref(), &mut p);
        let taken: BTreeSet<String> = p.symlinks.iter().map(|(l, _)| relpath(l, &dir).split('/').next().unwrap_or_default().to_string()).collect();
        self.plan_shared_exceptions(target_id, target, &dir, &taken, &mut p)?;
        let (res_files, anc) = self.plan_phase_sources(target, &dir, &mut p)?;
        self.plan_resources(target, &dir, res_files, anc.as_deref(), &synced_ib, infoplist.as_deref(), &mut ib_all, &mut p)?;
        p.excludes = p.excludes.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
        Ok(p)
    }

    /// The files of a synchronized folder (excluded: the target's membership exceptions, entitlements, the
    /// Info.plist, ObjC / C, Icon Composer icons, IB files until probed)
    fn synced_group_plan(&self, gid: &str, target_id: &str, infoplist: Option<&str>, gpath: Option<&str>) -> Synced {
        let mut s = Synced { swift: 0, resources: vec![], excludes: vec![], ib: vec![] };
        let Some(gpath) = gpath.filter(|g| is_dir(&self.proj(g))) else {
            self.warn(format!("synced group {} not found on disk; skipped", repr_opt(gpath)));
            return s;
        };
        let mut excluded = BTreeSet::new();
        for ex in ids(self.obj(gid), "exceptions") {
            let ex = self.obj(ex);
            if pbxproj::str(ex, "target") == Some(target_id) {
                excluded.extend(ids(ex, "membershipExceptions").into_iter().map(String::from));
            }
        }
        let ipf = infoplist.map(|i| relpath(i, gpath)).filter(|c| !c.starts_with(".."));
        let mut objc = vec![];
        self.classify(&self.proj(gpath), "", &excluded, ipf.as_deref(), &mut s, &mut objc);
        if !objc.is_empty() {
            self.warn(format!(
                "synced group {}: {} ObjC/C files excluded (not supported on Linux), e.g. {}; replace them with a Swift shim if target code calls them",
                repr_str(gpath),
                objc.len(),
                objc[0]
            ));
        }
        s
    }

    fn classify(&self, dir: &str, rel: &str, excluded: &BTreeSet<String>, ipf: Option<&str>, s: &mut Synced, objc: &mut Vec<String>) {
        for name in listdir(dir) {
            let p = join(dir, &name);
            let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let (d, e) = (is_dir(&p), ext(&name));
            if d && name.ends_with(".icon") || excluded.contains(&r) || name.ends_with(".entitlements") || ipf == Some(r.as_str()) {
                s.excludes.push(r);
            } else if OBJC_EXTS.contains(&e.as_str()) && !d {
                objc.push(r.clone());
                s.excludes.push(r);
            } else if IB_EXTS.contains(&e.as_str()) {
                s.ib.push(r.clone());
                s.excludes.push(r);
            } else if d {
                let n = walk_files(&p).iter().filter(|f| f.ends_with(".swift")).count();
                if n > 0 {
                    s.swift += n;
                    self.classify(&p, &r, excluded, ipf, s, objc);
                } else if walk_files(&p).iter().any(|f| IB_EXTS.contains(&ext(f).as_str())) {
                    // walked into: a .copy folder would still hand ibtool's probe a storyboard it cannot compile
                    self.classify(&p, &r, excluded, ipf, s, objc);
                } else {
                    s.resources.push((if processable(&name) { ".process" } else { dir_resource_kind(&p) }.into(), r));
                }
            } else if name.ends_with(".swift") {
                s.swift += 1;
            } else {
                s.resources.push((if processable(&name) { ".process" } else { ".copy" }.into(), r));
            }
        }
    }

    /// One link and plan per synchronized folder the target owns; returns the IB files (target-relative) and the
    /// set of them
    fn plan_synced_groups(&self, target_id: &str, target: &Dictionary, dir: &str, infoplist: Option<&str>, p: &mut Plan) -> (Vec<String>, BTreeSet<String>) {
        let (mut ib_all, mut synced_ib) = (vec![], BTreeSet::new());
        for gid in ids(target, "fileSystemSynchronizedGroups") {
            let g = self.obj(gid);
            let gpath = self.synced_group_path(gid).or_else(|| nz(g, "path").or(nz(g, "name")).map(String::from));
            let s = self.synced_group_plan(gid, target_id, infoplist, gpath.as_deref());
            let Some(gpath) = gpath else { continue };
            if s.swift == 0 && s.resources.is_empty() {
                if !s.excludes.is_empty() {
                    self.warn(format!("synced group {} has no Swift sources and only excluded assets; skipped", repr_str(&gpath)));
                }
                continue;
            }
            let top = basename(gpath.trim_end_matches('/')).to_string();
            p.symlinks.push((join(dir, &top), gpath.clone()));
            p.excludes.extend(s.excludes.iter().map(|e| format!("{top}/{e}")));
            for i in &s.ib {
                ib_all.push(format!("{top}/{i}"));
                synced_ib.insert(format!("{top}/{i}"));
            }
            p.resources.extend(s.resources.into_iter().map(|(k, r)| (k, format!("{top}/{r}"))));
            let base = self.proj(&gpath);
            p.swift.extend(walk_files(&base).into_iter().filter(|f| f.ends_with(".swift")).map(|f| join(&gpath, &relpath(&f, &base))));
        }
        (ib_all, synced_ib)
    }

    /// Exception sets naming this target on synchronized folders it does not own add those files to it (Xcode's
    /// way of sharing a few files of another target's folder)
    fn plan_shared_exceptions(&self, target_id: &str, target: &Dictionary, dir: &str, taken: &BTreeSet<String>, p: &mut Plan) -> Result<()> {
        let owned = ids(target, "fileSystemSynchronizedGroups");
        let mut added = vec![];
        for (gid, g) in self.pbx.of_isa("PBXFileSystemSynchronizedRootGroup") {
            if owned.contains(&gid) {
                continue;
            }
            let Some(gpath) = self.synced_group_path(gid).or_else(|| nz(g, "path").or(nz(g, "name")).map(String::from)) else { continue };
            for ex in ids(g, "exceptions").into_iter().map(|e| self.obj(e)) {
                if pbxproj::str(ex, "isa") != Some("PBXFileSystemSynchronizedBuildFileExceptionSet") || pbxproj::str(ex, "target") != Some(target_id) {
                    continue;
                }
                let mut top = basename(gpath.trim_end_matches('/')).to_string();
                if taken.contains(&top) {
                    top += "-shared";
                }
                for rel in ids(ex, "membershipExceptions") {
                    let f = join(&gpath, rel);
                    if rel.ends_with(".xcconfig") || rel.ends_with(".entitlements") || !exists(&self.proj(&f)) {
                        continue;
                    }
                    let link = join(&join(dir, &top), rel);
                    super::mkdirs(dirname(&join(&self.out_dir, &link)))?;
                    p.symlinks.push((link, f.clone()));
                    let e = ext(rel);
                    if e == ".swift" {
                        p.swift.push(f.clone());
                    } else if OBJC_EXTS.contains(&e.as_str()) {
                        p.excludes.push(format!("{top}/{rel}"));
                        self.warn(format!("{}: shared ObjC/C file {} excluded (not supported on Linux)", pbxproj::str(target, "name").unwrap_or_default(), repr_str(&f)));
                    } else {
                        p.resources.push((if processable(rel) { ".process" } else { ".copy" }.into(), format!("{top}/{rel}")));
                    }
                    added.push(f);
                }
            }
        }
        if let Some(first) = added.first() {
            self.warn(format!("{}: {} file(s) shared from other targets' synced folders added, e.g. {first}", pbxproj::str(target, "name").unwrap_or_default(), added.len()));
        }
        Ok(())
    }

    /// The Sources phase: Swift members (their common folder is linked as the source anchor, the rest of it
    /// excluded), ObjC (warned), and localized resources Xcode lists there. Returns the resource files and the anchor.
    fn plan_phase_sources(&self, target: &Dictionary, dir: &str, p: &mut Plan) -> Result<(Vec<Pair>, Option<String>)> {
        let src = self.phase_files(target, "PBXSourcesBuildPhase");
        let mut res = self.phase_files(target, "PBXResourcesBuildPhase");
        let (mut objc, mut anc_out) = (vec![], None);
        if !src.is_empty() {
            let (mut members, mut src_res) = (vec![], vec![]);
            for (r, f) in src {
                let e = ext(&f);
                if e == ".swift" {
                    members.push(f.clone());
                    p.swift.push(f);
                } else if OBJC_EXTS.contains(&e.as_str()) {
                    objc.push(f);
                } else {
                    src_res.push((r, f));
                }
            }
            src_res.append(&mut res);
            res = src_res;
            if !members.is_empty() {
                let uniq: BTreeSet<&str> = members.iter().map(String::as_str).collect();
                let anc = if uniq.len() == 1 {
                    dirname(uniq.first().unwrap()).to_string()
                } else {
                    let mut common: Vec<&str> = uniq.first().unwrap().split('/').collect();
                    for m in uniq.iter().skip(1) {
                        let n = common.iter().zip(m.split('/')).take_while(|(a, b)| *a == b).count();
                        common.truncate(n);
                    }
                    common.join("/")
                };
                if !anc.is_empty() && anc != "." {
                    p.symlinks.push((join(dir, basename(&anc)), anc.clone()));
                    let keep: Vec<String> = res.iter().map(|(_, f)| f.clone()).filter(|f| *f == anc || f.starts_with(&format!("{anc}/"))).collect();
                    for e in self.non_member_excludes(&anc, &members, &keep) {
                        p.excludes.push(format!("{}/{e}", basename(&anc)));
                    }
                } else {
                    for m in &members {
                        self.mirror_file(m, dir, p)?;
                    }
                }
                anc_out = Some(anc).filter(|a| !a.is_empty());
            }
        }
        if let Some(first) = objc.first() {
            self.warn(format!("{} ObjC/C source files are not supported and were excluded, e.g. {first}", objc.len()));
        }
        Ok((res, anc_out))
    }

    /// The paths under `anc` neither on a member's way nor kept (resources stay out of exclude, so SwiftPM sees no
    /// conflict)
    fn non_member_excludes(&self, anc: &str, members: &[String], keep: &[String]) -> Vec<String> {
        let mut on_way = BTreeSet::new();
        for m in members.iter().chain(keep) {
            let parts: Vec<String> = relpath(m, anc).split('/').map(String::from).collect();
            for i in 1..=parts.len() {
                on_way.insert(parts[..i].join("/"));
            }
        }
        let mut out = vec![];
        fn visit(d: &str, rel: &str, on_way: &BTreeSet<String>, keep: &[String], out: &mut Vec<String>) {
            for name in listdir(d) {
                let r = if rel.is_empty() { name.clone() } else { join(rel, &name) };
                if on_way.contains(&r) {
                    let p = join(d, &name);
                    if is_dir(&p) && !keep.contains(&r) {
                        visit(&p, &r, on_way, keep, out);
                    }
                } else {
                    out.push(r);
                }
            }
        }
        visit(&self.proj(anc), "", &on_way, keep, &mut out);
        out
    }

    /// Links one file (real folders above it)
    fn mirror_file(&self, rel: &str, dir: &str, p: &mut Plan) -> Result<()> {
        let link = join(dir, rel);
        super::mkdirs(dirname(&join(&self.out_dir, &link)))?;
        p.symlinks.push((link, rel.into()));
        Ok(())
    }

    /// A project-relative path below the source anchor as the anchor's link shows it (basename(anchor)/rest)
    fn under_anchor(p: &str, anc: Option<&str>) -> Option<String> {
        let a = anc.filter(|a| p == *a || p.starts_with(&format!("{a}/")))?;
        let rel = relpath(p, a);
        Some(if rel == "." { basename(a).into() } else { join(basename(a), &rel) })
    }

    /// Resource-phase files: IB files to the probe, Icon Composer icons left to the icon step, the rest as resources
    /// (below the anchor through its link); then the IB probe and the intent definitions' Swift
    #[allow(clippy::too_many_arguments)]
    fn plan_resources(
        &self,
        target: &Dictionary,
        dir: &str,
        res: Vec<(String, String)>,
        anc: Option<&str>,
        synced_ib: &BTreeSet<String>,
        infoplist: Option<&str>,
        ib_all: &mut Vec<String>,
        p: &mut Plan,
    ) -> Result<()> {
        let mut ib = vec![];
        for (_, f) in res {
            if IB_EXTS.contains(&ext(&f).as_str()) {
                ib.push(f);
            } else if f.ends_with(".icon") {
            } else if let Some(rp) = Self::under_anchor(&f, anc) {
                p.resources.push((kind_of(&f, &self.proj(&f)).into(), rp));
            } else {
                p.resources.push((if processable(&f) { ".process" } else { ".copy" }.into(), f.clone()));
                if is_dir(&self.proj(&f)) {
                    p.symlinks.push((join(dir, &f), f));
                } else {
                    self.mirror_file(&f, dir, p)?;
                }
            }
        }
        ib_all.extend(ib);
        let mut missing = vec![];
        for f in ib_all.iter() {
            let in_synced = synced_ib.contains(f);
            let under = if in_synced { None } else { Self::under_anchor(f, anc) };
            let rp = under.clone().unwrap_or_else(|| f.clone());
            if ibtool_compiles(&self.proj(f)) {
                p.resources.push((".process".into(), rp.clone()));
                // synchronized folders exclude their IB files beforehand
                p.excludes.retain(|e| *e != rp);
                if under.is_none() && !in_synced {
                    self.mirror_file(f, dir, p)?;
                }
            } else {
                p.excludes.push(rp);
                missing.push(f.clone());
            }
        }
        if !missing.is_empty() {
            self.warn(format!("{} Interface Builder resource(s) excluded - Linux ibtool cannot compile them: {}", missing.len(), missing.join(", ")));
        }
        if let Some(sb) = self.excluded_storyboard(&missing, infoplist) {
            self.warn(format!("Info.plist references excluded storyboard {}; the launch/main UI will be missing from the bundle", repr_str(&sb)));
        }
        let intents: Vec<String> = p.resources.iter().map(|(_, r)| r.clone()).filter(|r| r.ends_with(".intentdefinition")).collect();
        if !intents.is_empty() {
            let links = self.intent_swift(pbxproj::str(target, "name").unwrap_or_default(), &intents);
            p.symlinks.extend(links);
        }
        Ok(())
    }

    /// The excluded storyboard the Info.plist names, if any
    fn excluded_storyboard(&self, excluded: &[String], infoplist: Option<&str>) -> Option<String> {
        let d = plist::Value::from_file(self.proj(infoplist?)).ok()?.into_dictionary()?;
        let names: Vec<&str> = STORYBOARD_KEYS.iter().filter_map(|k| d.get(k)?.as_string()).filter(|s| !s.is_empty()).map(|s| splitext(s).0).collect();
        excluded.iter().map(|p| basename(p)).find(|b| names.contains(&splitext(b).0)).map(String::from)
    }

    /// The Swift of the target's intent definitions (intentbuilderc generate) into Generated/<Target>/<file>/, as
    /// (link, generated file) pairs; the .intentdefinition itself stays a .copy resource for Shortcuts
    fn intent_swift(&self, target: &str, defs: &[String]) -> Vec<(String, String)> {
        let mut out = vec![];
        for p in defs {
            let dir = join(&join(&join(&self.out_dir, "Generated"), target), basename(p));
            if let Err(e) = super::mkdirs(&dir) {
                self.warn(format!("{e:#}"));
                continue;
            }
            match crate::dev::intentbuilder::generate(std::path::Path::new(&self.proj(p)), &dir, false) {
                Ok(files) => out.extend(files.into_iter().map(|f| (format!("Sources/{target}/Generated/{}/{}", basename(p), basename(&f)), super::super::xcbuild::path::abspath(&f)))),
                Err(e) => self.warn(format!("intentbuilderc failed for {p} (rc=1): error: {e:#}")),
            }
        }
        if !out.is_empty() {
            let names: BTreeSet<&str> = out.iter().map(|(_, f)| basename(f)).collect();
            self.say(Line::Out(format!("{target}: generated {} intent Swift file(s) ({})", out.len(), names.into_iter().collect::<Vec<_>>().join(", "))));
        }
        out
    }

    /// SwiftPM wants one resource of a name per target: folders whose names collide are replaced by their entries
    /// (localized .lproj files are exempt)
    pub fn dedupe_resources(&self, resources: Vec<(String, String)>) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = vec![];
        for r in resources {
            if !entries.contains(&r) {
                entries.push(r);
            }
        }
        for _ in 0..6 {
            let mut count = std::collections::HashMap::<&str, usize>::new();
            for (_, p) in &entries {
                if !basename(dirname(p)).ends_with(".lproj") {
                    *count.entry(basename(p)).or_default() += 1;
                }
            }
            let colliding: BTreeSet<String> = count.into_iter().filter(|(_, n)| *n > 1).map(|(b, _)| b.to_string()).collect();
            if colliding.is_empty() {
                return entries;
            }
            let mut out = vec![];
            let mut expanded = false;
            for (k, p) in entries.iter().cloned() {
                let pj = self.proj(&p);
                if colliding.contains(basename(&p)) && is_dir(&pj) {
                    expanded = true;
                    // entitlements are no resources; SwiftPM refuses an Info.plist among them
                    for name in listdir(&pj).into_iter().filter(|n| !n.ends_with(".entitlements") && n != "Info.plist") {
                        let c = format!("{p}/{name}");
                        out.push((kind_of(&name, &join(&pj, &name)).into(), c));
                    }
                } else {
                    out.push((k, p));
                }
            }
            if !expanded {
                break;
            }
            entries = out;
        }
        let mut count = indexmap::IndexMap::<&str, usize>::new();
        for (_, p) in &entries {
            *count.entry(basename(p)).or_default() += 1;
        }
        for (b, n) in count {
            if n > 1 {
                self.warn(format!("multiple resources named {} remain; rename one (SwiftPM requires unique resource names per target)", repr_str(b)));
            }
        }
        entries
    }
}
