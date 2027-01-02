//! What a run runs: the test targets of an .xctestrun (FormatVersion 1 or a test plan's 2), of explicit bundles
//! (--app / --test-bundle / --ui-test-runner) or of a Swift package (--spm: built here for the simulator, its one
//! bundle linked again per test target as Xcode builds a package's tests); XCTest's own frameworks (Xcode's
//! <Platform>.platform, thinned to arm64 in the scratch dir) and libsimswt (Swift Testing's events).
use super::{dv, file_name, scratch, Platform, PLATFORMS};
use crate::exit::fail;
use anyhow::{Context, Result};
use plist::{Dictionary, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A test target: an .xctestrun's keys for it and what x86sim test knows of it
#[derive(Clone, Debug, Default)]
pub struct Spec {
    pub name: String,
    /// the test plan configuration it runs in
    pub config: Option<String>,
    /// the project's name (ContainerInfo)
    pub container: Option<String>,
    /// a Swift package bundle's other names: the test targets it holds
    pub modules: Vec<String>,
    /// the run has several configurations: its files are named for both
    pub multi: bool,
    pub d: Dictionary,
}

impl Spec {
    pub fn s(&self, k: &str) -> Option<String> {
        self.d.get(k).and_then(Value::as_string).map(String::from)
    }

    pub fn flag(&self, k: &str) -> bool {
        self.d.get(k).and_then(Value::as_boolean).unwrap_or(false)
    }

    pub fn strs(&self, k: &str) -> Vec<String> {
        self.d.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_string().map(String::from)).collect()
    }

    pub fn num(&self, k: &str) -> Option<f64> {
        self.d.get(k).and_then(|v| v.as_real().or_else(|| v.as_signed_integer().map(|i| i as f64)))
    }

    pub fn dict(&self, k: &str) -> Option<&Dictionary> {
        self.d.get(k).and_then(Value::as_dictionary)
    }

    /// string values of a dictionary key, in order
    pub fn env(&self, k: &str) -> Vec<(String, String)> {
        self.dict(k).into_iter().flatten().map(|(k, v)| (k.clone(), plain(v))).collect()
    }

    /// logic (the xctest tool), hosted (in an app) or ui (XCUITest)
    pub fn kind(&self) -> &'static str {
        if self.flag("IsUITestBundle") || self.d.contains_key("UITargetAppPath") {
            return "ui";
        }
        let host = self.s("TestHostPath").unwrap_or_default();
        if host.is_empty() || host.ends_with("/xctest") || host.contains("/Agents/") {
            "logic"
        } else {
            "hosted"
        }
    }
}

/// A plist value as Python's str() shows it (an .xctestrun's environment values are strings)
pub fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Boolean(b) => if *b { "True" } else { "False" }.into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(x) => super::py_float(*x),
        v => format!("{v:?}"),
    }
}

fn dict_of(pairs: &[(&str, Value)]) -> Dictionary {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

pub fn read_plist(p: &Path) -> Result<Dictionary> {
    plist::Value::from_file(p).with_context(|| p.display().to_string())?.into_dictionary().ok_or_else(|| anyhow::anyhow!("{}: not a dictionary", p.display()))
}

/// (products root, targets in run order) of an .xctestrun
pub fn load_xctestrun(path: &Path, products: Option<&Path>) -> Result<(PathBuf, Vec<Spec>)> {
    let d = read_plist(path)?;
    let root = crate::devlife::realpath(&products.map(PathBuf::from).unwrap_or_else(|| std::path::absolute(path).unwrap_or(path.into()).parent().map(PathBuf::from).unwrap_or_default()));
    let meta = d.get("__xctestrun_metadata__").and_then(Value::as_dictionary);
    let v2 = meta.and_then(|m| m.get("FormatVersion")).and_then(Value::as_signed_integer).unwrap_or(1) >= 2 || d.contains_key("TestConfigurations");
    let mut ts = vec![];
    if v2 {
        let plan = d.contains_key("TestPlan");
        for c in d.get("TestConfigurations").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary) {
            for t in c.get("TestTargets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary) {
                let mut s = Spec { d: t.clone(), ..Default::default() };
                s.name = s.s("BlueprintName").or(s.s("ProductModuleName")).unwrap_or_default();
                // (a test plan's configuration; one without a plan names its only one as it likes: Xcode's run is then
                // "Test Scheme Action")
                s.config = plan.then(|| c.get("Name").and_then(Value::as_string).map(String::from)).flatten();
                ts.push(s);
            }
        }
    } else {
        for (k, v) in d.iter().filter(|(k, _)| !k.starts_with("__")) {
            if let Some(t) = v.as_dictionary() {
                ts.push(Spec { name: k.clone(), d: t.clone(), ..Default::default() });
            }
        }
    }
    ts.sort_by_key(|t| t.num("RunOrder").unwrap_or(0.0) as i64);
    let ci = meta.and_then(|m| m.get("ContainerInfo")).or(d.get("ContainerInfo")).and_then(Value::as_dictionary);
    let container = ci.and_then(|c| c.get("ContainerName")).and_then(Value::as_string).map(String::from);
    for t in &mut ts {
        t.container = container.clone().or(t.s("BlueprintProviderName"));
    }
    Ok((root, ts))
}

pub fn bundle_id(app: &Path) -> Result<String> {
    read_plist(&app.join("Info.plist"))
        .ok()
        .and_then(|d| d.get("CFBundleIdentifier")?.as_string().map(String::from))
        .ok_or_else(|| anyhow::anyhow!("{}: no CFBundleIdentifier in its Info.plist", app.display()))
}

fn bundle_module(b: &Path) -> String {
    read_plist(&b.join("Info.plist")).ok().and_then(|d| d.get("CFBundleExecutable")?.as_string().map(String::from)).unwrap_or_else(|| stem(b))
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// the environment Xcode 27.2 puts in every scheme's test targets
pub const XCODE_SCHEME_ENV: [(&str, &str); 9] = [
    ("APP_DISTRIBUTOR_ID_OVERRIDE", "com.apple.AppStore"),
    ("IDE_CHOSEN_LOGGING_METHOD", "1"),
    ("OS_ACTIVITY_DT_MODE", "YES"),
    ("PERFC_ENABLE_EXTENDED_DIAGNOSTIC_FORMAT", "1"),
    ("PERFC_ENABLE_PROFILE_MODE", "1"),
    ("PERFC_RESET_INSERT_LIBRARIES", "1"),
    ("PERFC_SUPPRESS_SYSTEM_REPORTS", "1"),
    ("SQLITE_ENABLE_THREAD_ASSERTIONS", "1"),
    ("TERM", "dumb"),
];

fn sdict(pairs: Vec<(String, String)>) -> Value {
    Value::Dictionary(pairs.into_iter().map(|(k, v)| (k, Value::String(v))).collect())
}

/// Targets in the .xctestrun's schema from --app / --test-bundle / --ui-test-runner
pub fn explicit_targets(app: Option<&str>, bundles: &[String], runner: Option<&str>, xcb: &super::Xcodebuild) -> Result<(PathBuf, Vec<Spec>)> {
    let real = |p: &str| crate::devlife::realpath(Path::new(p));
    let s = |v: String| Value::String(v);
    let plugins = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(d.join("PlugIns")).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".xctest")).collect();
        v.sort();
        v
    };
    let mut ts = vec![];
    if let Some(r) = runner {
        let app = app.ok_or_else(|| fail(2, "x86sim test: --ui-test-runner needs --app (the app the UI tests drive)"))?;
        let r = real(r);
        for b in plugins(&r) {
            let n = b.trim_end_matches(".xctest").to_string();
            let d = dict_of(&[
                ("IsUITestBundle", Value::Boolean(true)),
                ("TestHostPath", s(r.display().to_string())),
                ("TestHostBundleIdentifier", s(bundle_id(&r)?)),
                ("TestBundlePath", s(format!("__TESTHOST__/PlugIns/{b}"))),
                ("UITargetAppPath", s(real(app).display().to_string())),
                ("ProductModuleName", s(n.clone())),
            ]);
            ts.push(Spec { name: n, d, ..Default::default() });
        }
        anyhow::ensure!(!ts.is_empty(), fail(2, format!("x86sim test: {} has no PlugIns/*.xctest", r.display())));
        return Ok((r.parent().map(PathBuf::from).unwrap_or_default(), ts));
    }
    if let Some(a) = app {
        let app = real(a);
        let mut bs: Vec<PathBuf> = bundles.iter().map(|b| real(b)).collect();
        if bs.is_empty() {
            bs = plugins(&app).into_iter().map(|n| app.join("PlugIns").join(n)).collect();
        }
        anyhow::ensure!(!bs.is_empty(), fail(2, format!("x86sim test: {a} has no PlugIns/*.xctest: give --test-bundle")));
        for b in bs {
            let inside = b.starts_with(&app);
            let bp = if inside { format!("__TESTHOST__{}", &b.display().to_string()[app.display().to_string().len()..]) } else { b.display().to_string() };
            let d = dict_of(&[
                ("IsAppHostedTestBundle", Value::Boolean(true)),
                ("TestHostPath", s(app.display().to_string())),
                ("TestHostBundleIdentifier", s(bundle_id(&app)?)),
                ("TestBundlePath", s(bp)),
                ("ProductModuleName", s(bundle_module(&b))),
            ]);
            ts.push(Spec { name: file_name(&b).trim_end_matches(".xctest").into(), d, ..Default::default() });
        }
        return Ok((app.parent().map(PathBuf::from).unwrap_or_default(), ts));
    }
    let pkg = xcb.package.clone().filter(|v| !v.is_empty());
    let scheme = xcb.scheme.clone().filter(|v| !v.is_empty());
    for b in bundles {
        let b = real(b);
        let mut d = dict_of(&[("TestBundlePath", s(b.display().to_string())), ("ProductModuleName", s(bundle_module(&b)))]);
        if pkg.is_some() {
            // (a package's bundle the xcodebuild stand-in built: the environment Xcode 27.2 gives its scheme's)
            let prod = b.parent().map(|p| p.display().to_string()).unwrap_or_default();
            d.insert("EnvironmentVariables".into(), sdict(XCODE_SCHEME_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()));
            let mut te = vec![
                ("DYLD_FRAMEWORK_PATH".to_string(), format!("{prod}:{prod}/PackageFrameworks")),
                ("DYLD_LIBRARY_PATH".into(), prod.clone()),
                ("PERFC_SUPPRESS_SYSTEM_REPORTS".into(), "1".into()),
                ("__XCODE_BUILT_PRODUCTS_DIR_PATHS".into(), prod.clone()),
                ("__XPC_DYLD_FRAMEWORK_PATH".into(), prod.clone()),
                ("__XPC_DYLD_LIBRARY_PATH".into(), prod.clone()),
            ];
            if let Some(sc) = &scheme {
                // (a package has no test plan: Xcode names its implicit one after the scheme)
                te.push(("XCODE_SCHEME_NAME".into(), sc.clone()));
                te.push(("XCODE_TEST_PLAN_NAME".into(), sc.clone()));
            }
            d.insert("TestingEnvironmentVariables".into(), sdict(te));
        }
        ts.push(Spec { name: file_name(&b).trim_end_matches(".xctest").into(), d, ..Default::default() });
    }
    let first = bundles.first().map(|b| real(b)).unwrap_or_default();
    Ok((first.parent().map(PathBuf::from).unwrap_or_default(), ts))
}

/// Xcode's <name>.platform (holding Developer/Library/Frameworks/XCTest.framework)
pub fn find_platform(name: &str, given: Option<&str>) -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let xdg_bundle = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms"));
    let xtool_root = std::env::var_os("XTOOL_SDK_ROOT")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("Developer/Platforms"));
    let env = std::env::var("X86SIM_XCTEST_PLATFORMS").ok();
    let cands: Vec<PathBuf> = [
        given.map(PathBuf::from),
        env.map(PathBuf::from),
        xtool_root,
        xdg_bundle,
        Some(crate::dev::sdk_bundle().join("Developer/Platforms")),
        Some(crate::aot::repo_root().join("sdks")),
        Some(home.join(".config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms")),
        Some(home.join(".swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms")),
    ]
    .into_iter()
    .flatten()
    .filter(|c| !c.as_os_str().is_empty())
    .collect();
    for c in cands {
        for p in [c.join(format!("{name}.platform")), c.clone()] {
            if p.join("Developer/Library/Frameworks/XCTest.framework").is_dir() {
                return Ok(crate::devlife::realpath(&p));
            }
        }
    }
    Err(fail(2, format!("x86sim test: no XCTest frameworks for {name}: set up the Darwin SDK from an Xcode .xip on this machine (x86sim dev setup sdk --xip Xcode.xip: Xcode from developer.apple.com, free Apple ID), or point --platform / X86SIM_XCTEST_PLATFORMS at a copy of Xcode's Contents/Developer/Platforms")))
}

/// the parts of <Platform>.platform/Developer a test process loads
pub const PLATFORM_PARTS: [&str; 8] = [
    "Library/Frameworks",
    "Library/PrivateFrameworks/XCTestCore.framework",
    "Library/PrivateFrameworks/XCTestSupport.framework",
    "Library/PrivateFrameworks/XCTAutomationSupport.framework",
    "usr/lib/libXCTestBundleInject.dylib",
    "usr/lib/libXCTestSwiftSupport.dylib",
    "usr/lib/lib_TestingInterop.dylib",
    "Library/Xcode/Agents/xctest",
];

fn mtime(p: &Path) -> Option<f64> {
    p.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

/// cp -a (symlinks kept), for a file or a directory tree
fn copy_tree(s: &Path, d: &Path) -> Result<()> {
    if let Some(p) = d.parent() {
        std::fs::create_dir_all(p)?;
    }
    let st = Command::new("cp").args(["-a", "--reflink=auto"]).arg(s).arg(d).status()?;
    anyhow::ensure!(st.success(), "cp {} {} failed", s.display(), d.display());
    Ok(())
}

/// An arm64-only copy of what a test process loads from the platform, in the scratch dir: a universal binary is
/// started as x86_64 by Darling's posix_spawn (dyld_sim refuses it), so the xctest agent and every library are thinned.
/// Remade when the source changes; runs on several phones at once share it (built under a lock, renamed into place).
/// The platforms dir.
pub fn thin_platform(src: &Path, p: &Platform) -> Result<PathBuf> {
    let dst_root = scratch("platforms2");
    let dst = dst_root.join(format!("{}.platform", p.name));
    // Xcode's xctest agent: the platform's own, else the one the setup took from Xcode.xip (xcrt); without either,
    // logic tests run in the runtime's /Developer/usr/bin/xctest
    let mut agent = src.join("Developer/Library/Xcode/Agents/xctest");
    if !agent.is_file() {
        agent = super::xcrt::agent(p.id).unwrap_or(agent);
    }
    let stamp = format!(
        "{} {} {}\n",
        src.display(),
        mtime(&src.join("Developer/Library/Frameworks/XCTest.framework")).map_or("-".into(), super::py_float),
        mtime(&agent).filter(|_| agent.is_file()).map_or("-".into(), super::py_float)
    );
    std::fs::create_dir_all(&dst_root)?;
    let lock = std::fs::File::create(dst_root.join(format!(".{}.lock", p.name)))?;
    use std::os::fd::AsRawFd;
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    if std::fs::read_to_string(dst.join(".x86sim-stamp")).is_ok_and(|s| s == stamp) {
        return Ok(dst_root);
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", dst.display(), std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let lipo = super::which("llvm-lipo").or_else(|| super::which("lipo"));
    for part in PLATFORM_PARTS {
        let s = if part == "Library/Xcode/Agents/xctest" { agent.clone() } else { src.join("Developer").join(part) };
        if s.exists() {
            copy_tree(&s, &tmp.join("Developer").join(part))?;
        }
    }
    let mut files = vec![];
    super::coverage::walk(&tmp, &|_| false, &mut files);
    for f in files.iter().filter(|f| !f.is_symlink()) {
        let mut head = [0u8; 4];
        let fat = std::fs::File::open(f).and_then(|mut h| std::io::Read::read_exact(&mut h, &mut head)).is_ok() && (head == [0xca, 0xfe, 0xba, 0xbe] || head == [0xbe, 0xba, 0xfe, 0xca]);
        if fat {
            let Some(l) = &lipo else {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(fail(2, format!("x86sim test: llvm-lipo is needed to thin {} (install llvm)", f.display())));
            };
            let thin = PathBuf::from(format!("{}.thin", f.display()));
            anyhow::ensure!(Command::new(l).args(["-thin", "arm64"]).arg(f).arg("-output").arg(&thin).status()?.success(), "lipo -thin {} failed", f.display());
            std::fs::rename(&thin, f)?;
        }
    }
    std::fs::write(tmp.join(".x86sim-stamp"), &stamp)?;
    let old = PathBuf::from(format!("{}.old.{}", dst.display(), std::process::id()));
    if dst.symlink_metadata().is_ok() {
        std::fs::rename(&dst, &old)?;
    }
    std::fs::rename(&tmp, &dst)?;
    let _ = std::fs::remove_dir_all(&old);
    Ok(dst_root)
}

/// External symbols a Mach-O (its arm64 slice) defines, from its symbol table
fn macho_exports(p: &Path) -> Option<std::collections::HashSet<String>> {
    let d = std::fs::read(p).ok()?;
    let (off, _) = crate::macho::arm64_slice(&d)?;
    let u32le = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let mut lc = off + 32;
    for _ in 0..u32le(off + 16) {
        let (cmd, size) = (u32le(lc), u32le(lc + 4) as usize);
        if cmd == 2 {
            let (symoff, nsyms, stroff) = (u32le(lc + 8) as usize, u32le(lc + 12) as usize, u32le(lc + 16) as usize);
            let mut out = std::collections::HashSet::new();
            for k in 0..nsyms {
                let e = off + symoff + 16 * k;
                let (strx, typ) = (u32le(e) as usize, d[e + 4]);
                if typ & 0x01 != 0 && typ & 0x0e == 0x0e {
                    let a = off + stroff + strx;
                    let end = d[a..].iter().position(|c| *c == 0).map_or(d.len(), |x| a + x);
                    out.insert(String::from_utf8_lossy(&d[a..end]).into_owned());
                }
            }
            return Some(out);
        }
        lc += size;
    }
    None
}

pub(super) fn sha_files(files: &[PathBuf], extra: &[u8]) -> Option<String> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(extra);
    for f in files {
        h.update(std::fs::read(f).ok()?);
    }
    Some(crate::hex(&h.finalize())[..16].to_string())
}

/// libsimswt.dylib for this platform and its Testing.framework (inserted into the test process: Swift Testing's events
/// as JSON lines, which the console does not tell): the prebuilt one (host/simswt/arm64*/, a release's) when it was built
/// from these sources and the platform's Testing exports every symbol it imports, else built here once (scratch).
/// None without either (Swift Testing's results then come from the console)
pub fn simswt(src: &Path, p: &Platform) -> Option<PathBuf> {
    let here = crate::aot::repo_root().join("host/simswt");
    let tface = src.join("Developer/Library/Frameworks/Testing.framework/Modules/Testing.swiftmodule").join(format!("{}.swiftinterface", p.triple));
    let mut srcs: Vec<PathBuf> = std::fs::read_dir(&here).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    srcs.sort();
    let srchash = sha_files(&srcs, b"")?;
    let pre = here.join(if p.id == "ios" { "arm64".to_string() } else { format!("arm64-{}", p.id) });
    let lib = pre.join("libsimswt.dylib");
    let current = std::fs::read_to_string(pre.join("libsimswt.src")).is_ok_and(|s| s.trim() == srchash);
    let need: Option<std::collections::HashSet<String>> = std::fs::read_to_string(pre.join("libsimswt.imports")).ok().map(|s| s.split_whitespace().map(String::from).collect());
    if let (true, Some(need), Some(have)) = (current, need, macho_exports(&src.join("Developer/Library/Frameworks/Testing.framework/Testing"))) {
        if lib.is_file() && need.is_subset(&have) {
            return Some(lib);
        }
    }
    let all: Vec<PathBuf> = srcs.into_iter().chain([tface]).collect();
    let h = sha_files(&all, p.id.as_bytes())?;
    let d = scratch("simswt");
    let out = d.join(format!("libsimswt-{}-{h}.dylib", p.id));
    if out.exists() {
        return Some(out);
    }
    std::fs::create_dir_all(&d).ok()?;
    let lock = std::fs::File::create(d.join(".lock")).ok()?;
    use std::os::fd::AsRawFd;
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
    if !out.exists() {
        let r = Command::new(here.join("build.sh")).arg(src).arg(p.id).arg(&out).output().ok()?;
        if !r.status.success() {
            // build.sh's own reason (no SDK / Swift toolchain: its first line) or the compiler's errors
            let err = String::from_utf8_lossy(&r.stderr).trim().to_string();
            let why = err.lines().find(|l| l.starts_with("simswt:") || l.starts_with("linux-swiftc:") || l.contains("error:")).or(err.lines().last()).unwrap_or("?");
            eprintln!("x86sim test: libsimswt not built (Swift Testing's results from its console lines): {why}");
            return None;
        }
    }
    Some(out)
}

/// `x86sim test fetch-platform [ios|tvos|watchos|xros] [--platform DIR]`: XCTest's platform files into sdks/
pub fn fetch_platform(args: &[String]) -> Result<i32> {
    let plat = args.iter().find(|x| !x.starts_with('-')).map(String::as_str).unwrap_or("ios");
    let p = PLATFORMS.iter().find(|p| p.id == plat).ok_or_else(|| fail(2, "x86sim test: fetch-platform ios|tvos|watchos|xros [--platform DIR]"))?;
    let given = args.iter().position(|x| x == "--platform").and_then(|k| args.get(k + 1)).map(String::as_str);
    let dst = crate::aot::repo_root().join("sdks");
    let sdk_plat = dst.join(format!("{}.platform", p.name));
    let src = find_platform(p.name, given)?;
    if crate::devlife::realpath(&src) == crate::devlife::realpath(&sdk_plat) {
        println!("{}", sdk_plat.display());
        return Ok(0);
    }
    eprintln!("x86sim test: copying {}'s XCTest files from {} into {}", p.name, src.display(), dst.display());
    for part in PLATFORM_PARTS.iter().chain(&["usr/lib/XCTest.swiftmodule"]) {
        let (s, d) = (src.join("Developer").join(part), sdk_plat.join("Developer").join(part));
        if s.exists() {
            let _ = std::fs::remove_dir_all(&d);
            copy_tree(&s, &d)?;
        }
    }
    println!("{}", sdk_plat.display());
    Ok(0)
}

// ---- Swift packages (--spm)

/// swift package describe (an empty object when it can't say)
fn spm_describe(d: &Path) -> serde_json::Value {
    let o = Command::new("swift").args(["package", "--package-path"]).arg(d).args(["describe", "--type", "json"]).output();
    o.ok().and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok()).filter(|v| v.is_object()).unwrap_or(serde_json::json!({}))
}

/// The framework search paths Xcode gives a package's targets: the platform's Developer/Library/Frameworks, then the
/// SDK's (the darwin Swift SDK's swift-sdk.json names it)
pub fn spm_framework_paths(p: &Platform, given: Option<&str>) -> Result<Vec<PathBuf>> {
    let pdir = find_platform(p.name, given)?;
    let mut paths = vec![pdir.join("Developer/Library/Frameworks")];
    let bundle = pdir.ancestors().nth(3).map(PathBuf::from).unwrap_or_default();
    let sdk = std::fs::read(bundle.join("swift-sdk.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["targetTriples"][p.triple]["sdkRootPath"].as_str().map(|r| bundle.join(r)))
        .or_else(|| {
            let mut v: Vec<PathBuf> = std::fs::read_dir(pdir.join("Developer/SDKs"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|x| file_name(x).starts_with(p.name) && file_name(x).ends_with(".sdk"))
                .collect();
            v.sort_by_key(|x| x.as_os_str().len());
            v.pop() // (the versioned name, iPhoneSimulator27.2.sdk, over the plain link)
        });
    if let Some(s) = sdk.map(|s| s.join("Developer/Library/Frameworks")).filter(|s| s.is_dir()) {
        paths.push(s);
    }
    Ok(paths)
}

/// What --spm built: the products dir, its targets, the package's name (the result bundle's project)
pub struct SpmBuild {
    pub root: PathBuf,
    pub targets: Vec<Spec>,
    pub project: String,
}

/// SwiftPM's build failed: the errors as Xcode lists a failed build's
pub struct SpmFailed {
    pub project: String,
    pub issues: Vec<super::model::BuildIssue>,
}

/// --spm DIR: the package's tests built for the simulator with the Darwin Swift SDK, its one bundle linked again per
/// test target (spm_split), each run as Xcode runs a package's tests. shown: where SwiftPM's output goes as it comes
pub fn spm_targets(dir: &str, p: &Platform, given: Option<&str>, coverage: bool, shown: &mut dyn std::io::Write) -> Result<std::result::Result<SpmBuild, SpmFailed>> {
    let d = crate::devlife::realpath(Path::new(dir));
    let desc = spm_describe(&d);
    let project = desc["name"].as_str().map(String::from).unwrap_or_else(|| file_name(&d));
    let mut cmd: Vec<String> =
        ["nice", "swift", "build", "--build-system", "native", "--build-tests", "--swift-sdk", "darwin", "--triple", p.triple, "--package-path"].iter().map(|s| s.to_string()).collect();
    cmd.push(d.display().to_string());
    cmd.extend(["-j".into(), std::env::var("X86SIM_BUILD_JOBS").unwrap_or("3".into())]);
    // Xcode 27.2 gives every target, compiler and linker, the platform's and the SDK's Developer/Library/Frameworks
    // (XCTest, Testing's cross-import overlays such as _Testing_UIKit, StoreKitTest); SwiftPM on Linux has no xcrun
    for fw in spm_framework_paths(p, given)? {
        let f = fw.display().to_string();
        cmd.extend(["-Xswiftc", "-F", "-Xswiftc", &f, "-Xlinker", "-F", "-Xlinker", &f].map(String::from));
    }
    // Pass the Darwin SDK's OpenAppleMacros server/plugins ahead of the host Linux toolchain's FoundationEssentials
    // plugins so SwiftPM test targets using @Model/@Parameter/@AppIntent/etc. resolve Apple SDK macros (#46/#58/#62).
    let sdk = crate::dev::sdk_bundle();
    let oam_server = sdk.join("OpenAppleMacrosServer");
    let oam_plugins = sdk.join("OpenAppleMacrosPlugins");
    if oam_server.is_file() && oam_plugins.is_dir() {
        cmd.extend([
            "-Xswiftc".into(),
            "-external-plugin-path".into(),
            "-Xswiftc".into(),
            format!("{}#{}", oam_plugins.display(), oam_server.display()),
        ]);
    }
    if coverage {
        cmd.push("--enable-code-coverage".into());
    }
    if p.id == "xros" {
        // (SwiftPM links the bundle for XCTest's minimum OS, which it can't read here for visionOS: the package's own
        // visionOS version instead, else XCTest's)
        let v = desc["platforms"].as_array().into_iter().flatten().find(|x| x["name"] == "visionos").and_then(|x| x["version"].as_str()).unwrap_or("1.0").to_string();
        cmd.extend(["-Xswiftc".into(), "-target".into(), "-Xswiftc".into(), format!("arm64-apple-xros{v}-simulator")]);
    }
    eprintln!("x86sim test: {}", cmd[1..].join(" "));
    let mut child = Command::new(&cmd[0]).args(&cmd[1..]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    let err = child.stderr.take();
    let errs = std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(mut e) = err {
            let _ = std::io::Read::read_to_end(&mut e, &mut b);
        }
        b
    });
    let mut lines = vec![];
    for l in std::io::BufRead::lines(std::io::BufReader::new(child.stdout.take().unwrap())).map_while(Result::ok) {
        let _ = writeln!(shown, "{l}");
        let _ = shown.flush();
        lines.push(l);
    }
    let eb = errs.join().unwrap_or_default();
    let _ = shown.write_all(&eb);
    lines.extend(String::from_utf8_lossy(&eb).lines().map(String::from));
    if !child.wait()?.success() {
        let re = regex_lite::Regex::new(r"^(/.+?):(\d+):(\d+): error: (.*)$").unwrap();
        let mut issues: Vec<super::model::BuildIssue> = vec![];
        for l in &lines {
            if let Some(c) = re.captures(l.trim_end()) {
                let mut m = c[4].to_string();
                if let Some(f) = m.get(..1).map(str::to_uppercase) {
                    m = f + &m[1..];
                }
                if !issues.iter().any(|i| i.message() == m && i.str("file") == Some(&c[1])) {
                    let kind = c[1].ends_with(".swift").then_some("Swift Compiler Error");
                    let (line, column) = (c[2].parse::<i64>().ok(), c[3].parse::<i64>().ok());
                    issues.push(super::model::BuildIssue(serde_json::json!({"severity": "error", "file": &c[1], "line": line, "column": column, "message": m, "type": kind})));
                }
            }
        }
        return Ok(Err(SpmFailed { project, issues }));
    }
    let o = Command::new(&cmd[1]).args(&cmd[2..]).arg("--show-bin-path").output()?;
    let bindir = String::from_utf8_lossy(&o.stdout).trim().lines().last().map(PathBuf::from).unwrap_or_else(|| d.join(".build").join(p.triple).join("debug"));
    let mut found: Vec<PathBuf> = std::fs::read_dir(&bindir).into_iter().flatten().flatten().map(|e| e.path()).filter(|x| file_name(x).ends_with(".xctest")).collect();
    found.sort();
    anyhow::ensure!(!found.is_empty(), fail(2, format!("x86sim test: no .xctest in {}", bindir.display())));
    // SwiftPM puts every test target in one <Package>PackageTests bundle, Xcode makes a bundle per target: selections
    // name the test target, and Swift Testing finds a selected or skipped test only when productModuleName is that
    // target's module. So the bundle is linked again per test target, and each runs alone as in Xcode.
    let tests: Vec<(String, String)> = desc["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "test")
        .filter_map(|t| Some((t["c99name"].as_str()?.to_string(), t["name"].as_str().unwrap_or("").to_string())))
        .collect();
    let modules: Vec<String> = tests.iter().map(|t| t.0.clone()).collect();
    if let Some(split) = (!modules.is_empty() && found.len() == 1).then(|| spm_split(&bindir, &found[0], &tests)).flatten() {
        let pkg = stem(&found[0]);
        let n = split.len();
        let targets = split
            .into_iter()
            .map(|(m, b)| Spec {
                name: m.clone(),
                modules: if n == 1 { vec![pkg.clone()] } else { vec![] },
                d: dict_of(&[("TestBundlePath", Value::String(b.display().to_string())), ("ProductModuleName", Value::String(m))]),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let root = targets.first().and_then(|t| t.s("TestBundlePath")).and_then(|b| Path::new(&b).parent().map(PathBuf::from)).unwrap_or_default();
        return Ok(Ok(SpmBuild { root, targets, project }));
    }
    if modules.len() > 1 {
        eprintln!(
            "x86sim test: {} holds {} test targets and could not be linked per target: it runs as one bundle, where Swift Testing skips match no test target",
            file_name(&found[0]),
            modules.len()
        );
    }
    let bundles: Vec<String> = found.iter().map(|b| ios_layout(b).map(|x| x.display().to_string())).collect::<Result<_>>()?;
    let (root, ts) = explicit_targets(None, &bundles, None, &Default::default())?;
    let targets = ts
        .into_iter()
        .map(|mut t| {
            if modules.len() == 1 {
                t.modules = vec![t.name.clone()];
                t.name = modules[0].clone();
                t.d.insert("ProductModuleName".into(), Value::String(modules[0].clone()));
            } else {
                t.modules = modules.clone();
            }
            t
        })
        .collect();
    Ok(Ok(SpmBuild { root, targets, project }))
}

/// The arguments of the llbuild manifest's (SwiftPM's <config>.yaml) command whose output is exe
pub fn link_command(manifest: &Path, exe: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let mut hit = false;
    for l in text.lines() {
        let s = l.trim();
        if s.starts_with('"') && s.ends_with(':') {
            hit = false;
        } else if let Some(o) = s.strip_prefix("outputs: ") {
            hit = serde_json::from_str::<Vec<String>>(o).is_ok_and(|v| v.iter().any(|x| x == exe));
        } else if let Some(a) = s.strip_prefix("args: ").filter(|_| hit) {
            return serde_json::from_str(a).ok();
        }
    }
    None
}

/// SwiftPM's link of the package's test bundle made into one test target's: its own object list, output, the rpath one
/// level less deep (the flat iOS layout) and no AST paths of the other test targets' modules; with XCTest and its Swift
/// support, as Xcode links every test bundle (a Swift Testing-only target otherwise runs nothing)
pub fn split_link_args(args: &[String], objects: &str, exe: &str, ast_skip: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < args.len() {
        let x = &args[i];
        if x == "-o" && i + 1 < args.len() {
            out.extend(["-o".into(), exe.into()]);
            i += 2;
            continue;
        }
        if x.starts_with('@') && x.ends_with(".LinkFileList") {
            out.push(format!("@{objects}"));
        } else if x == "@loader_path/../../../" {
            out.push("@loader_path/../../".into());
        } else if x == "-add_ast_path" && i + 2 < args.len() && args[i + 1] == "-Xlinker" && ast_skip.contains(&file_name(&args[i + 2])) && out.last().map(String::as_str) == Some("-Xlinker") {
            out.pop();
            i += 3;
            continue;
        } else {
            out.push(x.clone());
        }
        i += 1;
    }
    out.extend(["-framework", "XCTest", "-lXCTestSwiftSupport"].map(String::from));
    out
}

/// The package bundle's objects without the other test targets' and without SwiftPM's runner.swift (<pkg>.build/)
pub fn target_objects(objs: &[String], bindir: &Path, tests: &[(String, String)], module: &str, pkg: &str) -> Vec<String> {
    let owner = |o: &str| -> Option<String> {
        let p = Path::new(o.trim_matches('"'));
        let top = p.strip_prefix(bindir).ok()?.iter().next()?.to_string_lossy().into_owned();
        if top == format!("{pkg}.build") {
            return Some(pkg.into());
        }
        tests.iter().find(|(c, n)| top == format!("{c}.build") || top == format!("{n}.build")).map(|t| t.0.clone())
    };
    objs.iter().filter(|o| owner(o).is_none_or(|x| x == module)).cloned().collect()
}

/// One bundle per test target in <bindir>/x86sim-ios/<Target>.xctest; None when SwiftPM's link can't be found or fails
fn spm_split(bindir: &Path, bundle: &Path, tests: &[(String, String)]) -> Option<Vec<(String, PathBuf)>> {
    let name = stem(bundle);
    let exe = bundle.join("Contents/MacOS").join(&name);
    let manifest = bindir.parent()?.parent()?.join(format!("{}.yaml", file_name(bindir)));
    let args = link_command(&manifest, &exe.display().to_string())?;
    let lfl = args.iter().find_map(|x| x.strip_prefix('@').filter(|x| x.ends_with(".LinkFileList")))?.to_string();
    let objs: Vec<String> = std::fs::read_to_string(&lfl).ok()?.lines().filter(|l| !l.trim().is_empty()).map(String::from).collect();
    let flat_root = bindir.join("x86sim-ios");
    let _ = std::fs::remove_dir_all(&flat_root); // (ours only: no stale bundles)
    let mut out = vec![];
    for (m, _) in tests {
        let flat = flat_root.join(format!("{m}.xctest"));
        std::fs::create_dir_all(&flat).ok()?;
        let mine = flat_root.join(format!("{m}.LinkFileList"));
        std::fs::write(&mine, target_objects(&objs, bindir, tests, m, &name).iter().map(|o| format!("{o}\n")).collect::<String>()).ok()?;
        let skip: Vec<String> = tests.iter().filter(|t| &t.0 != m).map(|t| format!("{}.swiftmodule", t.0)).collect();
        let cmd = split_link_args(&args, &mine.display().to_string(), &flat.join(m).display().to_string(), &skip);
        let r = Command::new(&cmd[0]).args(&cmd[1..]).output().ok()?;
        if !r.status.success() {
            let o = String::from_utf8_lossy(&r.stdout).into_owned() + &String::from_utf8_lossy(&r.stderr);
            eprintln!("x86sim test: linking {m} alone failed:\n{}", &o[o.len().saturating_sub(2000)..]);
            return None;
        }
        copy_resources(bundle, &flat).ok()?;
        plist::Value::Dictionary(bundle_info(m, &bundle.join("Contents/Info.plist"))).to_file_xml(flat.join("Info.plist")).ok()?;
        out.push((m.clone(), flat));
    }
    Some(out)
}

fn copy_resources(bundle: &Path, flat: &Path) -> Result<()> {
    for e in std::fs::read_dir(bundle.join("Contents/Resources")).into_iter().flatten().flatten() {
        copy_tree(&e.path(), &flat.join(e.file_name()))?;
    }
    Ok(())
}

/// A flat iOS-style copy of a bundle SwiftPM wrote in the macOS layout (Contents/MacOS), with an Info.plist
fn ios_layout(b: &Path) -> Result<PathBuf> {
    let exe_dir = b.join("Contents/MacOS");
    if !exe_dir.is_dir() {
        return Ok(b.into());
    }
    let name = stem(b);
    let flat = b.parent().unwrap_or(Path::new("/")).join("x86sim-ios").join(file_name(b));
    let _ = std::fs::remove_dir_all(&flat);
    std::fs::create_dir_all(&flat)?;
    std::fs::copy(exe_dir.join(&name), flat.join(&name))?;
    copy_resources(b, &flat)?;
    plist::Value::Dictionary(bundle_info(&name, &b.join("Contents/Info.plist"))).to_file_xml(flat.join("Info.plist"))?;
    Ok(flat)
}

/// The Info.plist of a flat test bundle whose executable is name (old: its own, kept)
fn bundle_info(name: &str, old: &Path) -> Dictionary {
    let id: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' }).collect();
    let mut info = dict_of(&[
        ("CFBundleExecutable", name.into()),
        ("CFBundleIdentifier", format!("x86sim.spm.{id}").into()),
        ("CFBundleName", name.into()),
        ("CFBundlePackageType", "BNDL".into()),
        ("CFBundleInfoDictionaryVersion", "6.0".into()),
        ("CFBundleVersion", "1".into()),
        ("CFBundleShortVersionString", "1.0".into()),
        ("CFBundleSupportedPlatforms", Value::Array(vec!["iPhoneSimulator".into()])),
    ]);
    if let Ok(o) = read_plist(old) {
        info.extend(o);
        info.insert("CFBundleExecutable".into(), name.into());
    }
    info
}

/// dv() for a path given as the .xctestrun's (__TESTROOT__ etc. already replaced)
pub fn in_device(p: &str) -> String {
    if p.starts_with(super::DV) {
        p.into()
    } else {
        dv(p)
    }
}

/// Resolves the Mach-O executable inside a flat iOS `.xctest` bundle (`<B>.xctest/<Exec>`)
/// or macOS-layout bundle (`<B>.xctest/Contents/MacOS/<Exec>`).
pub fn test_bundle_executable(bundle: &Path) -> PathBuf {
    let flat_plist = bundle.join("Info.plist");
    let macos_plist = bundle.join("Contents/Info.plist");
    let exe_name = read_plist(&flat_plist)
        .or_else(|_| read_plist(&macos_plist))
        .ok()
        .and_then(|d| d.get("CFBundleExecutable")?.as_string().map(String::from))
        .unwrap_or_else(|| stem(bundle));
    let flat = bundle.join(&exe_name);
    if flat.is_file() {
        flat
    } else {
        let macos = bundle.join("Contents/MacOS").join(&exe_name);
        if macos.is_file() {
            macos
        } else {
            flat
        }
    }
}

/// Discovers test identifiers (`<target_name>/<Class>/<test>`) directly from a `.xctest` bundle's
/// Mach-O binary in-process without booting a simulator.
pub fn discover_bundle_tests(bundle: &Path, target_name: &str) -> Result<Vec<String>> {
    let exe = test_bundle_executable(bundle);
    let discovered = super::symbols::discover_binary_tests(&exe)
        .with_context(|| format!("Mach-O test discovery failed for {}", exe.display()))?;
    Ok(discovered
        .tests
        .into_iter()
        .map(|t| format!("{target_name}/{}/{}", t.class, t.name))
        .collect())
}

/// Resolves a target [`Spec`]'s `.xctest` bundle on the host filesystem and discovers its tests
/// in-process via Mach-O symbol inspection.
pub fn discover_target_tests(spec: &Spec, products_root: &Path) -> Result<Vec<String>> {
    let raw_bundle = spec.s("TestBundlePath").unwrap_or_default();
    anyhow::ensure!(!raw_bundle.is_empty(), "target {} has no TestBundlePath", spec.name);
    let root_s = products_root.display().to_string();
    let host_s = spec
        .s("TestHostPath")
        .map(|h| h.replace("__TESTROOT__", &root_s))
        .unwrap_or_default();
    let resolved = raw_bundle
        .replace("__TESTROOT__", &root_s)
        .replace("__TESTHOST__", &host_s);
    let local = PathBuf::from(super::undv(&resolved));
    discover_bundle_tests(&local, &spec.name)
}

/// Runs in-process Mach-O test discovery across all targets named by CLI [`super::args::Args`]
/// (`--xctestrun`, `--app`, `--test-bundle`, or `--ui-test-runner`).
pub fn discover_args_tests(a: &super::args::Args) -> Result<Vec<String>> {
    let (root, mut ts) = if let Some(x) = &a.xctestrun {
        load_xctestrun(Path::new(x), a.products.as_deref().map(Path::new))?
    } else {
        explicit_targets(a.app.as_deref(), &a.test_bundle, a.ui_test_runner.as_deref(), &a.xcb)?
    };
    if !a.target.is_empty() {
        ts.retain(|t| a.target.contains(&t.name));
    }
    let mut all = Vec::new();
    for t in &ts {
        all.extend(discover_target_tests(t, &root)?);
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"client:
  name: basic
commands:
  "C.Core-debug.module":
    tool: shell
    outputs: ["/b/Core.build/Core.swift.o"]
    args: ["/usr/bin/swiftc","-module-name","Core"]

  "C.MultiPackageTests-debug.test":
    tool: shell
    inputs: ["/b/AlphaTests.build/AlphaTests.swift.o"]
    outputs: ["/b/MultiPackageTests.xctest/Contents/MacOS/MultiPackageTests"]
    description: "Linking"
    args: ["/usr/bin/swiftc","-L","/b","-o","/b/MultiPackageTests.xctest/Contents/MacOS/MultiPackageTests","-Xlinker","-bundle","-Xlinker","-rpath","-Xlinker","@loader_path/../../../","@/b/MultiPackageTests.product/Objects.LinkFileList","-Xlinker","-add_ast_path","-Xlinker","/b/Modules/AlphaTests.swiftmodule","-Xlinker","-add_ast_path","-Xlinker","/b/Modules/BetaTests.swiftmodule","-Xlinker","-add_ast_path","-Xlinker","/b/Modules/Core.swiftmodule","-g"]

  "PackageStructure":
    tool: package-structure-tool
"#;

    /// (row 9 of the selection tests: a package's bundle linked per test target)
    #[test]
    fn split_link() {
        let f = std::env::temp_dir().join(format!("xct-manifest-{}.yaml", std::process::id()));
        std::fs::write(&f, MANIFEST).unwrap();
        let args = link_command(&f, "/b/MultiPackageTests.xctest/Contents/MacOS/MultiPackageTests").unwrap();
        assert!(link_command(&f, "/b/Other.xctest/Contents/MacOS/Other").is_none());
        let _ = std::fs::remove_file(&f);
        let got = split_link_args(&args, "/b/x86sim-ios/AlphaTests.LinkFileList", "/b/x86sim-ios/AlphaTests.xctest/AlphaTests", &["BetaTests.swiftmodule".into()]);
        let want = "/usr/bin/swiftc -L /b -o /b/x86sim-ios/AlphaTests.xctest/AlphaTests -Xlinker -bundle -Xlinker -rpath -Xlinker @loader_path/../../ @/b/x86sim-ios/AlphaTests.LinkFileList -Xlinker -add_ast_path -Xlinker /b/Modules/AlphaTests.swiftmodule -Xlinker -add_ast_path -Xlinker /b/Modules/Core.swiftmodule -g -framework XCTest -lXCTestSwiftSupport";
        assert_eq!(got.join(" "), want);
        let tests = vec![("AlphaTests".to_string(), "AlphaTests".to_string()), ("my_tests".to_string(), "my-tests".to_string())];
        let objs: Vec<String> = [
            "/b/AlphaTests.build/AlphaTests.swift.o",
            "/b/AlphaTests.build/resource_bundle_accessor.swift.o",
            "/b/my-tests.build/T.swift.o",
            "/b/Core.build/Core.swift.o",
            "/b/MultiPackageTests.build/runner.swift.o",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(target_objects(&objs, Path::new("/b"), &tests, "my_tests", "MultiPackageTests"), objs[2..4].to_vec());
        assert_eq!(target_objects(&objs, Path::new("/b"), &tests, "AlphaTests", "MultiPackageTests"), [&objs[..2], &objs[3..4]].concat());
    }

    #[test]
    fn discover_bundle_tests_reads_info_plist_and_macho_symbols() {
        let dir = std::env::temp_dir().join(format!("xct-discover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bundle = dir.join("DemoTests.xctest");
        std::fs::create_dir_all(&bundle).unwrap();
        plist::Value::Dictionary(bundle_info("DemoTests", Path::new("/nonexistent")))
            .to_file_xml(bundle.join("Info.plist"))
            .unwrap();

        // Build minimal thin arm64 Mach-O with one ObjC test and one Swift test
        let syms = ["-[ObjcSuite testAlpha]", "_$s9DemoTests10SwiftSuiteC8testBetayyF"];
        let mut strtab = vec![0u8];
        let mut strx = Vec::new();
        for s in syms {
            strx.push(strtab.len() as u32);
            strtab.extend_from_slice(s.as_bytes());
            strtab.push(0);
        }
        let mut bin = Vec::new();
        bin.extend_from_slice(&crate::macho::MH_MAGIC_64.to_le_bytes());
        bin.extend_from_slice(&crate::macho::CPU_TYPE_ARM64.to_le_bytes());
        bin.extend_from_slice(&0u32.to_le_bytes());
        bin.extend_from_slice(&crate::macho::MH_BUNDLE.to_le_bytes());
        bin.extend_from_slice(&1u32.to_le_bytes()); // ncmds
        bin.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        bin.extend_from_slice(&0u32.to_le_bytes());
        bin.extend_from_slice(&0u32.to_le_bytes());
        // LC_SYMTAB
        let symoff = 56u32;
        let stroff = symoff + (syms.len() as u32) * 16;
        bin.extend_from_slice(&2u32.to_le_bytes());
        bin.extend_from_slice(&24u32.to_le_bytes());
        bin.extend_from_slice(&symoff.to_le_bytes());
        bin.extend_from_slice(&(syms.len() as u32).to_le_bytes());
        bin.extend_from_slice(&stroff.to_le_bytes());
        bin.extend_from_slice(&(strtab.len() as u32).to_le_bytes());
        for (i, sx) in strx.into_iter().enumerate() {
            bin.extend_from_slice(&sx.to_le_bytes());
            bin.push(0x0f);
            bin.push(1);
            bin.extend_from_slice(&0u16.to_le_bytes());
            bin.extend_from_slice(&(0x1000u64 + (i as u64) * 16).to_le_bytes());
        }
        bin.extend_from_slice(&strtab);
        std::fs::write(bundle.join("DemoTests"), &bin).unwrap();

        let ids = discover_bundle_tests(&bundle, "DemoTests").unwrap();
        assert_eq!(ids, vec!["DemoTests/ObjcSuite/testAlpha", "DemoTests/SwiftSuite/testBeta()"]);

        let spec = Spec {
            name: "DemoTests".into(),
            d: dict_of(&[("TestBundlePath", Value::String("__TESTROOT__/DemoTests.xctest".into()))]),
            ..Default::default()
        };
        assert_eq!(discover_target_tests(&spec, &dir).unwrap(), ids);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
