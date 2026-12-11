//! The .xctestrun files Xcode 27.2's build-for-testing writes, made from the one Swift Build (sweetpad) wrote: what
//! CI scripts and `xcodebuild test-without-building -xctestrun` see. Xcode's rules (simulator builds):
//!
//! - name: <Scheme>_<sdk><version>-<arch>.xctestrun for a scheme without test plans (FormatVersion 1: one top-level
//!   dict per test target, RunOrder, TestInteropMode; ContainerInfo in __xctestrun_metadata__), and one
//!   <Scheme>_<Plan>_<sdk><version>-<arch>.xctestrun per test plan of the scheme (FormatVersion 2: TestConfigurations,
//!   TestPlan {IsDefault, Name}, CodeCoverageBuildableInfos at the top)
//! - every target lists the products of every target (DependentProductPaths, sorted), the bundle identifiers of the
//!   apps and test bundles (BundleIdentifiersForCrashReportEmphasis; not the UI runners'), the apps' process names,
//!   Xcode's fixed environment, the runtime's Main Thread Checker in DYLD_INSERT_LIBRARIES, and Xcode's defaults
//!
//! Also: test plans (the options sweetpad refuses are taken out while it builds and written here as Xcode writes them),
//! the test targets' order, and the .xctestrun of a tvOS / watchOS / visionOS simulator build (sweetpad's generator is
//! iOS-only).
use super::args::{sim_platform, Args};
use super::{say, Ctx};
use anyhow::Result;
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use serde_json::{json, Value as J};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------------------------------------ XML plists

/// A plist as Apple's XML plist writer writes it (and Python's plistlib, which the stand-in used): keys sorted, tab
/// indented, & < > escaped, empty arrays / dicts as <array/> / <dict/>
pub fn plist_xml(v: &Value) -> Vec<u8> {
    let mut o = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n",
    );
    write_value(&mut o, v, 0);
    o.push_str("</plist>\n");
    o.into_bytes()
}

fn esc(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn write_value(o: &mut String, v: &Value, level: usize) {
    use std::fmt::Write;
    let ind = "\t".repeat(level);
    let _ = match v {
        Value::Dictionary(d) if d.is_empty() => writeln!(o, "{ind}<dict/>"),
        Value::Dictionary(d) => {
            let _ = writeln!(o, "{ind}<dict>");
            let mut keys: Vec<&String> = d.keys().collect();
            keys.sort();
            for k in keys {
                let _ = writeln!(o, "{ind}\t<key>{}</key>", esc(k));
                write_value(o, &d[k], level + 1);
            }
            writeln!(o, "{ind}</dict>")
        }
        Value::Array(a) if a.is_empty() => writeln!(o, "{ind}<array/>"),
        Value::Array(a) => {
            let _ = writeln!(o, "{ind}<array>");
            a.iter().for_each(|x| write_value(o, x, level + 1));
            writeln!(o, "{ind}</array>")
        }
        Value::String(s) => writeln!(o, "{ind}<string>{}</string>", esc(s)),
        Value::Boolean(b) => writeln!(o, "{ind}<{b}/>"),
        Value::Integer(i) => writeln!(o, "{ind}<integer>{i}</integer>"),
        Value::Real(r) => writeln!(o, "{ind}<real>{}</real>", crate::xctest::py_float(*r)),
        Value::Date(d) => writeln!(o, "{ind}<date>{}</date>", d.to_xml_format()),
        // (no data in what the stand-in writes)
        _ => writeln!(o, "{ind}<string></string>"),
    };
}

pub fn write_plist(path: &Path, v: &Value) -> Result<()> {
    std::fs::write(path, plist_xml(v))?;
    Ok(())
}

/// A JSON value as a plist (what the stand-in builds .xctestrun files in), written as Apple writes it
pub fn write_json(path: &Path, v: &J) -> Result<()> {
    write_plist(path, &from_json(v))
}

pub fn read_dict(path: &Path) -> Option<Dictionary> {
    plist::from_file(path).ok()
}

/// A plist file as JSON (an .xctestrun, a test plan's)
pub fn read_json(path: &Path) -> Option<J> {
    plist::from_file::<_, J>(path).ok().filter(J::is_object)
}

/// a JSON value as a plist value (whole numbers: <integer>)
pub fn from_json(v: &J) -> Value {
    match v {
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => n.as_i64().map(|i| Value::Integer(i.into())).unwrap_or(Value::Real(n.as_f64().unwrap_or(0.0))),
        J::String(x) => Value::String(x.clone()),
        J::Array(a) => Value::Array(a.iter().map(from_json).collect()),
        J::Object(o) => Value::Dictionary(o.iter().map(|(k, v)| (k.clone(), from_json(v))).collect()),
        J::Null => Value::String(String::new()),
    }
}

/// Python's truth of a value
pub(crate) fn truthy(v: &J) -> bool {
    match v {
        J::Null => false,
        J::Bool(b) => *b,
        J::Number(n) => n.as_f64() != Some(0.0),
        J::String(s) => !s.is_empty(),
        J::Array(a) => !a.is_empty(),
        J::Object(o) => !o.is_empty(),
    }
}

fn st<'a>(v: &'a J, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// `v[k] = d` unless it has k
fn dflt(v: &mut J, k: &str, d: J) {
    if let Some(o) = v.as_object_mut() {
        o.entry(k).or_insert(d);
    }
}

/// An object's keys set from another object's
fn merge(v: &mut J, more: J) {
    if let (Some(o), J::Object(m)) = (v.as_object_mut(), more) {
        o.extend(m);
    }
}

// ------------------------------------------------------------------------------------------------ Xcode's .xctestrun

const XCODE_ENV: &str = "APP_DISTRIBUTOR_ID_OVERRIDE=com.apple.AppStore DYLD_INSERT_LIBRARIES=/usr/lib/libRPAC.dylib IDE_CHOSEN_LOGGING_METHOD=1 \
    OS_ACTIVITY_DT_MODE=YES PERFC_ENABLE_EXTENDED_DIAGNOSTIC_FORMAT=1 PERFC_ENABLE_PROFILE_MODE=1 PERFC_RESET_INSERT_LIBRARIES=1 \
    PERFC_SUPPRESS_SYSTEM_REPORTS=1 SQLITE_ENABLE_THREAD_ASSERTIONS=1 TERM=dumb";
const RPAC: &str = "/usr/lib/libRPAC.dylib";

fn bundle_id(path: &Path) -> Option<String> {
    [path.join("Info.plist"), path.join("Contents/Info.plist")].iter().find_map(|p| read_dict(p)?.get("CFBundleIdentifier")?.as_string().map(String::from))
}

fn testroot(p: &str, root: &Path) -> PathBuf {
    PathBuf::from(p.replace("__TESTROOT__", &root.to_string_lossy()))
}

/// the test targets of an .xctestrun (FormatVersion 2's configurations', or 1's top-level dicts)
fn targets_of(d: &J) -> Vec<J> {
    match d.get("TestConfigurations").and_then(J::as_array) {
        Some(cs) => cs.iter().flat_map(|c| c["TestTargets"].as_array().cloned().unwrap_or_default()).filter(J::is_object).collect(),
        None => d.as_object().into_iter().flatten().filter(|(k, v)| *k != "__xctestrun_metadata__" && v.is_object()).map(|(_, v)| v.clone()).collect(),
    }
}

/// every product path (__TESTROOT__ form) the targets name, sorted
fn products(all: &[J]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for t in all {
        out.extend(t["DependentProductPaths"].as_array().into_iter().flatten().filter_map(J::as_str).map(String::from));
        out.extend(["TestHostPath", "UITargetAppPath"].iter().map(|k| st(t, k)).filter(|v| v.starts_with("__TESTROOT__")).map(String::from));
        let (b, h) = (st(t, "TestBundlePath"), st(t, "TestHostPath"));
        if b.starts_with("__TESTHOST__") && h.starts_with("__TESTROOT__") {
            out.insert(b.replace("__TESTHOST__", h));
        } else if b.starts_with("__TESTROOT__") {
            out.insert(b.to_string());
        }
    }
    out.into_iter().collect()
}

fn sorted_names(d: &Path, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| keep(n)).collect();
    v.sort();
    v
}

/// What build-for-testing built (<sub>/<name> under the products root), sorted: apps, their PlugIns' test bundles, logic
/// test bundles
fn built(root: &Path) -> Vec<String> {
    let mut out = vec![];
    for sub in sorted_names(root, |n| !n.starts_with('.')).into_iter().filter(|s| root.join(s).is_dir()) {
        for n in sorted_names(&root.join(&sub), |n| !n.starts_with('.') && (n.ends_with(".app") || n.ends_with(".xctest"))) {
            out.push(format!("{sub}/{n}"));
            if n.ends_with(".app") {
                out.extend(sorted_names(&root.join(&sub).join(&n).join("PlugIns"), |x| !x.starts_with('.') && x.ends_with(".xctest")).into_iter().map(|x| format!("{sub}/{n}/PlugIns/{x}")));
            }
        }
    }
    out.sort();
    out
}

/// What build-for-testing built, in Xcode's __TESTROOT__ form, sorted
pub fn built_products(root: &Path) -> Vec<String> {
    built(root).into_iter().map(|p| format!("__TESTROOT__/{p}")).collect()
}

/// (bundle identifiers of the apps and test bundles but the UI runners, process names of the apps)
pub fn identities_of(deps: &[String], root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut ids, mut procs) = (BTreeSet::new(), BTreeSet::new());
    for p in deps {
        let real = testroot(p, root);
        let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(stem) = name.strip_suffix(".app") {
            procs.insert(stem.to_string());
        }
        if name.ends_with(".xctest") || name.ends_with(".app") && !name.ends_with("-Runner.app") {
            ids.extend(bundle_id(&real));
        }
    }
    (ids, procs)
}

/// A target's sources (pbxproj GUID, Swift files) by product name
#[derive(Clone, Debug, Default)]
pub struct Sources {
    pub id: String,
    pub files: Vec<String>,
}

/// What every rewrite of the build's .xctestrun files shares
#[derive(Clone, Debug, Default)]
pub struct Common {
    pub scheme: String,
    pub project_name: String,
    pub project_rel: String,
    pub root: PathBuf,
    pub runtime_root: Option<PathBuf>,
    pub deps: Vec<String>,
    pub sources: HashMap<String, Sources>,
    /// read before other plans' builds (Swift Build re-makes the products of a plan's targets only)
    pub identities: Option<(BTreeSet<String>, BTreeSet<String>)>,
    pub toolchains: Vec<String>,
}

/// d: Swift Build's .xctestrun (FormatVersion 2, or 1); returns Xcode's
pub fn rewrite(d: &J, c: &Common, plan: Option<&str>, plan_default: bool, coverage: bool) -> J {
    let found;
    let deps = if c.deps.is_empty() {
        found = products(&targets_of(d));
        &found
    } else {
        &c.deps
    };
    let made;
    let (ids, procs) = match &c.identities {
        Some(i) => i,
        None => {
            made = identities_of(deps, &c.root);
            &made
        }
    };
    let mtc = c.runtime_root.as_ref().map(|r| r.join("usr/lib/libMainThreadChecker.dylib")).filter(|p| p.exists()).map(|p| p.display().to_string());
    let target = |t: &J, order: usize, v1: bool| -> J {
        let mut x = t.clone();
        let ui = truthy(&x["IsUITestBundle"]) || truthy(&x["UITargetAppPath"]);
        let hosted = !ui && (truthy(&x["IsAppHostedTestBundle"]) || st(&x, "TestBundlePath").contains("__TESTHOST__"));
        let mut env: serde_json::Map<String, J> = XCODE_ENV.split_whitespace().filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        env.extend(x["EnvironmentVariables"].as_object().cloned().unwrap_or_default());
        let mut te = x["TestingEnvironmentVariables"].as_object().cloned().unwrap_or_default();
        let fw: Vec<&str> = te.get("DYLD_FRAMEWORK_PATH").and_then(J::as_str).unwrap_or("").split(':').filter(|p| !p.is_empty() && !p.ends_with("/PackageFrameworks")).collect();
        if !fw.is_empty() {
            let v = fw.join(":");
            te.insert("DYLD_FRAMEWORK_PATH".into(), v.into());
        }
        let mut ins: Vec<String> = te.get("DYLD_INSERT_LIBRARIES").and_then(J::as_str).unwrap_or("").split(':').filter(|p| !p.is_empty() && *p != RPAC).map(String::from).collect();
        ins.extend(mtc.clone().filter(|m| !ins.contains(m)));
        if !ui {
            ins.push(RPAC.into());
            te.insert("PERFC_SUPPRESS_SYSTEM_REPORTS".into(), "1".into());
        }
        te.insert("DYLD_INSERT_LIBRARIES".into(), ins.join(":").into());
        if let Some(p) = plan {
            te.insert("XCODE_TEST_PLAN_NAME".into(), p.into());
        }
        let o = x.as_object_mut().unwrap();
        o.extend([
            ("BlueprintProviderName".into(), c.project_name.clone().into()),
            ("BlueprintProviderRelativePath".into(), c.project_rel.clone().into()),
            ("BundleIdentifiersForCrashReportEmphasis".into(), json!(ids)),
            ("DependentProductPaths".into(), json!(deps)),
            ("EnvironmentVariables".into(), J::Object(env)),
            ("ProcessNamesForCrashReportCollection".into(), json!(procs)),
            ("TestingEnvironmentVariables".into(), J::Object(te)),
        ]);
        if coverage {
            o.insert("ClangProfileDataDirectoryPath".into(), "__DERIVEDDATA__/Build/ProfileData".into());
        }
        for (k, v) in [
            ("CommandLineArguments", json!([])),
            ("DefaultTestExecutionTimeAllowance", json!(600)),
            ("DiagnosticCollectionPolicy", json!(1)),
            ("IsMemoryTaggingAddressSanitizerEnabled", json!(false)),
            ("PreferredScreenCaptureFormat", json!("screenRecording")),
            ("SystemAttachmentLifetime", json!("deleteOnSuccess")),
            ("UserAttachmentLifetime", json!("deleteOnSuccess")),
            ("TestLanguage", json!("")),
            ("TestRegion", json!("")),
            ("TestTimeoutsEnabled", json!(false)),
            ("ToolchainsSettingValue", json!([])),
        ] {
            dflt(&mut x, k, v);
        }
        for k in ["OnlyTestIdentifiers", "SkipTestIdentifiers"] {
            if let Some(a) = x.get_mut(k).and_then(J::as_array_mut) {
                a.sort_by(|p, q| p.as_str().cmp(&q.as_str()));
            }
        }
        if ui {
            let mut ue = json!({"APP_DISTRIBUTOR_ID_OVERRIDE": "com.apple.AppStore"});
            ue.as_object_mut().unwrap().extend(x["UITargetAppEnvironmentVariables"].as_object().cloned().unwrap_or_default());
            if let Some(p) = plan {
                ue["XCODE_TEST_PLAN_NAME"] = p.into();
            }
            x["UITargetAppEnvironmentVariables"] = ue;
            dflt(&mut x, "UITargetAppCommandLineArguments", json!([]));
            dflt(&mut x, "UITargetAppPerformanceAntipatternCheckerEnabled", json!(true));
            x["IsUITestBundle"] = true.into();
            x["IsXCTRunnerHostedTestBundle"] = true.into();
            if let Some(b) = Some(st(&x, "TestHostPath")).filter(|h| !h.is_empty()).and_then(|h| bundle_id(&testroot(h, &c.root))) {
                x["TestHostBundleIdentifier"] = b.into();
            }
        } else if hosted {
            x["IsAppHostedTestBundle"] = true.into();
        }
        if v1 {
            x["RunOrder"] = order.into();
            dflt(&mut x, "TestInteropMode", json!("complete"));
        } else if let Some(o) = x.as_object_mut() {
            o.remove("RunOrder");
            o.remove("TestInteropMode");
        }
        x
    };
    let infos = (plan.is_some() || coverage).then(|| coverage_infos(deps, d, &c.sources, &c.toolchains));
    let info = json!({"ContainerName": c.project_name, "SchemeName": c.scheme});
    if let Some(p) = plan {
        let cs: Vec<J> = d["TestConfigurations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c.is_object())
            .map(|cfg| {
                let mut cc = cfg.clone();
                cc["TestTargets"] = cfg["TestTargets"].as_array().into_iter().flatten().filter(|t| t.is_object()).enumerate().map(|(i, t)| target(t, i, false)).collect();
                cc
            })
            .collect();
        let mut out = json!({"ContainerInfo": info, "TestPlan": {"IsDefault": plan_default, "Name": p}, "__xctestrun_metadata__": {"FormatVersion": 2}, "TestConfigurations": cs});
        if let Some(i) = infos {
            out["CodeCoverageBuildableInfos"] = J::Array(i);
        }
        return out;
    }
    let mut out = json!({"__xctestrun_metadata__": {"ContainerInfo": info, "FormatVersion": 1}});
    if let (true, Some(i)) = (coverage, infos) {
        // (FormatVersion 1: one architecture and product path)
        out["__xctestrun_metadata__"]["CodeCoverageBuildableInfos"] = i
            .into_iter()
            .map(|mut x| {
                let o = x.as_object_mut().unwrap();
                let arch = o.remove("Architectures").and_then(|a| a.get(0).cloned()).unwrap_or(json!("arm64"));
                let pp = o.remove("ProductPaths").and_then(|a| a.get(0).cloned()).unwrap_or(json!(""));
                o.extend([("Architecture".into(), arch), ("ProductPath".into(), pp)]);
                x
            })
            .collect();
    }
    for (i, t) in targets_of(d).iter().enumerate() {
        out[st(t, "BlueprintName")] = target(t, i, true);
    }
    out
}

/// os.path.commonpath of absolute paths
fn common_path(files: &[String]) -> String {
    let split: Vec<Vec<&str>> = files.iter().map(|f| f.split('/').filter(|p| !p.is_empty() && *p != ".").collect()).collect();
    let mut n = 0;
    while split.iter().all(|p| p.len() > n && p[n] == split[0][n]) {
        n += 1;
    }
    format!("/{}", split[0][..n].join("/"))
}

/// CodeCoverageBuildableInfos: each app and test bundle (not the UI runners), its executable and sources;
/// IncludeInReport as the plan's coverage targets say (kept from what plan_extras wrote)
fn coverage_infos(deps: &[String], d: &J, sources: &HashMap<String, Sources>, toolchains: &[String]) -> Vec<J> {
    let old: HashMap<&str, bool> = d["CodeCoverageBuildableInfos"].as_array().into_iter().flatten().map(|i| (st(i, "Name"), i["IncludeInReport"].as_bool().unwrap_or(true))).collect();
    let mut tcs: BTreeSet<&str> = toolchains.iter().map(String::as_str).collect();
    tcs.insert("com.apple.dt.toolchain.XcodeDefault");
    let mut out = vec![];
    for p in deps {
        let name = p.rsplit('/').next().unwrap_or(p);
        if name.ends_with("-Runner.app") || !(name.ends_with(".app") || name.ends_with(".xctest")) {
            continue;
        }
        let stem = name.rsplit_once('.').map_or(name, |x| x.0);
        let src = sources.get(stem);
        let mut files = src.map(|s| s.files.clone()).unwrap_or_default();
        files.sort();
        let mut info = json!({"Architectures": ["arm64"], "BuildableIdentifier": format!("{}:primary", src.map_or("", |s| &s.id)), "IncludeInReport": *old.get(name).unwrap_or(&true),
            "IsStatic": false, "Name": name, "ProductPaths": [format!("{p}/{stem}")], "Toolchains": tcs, "SourceFiles": files});
        if files.len() > 1 {
            let common = common_path(&files) + "/";
            info["SourceFiles"] = files.iter().map(|f| f.get(common.len()..).unwrap_or("")).collect();
            info["SourceFilesCommonPathPrefix"] = common.into();
        }
        out.push(info);
    }
    out
}

pub fn file_name(scheme: &str, sdk: &str, version: &str, plan: Option<&str>) -> String {
    format!("{scheme}_{}{sdk}{version}-arm64.xctestrun", plan.map(|p| format!("{p}_")).unwrap_or_default())
}

// ------------------------------------------------------------------------------------------------ test plans

/// test-plan options sweetpad's .xctestrun generator refuses ("the test plan collects code coverage, which a
/// generated .xctestrun doesn't", "unsupported test-plan option 'maximumTestRepetitions'"): the plan goes to it without
/// them, and plan_extras writes what Xcode 27.2 writes for them (the Main Thread Checker is not loaded here)
const PLAN_EXTRA_OPTIONS: [&str; 7] =
    ["codeCoverage", "testExecutionOrdering", "testRepetitionMode", "maximumTestRepetitions", "uiTestingScreenshotsLifetime", "userAttachmentLifetime", "mainThreadCheckerEnabled"];
/// a plan target's Swift Testing tag options (sweetpad: "unsupported test-plan target option") -> the .xctestrun's
const PLAN_TARGET_TAGS: [(&str, &str); 2] = [("selectedTags", "OnlyTestingTags"), ("skippedTags", "SkipTestingTags")];

type JMap = serde_json::Map<String, J>;

/// The run's test plan, read once before the build (PlanForSweetpad swaps the file while sweetpad builds)
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// its defaultOptions (None: no plan)
    pub options: Option<JMap>,
    /// each configuration's own options over the defaults, by name
    pub configs: IndexMap<String, JMap>,
    /// each target's Swift Testing tags: target -> [(option, tags)]
    pub tags: HashMap<String, Vec<(String, Vec<J>)>>,
}

/// a test plan's options with a configuration's own over them
fn with_options(base: &JMap, c: &J) -> JMap {
    let mut o = base.clone();
    o.extend(c["options"].as_object().cloned().unwrap_or_default());
    o
}

impl Plan {
    pub fn load(a: &Args) -> Plan {
        let Some(plan) = a.plan_path().and_then(|p| serde_json::from_slice::<J>(&std::fs::read(p).ok()?).ok()).filter(J::is_object) else { return Plan::default() };
        let options = plan["defaultOptions"].as_object().cloned().unwrap_or_default();
        let configs = plan["configurations"].as_array().into_iter().flatten().map(|c| (st(c, "name").to_string(), with_options(&options, c))).collect();
        let tags = plan["testTargets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| {
                let t = PLAN_TARGET_TAGS.iter().filter(|(k, _)| x.get(k).is_some()).map(|(k, _)| (k.to_string(), x[k]["tags"].as_array().cloned().unwrap_or_default())).collect();
                (st(&x["target"], "name").to_string(), t)
            })
            .collect();
        Plan { options: Some(options), configs, tags }
    }

    fn all(&self) -> impl Iterator<Item = &JMap> {
        self.options.iter().chain(self.configs.values())
    }

    /// the plan, or one of its configurations, sets an option sweetpad refuses
    pub fn any_extra(&self) -> bool {
        self.options.is_some() && (self.all().any(|o| PLAN_EXTRA_OPTIONS.iter().any(|k| o.contains_key(*k))) || self.tags.values().any(|t| !t.is_empty()))
    }

    /// (on, target names or None: every product) of the plan's code coverage: true / false, or {"targets": [...]};
    /// a plan that does not say collects it (Xcode 27.2); None without a plan or with codeCoverage false
    pub fn coverage(&self) -> Option<Option<Vec<String>>> {
        self.options.as_ref()?;
        let ccs: Vec<Option<&J>> = self.all().map(|o| o.get("codeCoverage")).collect();
        // (the first object, unless empty: then the first value that is set)
        let cc = match ccs.iter().flatten().find(|c| c.is_object()) {
            Some(o) if truthy(o) => Some(*o),
            _ => ccs.iter().flatten().find(|c| truthy(c)).copied(),
        };
        match cc {
            Some(J::Object(o)) => {
                let ts: Vec<String> = o.get("targets").and_then(J::as_array).into_iter().flatten().map(|t| st(t, "name")).filter(|n| !n.is_empty()).map(String::from).collect();
                Some((!ts.is_empty()).then_some(ts))
            }
            Some(_) => Some(None),
            None => ccs.iter().all(|c| c.is_none_or(J::is_null)).then_some(None),
        }
    }
}

/// While Swift Build (sweetpad) writes a test plan's .xctestrun: the plan without the options it refuses; the file
/// is put back when this is dropped
pub struct PlanForSweetpad {
    path: Option<(PathBuf, Vec<u8>)>,
}

impl PlanForSweetpad {
    pub fn new(x: &Ctx) -> Result<PlanForSweetpad> {
        let Some(path) = x.plan().any_extra().then(|| x.a.plan_path()).flatten() else { return Ok(PlanForSweetpad { path: None }) };
        let orig = std::fs::read(&path)?;
        let mut d: J = serde_json::from_slice(&orig)?;
        let strip = |o: Option<&mut J>, keys: &[&str]| {
            if let Some(J::Object(o)) = o {
                keys.iter().for_each(|k| drop(o.remove(*k)));
            }
        };
        strip(d.get_mut("defaultOptions"), &PLAN_EXTRA_OPTIONS);
        for c in d.get_mut("configurations").and_then(J::as_array_mut).into_iter().flatten() {
            strip(c.get_mut("options"), &PLAN_EXTRA_OPTIONS);
        }
        for t in d.get_mut("testTargets").and_then(J::as_array_mut).into_iter().flatten() {
            strip(Some(t), &PLAN_TARGET_TAGS.map(|p| p.0));
        }
        replace(&path, super::py_json(&d, 2).as_bytes())?;
        Ok(PlanForSweetpad { path: Some((path, orig)) })
    }
}

impl Drop for PlanForSweetpad {
    fn drop(&mut self) {
        if let Some((p, orig)) = &self.path {
            let _ = replace(p, orig);
        }
    }
}

fn replace(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = PathBuf::from(format!("{}.x86sim-tmp", path.display()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// What Xcode writes into a test plan's .xctestrun for the options sweetpad refuses: CodeCoverageBuildableInfos
/// (each product, IncludeInReport for the plan's coverage targets or every one), each target's tags,
/// TestExecutionOrdering, attachment lifetimes and TestRepetitionPolicy
pub fn plan_extras(x: &Ctx, xctestrun: Option<&Path>) -> Result<()> {
    let plan = x.plan();
    let Some(xr) = xctestrun.filter(|_| plan.any_extra()) else { return Ok(()) };
    let Some(mut d) = read_json(xr) else { return Ok(()) };
    let empty = JMap::new();
    for c in d.get_mut("TestConfigurations").and_then(J::as_array_mut).into_iter().flatten() {
        let own = plan.configs.get(st(c, "Name")).filter(|o| !o.is_empty());
        let opts = own.or(plan.options.as_ref().filter(|o| !o.is_empty())).unwrap_or(&empty);
        let opt = |k: &str| opts.get(k).filter(|v| truthy(v));
        for t in c.get_mut("TestTargets").and_then(J::as_array_mut).into_iter().flatten().filter(|t| t.is_object()) {
            for (k, v) in plan.tags.get(st(t, "BlueprintName")).into_iter().flatten() {
                if !v.is_empty() {
                    t[PLAN_TARGET_TAGS.iter().find(|p| p.0 == k).map_or("", |p| p.1)] = json!({"Tags": v});
                }
            }
            for (k, to) in [("testExecutionOrdering", "TestExecutionOrdering"), ("uiTestingScreenshotsLifetime", "SystemAttachmentLifetime"), ("userAttachmentLifetime", "UserAttachmentLifetime")] {
                if let Some(v) = opt(k) {
                    t[to] = v.clone();
                }
            }
            let mode = ["untilFailure", "retryOnFailure", "fixedIterations"].iter().position(|m| opts.get("testRepetitionMode").and_then(J::as_str) == Some(m));
            if let Some(m) = mode {
                let n = opt("maximumTestRepetitions").and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(3);
                t["TestRepetitionPolicy"] = json!({"XCTMaximumIterations": n, "XCTRepeatInNewRunnerProcess": false, "XCTRepetitionMode": m + 1});
            }
        }
    }
    if let Some(targets) = plan.coverage() {
        let root = super::args::parent_abs(xr);
        d["CodeCoverageBuildableInfos"] = built(&root)
            .iter()
            .filter(|p| !p.ends_with("-Runner.app"))
            .map(|rel| {
                let name = rel.rsplit('/').next().unwrap_or(rel);
                let stem = name.rsplit_once('.').map_or(name, |x| x.0);
                json!({"Name": name, "IncludeInReport": targets.as_ref().is_none_or(|t| t.iter().any(|x| x == stem)), "IsStatic": false,
                       "Architectures": ["arm64"], "ProductPaths": [format!("__TESTROOT__/{rel}/{stem}")]})
            })
            .collect();
    }
    write_json(xr, &d)
}

/// The test targets of the .xctestrun in the order Xcode runs them: the scheme's Testables, or a test plan's
/// testTargets (sweetpad writes them sorted by name)
pub fn order(a: &Args, path: Option<&Path>) -> Result<()> {
    let Some(mut d) = path.and_then(read_json) else { return Ok(()) };
    let order: Vec<String> = if d["TestPlan"].as_object().is_some_and(|t| !t.is_empty()) {
        // (a test plan's run: its testTargets' order, from <Name>.xctestplan)
        let file = format!("{}.xctestplan", st(&d["TestPlan"], "Name"));
        let hit = a.project_dirs().into_iter().find_map(|r| super::args::glob_tree(&r, &|n| n == file).into_iter().next());
        hit.and_then(|h| serde_json::from_slice::<J>(&std::fs::read(h).ok()?).ok())
            .and_then(|j| j["testTargets"].as_array()?.iter().map(|x| x["target"]["name"].as_str().map(String::from)).collect::<Option<Vec<_>>>())
            .unwrap_or_default()
    } else {
        use regex_lite::Regex;
        use std::sync::LazyLock;
        static TESTABLES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<Testables>(.*?)</Testables>").unwrap());
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"BlueprintName\s*=\s*"([^"]+)""#).unwrap());
        let text = a.scheme_text().unwrap_or_default();
        TESTABLES.captures(&text).map(|m| NAME.captures_iter(&m[1]).map(|n| n[1].to_string()).collect()).unwrap_or_default()
    };
    let mut changed = false;
    for ts in d.get_mut("TestConfigurations").and_then(J::as_array_mut).into_iter().flatten().filter_map(|c| c.get_mut("TestTargets")?.as_array_mut()) {
        let names = |ts: &[J]| ts.iter().map(|t| st(t, "BlueprintName").to_string()).collect::<Vec<_>>();
        let before = names(ts);
        ts.sort_by_key(|t| order.iter().position(|o| o == st(t, "BlueprintName")).unwrap_or(order.len()));
        changed |= names(ts) != before;
    }
    match (changed, path) {
        (true, Some(p)) => write_json(p, &d),
        _ => Ok(()),
    }
}

/// The keys a test plan's options (its defaults with a configuration's own over them) and its target entry give a
/// test target of its .xctestrun, as Swift Build writes them on iOS
fn plan_target_keys(opts: &JMap, entry: &J) -> JMap {
    let mut out = JMap::new();
    let entries = |k: &str, name: &str| -> Vec<J> {
        let enabled = |e: &J| e.get("enabled").is_none_or(truthy);
        opts.get(k).and_then(J::as_array).into_iter().flatten().filter(|e| !st(e, name).is_empty() && enabled(e)).cloned().collect()
    };
    let env: JMap = entries("environmentVariableEntries", "key").iter().map(|e| (st(e, "key").to_string(), J::from(st(e, "value")))).collect();
    if !env.is_empty() {
        out.insert("EnvironmentVariables".into(), J::Object(env));
    }
    let mut args: Vec<String> = entries("commandLineArgumentEntries", "argument").iter().map(|e| st(e, "argument").to_string()).collect();
    let (lang, region) = (opts.get("language").and_then(J::as_str).unwrap_or(""), opts.get("region").and_then(J::as_str).unwrap_or(""));
    if !lang.is_empty() {
        args.extend(["-AppleLanguages".into(), format!("({lang})"), "-AppleTextDirection".into(), "NO".into()]);
        if !region.is_empty() {
            args.extend(["-AppleLocale".into(), format!("{lang}_{region}")]);
        }
    }
    if !args.is_empty() {
        out.insert("CommandLineArguments".into(), json!(args));
    }
    if !lang.is_empty() || !region.is_empty() {
        out.extend([("TestLanguage".into(), lang.into()), ("TestRegion".into(), region.into())]);
    }
    if let Some(n) = opts.get("defaultTestExecutionTimeAllowance").filter(|v| truthy(v)).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))) {
        out.insert("DefaultTestExecutionTimeAllowance".into(), n.into());
    }
    if let Some(v) = opts.get("testTimeoutsEnabled") {
        out.insert("TestTimeoutsEnabled".into(), truthy(v).into());
    }
    for (k, to) in [("selectedTests", "OnlyTestIdentifiers"), ("skippedTests", "SkipTestIdentifiers")] {
        if entry[k].as_array().is_some_and(|a| !a.is_empty()) {
            out.insert(to.into(), entry[k].clone());
        }
    }
    out
}

/// Resolved build settings: {target: settings} for the scheme (None) or one target (sweetpad settings show)
pub type Settings<'a> = &'a dyn Fn(Option<&str>) -> IndexMap<String, IndexMap<String, J>>;

/// The .xctestrun Xcode's build-for-testing writes for a tvOS / watchOS / visionOS simulator build (sweetpad's
/// generator is iOS-only), in the shape sweetpad writes for iOS. The test targets are the .xctest bundles the build
/// made: next to the apps (logic tests: Xcode's xctest tool hosts them), in an app's PlugIns (hosted unit tests) or in
/// a <Target>-Runner.app's PlugIns (UI tests, which drive their TEST_TARGET_NAME's app). Returns its path.
pub fn write_other_platform(a: &Args, plan: Option<&str>, settings: Settings) -> Result<Option<PathBuf>> {
    let Some(plat) = sim_platform(a.sdk()) else { return Ok(None) };
    let st0 = settings(None).into_iter().next().map(|s| s.1).unwrap_or_default();
    let g = |k: &str| st0.get(k).and_then(J::as_str).map(String::from);
    let (Some(built), cfg, eff) = (g("BUILT_PRODUCTS_DIR").map(PathBuf::from).filter(|b| b.is_dir()), g("CONFIGURATION").unwrap_or("Debug".into()), g("EFFECTIVE_PLATFORM_NAME").unwrap_or_default())
    else {
        return Ok(None);
    };
    let root = built.parent().unwrap_or(&built).to_path_buf();
    let t = format!("__TESTROOT__/{}", built.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let pf = format!("__PLATFORMS__/{plat}.platform/Developer");
    let scheme = a.scheme().unwrap_or("").to_string();
    let xpc = json!({"XCODE_SCHEME_NAME": scheme, "__XCODE_BUILT_PRODUCTS_DIR_PATHS": t, "__XPC_DYLD_FRAMEWORK_PATH": t, "__XPC_DYLD_LIBRARY_PATH": t});
    let env = |kv: J| {
        let mut e = xpc.clone();
        merge(&mut e, json!({"DYLD_FRAMEWORK_PATH": format!("{t}:{t}/PackageFrameworks:{pf}/Library/Frameworks"), "DYLD_LIBRARY_PATH": format!("{t}:{pf}/usr/lib")}));
        merge(&mut e, kv);
        e
    };
    let names = sorted_names(&built, |_| true);
    let apps: Vec<&String> = names.iter().filter(|f| f.ends_with(".app")).collect();
    let plain: Vec<&&String> = apps.iter().filter(|x| !x.ends_with("-Runner.app")).collect();
    let mut targets: Vec<J> = names
        .iter()
        .filter(|f| f.ends_with(".xctest"))
        .map(|f| {
            json!({"BlueprintName": f.trim_end_matches(".xctest"), "DependentProductPaths": [format!("{t}/{f}")], "TestBundlePath": format!("{t}/{f}"),
                   "TestHostPath": format!("{pf}/Library/Xcode/Agents/xctest"), "TestingEnvironmentVariables": env(json!({"DYLD_INSERT_LIBRARIES": RPAC}))})
        })
        .collect();
    for app in &apps {
        for f in sorted_names(&built.join(app).join("PlugIns"), |n| n.ends_with(".xctest")) {
            let name = f.trim_end_matches(".xctest").to_string();
            let mut d = json!({"BlueprintName": name, "TestBundlePath": format!("__TESTHOST__/PlugIns/{f}"), "TestHostPath": format!("{t}/{app}"),
                               "TestHostBundleIdentifier": bundle_id(&built.join(app)).unwrap_or_default()});
            let extra = if app.ends_with("-Runner.app") {
                let ui = settings(Some(&name)).get(&name).and_then(|m| m.get("TEST_TARGET_NAME")?.as_str().map(String::from));
                let uiapp = ui.and_then(|u| settings(Some(&u)).get(&u)?.get("FULL_PRODUCT_NAME")?.as_str().map(String::from)).or_else(|| (plain.len() == 1).then(|| plain[0].to_string()));
                let Some(uiapp) = uiapp else {
                    say(&format!("{name}: no app under test (TEST_TARGET_NAME) found; it is left out of the .xctestrun"));
                    continue;
                };
                json!({"IsUITestBundle": true, "IsXCTRunnerHostedTestBundle": true, "DependentProductPaths": [format!("{t}/{uiapp}"), format!("{t}/{app}"), format!("{t}/{app}/PlugIns/{f}")],
                       "TestingEnvironmentVariables": env(json!({})), "UITargetAppPath": format!("{t}/{uiapp}"), "UITargetAppCommandLineArguments": [],
                       "UITargetAppEnvironmentVariables": {"DYLD_FRAMEWORK_PATH": t, "DYLD_LIBRARY_PATH": t, "XCODE_SCHEME_NAME": scheme, "__XCODE_BUILT_PRODUCTS_DIR_PATHS": t,
                                                           "__XPC_DYLD_FRAMEWORK_PATH": t, "__XPC_DYLD_LIBRARY_PATH": t}})
            } else {
                json!({"IsAppHostedTestBundle": true, "DependentProductPaths": [format!("{t}/{app}"), format!("{t}/{app}/PlugIns/{f}")],
                       "TestingEnvironmentVariables": env(json!({"XCInjectBundleInto": "unused", "DYLD_INSERT_LIBRARIES": "__TESTHOST__/Frameworks/libXCTestBundleInject.dylib:/usr/lib/libRPAC.dylib"}))})
            };
            merge(&mut d, extra);
            targets.push(d);
        }
    }
    let mut configs: Vec<(String, JMap)> = vec![(cfg.clone(), JMap::new())];
    let mut entries: IndexMap<String, J> = IndexMap::new();
    // a test plan's run: its own test targets in its order, one configuration per plan configuration with its options
    // (one unnamed configuration is Xcode's "Test Scheme Action")
    if let Some(pj) = plan.and_then(|p| a.find_plan(p)).and_then(|f| serde_json::from_slice::<J>(&std::fs::read(f).ok()?).ok()).filter(J::is_object) {
        entries = pj["testTargets"].as_array().into_iter().flatten().filter(|x| x.is_object()).map(|x| (st(&x["target"], "name").to_string(), x.clone())).collect();
        targets.retain(|t| entries.contains_key(st(t, "BlueprintName")));
        targets.sort_by_key(|t| entries.get_index_of(st(t, "BlueprintName")));
        let base = pj["defaultOptions"].as_object().cloned().unwrap_or_default();
        let named: Vec<(String, JMap)> =
            pj["configurations"].as_array().into_iter().flatten().filter(|c| !st(c, "name").is_empty()).map(|c| (st(c, "name").to_string(), with_options(&base, c))).collect();
        configs = if named.is_empty() { vec![("Test Scheme Action".into(), base)] } else { named };
    }
    if targets.is_empty() {
        return Ok(None);
    }
    for t in &mut targets {
        let name = st(t, "BlueprintName").to_string();
        merge(
            t,
            json!({"CommandLineArguments": [], "EnvironmentVariables": {}, "ProductModuleName": name, "SystemAttachmentLifetime": "deleteOnSuccess", "UserAttachmentLifetime": "deleteOnSuccess"}),
        );
    }
    let (cname, _) = a.container_name();
    let tcs: Vec<J> = configs
        .iter()
        .map(|(n, opts)| {
            let ts: Vec<J> = targets
                .iter()
                .map(|t| {
                    let mut t = t.clone();
                    let keys = plan_target_keys(opts, entries.get(st(&t, "BlueprintName")).unwrap_or(&J::Null));
                    t.as_object_mut().unwrap().extend(keys);
                    t
                })
                .collect();
            json!({"IsEnabled": true, "Name": n, "TestTargets": ts})
        })
        .collect();
    let source_root = super::args::parent_abs(Path::new(&a.container().ok().flatten().map(|c| c.1).unwrap_or(".".into())));
    let run = json!({"ContainerInfo": {"ContainerName": cname, "SchemeName": scheme}, "TestConfigurations": tcs,
                     "__xctestrun_metadata__": {"FormatVersion": 2, "SweetPadProductsRoot": root, "SweetPadSourceRoot": source_root}});
    let first = if scheme.is_empty() { cname } else { scheme };
    let out = root.join(format!("{first}{}-{cfg}{eff}.xctestrun", plan.map(|p| format!("-{p}")).unwrap_or_default()));
    write_json(&out, &run)?;
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_like_apple() {
        let d: Dictionary = [
            ("b".to_string(), Value::Array(vec![])),
            ("a".to_string(), Value::String("x & <y>".into())),
            ("c".to_string(), Value::Dictionary(Dictionary::new())),
            ("d".to_string(), Value::Array(vec![Value::Boolean(true), Value::Integer(3.into()), Value::Real(600.0)])),
        ]
        .into_iter()
        .collect();
        let x = String::from_utf8(plist_xml(&Value::Dictionary(d))).unwrap();
        assert!(x.ends_with("<plist version=\"1.0\">\n<dict>\n\t<key>a</key>\n\t<string>x &amp; &lt;y&gt;</string>\n\t<key>b</key>\n\t<array/>\n\t<key>c</key>\n\t<dict/>\n\t<key>d</key>\n\t<array>\n\t\t<true/>\n\t\t<integer>3</integer>\n\t\t<real>600.0</real>\n\t</array>\n</dict>\n</plist>\n"));
    }

    #[test]
    fn rewrite_v1_keys() {
        let d =
            json!({"__xctestrun_metadata__": {"FormatVersion": 1}, "T": {"BlueprintName": "T", "TestBundlePath": "__TESTROOT__/Debug-iphonesimulator/T.xctest", "SkipTestIdentifiers": ["b", "a"]}});
        let c = Common { scheme: "S".into(), project_name: "P".into(), deps: vec!["__TESTROOT__/Debug-iphonesimulator/T.xctest".into()], identities: Some(Default::default()), ..Default::default() };
        let t = &rewrite(&d, &c, None, false, false)["T"];
        assert!(t.get("OnlyTestIdentifiers").is_none()); // (no key a target does not have)
        assert_eq!(t["SkipTestIdentifiers"], json!(["a", "b"]));
        assert_eq!((t["RunOrder"].clone(), st(t, "TestInteropMode"), st(&t["TestingEnvironmentVariables"], "DYLD_INSERT_LIBRARIES")), (json!(0), "complete", RPAC));
    }

    #[test]
    fn names_and_paths() {
        assert_eq!(file_name("S", "iphonesimulator", "27.2", Some("P")), "S_P_iphonesimulator27.2-arm64.xctestrun");
        assert_eq!(file_name("S", "xrsimulator", "27.2", None), "S_xrsimulator27.2-arm64.xctestrun");
        assert_eq!(common_path(&["/a/b/x.swift".into(), "/a/b/c/y.swift".into()]), "/a/b");
        assert_eq!(common_path(&["/a/x".into(), "/b/y".into()]), "/");
    }

    // ---- the rows of the fork's test_xcodebuild_xctestrun.py (written before the code there): the .xctestrun of a
    // tvOS / watchOS / visionOS simulator build, sweetpad's settings stubbed, the products made here

    struct Rig {
        root: PathBuf,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let root = std::env::temp_dir().join(format!("x86sim-xctr-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Rig { root }
        }

        fn bundle(p: &Path, bid: Option<&str>) {
            std::fs::create_dir_all(p).unwrap();
            let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
            write_json(&p.join("Info.plist"), &json!({"CFBundleIdentifier": bid.unwrap_or(&stem)})).unwrap();
        }

        fn full(b: &Path, apps: &[&str]) {
            for app in apps {
                Rig::bundle(&b.join(app), Some(&format!("com.example.{}", app.trim_end_matches(".app"))));
            }
            Rig::bundle(&b.join("App.app/PlugIns/U.xctest"), None);
            Rig::bundle(&b.join("L.xctest"), None);
            Rig::bundle(&b.join("UI-Runner.app"), Some("com.example.UI.xctrunner"));
            Rig::bundle(&b.join("UI-Runner.app/PlugIns/UI.xctest"), None);
        }

        /// (the file, its targets by name)
        fn run(&self, sdk: &str, st: &[(&str, &str, &str)], make: impl Fn(&Path)) -> (Option<PathBuf>, HashMap<String, J>) {
            let built = self.root.join("Build/Products").join(format!("Debug-{sdk}"));
            std::fs::create_dir_all(&built).unwrap();
            make(&built);
            let scheme: IndexMap<String, J> = [("BUILT_PRODUCTS_DIR", built.display().to_string()), ("CONFIGURATION", "Debug".into()), ("EFFECTIVE_PLATFORM_NAME", format!("-{sdk}"))]
                .into_iter()
                .map(|(k, v)| (k.to_string(), J::String(v)))
                .collect();
            let settings = |t: Option<&str>| -> IndexMap<String, IndexMap<String, J>> {
                match t {
                    None => [("App".to_string(), scheme.clone())].into_iter().collect(),
                    Some(t) => st.iter().filter(|x| x.0 == t).map(|x| (t.to_string(), [(x.1.to_string(), J::String(x.2.into()))].into_iter().collect())).collect(),
                }
            };
            let argv: Vec<String> = ["-project", &self.root.join("Demo.xcodeproj").display().to_string(), "-scheme", "Demo", "-sdk", sdk, "build-for-testing"].iter().map(|x| x.to_string()).collect();
            let a = super::super::args::parse(&argv).unwrap();
            let out = write_other_platform(&a, None, &settings).unwrap();
            let ts = out
                .as_ref()
                .map(|o| read_json(o).unwrap()["TestConfigurations"][0]["TestTargets"].as_array().unwrap().iter().map(|t| (super::st(t, "BlueprintName").to_string(), t.clone())).collect())
                .unwrap_or_default();
            (out, ts)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const ST: &[(&str, &str, &str)] = &[("UI", "TEST_TARGET_NAME", "App"), ("App", "FULL_PRODUCT_NAME", "App.app")];

    #[test]
    fn row1_logic_row2_hosted() {
        let r = Rig::new("r12");
        let (_, t) = r.run("watchsimulator", ST, |b| Rig::full(b, &["App.app"]));
        let l = &t["L"];
        assert_eq!(st(l, "TestHostPath"), "__PLATFORMS__/WatchSimulator.platform/Developer/Library/Xcode/Agents/xctest");
        assert_eq!(st(l, "TestBundlePath"), "__TESTROOT__/Debug-watchsimulator/L.xctest");
        assert_eq!(st(&l["TestingEnvironmentVariables"], "DYLD_INSERT_LIBRARIES"), RPAC);
        assert!(l.get("IsUITestBundle").is_none());
        let u = &t["U"];
        assert_eq!(u["IsAppHostedTestBundle"], json!(true));
        assert_eq!(st(u, "TestHostPath"), "__TESTROOT__/Debug-watchsimulator/App.app");
        assert_eq!(st(u, "TestHostBundleIdentifier"), "com.example.App");
        assert_eq!(st(u, "TestBundlePath"), "__TESTHOST__/PlugIns/U.xctest");
        assert!(st(&u["TestingEnvironmentVariables"], "DYLD_INSERT_LIBRARIES").contains("libXCTestBundleInject.dylib"));
    }

    #[test]
    fn row3_ui_row4_one_app() {
        let r = Rig::new("r3");
        let (_, t) = r.run("watchsimulator", ST, |b| Rig::full(b, &["Aaa.app", "App.app"]));
        let ui = &t["UI"];
        assert!(ui["IsUITestBundle"] == json!(true) && ui["IsXCTRunnerHostedTestBundle"] == json!(true));
        assert_eq!(st(ui, "TestHostPath"), "__TESTROOT__/Debug-watchsimulator/UI-Runner.app");
        assert_eq!(st(ui, "TestHostBundleIdentifier"), "com.example.UI.xctrunner");
        assert_eq!(st(ui, "UITargetAppPath"), "__TESTROOT__/Debug-watchsimulator/App.app");
        let r = Rig::new("r4");
        let (_, t) = r.run("watchsimulator", &[], |b| Rig::full(b, &["App.app"]));
        assert_eq!(st(&t["UI"], "UITargetAppPath"), "__TESTROOT__/Debug-watchsimulator/App.app");
    }

    #[test]
    fn row5_two_apps_no_target() {
        let r = Rig::new("r5");
        let (_, t) = r.run("watchsimulator", &[], |b| Rig::full(b, &["App.app", "Other.app"]));
        assert!(!t.contains_key("UI") && t.contains_key("U") && t.contains_key("L"));
    }

    #[test]
    fn row6_platforms() {
        for (sdk, plat) in [("appletvsimulator", "AppleTVSimulator"), ("xrsimulator", "XRSimulator")] {
            let r = Rig::new(sdk);
            let (out, t) = r.run(sdk, &[], |b| Rig::full(b, &["App.app"]));
            let out = out.unwrap();
            assert_eq!(out.file_name().unwrap().to_string_lossy(), format!("Demo-Debug-{sdk}.xctestrun"));
            assert_eq!(out.parent().unwrap(), r.root.join("Build/Products"));
            assert!(st(&t["L"], "TestHostPath").starts_with(&format!("__PLATFORMS__/{plat}.platform/")));
            assert!(st(&t["UI"]["TestingEnvironmentVariables"], "DYLD_FRAMEWORK_PATH").contains(&format!("{plat}.platform")));
        }
    }

    #[test]
    fn row7_nothing_built() {
        let r = Rig::new("r7");
        let (out, _) = r.run("watchsimulator", &[], |b| Rig::bundle(&b.join("App.app"), None));
        assert!(out.is_none());
    }
}
