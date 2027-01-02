//! The result bundle's records, tests and diagnostics from a run's results (the action log: actionlog.rs). Facts:
//!
//! - test-results' views are computed from the legacy graph: ActionsInvocationRecord -> actions[ActionRecord]
//!   .actionResult.testsRef -> ActionTestPlanRunSummaries -> testableSummaries (one per target) -> "All tests" ->
//!   "<Target>.xctest" -> class -> ActionTestMetadata.summaryRef -> ActionTestSummary. Swift tests' ids are
//!   "Class/test()"; Swift Testing's by their suite path, beside "All tests".
//! - Expected failures: testStatus "Expected Failure", ActionTestExpectedFailure {failureReason, failureSummary with
//!   isTopLevelFailure false}; not in the issues' testFailureSummaries.
//! - Issue call stacks: every frame captured, symbolInfo only for test-bundle frames with a source line (the UI
//!   runner's frames by symbol alone); ActionTestFailureSummary.lineNumber 1-based, the issue URL's line 0-based.
//! - The screen recording is "kXCTAttachmentScreenRecording"; attachments sit in the activity they were added in,
//!   files "<name>_<index>_<activity uuid>.<ext>".
//! - environmentDescription "<scheme> · Built with macOS <version>": the Linux host's record leaves the version empty.
use super::bundle::{o, vb, vd, vi, vs, vso, vt, vto, Store, Val};
use super::model::*;
use super::{file_name, url_part};
use anyhow::Result;
use regex_lite::Regex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const RUN_NAME: &str = "Test Scheme Action";

/// action.xccovarchive's Metadata.plist
const METADATA_PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>formatVersion</key>\n\t<integer>1</integer>\n</dict>\n</plist>\n";

/// What the stream (and a bundle of several devices) reuses of a written run
#[derive(Clone, Default)]
pub struct Parts {
    pub action: Val,
    pub metrics: Val,
    pub issues: Val,
    pub meta: String,
}

impl Default for Val {
    fn default() -> Val {
        Val::Arr(vec![])
    }
}

/// `[]`: an empty array field
impl super::bundle::Field for [Val; 0] {
    fn field(self) -> Option<Val> {
        Some(Val::Arr(vec![]))
    }
}

fn no_coverage() -> Val {
    o! { "CodeCoverageInfo", hasCoverageData = vb(false) }
}

fn action_result(name: &str, status: &str, metrics: Val, issues: Val) -> Val {
    o! { "ActionResult", resultName = vs(name), status = vs(status), metrics = metrics, issues = issues, coverage = no_coverage() }
}

/// The objects -resultStreamPath's events are made of
#[derive(Default)]
pub struct StreamParts {
    /// Per-(target_name, test_ident) queue of ActionTestMetadata in execution order (handles retries, parameterized cases, multi-config, and multi-target runs)
    pub tests: HashMap<(String, String), VecDeque<Val>>,
    /// Per-(target_name, suite_ident) queue of ActionTestSummaryGroup in execution order (disambiguates same-leaf nested Swift Testing suites like First/Inner vs Second/Inner)
    pub groups: HashMap<(String, String), VecDeque<Val>>,
    pub log: Option<Val>,
    pub meta: Option<Val>,
    pub record: Option<Val>,
    pub action: Option<Val>,
    pub build: Option<Val>,
    pub action_index: usize,
}

/// The run destination
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub platform: String,
    pub pdesc: String,
    pub sdk: String,
    pub sdkname: String,
    pub version: String,
    pub build: String,
    pub arch: String,
    pub model: String,
    pub code: String,
    pub udid: String,
    pub name: String,
}

pub struct Writer<'a> {
    pub s: &'a Summary,
    /// where the bundle ends up (Xcode names its staging diagnostics by it)
    pub fin: PathBuf,
    pub multi_config: bool,
    pub st: Store,
    pub project: String,
    pub scheme: String,
    pub plan: String,
    pub plan_used: bool,
    pub source: Option<String>,
    pub di: DeviceInfo,
    pub t0: f64,
    pub issues: Vec<Val>,
    issue_keys: HashSet<(String, String, Option<String>, Option<i64>)>,
    pub learned: HashMap<(Option<String>, Option<String>), String>,
    pub stream: StreamParts,
    pub parts: Option<Parts>,
}

/// uuid5 of x86Sim's name for a thing (Python's str() of each part, None as "None")
pub fn uid(parts: &[&dyn std::fmt::Display]) -> String {
    let joined: Vec<String> = parts.iter().map(|p| p.to_string()).collect();
    crate::mksimdevice::uuid5_url(format!("x86sim-xcresult:{}", joined.join("\0")).as_bytes())
}

/// None as Python's str() shows it
pub fn py(x: &Option<String>) -> String {
    x.clone().unwrap_or_else(|| "None".into())
}

fn lib() -> PathBuf {
    crate::aot::repo_root().join("cli/lib")
}

fn plist_of(p: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(p).ok()?.into_dictionary()
}

/// The project's directory for an .xctestrun: Swift Build's metadata, else the derived data's info.plist
/// (WorkspacePath), else the common directory of its coverage infos' sources
pub fn xctestrun_source_root(path: &Path, d: &plist::Dictionary) -> Option<String> {
    let md = d.get("__xctestrun_metadata__").and_then(|v| v.as_dictionary());
    if let Some(r) = md.and_then(|m| m.get("SweetPadSourceRoot")).and_then(|v| v.as_string()).filter(|s| !s.is_empty()) {
        return Some(r.into());
    }
    let dd = std::path::absolute(path).ok()?.ancestors().nth(3)?.to_path_buf();
    if let Some(ws) = plist_of(&dd.join("info.plist")).and_then(|i| i.get("WorkspacePath")?.as_string().map(String::from)).filter(|s| !s.is_empty()) {
        return Path::new(&ws).parent().map(|p| p.display().to_string());
    }
    let infos = d.get("CodeCoverageBuildableInfos").or_else(|| md?.get("CodeCoverageBuildableInfos")).and_then(|v| v.as_array())?;
    let mut srcs = vec![];
    for i in infos.iter().filter_map(|v| v.as_dictionary()) {
        let pre = i.get("SourceFilesCommonPathPrefix").and_then(|v| v.as_string()).unwrap_or("");
        srcs.extend(i.get("SourceFiles").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|f| f.as_string()).map(|f| format!("{pre}{f}")).filter(|f| f.starts_with('/')));
    }
    let first: Vec<&str> = srcs.first()?.split('/').collect();
    let n = srcs.iter().map(|s| s.split('/').zip(&first).take_while(|(a, b)| a == *b).count()).min()?;
    Some(first[..n].join("/")).map(|p| if p.is_empty() { "/".into() } else { p })
}

/// What an .xctestrun says of the run: project and scheme (ContainerInfo), test plan, source root
#[derive(Default, Debug)]
pub struct XctestrunInfo {
    pub project: Option<String>,
    pub scheme: Option<String>,
    pub plan: Option<String>,
    pub source: Option<String>,
}

pub fn xctestrun_info(xctestrun: Option<&str>, products: Option<&Path>) -> XctestrunInfo {
    let mut cands: Vec<PathBuf> = xctestrun.map(PathBuf::from).into_iter().collect();
    if let Some(p) = products.filter(|p| p.is_dir()) {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| file_name(p).ends_with(".xctestrun")).collect();
        v.sort();
        cands.extend(v);
    }
    for p in cands {
        let Some(d) = plist_of(&p) else { continue };
        let md = d.get("__xctestrun_metadata__").and_then(|v| v.as_dictionary());
        let ci = d.get("ContainerInfo").and_then(|v| v.as_dictionary()).filter(|c| !c.is_empty()).or_else(|| md?.get("ContainerInfo")?.as_dictionary());
        let get = |k: &str| ci.and_then(|c| c.get(k)?.as_string().map(String::from));
        return XctestrunInfo {
            project: get("ContainerName"),
            scheme: get("SchemeName"),
            plan: d.get("TestPlan").and_then(|v| v.as_dictionary()?.get("Name")?.as_string().map(String::from)),
            source: xctestrun_source_root(&p, &d),
        };
    }
    XctestrunInfo::default()
}

/// The project's name without one: the targets' common prefix, else the first's name without "(UI)Tests"
pub fn guess_project(names: &[String]) -> String {
    let Some(first) = names.first() else { return "Tests".into() };
    let n = names.iter().map(|x| x.chars().zip(first.chars()).take_while(|(a, b)| a == b).count()).min().unwrap_or(0);
    let p: String = first.chars().take(n).collect();
    if names.len() == 1 || p.chars().count() < 2 {
        static TESTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(UI)?Tests?$").unwrap());
        let x = TESTS.replace(first, "").into_owned();
        return if x.is_empty() { first.clone() } else { x };
    }
    p
}

/// The run's device as Xcode names it
pub fn device_info(platform: &str, device: Option<&str>, runtime: Option<&str>, phone: Option<&str>) -> DeviceInfo {
    let p = super::platform(platform);
    static RUNTIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z]+-([\d.]+)-([0-9A-Za-z]+)-([a-z0-9_]+)$").unwrap());
    let (ver, build, arch) = match RUNTIME.captures(runtime.unwrap_or("")) {
        Some(c) => (c[1].to_string(), c[2].to_string(), c[3].to_string()),
        None => (String::new(), String::new(), "arm64".into()),
    };
    let dev = device.unwrap_or("");
    let mut model = std::fs::read_to_string(Path::new(dev).join("model")).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut code = String::new();
    if let Ok(types) = std::fs::read(lib().join("devicetypes-a64.json")).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<serde_json::Value>(&b)?)) {
        if model.is_empty() && platform == "ios" {
            model = "iPhone 17".into();
        }
        code = types[&model]["model"].as_str().unwrap_or("").to_string();
    }
    // (Xcode names the model by its product description: "Apple Watch Series 11", not the device type's "(46mm)")
    if let Ok(b) = std::fs::read(lib().join(format!("devicetype-{}.json", code.to_lowercase()))) {
        if let Some(desc) = serde_json::from_slice::<serde_json::Value>(&b).ok().and_then(|v| v["capabilities"]["ArtworkTraits"]["ArtworkDeviceProductDescription"].as_str().map(String::from)) {
            model = desc;
        }
    }
    let udid = if dev.is_empty() {
        crate::mksimdevice::uuid5_url(format!("x86sim:{}", phone.unwrap_or("")).as_bytes())
    } else {
        crate::mksimdevice::uuid5_url(std::path::absolute(dev).unwrap_or_else(|_| dev.into()).as_os_str().as_encoded_bytes())
    };
    let name = phone.filter(|p| !p.is_empty()).map(String::from).unwrap_or_else(|| if model.is_empty() { "x86Sim".into() } else { model.clone() });
    DeviceInfo {
        platform: p.ident.into(),
        pdesc: p.desc.into(),
        sdk: format!("{}{ver}", p.sdk),
        sdkname: format!("Simulator - {} {ver}", p.os),
        version: ver,
        build,
        arch,
        model: if model.is_empty() { name.clone() } else { model },
        code,
        udid,
        name,
    }
}

fn device_record(di: &DeviceInfo) -> Val {
    o! {
        "ActionDeviceRecord", name = vs(&di.name), isConcreteDevice = vb(true), operatingSystemVersion = vs(&di.version),
        operatingSystemVersionWithBuildNumber = vs(if di.build.is_empty() { di.version.clone() } else { format!("{} ({})", di.version, di.build) }), nativeArchitecture = vs(&di.arch),
        modelName = vs(&di.model), modelCode = vs(&di.code), modelUTI = vs(""), identifier = vs(&di.udid), isWireless = vb(false), cpuKind = vs(""), cpuCount = vi(0), cpuSpeedInMHz = vi(0),
        busSpeedInMHz = vi(0), ramSizeInMegabytes = vi(0), physicalCPUCoresPerPackage = vi(0), logicalCPUCoresPerPackage = vi(0),
        platformRecord = o! { "ActionPlatformRecord", identifier = vs(&di.platform), userDescription = vs(&di.pdesc) }
    }
}

pub fn uname() -> (String, String) {
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    unsafe { libc::uname(&mut u) };
    let f = |x: &[libc::c_char]| unsafe { std::ffi::CStr::from_ptr(x.as_ptr()) }.to_string_lossy().into_owned();
    (f(&u.release), f(&u.machine))
}

/// This Linux host, as the run's local computer (Xcode: the Mac). Its operatingSystemVersion stays empty:
/// xcresulttool's summary says "<scheme> · Built with macOS <it>" for any non-empty one
fn host_record() -> Val {
    let (release, machine) = uname();
    let ram = unsafe { libc::sysconf(libc::_SC_PAGESIZE) as i64 * libc::sysconf(libc::_SC_PHYS_PAGES) as i64 } / (1024 * 1024);
    let ncpu = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1);
    o! {
        "ActionDeviceRecord", name = vs("x86Sim host"), isConcreteDevice = vb(true), operatingSystemVersion = vs(""), operatingSystemVersionWithBuildNumber = vs(format!("Linux {release}")),
        nativeArchitecture = vs(&machine), modelName = vs("Linux"), modelCode = vs("Linux"), modelUTI = vs(""), identifier = vs(""), isWireless = vb(false), cpuKind = vs(&machine), cpuCount = vi(1),
        cpuSpeedInMHz = vi(0), busSpeedInMHz = vi(0), ramSizeInMegabytes = vi(ram), physicalCPUCoresPerPackage = vi(ncpu), logicalCPUCoresPerPackage = vi(ncpu),
        platformRecord = o! { "ActionPlatformRecord", identifier = vs("org.x86sim.platform.linux"), userDescription = vs("Linux") }
    }
}

/// A text file as Python reads it (UTF-8 with replacements, universal newlines)
pub fn read_text(p: &Path) -> Option<String> {
    let b = std::fs::read(p).ok()?;
    Some(String::from_utf8_lossy(&b).replace("\r\n", "\n").replace('\r', "\n"))
}

/// Where each XCTSkip was thrown, from the test process's log(s): (class, test) -> (file, line)
pub fn skip_locations(logs: &[String]) -> HashMap<(String, String), (String, i64)> {
    static SKIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*?):(\d+): -\[(\S+) (\S+)\] : Test skipped").unwrap());
    let mut out = HashMap::new();
    for l in logs {
        for ln in read_text(Path::new(l)).unwrap_or_default().lines() {
            if let Some(c) = SKIP.captures(ln) {
                out.insert((c[3].to_string(), c[4].to_string()), (c[1].to_string(), c[2].parse().unwrap_or(0)));
            }
        }
    }
    out
}

pub fn logs_of(t: &Target) -> Vec<String> {
    if t.logs.is_empty() {
        t.log.clone().into_iter().collect()
    } else {
        t.logs.clone()
    }
}

/// XCTest's top suite of a target's run, from its log: "All tests" or "Selected tests"
fn root_suite_name(t: &Target) -> &'static str {
    let starts = ["All tests", "Selected tests"].map(|n| (n, format!("Test Suite '{n}' started")));
    for l in t.log.iter().chain(&t.logs) {
        for ln in read_text(Path::new(l)).unwrap_or_default().lines() {
            if let Some((n, _)) = starts.iter().find(|(_, p)| ln.starts_with(p.as_str())) {
                return n;
            }
        }
    }
    "All tests"
}

fn is_swift(t: &Test) -> bool {
    t.class.contains('.') || t.class == "SwiftTesting"
}

/// The test's name as Xcode shows it ("()" for Swift's)
fn test_name(t: &Test) -> String {
    if t.name.contains('(') || !is_swift(t) {
        t.name.clone()
    } else {
        format!("{}()", t.name)
    }
}

/// An issue's kind as Xcode names it: XCTIssue.type when libsimswt recorded it, Swift Testing's from its message
/// (Issue.record and #expect: Assertion Failure), else from XCTest's message
pub fn issue_type(msg: &str, f: &Issue, swift: bool) -> &'static str {
    let named = |t: i64| match t {
        0 => Some("Assertion Failure"),
        1 => Some("Thrown Error"),
        2 => Some("Uncaught Exception"),
        3 => Some("Performance Regression"),
        4 => Some("System"),
        5 => Some("Unmatched Expected Failure"),
        103 => Some("UI Automation Failure"),
        _ => None,
    };
    if let Some(n) = f.issue_type.and_then(named) {
        return n;
    }
    if swift && !msg.starts_with("Caught error: ") && !msg.starts_with("Known issue was not recorded") {
        return "Assertion Failure";
    }
    if msg.starts_with("failed: caught error") || msg.starts_with("Caught error: ") {
        return "Thrown Error";
    }
    let unmatched = msg.starts_with("Known issue was not recorded")
        || msg.starts_with("Expected failure but none recorded")
        || msg.strip_prefix("Expected failure '").is_some_and(|r| r.contains("' but none recorded"));
    if unmatched {
        return "Unmatched Expected Failure";
    }
    let first: String = msg.split('\n').next().unwrap_or("").chars().take(60).collect();
    if msg.starts_with("XCT") || msg.starts_with("failed - ") || msg == "failed" || first.contains(" failed") {
        return "Assertion Failure";
    }
    "Uncategorized"
}

/// A test issue's DVTTextDocumentLocation URL (0-based line); one at line 0 (recorded with no location) the file alone
pub fn issue_url(path: &str, line: Option<i64>) -> String {
    let p = super::quote(path, "/");
    if line == Some(0) {
        return format!("file://{p}");
    }
    let ln = (line.unwrap_or(1) - 1).max(0);
    format!("file://{p}#EndingLineNumber={ln}&StartingLineNumber={ln}")
}

/// A DVTTextDocumentLocation URL as Xcode writes one for a build issue (0-based line and column)
pub fn text_location(path: &str, line: Option<i64>, column: Option<i64>, when: Option<f64>) -> String {
    let mut frag = vec![];
    if let Some(l) = line.filter(|l| *l != 0) {
        let (ln, col) = ((l - 1).max(0), (column.unwrap_or(1) - 1).max(0));
        frag = vec![format!("EndingColumnNumber={col}"), format!("EndingLineNumber={ln}"), format!("StartingColumnNumber={col}"), format!("StartingLineNumber={ln}")];
        if let Some(w) = when.filter(|w| *w != 0.0) {
            frag.push(format!("Timestamp={:.6}", w - 978307200.0));
        }
    }
    format!("file://{}{}", super::quote(path, "/"), if frag.is_empty() { String::new() } else { format!("#{}", frag.join("&")) })
}

pub fn text_doc(url: String) -> Val {
    o! { "DocumentLocation", concreteTypeName = vs("DVTTextDocumentLocation"), url = vs(url) }
}

fn build_issue(x: &BuildIssue) -> Val {
    let doc = x.str("file").map(|f| text_doc(text_location(f, x.int("line"), x.int("column"), x.0["time"].as_f64())));
    o! { "IssueSummary", issueType = vs(x.str("type").unwrap_or("Uncategorized")), message = vs(x.message()), documentLocationInCreatingWorkspace = doc }
}

fn kv_array(pairs: Vec<(String, Val)>) -> Val {
    o! { "SortedKeyValueArray", storage = pairs.into_iter().map(|(k, v)| o! { "SortedKeyValueArrayPair", key = vs(k), value = v }).collect::<Vec<_>>() }
}

fn associated_error(e: &ErrorInfo) -> Val {
    let mut ui: Vec<(String, Val)> = e.user_info.iter().flatten().map(|(k, v)| (k.clone(), vs(super::py_str(v)))).collect();
    ui.sort_by(|a, b| a.0.cmp(&b.0));
    o! { "TestAssociatedError", domain = vs(&e.domain), code = vi(e.code), userInfo = kv_array(ui) }
}

fn call_frame(x: &Frame) -> Val {
    let sym = x.symbol.as_ref().map(|sy| {
        let loc = x.file.as_ref().map(|f| o! { "SourceCodeLocation", filePath = vs(f), lineNumber = x.line.map(vi) });
        o! { "SourceCodeSymbolInfo", imageName = vso(x.image.clone()), symbolName = vs(sy), location = loc }
    });
    o! { "SourceCodeFrame", addressString = x.address.map(|a| vs(a.to_string())), symbolInfo = sym }
}

fn test_value(v: &TestValue) -> Val {
    o! {
        "TestValue", description = vs(&v.description), debugDescription = vso(v.debug.clone()), typeName = vso(v.kind.clone()), fullyQualifiedTypeName = vso(v.full_type.clone()),
        isCollection = vb(v.is_collection), label = vso(v.label.clone()), children = v.children.as_ref().map(|c| Val::Arr(c.iter().map(test_value).collect()))
    }
}

fn expression(x: &Expression) -> Val {
    o! { "TestExpression", sourceCode = vs(&x.source), value = x.value.as_ref().map(test_value), subexpressions = x.subexpressions.iter().map(expression).collect::<Vec<_>>() }
}

fn test_tags(tags: &[String]) -> Vec<Val> {
    let mut v = tags.to_vec();
    v.sort();
    v.into_iter().map(|x| o! { "TestTag", identifier = vs(""), name = vs(x), anchors = [] }).collect()
}

fn performance_metric(m: &Metric) -> Val {
    let polarity = match m.polarity {
        Some(-1) => "prefers smaller",
        Some(1) => "prefers larger",
        _ => "unspecified",
    };
    o! {
        "ActionTestPerformanceMetricSummary", displayName = vso(m.name.clone()), unitOfMeasurement = vso(m.units.clone()), measurements = m.values.iter().map(|v| vd(*v)).collect::<Vec<_>>(),
        identifier = vso(m.id.clone()), baselineName = vs(m.baseline_name.clone().unwrap_or_default()), baselineAverage = vd(m.baseline_average.unwrap_or(0.0)),
        maxPercentRegression = m.max_percent_regression.map(vd), maxPercentRelativeStandardDeviation = m.max_percent_relative_standard_deviation.map(vd),
        // (Xcode 27.2 keeps the relative standard deviation's limit as maxStandardDeviation too)
        maxRegression = m.max_regression.map(vd),
        maxStandardDeviation = m.max_percent_relative_standard_deviation.map(vd), polarity = vs(polarity)
    }
}

/// The run's build failed and no test ran: the test action is cancelled ("Testing cancelled because the build
/// failed."). Not with build-for-testing test-without-building on one command line (its own action)
pub fn testing_cancelled(s: &Summary) -> bool {
    s.build.as_deref() == Some("failed") && s.build_action.as_deref() != Some("separate")
}

/// The first test target's bundle name of an .xctestrun ("XCTestDemoTests.xctest")
fn first_test_bundle(xctestrun: Option<&str>) -> Option<String> {
    let d = plist_of(Path::new(xctestrun?))?;
    let mut tts: Vec<&plist::Dictionary> = d
        .get("TestConfigurations")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c.as_dictionary()?.get("TestTargets")?.as_array())
        .flatten()
        .filter_map(|t| t.as_dictionary())
        .collect();
    if tts.is_empty() {
        let mut ks: Vec<(&String, &plist::Dictionary)> = d.iter().filter_map(|(k, v)| Some((k, v.as_dictionary()?))).filter(|(_, v)| v.contains_key("TestBundlePath")).collect();
        ks.sort_by_key(|(k, _)| *k);
        tts = ks.into_iter().map(|(_, v)| v).collect();
    }
    let p = tts.first()?.get("TestBundlePath")?.as_string()?.trim_end_matches('/').to_string();
    Some(file_name(p)).filter(|n| !n.is_empty())
}

/// a type's file extension, as Xcode 27.2 names attachment files
fn type_ext(t: &str) -> Option<&'static str> {
    Some(match t {
        "com.apple.xml-property-list" | "com.apple.property-list" => ".plist",
        "public.plain-text" | "public.utf8-plain-text" => ".txt",
        "public.png" => ".png",
        "public.jpeg" => ".jpeg",
        "public.json" => ".json",
        "public.patch-file" => ".patch",
        "com.apple.ips" => ".ips",
        "public.mpeg-4" => ".mp4",
        "public.html" => ".html",
        _ => return None,
    })
}

/// A view of a test with one run's or one argument's outcome
struct Outcome<'t> {
    result: &'t str,
    duration: f64,
    failures: &'t [Issue],
    expected: &'t [Issue],
    skip_message: Option<&'t str>,
}

/// Swift Testing's suites as nested groups
#[derive(Default)]
struct SwNode {
    tests: Vec<(Val, f64)>,
    suites: indexmap::IndexMap<String, SwNode>,
    ident: String,
    traits: Traits,
}

impl<'a> Writer<'a> {
    pub fn new(s: &'a Summary, bundle: &Path, products: Option<&Path>, fin: &Path) -> Result<Writer<'a>> {
        let info = xctestrun_info(s.xctestrun.clone().flatten().as_deref(), products);
        let names: Vec<String> = s.targets.iter().map(|t| t.name.clone()).filter(|n| !n.is_empty()).collect();
        let nz = |x: &Option<String>| x.clone().filter(|v| !v.is_empty());
        let project = nz(&s.project).or(nz(&info.project)).unwrap_or_else(|| guess_project(&names));
        let scheme = nz(&s.scheme).or(nz(&info.scheme)).unwrap_or_else(|| project.clone());
        let plan_used = nz(&s.test_plan).is_some() || nz(&info.plan).is_some();
        let t0 = if s.started_unix != 0.0 { s.started_unix } else { parse_local(&s.started).unwrap_or_else(super::now) };
        Ok(Writer {
            s,
            fin: fin.into(),
            multi_config: s.targets.iter().map(|t| t.configuration.clone()).collect::<HashSet<_>>().len() > 1,
            st: Store::new(bundle)?,
            plan: nz(&s.test_plan).or(nz(&info.plan)).unwrap_or_else(|| scheme.clone()),
            plan_used,
            source: nz(&s.source_root).or(nz(&info.source)),
            di: device_info(&s.platform, s.device.as_deref(), s.runtime.as_deref(), s.phone.as_deref()),
            project,
            scheme,
            t0,
            issues: vec![],
            issue_keys: HashSet::new(),
            learned: HashMap::new(),
            stream: StreamParts::default(),
            parts: None,
        })
    }

    /// the device's screen scale (its sim.env), 3 when unknown
    fn screen_scale(&self) -> i64 {
        let env = std::fs::read_to_string(Path::new(self.s.device.as_deref().unwrap_or("")).join("sim.env")).unwrap_or_default();
        env.lines().find_map(|l| l.strip_prefix("SIMULATOR_MAINSCREEN_SCALE=")?.trim().parse::<f64>().ok()).map(|x| x.round() as i64).unwrap_or(3)
    }

    pub fn url(&self, parts: &[&str]) -> String {
        let mut v = vec![url_part(&self.project)];
        v.extend(parts.iter().map(|p| url_part(p)));
        format!("test://com.apple.xcode/{}", v.join("/"))
    }

    /// An attachment (ActionTestAttachment) and its time: the test's own time for it, kept inside the test's run.
    /// slot: (its index in its activity, the activity's uuid), for its inActivityIdentifier and file name
    fn attachment(&mut self, a: &Attachment, start: f64, end: f64, lifetime: &str, slot: Option<(usize, Option<&str>)>) -> Result<Option<(Val, f64)>> {
        let path = Path::new(&a.path);
        if a.path.is_empty() || !path.is_file() {
            return Ok(None);
        }
        let (oid, size) = self.st.file(path)?;
        let from = a.from.as_deref().unwrap_or("");
        let typed = matches!(from, "test" | "activity" | "issue" | "expected-issue");
        let mut name = a.name.clone().filter(|n| !n.is_empty()).or_else(|| a.kind.clone().filter(|k| typed && !k.is_empty())).unwrap_or_else(|| file_name(path));
        let lifetime = match a.lifetime.as_deref() {
            Some("0") => "keepAlways".to_string(),
            Some("1") => "deleteOnSuccess".to_string(),
            Some(l) if !l.is_empty() => l.to_string(),
            _ => lifetime.to_string(),
        };
        let kind = a.kind.clone().unwrap_or_default();
        let (when, mut info);
        if from == "x86sim" && kind.starts_with("public.mpeg-4") {
            name = "kXCTAttachmentScreenRecording".into();
            when = start;
            // XCTest's recording info (Xcode 27.2): the screen's scale, on iOS the interface's orientation at the start
            // (1: portrait) and the device's (0: unknown); visionOS both 0; tvOS and watchOS the scale alone
            let mut pairs: Vec<(String, Val)> = match self.s.platform.as_str() {
                "ios" | "" => vec![("initialDeviceOrientation".into(), vs("0")), ("initialInterfaceOrientation".into(), vs("1"))],
                "xros" => vec![("initialDeviceOrientation".into(), vs("0")), ("initialInterfaceOrientation".into(), vs("0"))],
                _ => vec![],
            };
            pairs.push(("scale".into(), vs(self.screen_scale().to_string())));
            info = Some(kv_array(pairs));
        } else {
            let mtime = || path.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
            when = a.time.filter(|x| *x != 0.0).or_else(mtime).map(|x| x.max(start).min(end)).unwrap_or(end);
            info = a.user_info.as_ref().filter(|u| !u.is_empty()).map(|u| {
                let mut v: Vec<(String, Val)> = u.iter().map(|(k, v)| (k.clone(), vs(super::py_str(v)))).collect();
                v.sort_by(|a, b| a.0.cmp(&b.0));
                kv_array(v)
            });
        }
        let u = uid(&[&"attachment", &a.path]);
        let mut ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        if ext.is_empty() || ext == ".bin" {
            ext = type_ext(&kind).map(String::from).unwrap_or(ext);
        }
        let (idx, au) = slot.map(|(k, au)| (k, au.map(String::from).unwrap_or_else(|| u.clone()))).unwrap_or((0, u.clone()));
        let fname = if a.original_name {
            info = info.or_else(|| Some(kv_array(vec![("HasOriginalFileName".into(), vb(true))])));
            file_name(path)
        } else if kind == "com.apple.dt.xctest.element-snapshot" {
            format!("Snapshot_{idx}_{au}")
        } else if name == "kXCTAttachmentLegacySynthesizedEvent" {
            format!("SynthesizedEvent_{idx}_{au}")
        } else if name.contains('.') && !name.starts_with("public.") && !name.starts_with("com.") {
            let (stem, sfx) = name.rsplit_once('.').unwrap_or((&name, ""));
            format!("{stem}_{idx}_{au}.{sfx}")
        } else {
            format!("{name}_{idx}_{au}{ext}")
        };
        // (an unnamed attachment of an issue or XCTestCase.add(_:) has no name in Xcode 27.2's record)
        let shown = if typed && a.name.as_deref().unwrap_or("").is_empty() { None } else { Some(name) };
        let att = o! {
            "ActionTestAttachment", uniformTypeIdentifier = vs(if kind.is_empty() { "public.data".to_string() } else { kind }), name = vso(shown), uuid = vs(&u), timestamp = vt(when), userInfo = info,
            lifetime = vs(lifetime), inActivityIdentifier = vi(idx as i64), filename = vs(fname), payloadRef = Val::Ref(oid, None), payloadSize = vi(size as i64)
        };
        Ok(Some((att, when)))
    }

    /// The activity an attachment without one of XCTest's is shown in
    fn activity(a: &Attachment, att: &Val, when: f64, start: f64, key: &[&dyn std::fmt::Display]) -> Val {
        let label = a.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| file_name(&a.path));
        let from = a.from.as_deref().unwrap_or("");
        let (title, kind) = if att.as_obj().and_then(|o| o.text("name")) == Some("kXCTAttachmentScreenRecording") {
            (format!("Start Test at {}", super::local_ms(start)), "internal")
        } else if from == "test" && a.name.as_deref().unwrap_or("").is_empty() {
            (format!("Added attachment of type '{}'", a.kind.as_deref().filter(|k| !k.is_empty()).unwrap_or("public.data")), "attachmentContainer")
        } else if from == "test" {
            (format!("Added attachment named '{label}'"), "attachmentContainer")
        } else {
            (label, "internal")
        };
        let mut k: Vec<&dyn std::fmt::Display> = vec![&"activity"];
        k.extend_from_slice(key);
        o! {
            "ActionTestActivitySummary", title = vs(title), activityType = vs(format!("com.apple.dt.xctest.activity-type.{kind}")), uuid = vs(uid(&k)), start = vt(when), finish = vt(when),
            attachments = vec![att.clone()], subactivities = [], failureSummaryIDs = [], expectedFailureIDs = [], warningSummaryIDs = []
        }
    }

    /// XCTest's activities as Xcode keeps them, each with the attachments added to it and the failures recorded in it
    fn activity_tree(&mut self, nodes: &[Activity], atts: &HashMap<String, Vec<&Attachment>>, start: f64, end: f64, lifetime: &str, fails: &HashMap<String, Vec<String>>) -> Result<Vec<Val>> {
        let mut out = vec![];
        for n in nodes {
            let mut mine = vec![];
            for (k, a) in atts.get(&n.uuid).into_iter().flatten().enumerate() {
                if let Some((v, _)) = self.attachment(a, start, end, lifetime, Some((k, Some(&n.uuid))))? {
                    mine.push(v);
                }
            }
            let subs = self.activity_tree(&n.children, atts, start, end, lifetime, fails)?;
            out.push(o! {
                "ActionTestActivitySummary", title = vs(&n.title), activityType = vs(n.kind.clone().unwrap_or_else(|| "com.apple.dt.xctest.activity-type.internal".into())), uuid = vs(&n.uuid),
                start = vto(n.start), finish = vto(n.finish), attachments = mine, subactivities = subs, failureSummaryIDs = fails.get(&n.uuid).into_iter().flatten().map(vs).collect::<Vec<_>>(),
                expectedFailureIDs = [], warningSummaryIDs = []
            });
        }
        Ok(out)
    }

    /// A test's ActionTestMetadata (and its summary) and its duration. Swift Testing's are identified by their suite
    /// path; arg: one case of a parameterized test (?args=<hash>); run: one run of a repeated test (?i=<run>)
    fn test_summary(&mut self, target: &Target, t: &Test, start: f64, skips: &HashMap<(String, String), (String, i64)>, arg: Option<&Case>, run: Option<&Iteration>) -> Result<(Val, f64)> {
        let swift = t.swift_testing;
        let mut v = Outcome { result: &t.result, duration: t.duration.unwrap_or(0.0), failures: &t.failures, expected: &t.expected_failures, skip_message: t.skip_message.as_deref() };
        if let Some(r) = run {
            v = Outcome { result: &r.result, duration: r.duration.unwrap_or(0.0), failures: &r.failures, expected: &r.expected_failures, skip_message: r.skip_message.as_deref() };
        }
        if let Some(a) = arg {
            v = Outcome { result: &a.result, duration: a.duration.unwrap_or(0.0), failures: &a.failures, expected: &a.expected_failures, skip_message: v.skip_message };
        }
        let dur = v.duration;
        let name = test_name(t);
        let cls = t.short_class().to_string();
        let ident = if swift { t.identifier.clone() } else { format!("{cls}/{name}") };
        let symbol = if swift { t.suite().iter().cloned().chain([name.clone()]).collect::<Vec<_>>().join(".") } else { format!("{cls}.{name}") };
        let mut url = if swift {
            let mut p = vec![target.name.as_str()];
            p.extend(ident.split('/'));
            self.url(&p)
        } else {
            self.url(&[&target.name, &cls, &t.name])
        };
        let mut query = vec![];
        if let Some(c) = target.configuration.as_ref().filter(|_| self.multi_config) {
            query.push(format!("config={}", url_part(c)));
        }
        if let Some(a) = arg {
            query.push(format!("args={}", a.id));
        }
        if let Some(r) = run {
            query.push(format!("i={}", r.iteration));
        }
        if !query.is_empty() {
            url += &format!("?{}", query.join("&"));
        }
        let key = format!("{ident}{}{}", arg.map(|a| format!("?{}", a.id)).unwrap_or_default(), run.map(|r| format!("?i={}", r.iteration)).unwrap_or_default());
        let status = match v.result {
            "passed" => "Success",
            "skipped" => "Skipped",
            "expected_failure" => "Expected Failure",
            _ => "Failure",
        };
        let lifetime = if status == "Failure" { "deleteOnSuccess" } else { "keepAlways" };
        let cfg = py(&target.configuration);
        let mut acts: Vec<(f64, Val)> = vec![];
        // XCTest's activity tree: each attachment in its activity, the screen recording in "Start Test at ..."
        let tree: &[Activity] = if arg.is_some() { &[] } else { &t.activities };
        let mut uuids = HashSet::new();
        let mut stack: Vec<&Activity> = tree.iter().collect();
        while let Some(n) = stack.pop() {
            uuids.insert(n.uuid.clone());
            stack.extend(&n.children);
        }
        let first = tree.first().filter(|n| n.title.starts_with("Start Test at ")).map(|n| n.uuid.clone());
        let is_recording = |a: &Attachment| a.from.as_deref() == Some("x86sim") && a.kind.as_deref().unwrap_or("").starts_with("public.mpeg-4");
        let mut placed: HashMap<String, Vec<&Attachment>> = HashMap::new();
        let mut rest = vec![];
        for a in &t.attachments {
            match a.activity.clone().filter(|u| uuids.contains(u)).or_else(|| first.clone().filter(|_| is_recording(a))) {
                Some(u) => placed.entry(u).or_default().push(a),
                None => rest.push(a),
            }
        }
        let mut issue_atts: HashMap<usize, Vec<Val>> = HashMap::new();
        let mut expected_atts: HashMap<usize, Vec<Val>> = HashMap::new();
        for (k, a) in rest.iter().enumerate() {
            let for_issue = a.from.as_deref() == Some("issue") && !v.failures.is_empty();
            let for_expected = a.from.as_deref() == Some("expected-issue") && !v.expected.is_empty();
            let (n, slot) = if for_issue {
                let n = a.issue.filter(|x| *x >= 0 && (*x as usize) < v.failures.len()).map(|x| x as usize).unwrap_or(0);
                (n, Some((issue_atts.get(&n).map_or(0, Vec::len), None)))
            } else if for_expected {
                let n = a.issue.filter(|x| *x >= 0 && (*x as usize) < v.expected.len()).map(|x| x as usize).unwrap_or(0);
                (n, Some((expected_atts.get(&n).map_or(0, Vec::len), None)))
            } else {
                (0, None)
            };
            let Some((att, when)) = self.attachment(a, start, start + dur, lifetime, slot)? else { continue };
            if for_issue {
                issue_atts.entry(n).or_default().push(att);
                continue;
            }
            if for_expected {
                expected_atts.entry(n).or_default().push(att);
                continue;
            }
            acts.push((when, Self::activity(a, &att, when, start, &[&target.name, &cfg, &key, &k])));
        }
        if !tree.is_empty() {
            // (a failure recorded in an activity, a failed UI step's: listed in it)
            let mut in_act: HashMap<String, Vec<String>> = HashMap::new();
            for (k, f) in v.failures.iter().enumerate() {
                if let Some(a) = &f.activity {
                    in_act.entry(a.clone()).or_default().push(uid(&[&"failure", &target.name, &cfg, &key, &k]));
                }
            }
            let vals = self.activity_tree(tree, &placed, start, start + dur, lifetime, &in_act)?;
            acts.extend(tree.iter().zip(vals).map(|(n, x)| (n.start.unwrap_or(start), x)));
        }
        acts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let acts: Vec<Val> = acts.into_iter().map(|(_, x)| x).collect();
        let failure = |f: &Issue, u: String, atts: Vec<Val>, top: bool| -> Val {
            let loc = f.file.as_ref().map(|file| o! { "SourceCodeLocation", filePath = vs(file), lineNumber = f.line.map(vi) });
            let stack: Vec<Val> = match &f.stack {
                Some(st) => st.iter().map(call_frame).collect(),
                // the test method's frame, as Xcode symbolicates it (its "Source Code Reference")
                None => loc
                    .iter()
                    .map(
                        |l| o! { "SourceCodeFrame", addressString = vs("0"), symbolInfo = o! { "SourceCodeSymbolInfo", imageName = vs(&target.name), symbolName = vs(&symbol), location = l.clone() } },
                    )
                    .collect(),
            };
            let when = f.time.filter(|x| *x != 0.0).map(|x| x.max(start).min(start + dur)).unwrap_or(start + dur);
            o! {
                "ActionTestFailureSummary", message = vs(&f.message), fileName = vs(f.file.clone().unwrap_or_default()),
                // (a crash's failure: line 1, an assertion failure, Xcode 27.2)
                lineNumber = vi(f.line.filter(|l| *l != 0).unwrap_or(if f.crash { 1 } else { 0 })), isPerformanceFailure = vb(false),
                uuid = vs(u), issueType = vs(if f.crash { "Assertion Failure" } else { issue_type(&f.message, f, swift) }), attachments = atts, detailedDescription = vso(f.detail.clone()),
                associatedError = f.error.as_ref().map(associated_error), sourceCodeContext = o! { "SourceCodeContext", location = loc, callStack = stack }, timestamp = vt(when),
                isTopLevelFailure = vb(top), expression = f.expression.as_ref().map(expression)
            }
        };
        let expected: Vec<Val> = v
            .expected
            .iter()
            .enumerate()
            .map(|(k, f)| {
                o! {
                    "ActionTestExpectedFailure", failureReason = vso(f.reason().filter(|r| !r.is_empty())),
                    failureSummary = failure(f, uid(&[&"expected-issue", &target.name, &cfg, &key, &k]), expected_atts.remove(&k).unwrap_or_default(), false), isTopLevelFailure = vb(true),
                    uuid = vs(uid(&[&"expected", &target.name, &cfg, &key, &k]))
                }
            })
            .collect();
        let mut fails = vec![];
        for (k, f) in v.failures.iter().enumerate() {
            fails.push(failure(f, uid(&[&"failure", &target.name, &cfg, &key, &k]), issue_atts.remove(&k).unwrap_or_default(), !(f.activity.is_some() && !tree.is_empty())));
            let doc = match &f.file {
                Some(file) => Some(text_doc(issue_url(file, f.line))),
                None if f.crash => Some(text_doc(String::new())),
                None => None,
            };
            // (Xcode 27.2: one per test, message and place: a failure repeated by repetitions, retries, relaunches or
            // test plan configurations is listed once)
            if self.issue_keys.insert((symbol.clone(), f.message.clone(), f.file.clone(), f.line)) {
                self.issues.push(o! { "TestFailureIssueSummary", issueType = vs("Uncategorized"), message = vs(&f.message), documentLocationInCreatingWorkspace = doc, testCaseName = vs(&symbol) });
            }
        }
        // (a skip notice whenever the test skipped: also XCTSkip after a failure, Xcode 27.2 keeps both)
        let skip = (status == "Skipped" || v.skip_message.is_some()).then(|| {
            let m = v.skip_message.filter(|m| !m.is_empty());
            let (file, line) = if swift { (t.skip_file.clone().unwrap_or_default(), t.skip_line.unwrap_or(0)) } else { skips.get(&(t.class.clone(), t.name.clone())).cloned().unwrap_or_default() };
            let msg = match m {
                Some(m) if swift => format!("Test skipped: {m}"),
                Some(m) => format!("Test skipped - {m}"),
                None => "Test skipped".into(),
            };
            o! { "ActionTestNoticeSummary", message = vs(msg), fileName = vs(file), lineNumber = vi(line), timestamp = vt(start + dur) }
        });
        let args: Vec<Val> = arg
            .map(|a| a.args.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|x| {
                o! {
                    "TestArgument", description = vs(""), parameter = o! { "TestParameter", label = vs(&x.label), typeName = vs(&x.kind), fullyQualifiedTypeName = vs(&x.full_type) },
                    value = o! { "TestValue", description = vs(&x.value), debugDescription = vs(&x.debug), typeName = vs(&x.value_type), fullyQualifiedTypeName = vs(&x.value_full_type), isCollection = vb(x.is_collection) }
                }
            })
            .collect();
        let rep = t.repetition.clone().unwrap_or_default();
        let reps = run.map(|r| o! { "ActionTestRepetitionPolicySummary", iteration = vi(r.iteration), totalIterations = rep.total.map(vi), repetitionMode = vso(rep.mode.clone()) });
        let perf: Vec<Val> = if swift || run.is_some() { vec![] } else { t.metrics.iter().map(performance_metric).collect() };
        let (nperf, nfails, nacts) = (perf.len() as i64, fails.len() as i64, acts.len() as i64);
        let tracked = t.bugs.iter().map(|x| o! { "IssueTrackingMetadata", identifier = vso(x.id.clone()), url = x.url.clone().filter(|u| !u.is_empty()).map(|u| Val::Leaf("URL", u)), comment = vso(x.title.clone()), summary = vs("") });
        let summ = o! {
            "ActionTestSummary", name = vs(&name), identifier = vs(&ident), identifierURL = vs(&url), testStatus = vs(status), duration = vd(dur), performanceMetrics = perf,
            failureSummaries = fails, expectedFailures = expected, skipNoticeSummary = skip, activitySummaries = acts, arguments = args, warningSummaries = [],
            summary = if swift { vso(t.display_name.clone().filter(|x| !x.is_empty())) } else { None },
            documentation = if swift { t.comments.iter().map(|c| o! { "TestDocumentation", content = vs(c), format = vs("plain") }).collect() } else { vec![] },
            trackedIssues = if swift { tracked.collect() } else { vec![] }, tags = if swift { test_tags(&t.tags) } else { vec![] }, repetitionPolicySummary = reps
        };
        let r = self.st.obj(&summ)?;
        let meta = o! {
            "ActionTestMetadata", name = vs(&name), identifier = vs(&ident), identifierURL = vs(url), testStatus = vs(status), duration = vd(dur), summaryRef = Val::Ref(r, Some("ActionTestSummary")),
            performanceMetricsCount = vi(nperf), failureSummariesCount = vi(nfails), activitySummariesCount = vi(nacts)
        };
        self.stream.tests.entry((target.name.clone(), ident)).or_default().push_back(meta.clone());
        Ok((meta, dur))
    }

    fn group(&mut self, target: &str, ident: &str, name: &str, subtests: Vec<Val>, dur: f64, traits: Option<&Traits>) -> Val {
        let mut p = vec![target];
        p.extend(ident.split('/'));
        let g = o! {
            "ActionTestSummaryGroup", name = vs(name), identifier = vs(ident), identifierURL = vs(self.url(&p)), duration = vd(dur), subtests = subtests, failureSummaries = [], warningSummaries = [],
            expectedFailures = [], activitySummaries = [], summary = vso(traits.and_then(|t| t.display()).filter(|x| !x.is_empty())), documentation = [], trackedIssues = [],
            tags = test_tags(traits.map(|t| t.tags()).unwrap_or(&[]))
        };
        self.stream.groups.entry((target.into(), ident.into())).or_default().push_back(g.clone());
        g
    }

    fn testable(&mut self, target: &Target, start: f64) -> Result<Val> {
        let skips = skip_locations(&logs_of(target));
        let tests = &target.tests;
        // each test where it really started; without that, the tests end when the target's run ends
        let mut clock = start.max(start + target.duration - super::fsum(tests.iter().map(|t| t.duration.unwrap_or(0.0))));
        let when = |x: Option<f64>, clock: f64| x.map(|v| v.max(start)).unwrap_or(clock);
        // Swift Testing's tests: beside "All tests", in their suites' groups
        let mut swift = SwNode::default();
        let i0 = self.issues.len();
        for t in tests.iter().filter(|t| t.swift_testing) {
            let mut node = &mut swift;
            for (k, su) in t.suite().iter().enumerate() {
                node = node.suites.entry(su.clone()).or_insert_with(|| SwNode { ident: t.suite()[..=k].join("/"), traits: t.suite_traits.get(k).cloned().unwrap_or_default(), ..Default::default() });
            }
            let cases: Vec<Option<&Case>> = if t.arguments.is_empty() { vec![None] } else { t.arguments.iter().map(Some).collect() };
            let mut done = vec![];
            for a in cases {
                let at = when(a.map_or(t.started, |a| a.started), clock);
                let (md, dur) = self.test_summary(target, t, at, &skips, a, None)?;
                clock = at + dur;
                done.push((md, dur));
            }
            let mut node = &mut swift;
            for su in t.suite() {
                node = node.suites.get_mut(su).expect("suite");
            }
            node.tests.extend(done);
        }
        // (the run's issues in the order they happened: XCTest's tests run first, Swift Testing's after)
        let swift_issues: Vec<Val> = self.issues.drain(i0..).collect();
        let mut classes: indexmap::IndexMap<String, Vec<(Val, f64)>> = indexmap::IndexMap::new();
        for t in tests.iter().filter(|t| !t.swift_testing && !t.system) {
            let cls = t.short_class().to_string();
            classes.entry(cls.clone()).or_default();
            let runs: Vec<Option<&Iteration>> = if t.iterations.is_empty() { vec![None] } else { t.iterations.iter().map(Some).collect() };
            for r in runs {
                let at = match r {
                    Some(r) if r.started.is_some() => when(r.started, clock),
                    Some(r) if r.iteration != 1 => clock,
                    _ => when(t.started, clock),
                };
                let x = self.test_summary(target, t, at, &skips, None, r)?;
                clock = at + x.1;
                classes[&cls].push(x);
            }
        }
        let mut groups = vec![];
        let mut total = 0.0;
        for (cls, v) in classes {
            let dur = super::fsum(v.iter().map(|x| x.1));
            total += dur;
            groups.push(self.group(&target.name, &cls, &cls, v.into_iter().map(|x| x.0).collect(), dur, None));
        }
        self.issues.extend(swift_issues);
        let bname = format!("{}.xctest", target.name);
        let mut bundle = self.group(&target.name, &bname, &bname, groups.clone(), total, None);
        let swift_tests = self.swift_nodes(&target.name, &swift).0;
        // attachments added outside a test (class setUp): the bundle's own activities
        let end = start + target.duration;
        let cfg = py(&target.configuration);
        let mut own = vec![];
        for (k, a) in target.attachments().iter().enumerate() {
            if let Some((att, w)) = self.attachment(a, start, end, "keepAlways", None)? {
                own.push(Self::activity(a, &att, w, start, &[&target.name, &cfg, &"_run", &k]));
            }
        }
        let had_own = !own.is_empty();
        if let Some(Val::Arr(v)) = bundle.obj_mut().get_mut("activitySummaries") {
            v.extend(own);
        }
        let (turl, proj) = (self.url(&[&target.name]), format!("{}.xcodeproj", self.project));
        let testable = |tests: Vec<Val>, fails: Vec<Val>, lang: &str, region: &str| {
            o! {
                "ActionTestableSummary", name = vs(&target.name), identifierURL = vs(&turl), projectRelativePath = vs(&proj), targetName = vs(&target.name), testKind = vs(kind_name(&target.kind)),
                tests = tests, diagnosticsDirectoryName = vs(""), failureSummaries = fails, testLanguage = vs(lang), testRegion = vs(region)
            }
        };
        if let Some(sf) = target.system_failure.as_ref().filter(|_| groups.is_empty() && swift_tests.is_empty()) {
            // the test process ended before any test ran: Xcode 27.2's "System Failures" group, its one failed test
            let err = sf.error.as_ref();
            let fail = o! {
                "ActionTestFailureSummary", message = vs(&sf.message), fileName = vs(""), lineNumber = vi(1), isPerformanceFailure = vb(false), issueType = vs("System"), isTopLevelFailure = vb(true),
                timestamp = vt(if sf.time != 0.0 { sf.time } else { start }), uuid = vs(uid(&[&"sysfail", &target.name, &sf.name])), attachments = err.map(|_| Val::Arr(vec![])),
                associatedError = err.map(associated_error)
            };
            let test = o! {
                "ActionTestSummary", name = vs(&sf.name), identifier = vs(&sf.name), testStatus = vs("Failure"), duration = vd(0.0), failureSummaries = vec![fail.clone()], activitySummaries = [],
                arguments = [], documentation = [], expectedFailures = [], performanceMetrics = [], tags = [], trackedIssues = [], warningSummaries = []
            };
            let group = o! {
                "ActionTestSummaryGroup", name = vs("System Failures"), identifier = vs("System Failures"), duration = vd(0.0), subtests = vec![test], failureSummaries = [], warningSummaries = [],
                expectedFailures = [], activitySummaries = [], documentation = [], trackedIssues = [], tags = []
            };
            return Ok(testable(vec![group], vec![fail], "", ""));
        }
        // a target without XCTest tests has an empty "All tests"; named as XCTest named its top suite
        let root = root_suite_name(target);
        let sub = if !groups.is_empty() || had_own || swift_tests.is_empty() { vec![bundle] } else { vec![] };
        let top = self.group(&target.name, root, root, sub, total, None);
        // parallel workers: no process ran a whole "All tests"; Xcode keeps the classes' groups under the target
        let tests: Vec<Val> = if !target.workers.is_empty() && !groups.is_empty() { groups.into_iter().chain(swift_tests).collect() } else { std::iter::once(top).chain(swift_tests).collect() };
        Ok(testable(tests, vec![], target.language.as_deref().unwrap_or(""), target.region.as_deref().unwrap_or("")))
    }

    fn swift_nodes(&mut self, target: &str, node: &SwNode) -> (Vec<Val>, f64) {
        let mut out = vec![];
        let mut total = 0.0;
        for (name, sub) in &node.suites {
            let (kids, dur) = self.swift_nodes(target, sub);
            out.push(self.group(target, &sub.ident, name, kids, dur, Some(&sub.traits)));
            total += dur;
        }
        out.extend(node.tests.iter().map(|x| x.0.clone()));
        (out, total + super::fsum(node.tests.iter().map(|x| x.1)))
    }

    /// Diagnostics as Xcode lays them out (diag_dirs()): each test process's output, the UI tests' app's, XCTest's
    /// session log, the scheduling log; listings' processes; the device's testmanagerd log; simctl diagnose's files
    fn diagnostics(&mut self) -> Result<Option<String>> {
        let mut ents: Vec<(String, bool, String)> = vec![];
        let s = self.s;
        for v in s.targets.iter().flat_map(super::actionlog::run_views) {
            let mut files = vec![];
            if let Some(sl) = v.session_log.as_ref().filter(|p| Path::new(p).is_file()) {
                files.push((Self::session_name(&v.name, v.started), false, self.st.file(Path::new(sl))?.0));
            }
            if v.log.as_ref().is_some_and(|p| Path::new(p).is_file()) {
                let text = if v.relaunched && v.logs.len() > 1 { Self::output_of_launches(&v, true) } else { Self::output(&v) };
                files.push(("StandardOutputAndStandardError.txt".into(), false, self.st.raw(text.as_bytes())?));
            }
            if let Some(ao) = v.app_output.as_ref().filter(|a| Path::new(&a.path).is_file()) {
                let text = Self::output_of(Some(&ao.path), &Env::new());
                files.push((format!("StandardOutputAndStandardError-{}.txt", py(&ao.bid)), false, self.st.raw(text.as_bytes())?));
            }
            if !files.is_empty() {
                let (outer, inner) = self.diag_dirs(&v.name, v.configuration.as_ref(), v.iteration_view.unwrap_or(1));
                let sched = self.scheduling_log(&v);
                let mut inners = vec![(inner.clone(), true, self.st.directory(files)?)];
                if v.driven && v.workers.len() > 1 {
                    inners = self.worker_diagnostics(&v, &inner)?;
                }
                if let Some(sc) = sched {
                    inners.push(("scheduling.log".into(), false, self.st.raw(sc.as_bytes())?));
                }
                ents.push((outer, true, self.st.directory(inners)?));
            }
        }
        // a test action whose build failed (Xcode 27.2): per target it would have run, a scheduling.log saying so
        for name in s.cancelled_targets.iter().flatten() {
            let (outer, _) = self.diag_dirs(name, None, 1);
            let stamp = super::local_ms(self.t0);
            let sched = format!("{stamp}: Test operation cancelled\n{stamp}: Finished executing tests (cancelled: Yes)\n");
            let id = self.st.raw(sched.as_bytes())?;
            ents.push((outer, true, self.st.directory(vec![("scheduling.log".into(), false, id)])?));
        }
        // a test listing (-enumerate-tests): per target its process's output and XCTest's debug log
        for e in &s.enumeration_diagnostics {
            let mut files = vec![];
            if let Some(sl) = e.session_log.as_ref().filter(|p| Path::new(p).is_file()) {
                files.push((Self::session_name(&e.name, e.started), false, self.st.file(Path::new(sl))?.0));
            }
            if e.log.as_ref().is_some_and(|p| Path::new(p).is_file()) {
                files.push(("StandardOutputAndStandardError.txt".into(), false, self.st.raw(Self::output_of(e.log.as_deref(), &Env::new()).as_bytes())?));
            }
            if !files.is_empty() {
                ents.push((format!("{}-{}", e.name, uid(&[&"diag-run", &s.out, &e.name, &"None"])), true, self.st.directory(files)?));
            }
        }
        // the device's testmanagerd log, in a folder named for each device the tests ran on
        if let Some(dev) = s.device.as_deref().filter(|_| (!ents.is_empty() || s.enumeration.is_some()) && !testing_cancelled(s)) {
            let data = std::fs::read(Path::new(dev).join("data/var/log/com.apple.testmanagerd.log")).unwrap_or_default();
            let mut names: Vec<String> = vec![];
            for t in &s.targets {
                let ds: Vec<String> = if t.workers.is_empty() { vec![self.di.name.clone()] } else { t.workers.iter().map(|w| w.device.clone().unwrap_or_else(|| self.di.name.clone())).collect() };
                for x in ds {
                    if !names.contains(&x) {
                        names.push(x);
                    }
                }
            }
            if names.is_empty() {
                names.push(self.di.name.clone());
            }
            for n in names {
                let id = self.st.raw(&data)?;
                ents.push((format!("{n}_{}", self.di.udid), true, self.st.directory(vec![("testmanagerd.log".into(), false, id)])?));
            }
        }
        if let Some(x) = self.failure_diagnostics()? {
            ents.push(("simctl_diagnostics".into(), true, x));
        }
        if ents.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.st.directory(ents)?))
    }

    /// -collect-test-diagnostics on-failure (Xcode's default) when a test failed: simctl diagnose's files of the device
    fn failure_diagnostics(&mut self) -> Result<Option<String>> {
        let s = self.s;
        let failed_once = s.result != "passed" || s.tests().any(|t| t.failed_once());
        if s.collect_diagnostics.as_deref().unwrap_or("on-failure") != "on-failure" || !failed_once || testing_cancelled(s) {
            return Ok(None);
        }
        let Some(dev) = s.device.as_deref().map(Path::new).filter(|d| d.join("data").is_dir()) else { return Ok(None) };
        let tmp = crate::aot::scratch().join(format!("diagnose-{}-{}", std::process::id(), crate::simctl::rand_hex(8)));
        let mut notes = vec![];
        // (Xcode waits for simctl diagnose; a stuck step does not hold the run: 120 s)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        crate::diagnose::gather(&tmp, &[crate::instance::load(dev)], &crate::simdevice::Scan::now(), &mut |l| notes.push(l.to_string()), Some(deadline), true);
        #[derive(Default)]
        struct Dir(std::collections::BTreeMap<String, Result<String, Dir>>);
        let mut root = Dir::default();
        let put = |rel: &Path, id: String, root: &mut Dir| {
            let parts: Vec<String> = rel.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let mut d = root;
            for p in &parts[..parts.len() - 1] {
                d = match d.0.entry(p.clone()).or_insert_with(|| Err(Dir::default())) {
                    Err(x) => x,
                    Ok(_) => return,
                };
            }
            d.0.insert(parts[parts.len() - 1].clone(), Ok(id));
        };
        let mut files = vec![];
        super::coverage::walk(&tmp, &|_| false, &mut files);
        for p in files.iter().filter(|p| p.is_file()) {
            if let (Ok(rel), Ok((id, _))) = (p.strip_prefix(&tmp), self.st.file(p)) {
                put(rel, id, &mut root);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
        let log: String = notes.iter().filter(|n| !n.ends_with("crash reports...")).map(|n| format!("{n}\n")).collect();
        let id = self.st.raw(log.as_bytes())?;
        put(Path::new("diagnose.log"), id, &mut root);
        fn build(st: &mut Store, d: &Dir) -> Result<String> {
            let mut ents = vec![];
            for (k, v) in &d.0 {
                ents.push(match v {
                    Ok(id) => (k.clone(), false, id.clone()),
                    Err(sub) => (k.clone(), true, build(st, sub)?),
                });
            }
            st.directory(ents)
        }
        Ok(Some(build(&mut self.st, &root)?))
    }

    fn metrics(&self, tests: bool, errors: usize, warnings: usize) -> Val {
        let s = self.s;
        let all: Vec<&Test> = s.tests().collect();
        let nsys = all.iter().filter(|t| t.system).count() as i64;
        let c = &s.counts;
        let counted = c.total != 0 || c.failed != 0 || c.skipped != 0;
        let n = if counted { c.total } else { all.len() as i64 } - nsys;
        let nf = if counted { c.failed } else { all.iter().filter(|t| t.result == "failed").count() as i64 } - nsys;
        let ns = if counted { c.skipped } else { all.iter().filter(|t| t.result == "skipped").count() as i64 };
        o! {
            "ResultMetrics", analyzerWarningCount = vi(0), errorCount = vi(errors as i64), warningCount = vi(warnings as i64), testsCount = vi(if tests { n } else { 0 }),
            testsFailedCount = vi(if tests { nf } else { 0 }), testsSkippedCount = vi(if tests { ns } else { 0 })
        }
    }

    fn issues_of(fails: Vec<Val>, errors: Vec<Val>, warnings: Vec<Val>) -> Val {
        o! {
            "ResultIssueSummaries", analyzerWarningSummaries = [], errorSummaries = errors, testFailureSummaries = fails, warningSummaries = warnings, testWarningSummaries = []
        }
    }

    fn metadata(&mut self) -> Result<(Val, String)> {
        let ws = match &self.source {
            Some(src) => format!("{src}/{}.xcodeproj", self.project),
            None => format!("{}.xcodeproj", self.project),
        };
        let m = o! {
            "ActionsInvocationMetadata", creatingWorkspaceFilePath = vs(ws), uniqueIdentifier = vs(uid(&[&"run", &self.s.out, &self.s.started])),
            schemeIdentifier = o! { "EntityIdentifier", entityName = vs(&self.scheme), containerName = vs(format!("{} project", self.project)), entityType = vs("scheme"), sharedState = vs("shared") }
        };
        let id = self.st.obj(&m)?;
        Ok((m, id))
    }

    /// Xcode's bundle of a test run refused before it started (x86sim test --start-error): the action
    /// "failedToStart" with the error, the build "succeeded" without a log, an empty run destination
    fn write_failed_start(&mut self) -> Result<String> {
        let err = self.s.start_error.clone().unwrap_or_default();
        // its title: the scheme's first test bundle, or what the refusal names (an unknown test plan: the scheme)
        let title = self
            .s
            .start_title
            .clone()
            .flatten()
            .or_else(|| self.s.first_testable.clone().filter(|x| !x.is_empty()))
            .or_else(|| first_test_bundle(self.s.xctestrun.clone().flatten().as_deref()))
            .unwrap_or_else(|| self.scheme.clone());
        let issue = o! { "IssueSummary", issueType = vs("Uncategorized"), message = vs(&err) };
        let log = o! {
            "ActivityLogSection", domainType = vs("com.apple.dt.unit.cocoaUnitTest"), title = vs(&title), startTime = vt(self.t0), duration = vd(0.0), result = vs("failed"), subsections = [],
            attachments = [], messages = vec![o! { "ActivityLogMessage", r#type = vs("error"), title = vs(&err), shortTitle = vs(&err), annotations = [] }]
        };
        let log_ref = self.st.obj(&log)?;
        let metrics =
            |errors: i64| o! { "ResultMetrics", analyzerWarningCount = vi(0), errorCount = vi(errors), warningCount = vi(0), testsCount = vi(0), testsFailedCount = vi(0), testsSkippedCount = vi(0) };
        let nodev = || {
            o! {
                "ActionDeviceRecord", name = vs(""), isConcreteDevice = vb(false), operatingSystemVersion = vs(""), operatingSystemVersionWithBuildNumber = vs(""), nativeArchitecture = vs(""),
                modelName = vs(""), modelCode = vs(""), modelUTI = vs(""), identifier = vs(""), isWireless = vb(false), cpuKind = vs(""),
                platformRecord = o! { "ActionPlatformRecord", identifier = vs(""), userDescription = vs("") }
            }
        };
        let dest = o! {
            "ActionRunDestinationRecord", displayName = vs(""), targetArchitecture = vs(""), targetDeviceRecord = nodev(), localComputerRecord = nodev(),
            targetSDKRecord = o! { "ActionSDKRecord", name = vs(""), identifier = vs(""), operatingSystemVersion = vs(""), isInternal = vb(false) }
        };
        let mut action = action_result("All Tests", "failedToStart", metrics(1), Self::issues_of(vec![], vec![issue.clone()], vec![]));
        action.obj_mut().set("logRef", Val::Ref(log_ref, Some("ActivityLogSection")));
        let build = action_result("Build Succeeded", "succeeded", metrics(0), Self::issues_of(vec![], vec![], vec![]));
        let rec = o! {
            "ActionRecord", schemeCommandName = vs("Test"), schemeTaskName = vs("BuildAndAction"), title = vs(&title), startedTime = vt(self.t0), endedTime = vt(self.t0), runDestination = dest,
            buildResult = build, actionResult = action, testPlanName = if self.plan_used { Some(vs(&self.plan)) } else { None }
        };
        let (_, meta) = self.metadata()?;
        let (top, iss) = (metrics(1), Self::issues_of(vec![], vec![issue], vec![]));
        self.parts = Some(Parts { action: rec.clone(), metrics: top.clone(), issues: iss.clone(), meta: meta.clone() });
        self.st.obj(&o! { "ActionsInvocationRecord", metadataRef = Val::Ref(meta, Some("ActionsInvocationMetadata")), metrics = top, issues = iss, actions = vec![rec] })
    }

    /// Writes the run's objects; the root record's id
    pub fn write(&mut self) -> Result<String> {
        let s = self.s;
        if s.start_error.is_some() {
            return self.write_failed_start();
        }
        let mut clock = self.t0;
        let mut runs: indexmap::IndexMap<String, Vec<Val>> = indexmap::IndexMap::new();
        // a test plan's run: each configuration's targets in a "Testing <configuration>" group (Xcode 27.2)
        let mut logs: Vec<Result<Val, String>> = vec![];
        let mut groups: HashMap<String, (f64, f64, Vec<Val>)> = HashMap::new();
        for tg in &s.targets {
            let at = tg.started.map(|x| x.max(self.t0)).unwrap_or(clock);
            let cfg = tg.configuration.clone().unwrap_or_else(|| RUN_NAME.into());
            let testable = self.testable(tg, at)?;
            runs.entry(cfg.clone()).or_default().push(testable);
            let views = super::actionlog::run_views(tg);
            let many = views.len() > 1;
            for v in &views {
                let st = if many { v.started.map(|x| x.max(self.t0)).unwrap_or(at) } else { at };
                let sec = self.log_section(v, st)?;
                if self.plan_used {
                    let g = groups.entry(cfg.clone()).or_insert_with(|| {
                        logs.push(Err(cfg.clone()));
                        (at, at, vec![])
                    });
                    g.2.push(sec);
                    g.1 = g.1.max(at + tg.duration);
                } else {
                    logs.push(Ok(sec));
                }
            }
            clock = at + tg.duration;
        }
        let mut logs: Vec<Val> = logs
            .into_iter()
            .map(|x| match x {
                Ok(v) => v,
                Err(n) => {
                    let (a, e, l) = groups.remove(&n).unwrap_or_default();
                    o! {
                        "ActivityLogMajorSection", domainType = vs("Xcode.IDEActivityLogDomainType.TestLogConfigurationGroup"), title = vs(format!("Testing {n}")),
                        subtitle = vs(format!("Test plan {}", self.plan)), startTime = vt(a), duration = vd(e - a), result = vs("succeeded"), subsections = l, messages = [], attachments = []
                    }
                }
            })
            .collect();
        if let Some(c) = self.coverage_log(s.coverage.as_ref(), &s.targets) {
            logs.insert(0, c);
        }
        if let Some(l) = self.launch_actions(&s.targets) {
            logs.insert(0, l);
        }
        let end = self.t0 + if s.duration != 0.0 { s.duration } else { clock - self.t0 };
        let cancelled = testing_cancelled(s);
        // (a test action whose build failed, Xcode 27.2: no test plan run, its log's error, an empty "Launch actions")
        let summaries: Vec<Val> = if cancelled {
            vec![]
        } else if runs.is_empty() {
            vec![o! { "ActionTestPlanRunSummary", name = vs(RUN_NAME), testableSummaries = [] }]
        } else {
            runs.into_iter().map(|(n, ts)| o! { "ActionTestPlanRunSummary", name = vs(n), testableSummaries = ts }).collect()
        };
        let tests_ref = self.st.obj(&o! { "ActionTestPlanRunSummaries", summaries = summaries })?;
        if cancelled && logs.is_empty() {
            logs = vec![o! {
                "ActivityLogSection", domainType = vs("Xcode.IDEActivityLogDomainType.LaunchLog"), title = vs("Launch actions"), startTime = vt(self.t0), duration = vd(0.0), result = vs("succeeded"),
                subsections = [], messages = [], attachments = []
            }];
        }
        let msg = "Testing cancelled because the build failed.";
        let top_log = o! {
            "ActivityLogSection", domainType = vs("com.apple.dt.unit.cocoaUnitTest"), title = vs(format!("Test {}", self.scheme)), startTime = vt(self.t0), duration = vd(end - self.t0),
            result = vs("succeeded"), subsections = logs, attachments = [],
            messages = if cancelled { vec![o! { "ActivityLogMessage", r#type = vs("error"), title = vs(msg), shortTitle = vs(msg), annotations = [] }] } else { vec![] }
        };
        let log_ref = self.st.obj(&top_log)?;
        self.stream.log = Some(top_log);
        let diag = self.diagnostics()?;
        // the build's errors and warnings, and Xcode's own error when the build failed
        let b_err: Vec<Val> = s.issues().iter().filter(|x| x.severity() == "error").map(build_issue).collect();
        let b_warn: Vec<Val> = s.issues().iter().filter(|x| x.severity() == "warning").map(build_issue).collect();
        let mut a_err = vec![];
        if cancelled {
            a_err.push(o! { "IssueSummary", issueType = vs("Uncategorized"), message = vs(msg) });
        }
        for tg in &s.targets {
            if let Some(sf) = &tg.system_failure {
                a_err.push(o! { "IssueSummary", issueType = vs("Uncategorized"), message = vs(format!("{} ({})", sf.name, sf.message)) });
            }
        }
        let mut cov = no_coverage();
        let mut pct = None;
        if let Some(rep) = s.coverage.as_ref().and_then(super::coverage::report) {
            let (cf, ix) = (self.st.raw(&rep.archive.0)?, self.st.raw(&rep.archive.1)?);
            let mid = self.st.raw(METADATA_PLIST.as_bytes())?;
            let arch = self.st.directory(vec![("Coverage".into(), false, cf), ("Index".into(), false, ix), ("Metadata.plist".into(), false, mid)])?;
            let rid = self.st.raw(&rep.report)?;
            cov = o! { "CodeCoverageInfo", hasCoverageData = vb(true), reportRef = Val::Ref(rid, None), archiveRef = Val::Ref(arch, None) };
            pct = Some(if rep.executable != 0 { rep.covered as f64 / rep.executable as f64 } else { 0.0 });
        }
        let failed = s.result != "passed";
        let issues = self.issues.clone();
        let status = match (cancelled, failed) {
            (true, _) => "cancelled",
            (_, true) => "failed",
            _ => "succeeded",
        };
        let mut action = action_result("action", status, self.metrics(true, a_err.len(), 0), Self::issues_of(issues.clone(), a_err.clone(), vec![]));
        let ao = action.obj_mut();
        ao.set("coverage", cov);
        ao.set("logRef", Val::Ref(log_ref, Some("ActivityLogSection")));
        ao.set("testsRef", Val::Ref(tests_ref, Some("ActionTestPlanRunSummaries")));
        if let Some(d) = diag {
            ao.set("diagnosticsRef", Val::Ref(d, None));
        }
        if s.enumeration.is_some() {
            // xcodebuild -enumerate-tests: nothing ran (no tests, no action log; its diagnostics: the listings')
            action.obj_mut().remove("testsRef");
            action.obj_mut().remove("logRef");
        }
        // the build action: "notRequested" for test-without-building, "succeeded" / "failed" when the run built
        let blog = match &s.build_log {
            Some(l) => Some(self.build_log(l)?),
            None => None,
        };
        let mut build = action_result("build", s.build.as_deref().unwrap_or("notRequested"), self.metrics(false, b_err.len(), b_warn.len()), Self::issues_of(vec![], b_err.clone(), b_warn.clone()));
        if let Some(x) = blog {
            build.obj_mut().set("logRef", Val::Ref(x, Some("ActivityLogSection")));
        }
        let not_requested = |name: &str| action_result(name, "notRequested", self.metrics(false, 0, 0), Self::issues_of(vec![], vec![], vec![]));
        let di = self.di.clone();
        let dest = || {
            o! {
                "ActionRunDestinationRecord", displayName = vs(&di.name), targetArchitecture = vs(&di.arch), targetDeviceRecord = device_record(&di), localComputerRecord = host_record(),
                targetSDKRecord = o! { "ActionSDKRecord", name = vs(&di.sdkname), identifier = vs(&di.sdk), operatingSystemVersion = vs(&di.version), isInternal = vb(false) }
            }
        };
        let mut records = vec![];
        let separate = s.build_action.as_deref() == Some("separate") && s.build.is_some();
        if separate {
            // build-for-testing test-without-building on one command line: the build is its own action, then the run
            records.push(o! {
                "ActionRecord", schemeCommandName = vs("Test"), schemeTaskName = vs("Build"), title = vs(format!("Build for Testing \"{}\"", self.scheme)), startedTime = vt(self.t0),
                endedTime = vt(self.t0), runDestination = dest(), buildResult = build, actionResult = not_requested("action")
            });
            build = not_requested("build");
        }
        let built_here = s.build.is_some() && !separate;
        // test-without-building: "Action", no title; xcodebuild test: "BuildAndAction", titled with the project
        let title = built_here.then(|| vs(format!("Testing {} {} with scheme {}", s.container.as_deref().unwrap_or("project"), self.project, self.scheme)));
        records.push(o! {
            "ActionRecord", schemeCommandName = vs("Test"), schemeTaskName = vs(if built_here { "BuildAndAction" } else { "Action" }), title = title, startedTime = vt(self.t0), endedTime = vt(end),
            runDestination = dest(), buildResult = build.clone(), actionResult = action.clone(), testPlanName = vs(&self.plan)
        });
        let rec = records.last().cloned().unwrap_or_default();
        let (meta_v, meta) = self.metadata()?;
        self.stream.meta = Some(meta_v);
        self.stream.record = Some(rec.clone());
        self.stream.action_index = records.len() - 1;
        self.stream.action = Some(action);
        self.stream.build = Some(build);
        let mut top = self.metrics(true, b_err.len() + a_err.len(), b_warn.len());
        if let Some(p) = pct {
            top.obj_mut().set("totalCoveragePercentage", vd(p));
        }
        let iss = Self::issues_of(issues, b_err.into_iter().chain(a_err).collect(), b_warn);
        self.parts = Some(Parts { action: rec, metrics: top.clone(), issues: iss.clone(), meta: meta.clone() });
        self.st.obj(&o! { "ActionsInvocationRecord", metadataRef = Val::Ref(meta, Some("ActionsInvocationMetadata")), metrics = top, issues = iss, actions = records })
    }
}

/// "%Y-%m-%dT%H:%M:%S" (or with a space) in local time as a Unix time
pub fn parse_local(x: &str) -> Option<f64> {
    let n: Vec<i32> = x.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).map(|p| p.parse().unwrap_or(0)).collect();
    if n.len() < 6 {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (n[0] - 1900, n[1] - 1, n[2], n[3], n[4], n[5], -1);
    let t = unsafe { libc::mktime(&mut tm) };
    (t != -1).then_some(t as f64)
}

pub fn kind_name(kind: &str) -> &'static str {
    match kind {
        "logic" => "xctest-tool hosted",
        "ui" => "UI",
        _ => "app hosted",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_kinds() {
        let f = Issue::default();
        assert_eq!(issue_type("XCTAssertEqual failed", &f, false), "Assertion Failure");
        assert_eq!(issue_type("failed - why", &f, false), "Assertion Failure");
        assert_eq!(issue_type("Caught error: x", &f, true), "Thrown Error");
        assert_eq!(issue_type("Expected failure 'a' but none recorded", &f, false), "Unmatched Expected Failure");
        assert_eq!(issue_type("Expectation failed: x", &f, true), "Assertion Failure");
        assert_eq!(issue_type("something", &f, false), "Uncategorized");
        assert_eq!(issue_type("x", &Issue { issue_type: Some(103), ..Default::default() }, false), "UI Automation Failure");
    }

    #[test]
    fn urls_and_names() {
        assert_eq!(issue_url("/a b/T.swift", Some(12)), "file:///a%20b/T.swift#EndingLineNumber=11&StartingLineNumber=11");
        assert_eq!(issue_url("/a/T.swift", Some(0)), "file:///a/T.swift");
        assert_eq!(guess_project(&["XCTestDemoTests".into(), "XCTestDemoUITests".into()]), "XCTestDemo");
        assert_eq!(guess_project(&["CalcTests".into()]), "Calc");
        assert_eq!(text_location("/p/A.swift", Some(3), Some(5), None), "file:///p/A.swift#EndingColumnNumber=4&EndingLineNumber=2&StartingColumnNumber=4&StartingLineNumber=2");
    }

    #[test]
    fn expected_issue_attachments_route_to_expected_failure_summary_only() {
        let d = std::env::temp_dir().join(format!("xct-writer-xfatt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let xf_named = d.join("xfail-shot.txt");
        let xf_unnamed = d.join("xfail-raw.txt");
        let real_named = d.join("real-shot.txt");
        std::fs::write(&xf_named, "expected failure payload").unwrap();
        std::fs::write(&xf_unnamed, "unnamed expected failure payload").unwrap();
        std::fs::write(&real_named, "unexpected failure payload").unwrap();

        let mut test = Test::new("M.C", "testBoth");
        test.result = "failed".into();
        test.duration = Some(0.05);
        test.failures.push(Issue::new(Some("/src/C.swift".into()), Some(10), "real failure"));
        let mut xf = Issue::new(Some("/src/C.swift".into()), Some(20), "expected failure");
        xf.reason = Some(Some("known bug".into()));
        test.expected_failures.push(xf);
        test.attachments = vec![
            Attachment {
                name: Some("xfail-shot".into()),
                path: xf_named.display().to_string(),
                kind: Some("public.plain-text".into()),
                from: Some("expected-issue".into()),
                issue: Some(0),
                lifetime: Some("0".into()),
                ..Default::default()
            },
            Attachment {
                name: None,
                path: xf_unnamed.display().to_string(),
                kind: Some("public.plain-text".into()),
                from: Some("expected-issue".into()),
                issue: Some(0),
                lifetime: Some("0".into()),
                ..Default::default()
            },
            Attachment {
                name: Some("real-shot".into()),
                path: real_named.display().to_string(),
                kind: Some("public.plain-text".into()),
                from: Some("issue".into()),
                issue: Some(0),
                lifetime: Some("1".into()),
                ..Default::default()
            },
        ];

        let target = Target {
            name: "DemoTests".into(),
            kind: "logic".into(),
            result: "failed".into(),
            duration: 0.05,
            tests: vec![test.clone()],
            ..Default::default()
        };
        let summary = Summary {
            platform: "ios".into(),
            started_unix: 1_700_000_000.0,
            duration: 0.05,
            result: "failed".into(),
            out: d.display().to_string(),
            targets: vec![target.clone()],
            ..Default::default()
        };

        let bundle = d.join("out.xcresult");
        let mut w = Writer::new(&summary, &bundle, None, &bundle).unwrap();
        let (meta, _) = w.test_summary(&target, &test, 1_700_000_000.0, &HashMap::new(), None, None).unwrap();
        let meta_obj = meta.as_obj().unwrap();
        // Neither expected-issue nor issue attachments should leak into stray activities.
        assert_eq!(meta_obj.text("activitySummariesCount"), Some("0"));
        assert_eq!(meta_obj.text("failureSummariesCount"), Some("1"));

        let ref_id = match meta_obj.get("summaryRef") {
            Some(Val::Ref(id, _)) => id.as_str(),
            other => panic!("expected summaryRef Ref, got {other:?}"),
        };
        let stored = std::fs::read(bundle.join("Data").join(format!("data.{ref_id}"))).unwrap();
        let raw = if stored.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            zstd::bulk::decompress(&stored, 1024 * 1024).unwrap()
        } else {
            stored
        };
        let encoded = String::from_utf8_lossy(&raw);
        let pos_act = encoded.find("K17:activitySummaries").unwrap();
        let pos_exp = encoded.find("K16:expectedFailures").unwrap();
        let pos_fail = encoded.find("K16:failureSummaries").unwrap();
        let pos_ident = encoded.find("K10:identifier").unwrap();
        assert!(pos_act < pos_exp && pos_exp < pos_fail && pos_fail < pos_ident);

        let act_sec = &encoded[pos_act..pos_exp];
        let exp_sec = &encoded[pos_exp..pos_fail];
        let fail_sec = &encoded[pos_fail..pos_ident];

        assert!(!act_sec.contains("ActionTestActivitySummary"), "expected-issue leaked into stray activity: {act_sec}");
        assert!(!act_sec.contains("xfail-shot"));
        assert!(exp_sec.contains("ActionTestExpectedFailure"));
        assert!(exp_sec.contains("ActionTestAttachment"));
        assert!(exp_sec.contains("xfail-shot_0_"), "named expected-issue attachment missing from expectedFailures: {exp_sec}");
        assert!(exp_sec.contains("public.plain-text_1_"), "unnamed typed expected-issue attachment missing from expectedFailures: {exp_sec}");
        assert!(!exp_sec.contains("real-shot"), "unexpected-issue attachment leaked into expectedFailures: {exp_sec}");
        assert!(fail_sec.contains("ActionTestFailureSummary"));
        assert!(fail_sec.contains("real-shot_0_"), "issue attachment missing from failureSummaries: {fail_sec}");
        assert!(!fail_sec.contains("xfail-shot"), "expected-issue attachment hijacked failureSummaries[0]: {fail_sec}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
