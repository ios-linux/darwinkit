//! The XCTestConfiguration Xcode 27.2 hands a test process in `xcodebuild test-without-building` (read on the Mac from
//! XCTestConfiguration.activeTestConfiguration; NSKeyedArchiver, every key its initWithCoder: reads), test selection as
//! Xcode encodes -only-testing / -skip-testing, repetitions, -testLanguage / -testRegion, performance baselines.
use super::keyed::{archive, Ns};
use super::targets::Spec;
use std::collections::BTreeSet;
use std::path::Path;

/// A test identifier object (XCTTestIdentifier): components and options bits (1 container, 2 XCTest method, 4 Swift)
fn ident(c: Vec<String>, o: i64) -> Ns {
    let mut f = vec![("a", if o & 3 == 2 { Ns::Array(vec![]) } else { Ns::Null }), ("c", Ns::Array(c.into_iter().map(Ns::Str).collect())), ("o", Ns::Int(o))];
    for (k, bit) in [("oc", 1), ("ocm", 2), ("os", 4)] {
        if o & bit != 0 {
            f.push((k, Ns::Bool(true)));
        }
    }
    Ns::Obj(&["XCTTestIdentifier", "NSObject"], f)
}

/// The identifiers Xcode 27.2 puts in an XCTestConfiguration for an -only-testing / -skip-testing string: XCTest's
/// ("Class": o 3; "Class/method": o 2, "Class/method()": o 6, a skip both) and Swift Testing's (the components as
/// written, o 0 for a test, 5 for one with labelled arguments "f(x:)", 1 for a suite; "Class" also gets o 0)
pub fn test_identifiers(s: &str, skip: bool) -> Vec<(i64, Vec<String>)> {
    let parts: Vec<String> = s.split('/').filter(|p| !p.is_empty()).map(String::from).collect();
    let Some(last) = parts.last().cloned() else { return vec![] };
    let mut out = vec![];
    let lone_class = parts.len() == 1 && !last.ends_with(')');
    if lone_class {
        out.push((3, parts.clone()));
    } else if parts.len() == 2 {
        let m = match last.find('(') {
            Some(k) if last.ends_with(')') => last[..k].to_string(),
            _ => last.clone(),
        };
        let c = vec![parts[0].clone(), m];
        let swift = last.ends_with(')');
        if swift && !skip {
            out.push((6, c));
        } else {
            out.push((2, c.clone()));
            if skip {
                out.push((6, c));
            }
        }
    }
    out.push((
        if last.ends_with(":)") {
            5
        } else if last.ends_with(')') {
            0
        } else {
            1
        },
        parts.clone(),
    ));
    if lone_class {
        out.push((0, parts));
    }
    out
}

fn identifier_set(ids: &[String], skip: bool) -> Ns {
    Ns::Obj(&["XCTTestIdentifierSet", "NSObject"], vec![("identifiers", Ns::Array(ids.iter().flat_map(|x| test_identifiers(x, skip)).map(|(o, c)| ident(c, o)).collect()))])
}

/// XCTTagSelection of Swift Testing tag names (Xcode 27.2's: mode 1, XCTest's tests not included)
fn tag_selection(tags: &[String]) -> Ns {
    let set: BTreeSet<&String> = tags.iter().collect();
    Ns::Obj(
        &["XCTTagSelection", "NSObject"],
        vec![
            ("XCTTagSelectionIncludeXCTests", Ns::Bool(false)),
            ("XCTTagSelectionMode", Ns::Int(1)),
            ("XCTTagSelectionTagSet", Ns::Set(set.into_iter().map(|x| Ns::Obj(&["XCTTag", "NSObject"], vec![("XCTTagSourceCodeRepresentation", x.clone().into())])).collect())),
        ],
    )
}

/// Xcode 27.2's capabilities as an IDE (the configuration of a runner it started carries them)
const XCODE_IDE_CAPABILITIES: [(&str, i64); 18] = [
    ("XCTIssue capability", 1),
    ("delayed attachment transfer", 1),
    ("expected failure test capability", 1),
    ("in-process test parallelization capability", 1),
    ("lazy test case snapshots", 1),
    ("monitoring crash reports for additional processes", 1),
    ("request diagnostics for specific devices", 1),
    ("request spindump capability", 1),
    ("runner plan", 1),
    ("skipped suite capability", 1),
    ("skipped test capability", 1),
    ("sync crash reporter capability", 1),
    ("test case run configurations", 1),
    ("test iterations", 3),
    ("test timeout capability", 1),
    ("traits", 1),
    ("ubiquitous test identifiers", 1),
    ("unified issue recorded", 1),
];

/// XCTRepetitionMode (1 until failure, 2 retry, 3 fixed), the maximum iterations, the result bundle's name for it
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Repetition {
    pub mode: i64,
    pub total: i64,
    pub name: &'static str,
}

/// What the run's options say of repetitions and time limits
#[derive(Clone, Debug, Default)]
pub struct RunOpts {
    pub iterations: Option<i64>,
    pub retry: bool,
    pub until_failure: bool,
    pub relaunch: bool,
    pub timeouts: Option<bool>,
    pub default_allowance: Option<i64>,
    pub max_allowance: Option<i64>,
    /// a random order's seed (a test plan's TestExecutionOrdering random)
    pub seed: i64,
}

fn rep_kind(mode: i64, total: Option<i64>) -> Option<Repetition> {
    let (default, name) = match mode {
        1 => (100, "RunUntilFailure"),
        2 => (3, "RunRetryOnFailure"),
        3 => (1, "FixedIterations"),
        _ => return None,
    };
    Some(Repetition { mode, total: total.filter(|t| *t != 0).unwrap_or(default), name })
}

/// The run's repetition (x86sim test's options, else the target's test plan configuration's), None for one run each
pub fn repetition(o: &RunOpts, t: Option<&Spec>) -> Option<Repetition> {
    if o.until_failure {
        return rep_kind(1, o.iterations);
    }
    if o.retry {
        return rep_kind(2, o.iterations);
    }
    if o.iterations.is_some() {
        return rep_kind(3, o.iterations);
    }
    let pol = t?.dict("TestRepetitionPolicy")?;
    let n = |k: &str| pol.get(k).and_then(|v| v.as_signed_integer());
    rep_kind(n("XCTRepetitionMode")?, n("XCTMaximumIterations"))
}

/// a UI test's app: (path, bundle id, arguments, environment)
pub type TargetApp<'a> = (&'a str, &'a str, &'a [String], &'a [(String, String)]);

/// What a test process's configuration depends on beyond its target
pub struct Config<'a> {
    pub bundle: &'a str,
    pub module: &'a str,
    pub target_app: Option<TargetApp<'a>>,
    pub only: Option<&'a [String]>,
    pub skip: &'a [String],
    pub interop: i64,
    pub t: &'a Spec,
    pub scheme: &'a Scheme,
    pub opts: &'a RunOpts,
    /// (relative path, URL) of a performance baseline for this machine and device
    pub baseline: Option<(String, String)>,
    /// for an IDE session: what Xcode's has too (results to the IDE, its capabilities, the scheme's apps)
    pub ide: bool,
    /// a parallel worker the IDE hands tests to
    pub driven: bool,
}

/// (bundle id, localizations, supported orientations keys of its Info.plist)
pub type BundleInfo = (String, Vec<String>, Vec<(String, plist::Value)>);

/// What Xcode puts in every test process's configuration about the scheme
#[derive(Clone, Debug, Default)]
pub struct Scheme {
    pub project: Option<String>,
    pub image_names: Vec<String>,
    pub bundle_ids: Vec<String>,
    pub bundle_infos: Vec<BundleInfo>,
    pub automation: Option<String>,
    /// bundle id -> its build product
    pub app_deps: Vec<(String, String)>,
}

fn pv(v: &plist::Value) -> Ns {
    match v {
        plist::Value::String(s) => Ns::Str(s.clone()),
        plist::Value::Boolean(b) => Ns::Bool(*b),
        plist::Value::Integer(i) => Ns::Int(i.as_signed().unwrap_or(0)),
        plist::Value::Real(x) => Ns::Real(*x),
        plist::Value::Array(a) => Ns::Array(a.iter().map(pv).collect()),
        plist::Value::Dictionary(d) => Ns::Dict(d.iter().map(|(k, v)| (k.clone(), pv(v))).collect()),
        _ => Ns::Null,
    }
}

const LIFETIMES: [(&str, i64); 3] = [("keepAlways", 0), ("deleteOnSuccess", 1), ("keepNever", 2)];

fn lifetime(t: &Spec, k: &str) -> i64 {
    t.s(k).and_then(|v| LIFETIMES.iter().find(|x| x.0 == v).map(|x| x.1)).unwrap_or(1)
}

fn set(v: &[String]) -> Ns {
    if v.is_empty() {
        return Ns::Null;
    }
    let s: BTreeSet<&String> = v.iter().collect();
    Ns::Set(s.into_iter().map(|x| Ns::Str(x.clone())).collect())
}

/// The configuration's archive
pub fn configuration(c: &Config) -> Vec<u8> {
    let (t, sc, o) = (c.t, c.scheme, c.opts);
    let rep = repetition(o, Some(t));
    let to_run = c.only.map(|ids| identifier_set(ids, false)).unwrap_or(Ns::Null);
    let tags = |k: &str| t.dict(k).map(|d| d.get("Tags").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|x| x.as_string().map(String::from)).collect::<Vec<_>>());
    let sel = Ns::Obj(
        &["XCTTestSelection", "NSObject"],
        vec![
            ("IdentifiersToRun", to_run.clone()),
            ("IdentifiersToSkip", identifier_set(c.skip, true)),
            // a test plan target's Swift Testing tags (OnlyTestingTags / SkipTestingTags), XCTest's own tests not included
            ("TagsToRun", tags("OnlyTestingTags").map_or(Ns::Null, |x| tag_selection(&x))),
            ("TagsToSkip", tag_selection(&tags("SkipTestingTags").unwrap_or_default())),
        ],
    );
    let random = t.s("TestExecutionOrdering").as_deref() == Some("random");
    let url = |u: String| Ns::Url(u);
    let (tpath, tbid, targs, tenv) = c.target_app.map_or((None, None, &[][..], None), |(p, b, a, e)| (Some(p), Some(b), a, Some(e)));
    let ui = tpath.is_some();
    let f: Vec<(&'static str, Ns)> = vec![
        (
            "ApplicationBundleInfos",
            if ui && !sc.bundle_infos.is_empty() {
                Ns::Dict(
                    sc.bundle_infos
                        .iter()
                        .map(|(b, locs, info)| {
                            (
                                b.clone(),
                                Ns::Obj(
                                    &["XCTApplicationBundleInfo", "NSObject"],
                                    vec![("localizations", set(locs)), ("info", Ns::Dict(info.iter().map(|(k, v)| (k.clone(), pv(v))).collect())), ("infoUnprocessed", Ns::Bool(true))],
                                ),
                            )
                        })
                        .collect(),
                )
            } else {
                Ns::Null
            },
        ),
        ("EnablePerformanceTestsDiagnostics", Ns::Null),
        (
            "IDECapabilities",
            if c.ide {
                Ns::Obj(&["XCTCapabilities", "NSObject"], vec![("capabilities-dictionary", Ns::Dict(XCODE_IDE_CAPABILITIES.iter().map(|(k, v)| (k.to_string(), Ns::Int(*v))).collect()))])
            } else {
                Ns::Null
            },
        ),
        ("IsMemoryTaggingAddressSanitizerEnabled", Ns::Bool(false)),
        ("aggregateStatisticsBeforeCrash", Ns::MutDict(vec![("XCSuiteRecordsKey".into(), Ns::MutDict(vec![]))])),
        ("applicationCrashDetectionPolicy", Ns::Obj(&["XCTApplicationCrashDetectionPolicy", "NSObject"], vec![("XCTApplicationCrashDetectionSeverity", Ns::Int(2))])),
        ("automationFrameworkPath", sc.automation.clone().into()),
        ("baseTestsURL", sc.project.as_ref().map_or(Ns::Null, |p| url(format!("test://com.apple.xcode/{}/{}", super::url_part(p), super::url_part(c.module))))),
        // a performance baseline for this machine and device, as Xcode's harness hands it to XCTest
        ("baselineFileRelativePath", c.baseline.as_ref().map_or(Ns::Null, |b| Ns::Str(b.0.clone()))),
        ("baselineFileURL", c.baseline.as_ref().map_or(Ns::Null, |b| url(b.1.clone()))),
        ("bundleIDsForCrashReportEmphasis", set(&sc.bundle_ids)),
        ("defaultTestExecutionTimeAllowance", Ns::Num(o.default_allowance.or(t.num("DefaultTestExecutionTimeAllowance").map(|x| x as i64)).filter(|x| *x != 0).unwrap_or(600))),
        ("deferSymbolicationToHarness", Ns::Bool(false)),
        ("disablePerformanceMetrics", Ns::Bool(false)),
        ("emitOSLogs", Ns::Bool(false)),
        ("formatVersion", Ns::Int(2)),
        ("gatherLocalizableStringsData", Ns::Bool(false)),
        ("hangDetectionPolicy", Ns::Obj(&["XCTHangDetectionPolicy", "NSObject"], vec![("detectionEnabled", Ns::Bool(false)), ("durationThreshold", Ns::Real(1.0)), ("severity", Ns::Int(0))])),
        ("inProcessParallelizationEnabled", Ns::Bool(true)),
        ("initializeForMultiDevice", Ns::Bool(false)),
        ("initializeForUITesting", Ns::Bool(ui)),
        ("leaksCheckingMode", Ns::Int(0)),
        ("maximumTestExecutionTimeAllowance", o.max_allowance.or(t.num("MaximumTestExecutionTimeAllowance").map(|x| x as i64)).filter(|x| *x != 0).map_or(Ns::Null, Ns::Num)),
        ("multiDevicePlatformVersionMap", Ns::Null),
        ("multiDeviceRemoteRunnerPlatformMap", Ns::Null),
        ("multiDeviceRequirementsFilePath", Ns::Null),
        ("performanceTestConfiguration", Ns::Null),
        ("preferredScreenCaptureFormat", Ns::Int(1)),
        ("productModuleName", c.module.into()),
        // a test plan's random order: XCTest's ordering 1 with this run's seed, as Xcode picks one
        ("randomExecutionOrderingSeed", if random { Ns::Num(o.seed) } else { Ns::Null }),
        (
            "repetitionPolicy",
            Ns::Obj(
                &["XCTRepetitionPolicy", "NSObject"],
                vec![
                    ("XCTMaximumIterations", Ns::Int(rep.map_or(1, |r| r.total))),
                    ("XCTRepeatInNewRunnerProcess", Ns::Bool(rep.is_some() && o.relaunch)),
                    ("XCTRepetitionMode", Ns::Int(rep.map_or(0, |r| r.mode))),
                ],
            ),
        ),
        // no IDE session: XCTest reports to its log only (reportResultsToIDE / sessionIdentifier unset)
        ("reportActivities", Ns::Bool(true)),
        ("reportResultsToIDE", Ns::Bool(c.ide)),
        ("resultChannelConfiguration", Ns::Null),
        ("runAsMultiDeviceRemoteRunner", Ns::Bool(false)),
        ("runtimeDiagnosticsPolicy", Ns::Obj(&["XCTRuntimeDiagnosticsPolicy", "NSObject"], vec![])),
        ("sessionIdentifier", Ns::Null),
        ("shouldExtractMultiDeviceRequirements", Ns::Bool(false)),
        ("symbolicationImageNames", set(&sc.image_names)),
        // deleteOnSuccess by default, as Xcode: failure screenshots are kept
        ("systemAttachmentLifetime", Ns::Int(lifetime(t, "SystemAttachmentLifetime"))),
        ("targetApplicationArguments", Ns::Array(targs.iter().map(|x| Ns::Str(x.clone())).collect())),
        ("targetApplicationBundleID", tbid.map(String::from).into()),
        ("targetApplicationEnvironment", tenv.map_or(Ns::Null, |e| Ns::Dict(e.iter().map(|(k, v)| (k.clone(), Ns::Str(v.clone()))).collect()))),
        // (with testApplicationDependencies XCUIApplication has the IDE launch the app: only with an IDE session)
        ("targetApplicationPath", tpath.map(String::from).into()),
        ("testApplicationDependencies", if c.ide && !sc.app_deps.is_empty() { Ns::Dict(sc.app_deps.iter().map(|(k, v)| (k.clone(), Ns::Str(v.clone()))).collect()) } else { Ns::Null }),
        ("testApplicationUserOverrides", Ns::Null),
        ("testBundleRelativePath", rel_bundle(c.bundle).into()),
        ("testBundleURL", url(format!("{}/", c.bundle.trim_end_matches('/')))),
        ("testExecutionOrdering", Ns::Int(random as i64)),
        ("testIdentifiersToRun", to_run),
        ("testInstructionsSet", Ns::Null),
        ("testInteropMode", Ns::Int(c.interop)),
        ("testSelection", sel),
        ("testTimeoutsEnabled", Ns::Bool(o.timeouts.unwrap_or(t.flag("TestTimeoutsEnabled")))),
        ("testsDrivenByIDE", Ns::Bool(c.driven && c.ide)),
        ("testsMustRunOnMainThread", Ns::Bool(ui)),
        ("traceCollectionEnabled_v2", Ns::Null),
        ("treatMissingBaselinesAsFailures", Ns::Bool(false)),
        ("userAttachmentLifetime", Ns::Int(lifetime(t, "UserAttachmentLifetime"))),
    ];
    archive(&Ns::Obj(&["XCTestConfiguration", "NSObject"], f))
}

/// testBundleRelativePath: a hosted bundle's path in its host app (PlugIns/<name>.xctest)
fn rel_bundle(b: &str) -> Option<String> {
    let k = b.rfind(".app/PlugIns/")?;
    let r = b[k + 5..].trim_end_matches('/');
    (r.ends_with(".xctest") && r.matches('/').count() == 1).then(|| r.to_string())
}

/// Swift Testing's Interop.Mode by an .xctestrun's TestInteropMode (none / limited / complete / strict); limited without
pub fn interop_mode(t: &Spec) -> i64 {
    match t.s("TestInteropMode").unwrap_or("limited".into()).to_lowercase().as_str() {
        "none" => 0,
        "complete" => 2,
        "strict" => 3,
        _ => 1,
    }
}

/// (identifiers to run, to skip) of a target from -only-testing / -skip-testing (Target[/Class[/test]], or Class[/test]
/// for every target) and the .xctestrun's own lists; None: the target is left out. An empty run list: every test.
/// strict (xcodebuild's): the first part is always a target, so a skip of no target skips nothing
pub fn selection(t: &Spec, only: &[String], skip: &[String], names: &BTreeSet<String>, strict: bool) -> Option<(Vec<String>, Vec<String>)> {
    let mine_names: BTreeSet<&String> = std::iter::once(&t.name).chain(&t.modules).collect();
    // Some(None): the whole target; Some(Some(list)); None: nothing about it
    let mine = |ids: &[String]| -> Option<Option<Vec<String>>> {
        let mut out = vec![];
        for i in ids {
            let p: Vec<&str> = i.split('/').filter(|x| !x.is_empty()).collect();
            if p.is_empty() {
                continue;
            }
            if names.contains(p[0]) {
                if !mine_names.contains(&p[0].to_string()) {
                    continue;
                }
                if p.len() == 1 {
                    return Some(None);
                }
                out.push(p[1..].join("/"));
            } else if !strict {
                out.push(p.join("/"));
            }
        }
        (!out.is_empty()).then_some(Some(out))
    };
    let (o, s) = (mine(only), mine(skip));
    if s == Some(None) || (!only.is_empty() && o.is_none()) {
        return None;
    }
    let mut o = o.flatten().unwrap_or_default();
    let mut s = s.flatten().unwrap_or_default();
    o.extend(t.strs("OnlyTestIdentifiers"));
    s.extend(t.strs("SkipTestIdentifiers"));
    Some((o, s))
}

/// xcodebuild's error for an -only-testing whose first part is no test target of the run (Xcode 27.2 refuses it,
/// exit 70; x86sim test alone takes a bare Class for every target)
pub fn start_error(xcodebuild: bool, only: &[String], names: &BTreeSet<String>) -> Option<String> {
    if !xcodebuild {
        return None;
    }
    only.iter().find_map(|i| {
        let p = i.split('/').find(|x| !x.is_empty())?;
        (!names.contains(p)).then(|| format!("Tests in the target \u{201c}{p}\u{201d} can\u{2019}t be run because \u{201c}{p}\u{201d} isn\u{2019}t a member of the specified test plan or scheme."))
    })
}

/// An .xctestrun's CommandLineArguments as Xcode launches them: each entry split into words as a shell does
pub fn launch_words(args: &[String]) -> Vec<String> {
    args.iter().flat_map(|x| shlex::split(x).unwrap_or_else(|| x.split_whitespace().map(String::from).collect())).collect()
}

const RTL: [&str; 16] = ["ar", "arc", "ckb", "dv", "fa", "he", "iw", "ks", "ku", "pa-Arab", "ps", "sd", "syr", "ug", "ur", "yi"];

/// The test process's arguments for -testLanguage L / -testRegion R: "-AppleLanguages (L) -AppleTextDirection YES|NO"
/// and "-AppleLocale <lang>_R" (the language L, else the device's first)
pub fn locale_args(language: Option<&str>, region: Option<&str>, data: &Path) -> Vec<String> {
    let base = |l: &str| l.split(['-', '_']).next().unwrap_or(l).to_string();
    let mut out = vec![];
    if let Some(l) = language {
        out.extend(["-AppleLanguages".into(), format!("({l})"), "-AppleTextDirection".into(), if RTL.contains(&base(l).as_str()) || RTL.contains(&l) { "YES" } else { "NO" }.into()]);
    }
    if let Some(r) = region {
        let lang = language.map(String::from).unwrap_or_else(|| {
            plist::Value::from_file(data.join("Library/Preferences/.GlobalPreferences.plist"))
                .ok()
                .and_then(|v| v.into_dictionary()?.get("AppleLanguages")?.as_array()?.first()?.as_string().map(String::from))
                .unwrap_or("en".into())
        });
        out.extend(["-AppleLocale".into(), format!("{}_{r}", base(&lang))]);
    }
    out
}

/// the environment Xcode 27.2 launches a UI test's app with: the products for dyld, the runtime's Main Thread Checker
/// and RPAC, logging and diagnostics settings
pub fn xcode_app_env(products: &str, scheme: &str) -> Vec<(String, String)> {
    [
        ("__XPC_DYLD_FRAMEWORK_PATH", products),
        ("CA_ASSERT_MAIN_THREAD_TRANSACTIONS", "0"),
        ("__XCODE_BUILT_PRODUCTS_DIR_PATHS", products),
        ("__XPC_DYLD_LIBRARY_PATH", products),
        ("LLVM_PROFILE_FILE", "/dev/null"),
        ("CA_DEBUG_TRANSACTIONS", "0"),
        ("DYLD_FRAMEWORK_PATH", products),
        ("DYLD_INSERT_LIBRARIES", "/usr/lib/libMainThreadChecker.dylib:/usr/lib/libRPAC.dylib:/usr/lib/libRPAC.dylib"),
        ("XCODE_SCHEME_NAME", scheme),
        ("PERFC_SUPPRESS_SYSTEM_REPORTS", "1"),
        ("DYLD_LIBRARY_PATH", products),
        ("NSUnbufferedIO", "YES"),
        ("SWIFT_BACKTRACE", "enable=no"),
        ("OS_ACTIVITY_DT_MODE", "YES"),
        ("APP_DISTRIBUTOR_ID_OVERRIDE", "com.apple.AppStore"),
        ("PERFC_RESET_INSERT_LIBRARIES", "1"),
        ("__XPC_LLVM_PROFILE_FILE", "/dev/null"),
        ("TERM", "dumb"),
        ("PERFC_ENABLE_PROFILE_MODE", "1"),
        ("OS_ACTIVITY_MODE", "info"),
        ("PERFC_ENABLE_EXTENDED_DIAGNOSTIC_FORMAT", "1"),
        ("IDE_CHOSEN_LOGGING_METHOD", "1"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

// ---- performance baselines (Xcode's xcbaselines: Swift Build copies <project>/xcshareddata/xcbaselines/<target>.xcbaseline
// into the test bundle; a run destination is a machine and a device, matched exactly)

/// This machine as a baseline's localComputer (Xcode's keys, Linux's facts)
fn host_record() -> plist::Dictionary {
    let (mut kind, mut packages, mut physical) = (String::new(), BTreeSet::new(), None);
    for ln in std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default().lines() {
        let (k, v) = ln.split_once(':').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((ln, ""));
        match k {
            "model name" if kind.is_empty() => kind = v.into(),
            "physical id" => {
                packages.insert(v.to_string());
            }
            "cpu cores" if physical.is_none() => physical = v.parse::<i64>().ok(),
            _ => {}
        }
    }
    let cores = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1);
    let model = std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name").map(|s| s.trim().to_string()).unwrap_or_default();
    let n = packages.len().max(1) as i64;
    let mut d = plist::Dictionary::new();
    d.insert("busSpeedInMHz".into(), 0.into());
    d.insert("cpuCount".into(), n.into());
    d.insert("cpuKind".into(), if kind.is_empty() { super::writer::uname().1 } else { kind }.into());
    d.insert("cpuSpeedInMHz".into(), 0.into());
    d.insert("logicalCPUCoresPerPackage".into(), (cores / n).into());
    d.insert("modelCode".into(), if model.is_empty() { "Linux".into() } else { model }.into());
    d.insert("physicalCPUCoresPerPackage".into(), physical.unwrap_or(cores / n).into());
    d.insert("platformIdentifier".into(), "com.x86sim.platform.linux".into());
    d
}

fn destination(code: &str, platform: &str) -> plist::Value {
    let mut td = plist::Dictionary::new();
    td.insert("modelCode".into(), code.into());
    td.insert("platformIdentifier".into(), platform.into());
    let mut d = plist::Dictionary::new();
    d.insert("localComputer".into(), host_record().into());
    d.insert("targetArchitecture".into(), "arm64".into());
    d.insert("targetDevice".into(), td.into());
    d.into()
}

/// The bundle's baseline for this machine and device: its relative path
pub fn baseline_for(bundle: &Path, code: &str, platform: &str) -> Option<String> {
    let info = super::targets::read_plist(&bundle.join("xcbaselines/Info.plist")).ok()?;
    let want = destination(code, platform);
    info.get("runDestinationsByUUID")?.as_dictionary()?.iter().find(|(u, d)| **d == want && bundle.join(format!("xcbaselines/{u}.plist")).is_file()).map(|(u, _)| format!("xcbaselines/{u}.plist"))
}

/// Xcode's "Set Baseline" for a target's performance tests: each metric's average into
/// <project>/xcshareddata/xcbaselines/<target GUID>.xcbaseline, for this machine and device. The folder.
pub fn record_baselines(project: &Path, target: &str, tests: &[super::model::Test], code: &str, platform: &str) -> Option<std::path::PathBuf> {
    let pbx = std::fs::read_to_string(project.join("project.pbxproj")).ok()?;
    // the target's id: its PBXNativeTarget block names it
    let re = regex_lite::Regex::new(r"(?s)([0-9A-Fa-f]{24}) (?:/\*[^*]*\*/ )?= \{\s*isa = PBXNativeTarget;(.*?)\n\s*\};").ok()?;
    let name_re = regex_lite::Regex::new(&format!(r#"\bname = "?{}"?;"#, regex_lite::escape(target))).ok()?;
    let guid = re.captures_iter(&pbx).find(|c| name_re.is_match(&c[2]))?[1].to_string();
    let d = project.join("xcshareddata/xcbaselines").join(format!("{guid}.xcbaseline"));
    std::fs::create_dir_all(&d).ok()?;
    let mut info = super::targets::read_plist(&d.join("Info.plist")).unwrap_or_default();
    let want = destination(code, platform);
    let mut dests = info.get("runDestinationsByUUID").and_then(|v| v.as_dictionary()).cloned().unwrap_or_default();
    let u = match dests.iter().find(|(_, v)| **v == want) {
        Some((k, _)) => k.clone(),
        None => {
            let key = serde_json::to_string(&plist_json(&want)).unwrap_or_default();
            let u = crate::mksimdevice::uuid5_url(format!("x86sim-baseline:{key}").as_bytes());
            dests.insert(u.clone(), want);
            u
        }
    };
    info.insert("runDestinationsByUUID".into(), dests.into());
    plist::Value::Dictionary(info).to_file_xml(d.join("Info.plist")).ok()?;
    let bp = d.join(format!("{u}.plist"));
    let mut base = super::targets::read_plist(&bp).unwrap_or_default();
    let mut classes = base.get("classNames").and_then(|v| v.as_dictionary()).cloned().unwrap_or_default();
    for t in tests {
        for m in t.metrics.iter().filter(|m| !m.values.is_empty()) {
            let avg = super::round(super::fsum(m.values.iter().copied()) / m.values.len() as f64, 6);
            let mut e = plist::Dictionary::new();
            e.insert("baselineAverage".into(), avg.into());
            e.insert("baselineIntegrationDisplayName".into(), "Local Baseline".into());
            let mut cd = classes.get(t.short_class()).and_then(|v| v.as_dictionary()).cloned().unwrap_or_default();
            let mut td = cd.get(&t.swift_name()).and_then(|v| v.as_dictionary()).cloned().unwrap_or_default();
            td.insert(m.id.clone().unwrap_or_default(), e.into());
            cd.insert(t.swift_name(), td.into());
            classes.insert(t.short_class().to_string(), cd.into());
        }
    }
    base.insert("classNames".into(), classes.into());
    plist::Value::Dictionary(base).to_file_xml(&bp).ok()?;
    Some(d)
}

/// A plist as JSON with sorted keys (the destination's name for its UUID, as Python's json.dumps(sort_keys=True))
fn plist_json(v: &plist::Value) -> serde_json::Value {
    match v {
        plist::Value::Dictionary(d) => serde_json::Value::Object(d.iter().map(|(k, v)| (k.clone(), plist_json(v))).collect()),
        plist::Value::Array(a) => serde_json::Value::Array(a.iter().map(plist_json).collect()),
        plist::Value::String(s) => s.clone().into(),
        plist::Value::Integer(i) => i.as_signed().unwrap_or(0).into(),
        plist::Value::Real(x) => (*x).into(),
        plist::Value::Boolean(b) => (*b).into(),
        _ => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(s: &str, skip: bool) -> Vec<(i64, Vec<&str>)> {
        test_identifiers(s, skip).into_iter().map(|(o, c)| (o, c.iter().map(|x| Box::leak(x.clone().into_boxed_str()) as &str).collect())).collect()
    }

    /// rows 1-7: Xcode 27.2's identifiers for each -only-testing / -skip-testing form
    #[test]
    fn identifiers() {
        assert_eq!(ids("DumpXCTests", false), vec![(3, vec!["DumpXCTests"]), (1, vec!["DumpXCTests"]), (0, vec!["DumpXCTests"])]);
        assert_eq!(ids("DumpXCTests/testDump", false), vec![(2, vec!["DumpXCTests", "testDump"]), (1, vec!["DumpXCTests", "testDump"])]);
        assert_eq!(ids("DumpXCTests/testDump()", false), vec![(6, vec!["DumpXCTests", "testDump"]), (0, vec!["DumpXCTests", "testDump()"])]);
        assert_eq!(ids("dumpConfig()", false), vec![(0, vec!["dumpConfig()"])]);
        assert_eq!(ids("CalcKitXCTests/testAdd", true), vec![(2, vec!["CalcKitXCTests", "testAdd"]), (6, vec!["CalcKitXCTests", "testAdd"]), (1, vec!["CalcKitXCTests", "testAdd"])]);
        assert_eq!(ids("f(x:)", false), vec![(5, vec!["f(x:)"])]);
    }

    /// rows 8 and 21: selections per target, x86sim test's and xcodebuild's
    #[test]
    fn selections() {
        let t = Spec { name: "CalcKitPackageTests".into(), modules: vec!["CalcKitTests".into()], ..Default::default() };
        let names: BTreeSet<String> = ["CalcKitPackageTests", "CalcKitTests", "Other"].map(String::from).into();
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(selection(&t, &v(&["CalcKitTests/Suite/test()"]), &[], &names, false), Some((v(&["Suite/test()"]), vec![])));
        assert_eq!(selection(&t, &v(&["CalcKitPackageTests/C/m"]), &v(&["CalcKitTests/f()"]), &names, false), Some((v(&["C/m"]), v(&["f()"]))));
        assert_eq!(selection(&t, &v(&["Other/C/m"]), &[], &names, false), None);
        assert_eq!(selection(&t, &[], &v(&["CalcKitTests"]), &names, false), None);
        let t = Spec { name: "XCTestDemoTests".into(), ..Default::default() };
        let names: BTreeSet<String> = ["XCTestDemoTests", "XCTestDemoLogicTests"].map(String::from).into();
        assert_eq!(selection(&t, &[], &v(&["CalcTests"]), &names, false), Some((vec![], v(&["CalcTests"]))));
        assert_eq!(selection(&t, &[], &v(&["CalcTests"]), &names, true), Some((vec![], vec![])));
        assert_eq!(selection(&t, &[], &v(&["XCTestDemoTests/CalcTests"]), &names, true), Some((vec![], v(&["CalcTests"]))));
        assert_eq!(
            start_error(true, &v(&["XCTestDemoTests/CalcTests", "CalcTests/testAdd"]), &names).unwrap(),
            "Tests in the target \u{201c}CalcTests\u{201d} can\u{2019}t be run because \u{201c}CalcTests\u{201d} isn\u{2019}t a member of the specified test plan or scheme."
        );
        assert_eq!(start_error(true, &v(&["XCTestDemoTests/CalcTests"]), &names), None);
        assert_eq!(start_error(false, &v(&["CalcTests"]), &names), None);
        assert_eq!(launch_words(&v(&["-ProbeFrench YES", "-a"])), v(&["-ProbeFrench", "YES", "-a"]));
        assert_eq!(rel_bundle("/V/x/App.app/PlugIns/T.xctest"), Some("PlugIns/T.xctest".into()));
        assert_eq!(rel_bundle("/V/x/T.xctest"), None);
    }
}
