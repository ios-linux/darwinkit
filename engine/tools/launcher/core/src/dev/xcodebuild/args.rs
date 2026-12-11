//! xcodebuild's command line (actions, -options with values, KEY=VALUE settings, flags) and what it names: the
//! container in the current directory, the SDK, the scheme's file, its test plans.
use super::die;
use anyhow::Result;
use regex_lite::Regex;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const ACTIONS: &[&str] = &["build", "clean", "test", "build-for-testing", "test-without-building", "archive", "analyze", "install", "installsrc", "docbuild"];
const VALUE_OPTS: &str = "-workspace -project -scheme -target -configuration -sdk -destination -arch -derivedDataPath -archivePath -exportPath \
    -exportOptionsPlist -xcconfig -resultBundlePath -jobs -toolchain -testPlan -testLanguage -testRegion -test-enumeration-style \
    -test-enumeration-format -test-enumeration-output-path -only-testing -skip-testing -xctestrun -testProductsPath -destination-timeout \
    -maximum-concurrent-test-simulator-destinations -test-timeouts-enabled -default-test-execution-time-allowance \
    -maximum-test-execution-time-allowance -scmProvider -clonedSourcePackagesDirPath -packageCachePath -resultBundleVersion \
    -authenticationKeyPath -authenticationKeyID -authenticationKeyIssuerID -runFirstLaunch -parallel-testing-worker-count \
    -only-test-configuration -skip-test-configuration -test-iterations -test-repetition-relaunch-enabled -collect-test-diagnostics \
    -parallel-testing-enabled -enableCodeCoverage -enableAddressSanitizer -enableThreadSanitizer -enableUndefinedBehaviorSanitizer \
    -resultStreamPath -localizationPath -exportLanguage -defaultPackageRegistryURL -packageDependencySCMToRegistryTransformation \
    -maximum-parallel-testing-workers -enablePerformanceTestsDiagnostics -maximum-concurrent-test-device-destinations";

/// SDK name -> sweetpad's / xcodebuild's generic destination
pub const GENERIC: &[(&str, &str)] = &[
    ("iphonesimulator", "generic/platform=iOS Simulator"),
    ("iphoneos", "generic/platform=iOS"),
    ("appletvsimulator", "generic/platform=tvOS Simulator"),
    ("appletvos", "generic/platform=tvOS"),
    ("watchsimulator", "generic/platform=watchOS Simulator"),
    ("watchos", "generic/platform=watchOS"),
    ("xrsimulator", "generic/platform=visionOS Simulator"),
    ("xros", "generic/platform=visionOS"),
    ("macosx", "generic/platform=macOS"),
];
const PLATFORM_SDK: &[(&str, &str)] = &[
    ("iOS Simulator", "iphonesimulator"),
    ("iOS", "iphoneos"),
    ("tvOS Simulator", "appletvsimulator"),
    ("tvOS", "appletvos"),
    ("watchOS Simulator", "watchsimulator"),
    ("watchOS", "watchos"),
    ("visionOS Simulator", "xrsimulator"),
    ("visionOS", "xros"),
    ("xrOS Simulator", "xrsimulator"),
    ("macOS", "macosx"),
];
/// simulator SDK -> its platform dir (sweetpad writes .xctestrun files for iPhoneSimulator only)
pub const SIM_PLATFORM_DIR: &[(&str, &str)] = &[("iphonesimulator", "iPhoneSimulator"), ("appletvsimulator", "AppleTVSimulator"), ("watchsimulator", "WatchSimulator"), ("xrsimulator", "XRSimulator")];

pub fn sim_platform(sdk: &str) -> Option<&'static str> {
    SIM_PLATFORM_DIR.iter().find(|(s, _)| *s == sdk).map(|(_, p)| *p)
}

static SETTING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(\[[^\]]*\])*=").unwrap());

#[derive(Clone, Debug, Default)]
pub struct Args {
    /// the command line as given
    pub argv: Vec<String>,
    pub actions: Vec<String>,
    pub opts: HashMap<String, String>,
    pub destinations: Vec<String>,
    pub settings: Vec<String>,
    pub flags: BTreeSet<String>,
    pub only_testing: Vec<String>,
    pub skip_testing: Vec<String>,
    /// build-for-testing test-without-building on one command line
    pub chain: bool,
    /// a Swift package's tests built by Swift Build: the package (its result bundle's project)
    pub package_name: Option<String>,
}

pub fn parse(argv: &[String]) -> Result<Args> {
    let mut a = Args { argv: argv.to_vec(), ..Default::default() };
    let mut it = argv.iter();
    while let Some(x) = it.next() {
        if ACTIONS.contains(&x.as_str()) {
            a.actions.push(x.clone());
        } else if VALUE_OPTS.split_whitespace().any(|o| o == x) {
            let Some(v) = it.next() else { return die(&format!("option {x} needs a value"), 64) };
            match x.as_str() {
                "-destination" => a.destinations.push(v.clone()),
                "-only-testing" => a.only_testing.push(v.clone()),
                "-skip-testing" => a.skip_testing.push(v.clone()),
                _ => {
                    a.opts.insert(x.clone(), v.clone());
                }
            }
        } else if let Some(t) = x.strip_prefix("-only-testing:") {
            a.only_testing.push(t.into());
        } else if let Some(t) = x.strip_prefix("-skip-testing:") {
            a.skip_testing.push(t.into());
        } else if SETTING.is_match(x) {
            a.settings.push(x.clone());
        } else if x.starts_with('-') {
            a.flags.insert(x.clone());
        } else {
            return die(&format!("unknown argument {}", py_repr(x)), 64);
        }
    }
    Ok(a)
}

/// a string as Python's repr writes it (the stand-in's error lines named arguments so)
pub fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// The container kind
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Workspace,
    Project,
}

impl Kind {
    /// sweetpad's option
    pub fn opt(self) -> &'static str {
        match self {
            Kind::Workspace => "--workspace",
            Kind::Project => "--project",
        }
    }

    /// how xcodebuild names it in its lines
    pub fn word(self) -> &'static str {
        match self {
            Kind::Workspace => "workspace",
            Kind::Project => "project",
        }
    }
}

impl Args {
    pub fn opt(&self, k: &str) -> Option<&str> {
        self.opts.get(k).map(String::as_str).filter(|v| !v.is_empty())
    }

    pub fn flag(&self, f: &str) -> bool {
        self.flags.contains(f)
    }

    pub fn quiet(&self) -> bool {
        self.flag("-quiet")
    }

    pub fn scheme(&self) -> Option<&str> {
        self.opt("-scheme")
    }

    pub fn has_action(&self, any: &[&str]) -> bool {
        self.actions.iter().any(|x| any.contains(&x.as_str()))
    }

    /// -IDEBuildingContinueBuildingAfterErrors=YES (a user default on the command line, as xcodebuild takes any): the
    /// build goes on past a failed task. Off by default, as in Xcode
    pub fn continue_after_errors(&self) -> bool {
        let v = self.flags.iter().filter_map(|f| f.strip_prefix("-IDEBuildingContinueBuildingAfterErrors=")).next_back();
        matches!(v.unwrap_or("").trim().to_lowercase().as_str(), "yes" | "true" | "1")
    }

    /// (kind, path) of -workspace / -project, else found in the current directory as xcodebuild does
    pub fn container(&self) -> Result<Option<(Kind, String)>> {
        if let Some(w) = self.opt("-workspace") {
            return Ok(Some((Kind::Workspace, w.into())));
        }
        if let Some(p) = self.opt("-project") {
            return Ok(Some((Kind::Project, p.into())));
        }
        let mut here: Vec<String> = std::fs::read_dir(".").into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        here.sort();
        let pj: Vec<&String> = here.iter().filter(|f| f.ends_with(".xcodeproj")).collect();
        let ws: Vec<&String> = here.iter().filter(|f| f.ends_with(".xcworkspace")).collect();
        // a workspace wins over the project next to it (CocoaPods: App.xcworkspace holds App.xcodeproj and Pods)
        if ws.len() > 1 {
            return die("the directory contains several workspaces; say which with -workspace", 66);
        }
        if let Some(w) = ws.first() {
            return Ok(Some((Kind::Workspace, w.to_string())));
        }
        if pj.len() > 1 {
            return die("the directory contains several projects; say which with -project", 66);
        }
        Ok(pj.first().map(|p| (Kind::Project, p.to_string())))
    }

    /// The container's name (App for App.xcodeproj) and kind; ("", Workspace) without one
    pub fn container_name(&self) -> (String, Kind) {
        match self.container().ok().flatten() {
            Some((k, p)) => (stem(&p), k),
            None => (String::new(), Kind::Workspace),
        }
    }

    /// The SDK the destination / -sdk asks for
    pub fn sdk(&self) -> &'static str {
        static PLATFORM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"platform=([^,]+)").unwrap());
        for d in &self.destinations {
            if let Some(m) = PLATFORM.captures(d) {
                if let Some((_, s)) = PLATFORM_SDK.iter().find(|(p, _)| *p == m[1].trim()) {
                    return s;
                }
            }
        }
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([a-z]+?)(\d[\d.]*)?$").unwrap());
        let sdk = self.opt("-sdk").unwrap_or("");
        NAME.captures(sdk).and_then(|m| GENERIC.iter().find(|(s, _)| *s == &m[1])).map_or("iphonesimulator", |(s, _)| s)
    }

    pub fn destination(&self) -> &'static str {
        let s = self.sdk();
        GENERIC.iter().find(|(k, _)| *k == s).map_or("generic/platform=iOS Simulator", |(_, d)| d)
    }

    /// The project files: each project's project.pbxproj (a workspace's projects from its contents.xcworkspacedata)
    /// and the .xcconfig files under each project's folder
    pub fn project_files(&self) -> Vec<PathBuf> {
        let Some((kind, path)) = self.container().ok().flatten() else { return vec![] };
        let projs: Vec<PathBuf> = if kind == Kind::Project {
            vec![path.into()]
        } else {
            static LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"location\s*=\s*"([^"]+)""#).unwrap());
            let text = std::fs::read_to_string(Path::new(&path).join("contents.xcworkspacedata")).unwrap_or_default();
            let base = parent_abs(Path::new(&path));
            LOC.captures_iter(&text)
                .filter_map(|m| {
                    let (k, rel) = m[1].split_once(':').unwrap_or(("", ""));
                    let p = if k == "absolute" { PathBuf::from(rel) } else { base.join(rel) };
                    p.to_string_lossy().ends_with(".xcodeproj").then_some(p)
                })
                .collect()
        };
        let mut files = vec![];
        for p in projs {
            files.push(p.join("project.pbxproj"));
            files.extend(glob_tree(&parent_abs(&p), &|n| n.ends_with(".xcconfig")));
        }
        files
    }

    /// The folders the project files sit in (each .xcodeproj's parent), else the current directory
    pub fn project_dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = vec![];
        for f in self.project_files() {
            let mut p = std::path::absolute(&f).unwrap_or(f);
            while p.parent().is_some() && (p.extension().is_some_and(|e| e == "pbxproj" || e == "xcodeproj")) {
                p = p.parent().unwrap().to_path_buf();
            }
            if !out.contains(&p) {
                out.push(p);
            }
        }
        if out.is_empty() {
            out.push(std::env::current_dir().unwrap_or_default());
        }
        out
    }

    /// The scheme's .xcscheme text (shared schemes of the project, or of the workspace and its projects, then the
    /// user's); None without one
    pub fn scheme_text(&self) -> Option<String> {
        let name = self.scheme()?;
        let mut dirs: Vec<PathBuf> = self.container().ok().flatten().map(|(_, p)| PathBuf::from(p)).into_iter().collect();
        dirs.extend(self.project_files().iter().filter(|f| f.extension().is_some_and(|e| e == "pbxproj")).filter_map(|f| f.parent().map(Path::to_path_buf)));
        let file = format!("{name}.xcscheme");
        for d in dirs {
            let shared = d.join("xcshareddata/xcschemes").join(&file);
            // (in listing order, as glob gives them)
            let user: Vec<PathBuf> = std::fs::read_dir(d.join("xcuserdata"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "xcuserdatad"))
                .map(|p| p.join("xcschemes").join(&file))
                .filter(|p| p.is_file())
                .collect();
            for f in std::iter::once(shared).filter(|p| p.is_file()).chain(user) {
                if let Ok(t) = std::fs::read_to_string(&f) {
                    return Some(t);
                }
            }
        }
        None
    }

    /// [(name, is default)] of the scheme's TestPlanReferences, in the scheme's order
    pub fn scheme_plans(&self) -> Vec<(String, bool)> {
        static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<TestPlanReference\b([^>]*?)/?>").unwrap());
        static CONT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"reference\s*=\s*"container:([^"]+?)\.xctestplan""#).unwrap());
        static DFLT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"default\s*=\s*"YES""#).unwrap());
        let t = self.scheme_text().unwrap_or_default();
        REF.captures_iter(&t).filter_map(|m| CONT.captures(&m[1]).map(|r| (base_name(&r[1]), DFLT.is_match(&m[1])))).collect()
    }

    /// The scheme's default test plan (a scheme with -scheme only)
    pub fn default_plan(&self) -> Option<String> {
        self.scheme()?;
        self.scheme_plans().into_iter().find(|p| p.1).map(|p| p.0)
    }

    /// The scheme's first test bundle ("XCTestDemoTests.xctest"): Xcode's name for a run it refused
    pub fn first_testable(&self) -> Option<String> {
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)<Testables>.*?<BuildableReference\b[^>]*?BuildableName\s*=\s*"([^"]+)""#).unwrap());
        RE.captures(&self.scheme_text()?).map(|m| m[1].to_string())
    }

    /// The scheme's test targets that are not skipped (their BuildableName without .xctest)
    pub fn scheme_testables(&self) -> Vec<String> {
        // (regex-lite has no look-ahead: each TestableReference's opening tag is checked for skipped = "YES")
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)<TestableReference\b([^>]*)>.*?BuildableName\s*=\s*"([^"]+)""#).unwrap());
        static SKIP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"skipped\s*=\s*"YES""#).unwrap());
        let t = self.scheme_text().unwrap_or_default();
        RE.captures_iter(&t).filter(|m| !SKIP.is_match(&m[1])).map(|m| m[2].trim_end_matches(".xctest").to_string()).collect()
    }

    /// The scheme's TestAction codeCoverageEnabled (Xcode's "Gather coverage"). A package's scheme (no project or
    /// workspace, Package.swift here): Xcode generates it with coverage on
    pub fn scheme_coverage(&self) -> bool {
        let text = self.scheme_text();
        if text.is_none() && self.container().ok().flatten().is_none() && Path::new("Package.swift").exists() {
            return true;
        }
        static TA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<TestAction\b[^>]*>").unwrap());
        static CC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"codeCoverageEnabled\s*=\s*"YES""#).unwrap());
        TA.find(&text.unwrap_or_default()).is_some_and(|m| CC.is_match(m.as_str()))
    }

    /// The test plan the run uses: -testPlan NAME, else the scheme's default TestPlanReference; its .xctestplan in
    /// the project's folders
    pub fn plan_path(&self) -> Option<PathBuf> {
        let name = match self.opt("-testPlan") {
            Some(n) => n.to_string(),
            None => {
                static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"<TestPlanReference\s+reference\s*=\s*"container:([^"]+?)\.xctestplan"\s+default\s*=\s*"YES""#).unwrap());
                base_name(&RE.captures(&self.scheme_text()?)?[1])
            }
        };
        self.find_plan(&name)
    }

    /// <name>.xctestplan in the project's folders (the first found, as glob's recursive walk finds it)
    pub fn find_plan(&self, name: &str) -> Option<PathBuf> {
        let file = format!("{name}.xctestplan");
        self.project_dirs().into_iter().find_map(|d| glob_tree(&d, &|n| n == file).into_iter().next())
    }
}

pub fn stem(p: &str) -> String {
    let b = base_name(p.trim_end_matches('/'));
    match b.rsplit_once('.') {
        Some((s, _)) if !s.is_empty() => s.to_string(),
        _ => b,
    }
}

pub fn base_name(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

/// a path's folder, absolute (os.path.dirname(os.path.abspath(p)))
pub fn parent_abs(p: &Path) -> PathBuf {
    let a = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    a.parent().map(Path::to_path_buf).unwrap_or(a)
}

/// Every file under `root` (`root/**/NAME`, as Python's recursive glob: hidden entries left out, links followed)
/// whose name passes `want`, in glob's order: each folder's entries as the file system lists them, files and
/// folders mixed, a folder's own matches before its subfolders'
pub fn glob_tree(root: &Path, want: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = vec![];
    // glob("**") yields the folder itself, then each subfolder's tree in listing order
    fn walk(d: &Path, want: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>, depth: usize) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let entries: Vec<_> = rd.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).collect();
        for e in &entries {
            let n = e.file_name().to_string_lossy().into_owned();
            if want(&n) {
                out.push(e.path());
            }
        }
        if depth > 40 {
            return;
        }
        for e in entries {
            if e.path().is_dir() {
                walk(&e.path(), want, out, depth + 1);
            }
        }
    }
    walk(root, want, &mut out, 0);
    out
}

/// Python's glob.glob of a pattern with `*` in its path components: sorted; hidden entries only for a component that
/// starts with "."
pub fn glob(pat: impl AsRef<Path>) -> Vec<PathBuf> {
    fn wild(p: &str, s: &str) -> bool {
        let parts: Vec<&str> = p.split('*').collect();
        let (first, last) = (parts[0], parts[parts.len() - 1]);
        let mut rest = match s.strip_prefix(first) {
            Some(r) if r.len() >= last.len() => &r[..r.len() - last.len()],
            _ => return false,
        };
        if !s.ends_with(last) {
            return false;
        }
        for mid in &parts[1..parts.len() - 1] {
            match rest.find(mid) {
                Some(i) => rest = &rest[i + mid.len()..],
                None => return false,
            }
        }
        true
    }
    let mut found = vec![PathBuf::new()];
    for c in pat.as_ref().components() {
        let c = c.as_os_str().to_string_lossy().into_owned();
        found = if !c.contains('*') {
            found.into_iter().map(|p| p.join(&c)).filter(|p| p.symlink_metadata().is_ok()).collect()
        } else {
            found
                .iter()
                .flat_map(|d| {
                    let rd = std::fs::read_dir(if d.as_os_str().is_empty() { Path::new(".") } else { d });
                    let mut v: Vec<PathBuf> = rd
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .filter(|n| wild(&c, n) && (!n.starts_with('.') || c.starts_with('.')))
                        .map(|n| d.join(n))
                        .collect();
                    v.sort();
                    v
                })
                .collect()
        };
    }
    found
}

/// "KEY=VALUE" pairs as a map
pub fn settings_map(s: &[String]) -> Vec<(String, String)> {
    s.iter().map(|x| x.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((x.clone(), String::new()))).collect()
}

/// where xcodebuild is on a Mac: its "Command line invocation:" line names it
pub const XCODEBUILD_PATH: &str = "/Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild";

/// An argument as xcodebuild's "Command line invocation:" line writes it: in double quotes when it has more than
/// letters, digits and -_./=,@+ (Xcode 27.2: "-only-testing:T/C/t", -destination id=...)
pub fn invocation_arg(x: &str) -> String {
    if !x.is_empty() && x.chars().all(|c| c.is_ascii_alphanumeric() || "_./=,@+-".contains(c)) {
        x.to_string()
    } else {
        format!("\"{}\"", x.replace('"', "\\\""))
    }
}

/// xcodebuild's first lines
pub fn invocation(argv: &[String]) -> String {
    format!("Command line invocation:\n    {XCODEBUILD_PATH} {}\n", argv.iter().map(|x| invocation_arg(x)).collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn command_line() {
        let a = parse(&v(&["-scheme", "S", "-destination", "platform=tvOS Simulator,name=A", "-only-testing:T/C", "-skip-testing", "T/D", "A=1", "B[sdk=x*]=2", "-quiet", "test"])).unwrap();
        assert_eq!((a.scheme(), a.sdk(), a.destination()), (Some("S"), "appletvsimulator", "generic/platform=tvOS Simulator"));
        assert_eq!((a.only_testing.clone(), a.skip_testing.clone(), a.settings.clone()), (v(&["T/C"]), v(&["T/D"]), v(&["A=1", "B[sdk=x*]=2"])));
        assert!(a.quiet() && a.has_action(&["test"]));
        assert_eq!(parse(&v(&["-sdk", "watchsimulator27.2"])).unwrap().sdk(), "watchsimulator");
        assert_eq!(parse(&v(&["-sdk", "bogus"])).unwrap().sdk(), "iphonesimulator");
        assert_eq!(crate::exit::code(&parse(&v(&["-scheme"])).unwrap_err()), 64);
        assert_eq!(parse(&v(&["what's"])).unwrap_err().to_string(), "error: unknown argument \"what's\"");
        assert!(parse(&v(&["-IDEBuildingContinueBuildingAfterErrors=YES"])).unwrap().continue_after_errors());
    }

    #[test]
    fn invocation_quotes() {
        assert_eq!(invocation_arg("-only-testing:T/C/t"), "\"-only-testing:T/C/t\"");
        assert_eq!(invocation_arg("platform=iOS Simulator,id=X"), "\"platform=iOS Simulator,id=X\"");
        assert_eq!(invocation_arg("-scheme"), "-scheme");
        assert_eq!(invocation_arg(""), "\"\"");
    }
}
