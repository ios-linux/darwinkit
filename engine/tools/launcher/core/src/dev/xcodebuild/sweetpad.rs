//! Swift Build through sweetpad's Linux CLI: its environment, the build settings the command line adds, the ndjson
//! build stream (Xcode's lines held back for the log, diagnostics kept), the retries the stand-in makes, `settings
//! show`, `scheme list`.
#[cfg(unix)]
use super::args::Args;
#[cfg(unix)]
use super::{die, helpers, py_json, say, Ctx};
#[cfg(not(unix))]
use super::{die, py_json, say, Ctx};
#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use indexmap::IndexMap;
use regex_lite::Regex;
use serde_json::{json, Value as J};
use std::collections::HashSet;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::LazyLock;

/// The Darwin SDK bundle: $SWEETPAD_DARWIN_SDK / $DARWIN_SDK_BUNDLE, else SwiftPM's (x86sim dev setup sdk)
pub fn sdk_bundle() -> Result<PathBuf> {
    if let Some(b) = ["SWEETPAD_DARWIN_SDK", "DARWIN_SDK_BUNDLE"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())) {
        return Ok(b.into());
    }
    let b = crate::dev::sdk_bundle();
    if b.is_dir() {
        return Ok(b);
    }
    die("no Darwin SDK bundle (x86sim dev setup sdk registers it in SwiftPM's swift-sdks)", 65)
}

#[cfg(unix)]
pub fn sweetpad() -> Result<PathBuf> {
    match crate::dev::setup::swiftbuild::sweetpad().or_else(|| crate::dev::which("sweetpad")) {
        Some(p) => Ok(p),
        None => die("Swift Build is not installed: x86sim dev setup swiftbuild (or XCODEBUILD_ENGINE=xcbuild)", 65),
    }
}

/// sweetpad's environment: the SDK bundle, non-interactive, the stand-in's ld and the CocoaPods shims first on PATH,
/// TMPDIR off /tmp
#[cfg(unix)]
pub fn build_env() -> Result<Vec<(String, String)>> {
    let b = sdk_bundle()?.display().to_string();
    let mut env = vec![("SWEETPAD_DARWIN_SDK".to_string(), b.clone()), ("DARWIN_SDK_BUNDLE".into(), b), ("SWEETPAD_NONINTERACTIVE".into(), "1".into())];
    // ld (clang links that name no linker: Darwin ones to ld64.lld), then what Podfile scripts ask of a Mac
    let extra = [helpers::ld_dir()?, helpers::cocoapods_shims()?];
    let path = std::env::var("PATH").unwrap_or_default();
    let rest = std::env::split_paths(&path).filter(|p| !p.as_os_str().is_empty() && !extra.contains(p));
    env.push(("PATH".into(), std::env::join_paths(extra.iter().cloned().chain(rest))?.to_string_lossy().into_owned()));
    if std::env::var("TMPDIR").map_or(true, |t| t.is_empty()) {
        // Swift Build stages files in TMPDIR; /tmp is often RAM
        let t = crate::dev::xdg("XDG_CACHE_HOME", ".cache").join("omarchy-apple-dev/tmp");
        std::fs::create_dir_all(&t)?;
        env.push(("TMPDIR".into(), t.display().to_string()));
    }
    Ok(env)
}

#[cfg(unix)]
pub fn tmpdir(env: &[(String, String)]) -> PathBuf {
    env.iter().find(|(k, _)| k == "TMPDIR").map(|(_, v)| v.into()).or_else(|| std::env::var_os("TMPDIR").map(PathBuf::from)).unwrap_or_else(|| "/tmp".into())
}

#[cfg(unix)]
const SANITIZERS: [(&str, &str, &str, &str); 3] = [
    ("-enableAddressSanitizer", "ENABLE_ADDRESS_SANITIZER", "asan", "AddressSanitizer"),
    ("-enableThreadSanitizer", "ENABLE_THREAD_SANITIZER", "tsan", "ThreadSanitizer"),
    ("-enableUndefinedBehaviorSanitizer", "ENABLE_UNDEFINED_BEHAVIOR_SANITIZER", "ubsan", "UndefinedBehaviorSanitizer"),
];

/// A clang for Swift Build's sanitizer builds: the toolchain's, with a resource directory that also has the Darwin
/// SDK's clang runtimes (Swift Build looks for a sanitizer's library next to the clang it runs, which on Linux has
/// none). (clang, the runtimes' dir)
#[cfg(unix)]
fn sanitizer_clang() -> Result<Option<(PathBuf, PathBuf)>> {
    let real = Some(PathBuf::from("/usr/lib/swift/usr/bin/clang")).filter(|p| p.is_file()).or_else(|| crate::dev::which("clang"));
    let darwin = sdk_bundle()?.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/lib/darwin");
    let Some(real) = real.filter(|_| darwin.is_dir()) else { return Ok(None) };
    let out = |a: &str| Command::new(&real).arg(a).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let res = PathBuf::from(out("-print-resource-dir"));
    static VER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"clang version (\d+(?:\.\d+)*)").unwrap());
    let ver = VER.captures(&out("--version")).map(|m| m[1].to_string());
    let root = crate::dev::data_dir("swiftbuild/sanitizer-clang");
    let resname = res.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let rd = root.join("usr/lib/clang").join(&resname);
    std::fs::create_dir_all(rd.join("lib"))?;
    std::fs::create_dir_all(root.join("usr/bin"))?;
    let link = |src: &Path, dst: &Path| {
        if dst.symlink_metadata().is_err() {
            let _ = std::os::unix::fs::symlink(src, dst);
        }
    };
    // the toolchain's own (headers, Linux runtimes) and the SDK's Darwin runtimes
    for e in std::fs::read_dir(&res).into_iter().flatten().flatten().filter(|e| e.file_name() != "lib") {
        link(&e.path(), &rd.join(e.file_name()));
    }
    for e in std::fs::read_dir(res.join("lib")).into_iter().flatten().flatten() {
        link(&e.path(), &rd.join("lib").join(e.file_name()));
    }
    link(&darwin, &rd.join("lib/darwin"));
    if let Some(v) = ver.filter(|v| *v != resname) {
        link(Path::new(&resname), &root.join("usr/lib/clang").join(v)); // (its full version)
    }
    use std::os::unix::fs::PermissionsExt;
    for t in ["clang", "clang++"] {
        let w = root.join("usr/bin").join(t);
        std::fs::write(&w, format!("#!/bin/sh\nexec \"{}\" -resource-dir \"{}\" \"$@\"\n", real.with_file_name(t).display(), rd.display()))?;
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(Some((root.join("usr/bin/clang"), rd.join("lib/darwin"))))
}

/// Xcode's sanitizer options as build settings. UndefinedBehaviorSanitizer runs as on a Mac (its runtime from the
/// Darwin SDK, linked and copied into the products); Address- and ThreadSanitizer start but their shadow memory does
/// not map under x86Sim's translator yet: refused here
#[cfg(unix)]
fn sanitizer_settings(a: &Args, out: &[String]) -> Result<Vec<String>> {
    let mut on: Vec<&(&str, &str, &str, &str)> = SANITIZERS.iter().filter(|s| a.opt(s.0).is_some_and(|v| v.to_uppercase() == "YES")).collect();
    for s in &SANITIZERS {
        if out.iter().any(|x| *x == format!("{}=YES", s.1)) && !on.contains(&s) {
            on.push(s);
        }
    }
    if on.is_empty() {
        return Ok(vec![]);
    }
    let bad: Vec<&str> = on.iter().filter(|s| s.2 != "ubsan").map(|s| s.3).collect();
    if !bad.is_empty() {
        return die(&format!("{}: its runtime starts but its shadow memory does not map under x86Sim's translator yet (-enableUndefinedBehaviorSanitizer YES works)", bad.join(" and ")), 65);
    }
    let Some((cc, darwin)) = sanitizer_clang()? else {
        return die("UndefinedBehaviorSanitizer needs the Darwin SDK's clang runtimes (lib/darwin in its toolchain): x86sim dev setup sdk --xip Xcode.xip", 65);
    };
    let rt = match a.sdk() {
        "appletvsimulator" => "tvossim",
        "watchsimulator" => "watchossim",
        "xrsimulator" => "xrossim",
        _ => "iossim",
    };
    Ok(vec![
        "ENABLE_UNDEFINED_BEHAVIOR_SANITIZER=YES".into(),
        format!("CC={}", cc.display()),
        format!("OTHER_LDFLAGS=$(inherited) -Wl,{}", darwin.join(format!("libclang_rt.ubsan_{rt}_dynamic.dylib")).display()),
    ])
}

/// The build settings and options the command line gives Swift Build
#[cfg(unix)]
pub fn passthrough(x: &Ctx) -> Result<Vec<String>> {
    let a = &x.a;
    let mut out = a.settings.clone();
    let key = |s: &str| s.split('=').next().unwrap_or("").split('[').next().unwrap_or("").to_string();
    // code coverage, as Xcode builds for it: instrumented Swift / C code
    if x.coverage_on() && !out.iter().any(|s| s.starts_with("CLANG_COVERAGE_MAPPING=")) {
        out.push("CLANG_COVERAGE_MAPPING=YES".into());
    }
    let san = sanitizer_settings(a, &out)?;
    out.extend(san);
    // x86Sim phones are arm64: a generic simulator build would also make an x86_64 slice nobody runs
    if a.sdk().ends_with("simulator") && !out.iter().any(|s| s.starts_with("ARCHS=") || s.starts_with("ARCHS[")) {
        out.push("ARCHS=arm64".into());
    }
    // Pass our actool@lines wrapper explicitly so Swift Build invokes the patched actool over SweetPad's cache (#55).
    if !out.iter().any(|s| key(s) == "ACTOOL") {
        if let Some(w) = helpers::actool_wrapper_path() {
            out.push(format!("ACTOOL={}", w.display()));
        }
    }
    // SwiftUI, AppIntents (#58), TipKit (#62), and SwiftData (#46) macros from the SDK bundle's OpenAppleMacrosServer,
    // ahead of sweetpad's: the first plugin named wins
    let oam = sdk_bundle()?.join("OpenAppleMacrosServer");
    if crate::dev::xcrun::command_v(&oam.to_string_lossy()).is_some() && !out.iter().any(|s| s.starts_with("OTHER_SWIFT_FLAGS=")) {
        out.push(format!(
            "OTHER_SWIFT_FLAGS=-load-plugin-executable {}#SwiftUIMacros,AppIntentsMacros,TipKitMacros,SwiftDataMacros $(inherited)",
            oam.display()
        ));
    }
    // Xcode's previews engine (XOJIT): a Debug app's code in <Name>.debug.dylib loaded by a stub executable, as Xcode
    // 27 builds it (sweetpad asks for the older dynamic-replacement previews); off for optimized builds and archives.
    // ld64.lld cannot yet link .debug.dylib alias symbols (kind 3) in app extensions, so disable debug dylibs when the
    // project contains an app-extension target unless the caller explicitly asked for previews/debug dylibs.
    if !out.iter().any(|s| matches!(key(s).as_str(), "ENABLE_PREVIEWS" | "ENABLE_XOJIT_PREVIEWS" | "ENABLE_DEBUG_DYLIB")) {
        let has_appex = a.project_files().iter().any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains("com.apple.product-type.app-extension")));
        if has_appex {
            out.extend(["ENABLE_DEBUG_DYLIB=NO".into(), "ENABLE_XOJIT_PREVIEWS=NO".into(), "ENABLE_PREVIEWS=NO".into()]);
        } else {
            out.extend(["ENABLE_XOJIT_PREVIEWS=YES".into(), "ENABLE_PREVIEWS=NO".into()]);
        }
    }
    match (a.opt("-xcconfig"), std::env::var("XCODE_XCCONFIG_FILE").ok().filter(|v| !v.is_empty())) {
        (Some(c), _) => out.extend(["-xcconfig".into(), c.into()]),
        // (as xcodebuild reads it: Carthage users set it)
        (None, Some(c)) => out.extend(["-xcconfig".into(), c]),
        _ => {}
    }
    if let Some(d) = a.opt("-derivedDataPath") {
        out.extend(["-derivedDataPath".into(), d.into()]);
    }
    if let (Some(p), true) = (a.opt("-testPlan"), a.has_action(&["test", "build-for-testing"])) {
        // Swift Build writes that plan's .xctestrun (not the scheme's default plan's)
        out.extend(["-testPlan".into(), p.into()]);
    }
    Ok(out)
}

/// One sweetpad build's results
#[derive(Default)]
pub struct Run {
    pub ok: bool,
    pub data: J,
    pub diags: String,
}

/// `sweetpad -o ndjson CMD`: Swift Build's lines shown as they come (or held for the log), diagnostics kept
#[cfg(unix)]
pub fn run(x: &mut Ctx, cmd: &[&str], extra: &[String], stream: bool) -> Result<Run> {
    let a = x.a.clone();
    let mut full: Vec<String> = vec!["-o".into(), "ndjson".into()];
    full.extend(cmd.iter().map(|c| c.to_string()));
    if let Some((k, p)) = a.container()? {
        full.extend([k.opt().into(), p]);
    }
    for (o, f) in [("-scheme", "--scheme"), ("-configuration", "--configuration")] {
        if let Some(v) = a.opt(o) {
            full.extend([f.into(), v.into()]);
        }
    }
    if cmd[0] != "settings" || !a.destinations.is_empty() || a.opt("-sdk").is_some() {
        full.extend(["--destination".into(), a.destination().into()]);
    }
    full.extend(["--non-interactive".into(), "--".into()]);
    full.extend(passthrough(x)?);
    full.extend(extra.iter().cloned());
    let sp = sweetpad()?;
    if a.flag("-verbose") {
        say(&format!("run: {} {}", sp.display(), full.iter().map(|f| super::args::invocation_arg(f)).collect::<Vec<_>>().join(" ")));
    }
    let mut env = build_env()?;
    // Swift Build's build events (x86sim tool swbuild-events between sweetpad and swbuild): Xcode's build log and
    // console (XCODEBUILD_SWBUILD_EVENTS: kept there, for a look)
    let keep = std::env::var("XCODEBUILD_SWBUILD_EVENTS").ok().filter(|v| !v.is_empty());
    let events = keep.clone().map(PathBuf::from).unwrap_or_else(|| tmpdir(&env).join(format!("xcodebuild-{}-swbuild-events.jsonl", std::process::id())));
    let _ = std::fs::remove_file(&events);
    let wrapper = helpers::swbuild_events()?;
    if let Some(real) = std::env::var("SWEETPAD_SWBUILD").ok().filter(|v| !v.is_empty() && Path::new(v) != wrapper) {
        env.push(("X86SIM_SWBUILD_REAL".into(), real));
    }
    env.push(("SWEETPAD_SWBUILD".into(), wrapper.display().to_string()));
    env.push(("X86SIM_SWBUILD_EVENTS".into(), events.display().to_string()));
    // Xcode 27.2 builds with continueBuildingAfterErrors off, as sweetpad does: the first failed task cancels what has
    // not started yet. Xcode's "Continue building after errors" (-IDEBuildingContinueBuildingAfterErrors=YES) turns it on
    if a.continue_after_errors() {
        env.push(("X86SIM_SWBUILD_CONTINUE_AFTER_ERRORS".into(), "1".into()));
    }
    if keep.is_none() {
        x.temp_events.push(events.clone());
    }
    let watch_sdk_missing = (a.sdk() == "iphonesimulator" || a.sdk() == "iphoneos")
        && sdk_bundle().ok().is_some_and(|b| {
            !b.join("Developer/Platforms/WatchOS.platform/Developer/SDKs").is_dir()
                && !b.join("Developer/Platforms/WatchSimulator.platform/Developer/SDKs").is_dir()
        });
    let _pbx_guard = stage_missing_package_product_dependencies(&a.project_files(), watch_sdk_missing);
    let (r, w) = std::io::pipe()?;
    let mut child = Command::new(&sp).args(&full).envs(env).stdout(w.try_clone()?).stderr(w).spawn().with_context(|| sp.display().to_string())?;
    x.last = super::LastBuild { started: Some(super::now()), events: Some(events), ..Default::default() };
    let (mut result, mut diags): (Option<J>, Vec<String>) = (None, vec![]);
    let mut glue = false;
    // Xcode's layout of the build description step: a blank line after "CreateBuildDescription", and the first task
    // straight after "Build description path:"
    let mut show = |x: &mut Ctx, line: &str| {
        if glue && line.is_empty() {
            glue = false;
            return;
        }
        glue = line.starts_with("Build description path: ");
        let lines: &[&str] = if line == "CreateBuildDescription" { &[line, ""] } else { &[line] };
        for l in lines {
            match &mut x.held {
                Some(h) => h.push(l.to_string()),
                None => super::out(l),
            }
        }
    };
    let quiet = a.quiet();
    for line in BufReader::new(r).split(b'\n') {
        let line = String::from_utf8_lossy(&line?).into_owned();
        let Ok(ev) = serde_json::from_str::<J>(&line).map_err(|_| ()).and_then(|v| if v.is_object() { Ok(v) } else { Err(()) }) else {
            if stream {
                show(x, &line);
            }
            continue;
        };
        match ev["event"].as_str().unwrap_or("") {
            "output" if stream && !quiet => {
                let t = ["line", "text", "data"].iter().find_map(|k| ev[*k].as_str().filter(|s| !s.is_empty())).unwrap_or("");
                show(x, t);
            }
            "scheme_action_output" if stream => show(x, &format!("{}: {}", ev["title"].as_str().unwrap_or("scheme action"), ev["message"].as_str().unwrap_or(""))),
            "task" if stream && !quiet => show(x, format!("{} {}", ev["kind"].as_str().unwrap_or("task"), ev["name"].as_str().unwrap_or("")).trim_end()),
            "diagnostic" => {
                let mut msg = format!("{}: {}", ev["severity"].as_str().unwrap_or("note"), ev["message"].as_str().unwrap_or(""));
                match &ev["location"] {
                    J::Object(l) if l.get("path").and_then(J::as_str).is_some_and(|p| !p.is_empty()) => {
                        let n = |k: &str| l.get(k).map(|v| if v.is_null() { "None".to_string() } else { v.to_string() }).unwrap_or("0".into());
                        msg = format!("{}:{}:{}: {msg}", l["path"].as_str().unwrap(), n("line"), n("column"));
                    }
                    J::String(l) if !l.is_empty() => msg = format!("{l}: {msg}"), // (sweetpad: "path:line:column")
                    _ => {}
                }
                let mut d = ev;
                d["time"] = json!(super::now()); // (when: the issue's Timestamp)
                x.last.diagnostics.push(d);
                if stream {
                    show(x, &msg);
                }
                diags.push(msg);
            }
            "result" => result = Some(ev),
            _ => {}
        }
    }
    let status = child.wait()?;
    x.last.ended = Some(super::now());
    let res = result.unwrap_or(J::Null);
    let ok = res["ok"].as_bool().unwrap_or(false) && status.success();
    if !res.is_null() && !ok {
        let err = &res["error"];
        for d in err["diagnostics"].as_array().into_iter().flatten() {
            let m = format!("{}: {}", d["severity"].as_str().unwrap_or("error"), d["message"].as_str().unwrap_or(""));
            if !diags.contains(&m) {
                diags.push(m);
            }
        }
        if let Some(m) = err["message"].as_str().filter(|m| !m.is_empty()) {
            diags.push(format!("error: {m}"));
        }
    }
    let data = res.get("data").filter(|d| d.is_object()).cloned().unwrap_or(json!({}));
    Ok(Run { ok, data, diags: diags.join("\n") })
}

/// KEY=MIN for a deployment-target error, when no target of the project sets KEY above MIN
#[cfg(unix)]
fn deployment_retry(x: &Ctx, diags: &str) -> Option<Vec<String>> {
    static ERR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"deployment target '([A-Z_]+)' is set to ([\d.]+), but the range of supported deployment target versions is ([\d.]+) to").unwrap());
    let fixes: std::collections::BTreeMap<String, String> = ERR.captures_iter(diags).map(|m| (m[1].to_string(), m[3].to_string())).collect();
    if fixes.is_empty() {
        return None;
    }
    let ver = |s: &str| s.split('.').filter(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit())).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let res: Vec<(&String, &String, Regex)> = fixes.iter().map(|(k, mn)| (k, mn, Regex::new(&format!(r#"{}\s*=\s*"?([\d.]+)"#, regex_lite::escape(k))).unwrap())).collect();
    for f in x.a.project_files() {
        let Ok(b) = std::fs::read(&f) else { continue };
        let text = String::from_utf8_lossy(&b);
        for (k, mn, re) in &res {
            for v in re.captures_iter(&text) {
                if ver(&v[1]) > ver(mn) {
                    say(&format!("a target sets {k} = {}, others are below the SDK's {mn}: raise those in the project", &v[1]));
                    return None;
                }
            }
        }
    }
    Some(fixes.iter().map(|(k, v)| format!("{k}={v}")).collect())
}

/// A build with the stand-in's retries: deployment targets the SDK no longer supports (not for test actions, as
/// Xcode; XCODEBUILD_STRICT), App Intents metadata the Linux processor refuses, package Clang modules' module maps
/// for transitive importers. (ok, sweetpad's result data)
#[cfg(unix)]
pub fn build_with_retries(x: &mut Ctx, cmd: &[&str], before: Option<&dyn Fn()>) -> Result<(bool, J)> {
    let mut extra: Vec<String> = vec![];
    for _ in 0..3 {
        if let Some(b) = before {
            b();
        }
        let r = run(x, cmd, &extra, true)?;
        x.last_diags = r.diags.clone();
        if r.ok {
            return Ok((true, r.data));
        }
        let mut more = vec![];
        // (a test action is Apple's: tests are a project's check, and Xcode fails the build there)
        let tests = x.a.has_action(&["test", "build-for-testing", "test-without-building"]);
        let strict = std::env::var("XCODEBUILD_STRICT").unwrap_or_else(|_| if tests { "1" } else { "0" }.into());
        let dt = if strict != "1" { deployment_retry(x, &r.diags) } else { None };
        if let Some(dt) = dt.filter(|d| !d.iter().all(|s| extra.contains(s))) {
            say(&format!("raising deployment targets the SDK no longer supports (Xcode stops here; XCODEBUILD_STRICT=1 does too): {}", dt.join(" ")));
            more.extend(dt);
        }
        if (r.diags.contains("appintentsmetadataprocessor")
            || r.diags.contains("appintentsnltrainingprocessor")
            || r.diags.contains("appintents-phrases.json"))
            && !extra.iter().any(|e| e == "LM_SKIP_METADATA_EXTRACTION=YES")
        {
            say("the Linux App Intents processor refused this project's App Intents (above); building without their metadata (LM_SKIP_METADATA_EXTRACTION=YES): the app runs, its App Shortcuts are not registered");
            more.push("LM_SKIP_METADATA_EXTRACTION=YES".into());
        }
        if r.diags.contains("support aliasing to symbols of kind 3") && !extra.iter().any(|e| e.starts_with("ENABLE_DEBUG_DYLIB=")) {
            say("ld64.lld hit unsupported kind-3 alias symbols in a .debug.dylib target; retrying with ENABLE_DEBUG_DYLIB=NO");
            more.extend(["ENABLE_DEBUG_DYLIB=NO".into(), "ENABLE_XOJIT_PREVIEWS=NO".into(), "ENABLE_PREVIEWS=NO".into()]);
        }
        // a Clang module a Swift package builds, needed by importers of the package's Swift modules further down the
        // graph: Xcode finds its generated module map there, Swift Build only for direct dependents
        static MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"missing required module '([A-Za-z0-9_]+)'").unwrap());
        let mods: std::collections::BTreeSet<String> = MISSING.captures_iter(&r.diags).map(|m| m[1].to_string()).collect();
        let have = extra.iter().find(|e| e.starts_with("OTHER_SWIFT_FLAGS=")).cloned().unwrap_or_default();
        let maps: Vec<String> = mods.iter().map(|m| format!("-Xcc -fmodule-map-file=$(OBJROOT)/GeneratedModuleMaps-$(PLATFORM_NAME)/{m}.modulemap")).filter(|m| !have.contains(m.as_str())).collect();
        if !maps.is_empty() {
            say(&format!("passing the module maps of package Clang modules to their transitive importers: {}", mods.iter().cloned().collect::<Vec<_>>().join(", ")));
            extra.retain(|e| *e != have);
            more.push(format!("{} {}", if have.is_empty() { "OTHER_SWIFT_FLAGS=$(inherited)" } else { &have }, maps.join(" ")));
        }
        // Linux ext4 is case-sensitive whereas macOS APFS resolves `#import <openssl/provider.h>`
        // against `OpenSSL.framework/Headers/provider.h` (#47). Create case-alias symlinks outside
        // BUILT_PRODUCTS_DIR and pass `-F<alias_dir>` on retry.
        if let Some((alias_dir, created)) = case_framework_retry(x, &r.diags) {
            let fflag = format!("-F{}", alias_dir.display());
            let mut added = false;
            for key in ["OTHER_CFLAGS", "OTHER_CPLUSPLUSFLAGS"] {
                let prefix = format!("{key}=");
                let have = extra.iter().chain(more.iter()).find(|e| e.starts_with(&prefix)).cloned().unwrap_or_default();
                if !have.contains(fflag.as_str()) {
                    extra.retain(|e| !e.starts_with(&prefix));
                    more.retain(|e| !e.starts_with(&prefix));
                    let base = if have.is_empty() { format!("{key}=$(inherited)") } else { have };
                    more.push(format!("{base} {fflag}"));
                    added = true;
                }
            }
            let swift_fflag = format!("-Xcc {fflag}");
            let have_swift = extra.iter().chain(more.iter()).find(|e| e.starts_with("OTHER_SWIFT_FLAGS=")).cloned().unwrap_or_default();
            if !have_swift.contains(swift_fflag.as_str()) {
                extra.retain(|e| !e.starts_with("OTHER_SWIFT_FLAGS="));
                more.retain(|e| !e.starts_with("OTHER_SWIFT_FLAGS="));
                let base = if have_swift.is_empty() { "OTHER_SWIFT_FLAGS=$(inherited)".to_string() } else { have_swift };
                more.push(format!("{base} {swift_fflag}"));
                added = true;
            }
            if added {
                say(&format!(
                    "aliasing case-mismatched framework headers on Linux ({}) via -F{}",
                    created.join(", "),
                    alias_dir.display()
                ));
            }
        }
        if more.is_empty() {
            return Ok((false, r.data));
        }
        extra.extend(more);
    }
    Ok((false, json!({})))
}

#[cfg(unix)]
fn extract_missing_framework_headers(diags: &str) -> Vec<(String, String)> {
    static MISSING_HDR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"error: '([A-Za-z0-9_.-]+)/([^']+)' file not found").unwrap());
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for cap in MISSING_HDR.captures_iter(diags) {
        let pair = (cap[1].to_string(), cap[2].to_string());
        if seen.insert(pair.clone()) {
            out.push(pair);
        }
    }
    out
}

#[cfg(unix)]
fn create_case_framework_aliases(derived_data: &Path, missing: &[(String, String)]) -> Option<(PathBuf, Vec<String>)> {
    if missing.is_empty() {
        return None;
    }
    let products_root = derived_data.join("Build/Products");
    if !products_root.is_dir() {
        return None;
    }
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&products_root).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            let pkg_fw = p.join("PackageFrameworks");
            if pkg_fw.is_dir() {
                search_dirs.push(pkg_fw);
            }
            search_dirs.push(p);
        }
    }
    let alias_dir = derived_data.join("Build/Intermediates.noindex/x86sim-case-frameworks");
    let mut created = Vec::new();
    let mut seen_fw = std::collections::BTreeSet::new();
    for (req_fw, _req_hdr) in missing {
        if !seen_fw.insert(req_fw.clone()) {
            continue;
        }
        let target_name = format!("{req_fw}.framework");
        let mut matched: Option<PathBuf> = None;
        'dirs: for dir in &search_dirs {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let fname = entry.file_name();
                let fname_str = fname.to_string_lossy();
                let Some(actual_fw) = fname_str.strip_suffix(".framework") else { continue };
                if actual_fw.eq_ignore_ascii_case(req_fw) && actual_fw != req_fw {
                    let candidate = entry.path();
                    if candidate.join("Headers").is_dir() {
                        matched = Some(candidate);
                        break 'dirs;
                    }
                }
            }
        }
        if let Some(actual_path) = matched {
            if std::fs::create_dir_all(&alias_dir).is_err() {
                continue;
            }
            let link_path = alias_dir.join(&target_name);
            let _ = std::fs::remove_file(&link_path);
            if std::os::unix::fs::symlink(&actual_path, &link_path).is_ok() {
                let actual_name = actual_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                created.push(format!("{target_name}->{actual_name}"));
            }
        }
    }
    if created.is_empty() {
        None
    } else {
        Some((alias_dir, created))
    }
}

#[cfg(unix)]
fn case_framework_retry(x: &Ctx, diags: &str) -> Option<(PathBuf, Vec<String>)> {
    let missing = extract_missing_framework_headers(diags);
    if missing.is_empty() {
        return None;
    }
    let derived_data = x.a.opt("-derivedDataPath").map(PathBuf::from).or_else(|| {
        settings(x, None).values().find_map(|st| {
            let bd = st.get("BUILD_DIR").and_then(J::as_str)?;
            Path::new(bd).parent()?.parent().map(PathBuf::from)
        })
    })?;
    create_case_framework_aliases(&derived_data, &missing)
}

/// `sweetpad settings show` (JSON): the targets' resolved settings, or sweetpad's output when it gave none
#[cfg(unix)]
fn settings_show(x: &Ctx, target: Option<&str>) -> Result<std::result::Result<Vec<J>, String>> {
    let a = &x.a;
    let mut full: Vec<String> = vec!["-o".into(), "json".into(), "settings".into(), "show".into()];
    if let Some((k, p)) = a.container()? {
        full.extend([k.opt().into(), p]);
    }
    if let Some(t) = target {
        full.extend(["--target".into(), t.into()]);
    }
    for (o, f) in [("-scheme", "--scheme"), ("-configuration", "--configuration")] {
        if let Some(v) = a.opt(o) {
            full.extend([f.into(), v.into()]);
        }
    }
    full.extend(["--destination".into(), a.destination().into(), "--".into()]);
    full.extend(passthrough(x)?);
    let o = Command::new(sweetpad()?).args(&full).envs(build_env()?).stdin(Stdio::null()).output()?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    match serde_json::from_str::<J>(&text).ok().and_then(|j| j["data"]["targets"].as_array().cloned()) {
        Some(t) => Ok(Ok(t)),
        None => Ok(Err(text + &String::from_utf8_lossy(&o.stderr))),
    }
}

#[cfg(unix)]
fn target_name(t: &J) -> String {
    ["target", "name"].iter().find_map(|k| t[*k].as_str().filter(|s| !s.is_empty())).or(t["settings"]["TARGET_NAME"].as_str()).unwrap_or("").to_string()
}

fn read_plist_dict(path: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(path).ok()?.into_dictionary()
}

fn read_json_obj(path: &Path) -> Option<serde_json::Map<String, J>> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<J>(&bytes).ok()?.as_object().cloned()
}

fn plist_str(dict: &Option<plist::Dictionary>, key: &str) -> Option<String> {
    dict.as_ref()?.get(key)?.as_string().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn json_str(obj: &Option<serde_json::Map<String, J>>, key: &str) -> Option<String> {
    obj.as_ref()?.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn parse_sdk_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().split('.').map(|p| p.parse::<u32>().ok());
    let major = parts.next()??;
    let minor = match parts.next() {
        Some(Some(m)) => m,
        Some(None) => return None,
        None => 0,
    };
    let patch = match parts.next() {
        Some(Some(p)) => p,
        Some(None) => return None,
        None => 0,
    };
    Some((major, minor, patch))
}

fn as_legal_c_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if i == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn sdk_base_name(canonical: &str) -> Option<&str> {
    let idx = canonical.find(|c: char| c.is_ascii_digit())?;
    (idx > 0).then(|| &canonical[..idx])
}

fn trailing_version(canonical: &str) -> Option<&str> {
    let idx = canonical.find(|c: char| c.is_ascii_digit())?;
    let tail = &canonical[idx..];
    parse_sdk_version(tail).map(|_| tail)
}

fn resolve_short_sdk_path(name: &str) -> Option<PathBuf> {
    const PLATFORMS: [(&str, &str); 9] = [
        ("iphonesimulator", "iPhoneSimulator"),
        ("iphoneos", "iPhoneOS"),
        ("appletvsimulator", "AppleTVSimulator"),
        ("appletvos", "AppleTVOS"),
        ("watchsimulator", "WatchSimulator"),
        ("watchos", "WatchOS"),
        ("xrsimulator", "XRSimulator"),
        ("xros", "XROS"),
        ("macosx", "MacOSX"),
    ];
    let lower = name.to_ascii_lowercase();
    let (_, plat) = PLATFORMS.iter().find(|(p, _)| lower == *p || lower.starts_with(p))?;
    let sdks_dir = sdk_bundle().ok()?.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs"));
    let alias = sdks_dir.join(format!("{plat}.sdk"));
    if alias.is_dir() {
        return Some(std::fs::canonicalize(&alias).unwrap_or(alias));
    }
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&sdks_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(plat) && n.ends_with(".sdk"))
        })
        .collect();
    candidates.sort();
    candidates.pop()
}

/// Fill SDK identity settings (`SDK_DIR`, `SDK_NAME`, `SDK_NAMES`, `SDK_VERSION*`, `SDK_PRODUCT_BUILD_VERSION`,
/// `SDK_DIR_<ident>`) from `SDKROOT` and its `SDKSettings.plist` / `SDKSettings.json` / `SystemVersion.plist`,
/// matching Swift Build's `Settings.swift` when sweetpad's settings dump omits them.
pub(crate) fn fill_sdk_settings(st: &mut IndexMap<String, J>) {
    let Some(sdkroot) = st.get("SDKROOT").and_then(J::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string) else {
        return;
    };
    let (sdk_dir, sdk_path) = if Path::new(&sdkroot).is_dir() || sdkroot.starts_with('/') {
        (sdkroot.clone(), PathBuf::from(&sdkroot))
    } else if let Some(resolved) = resolve_short_sdk_path(&sdkroot) {
        (resolved.display().to_string(), resolved)
    } else {
        return;
    };

    let sdk_plist = read_plist_dict(&sdk_path.join("SDKSettings.plist"));
    let sdk_json = read_json_obj(&sdk_path.join("SDKSettings.json"));
    let sys_ver = read_plist_dict(&sdk_path.join("System/Library/CoreServices/SystemVersion.plist"));

    let mut version_str = plist_str(&sdk_plist, "Version")
        .or_else(|| json_str(&sdk_json, "Version"))
        .or_else(|| plist_str(&sys_ver, "Version"))
        .or_else(|| plist_str(&sys_ver, "ProductVersion"));

    let canonical_name = plist_str(&sdk_plist, "CanonicalName")
        .or_else(|| json_str(&sdk_json, "CanonicalName"))
        .or_else(|| {
            let resolved = std::fs::canonicalize(&sdk_path).unwrap_or_else(|_| sdk_path.clone());
            let fname = resolved.file_name()?.to_string_lossy();
            let stem = fname.strip_suffix(".sdk").or_else(|| fname.strip_suffix(".SDK"))?;
            let lower = stem.to_ascii_lowercase();
            if lower.is_empty() {
                return None;
            }
            if !lower.chars().any(|c| c.is_ascii_digit()) {
                if let Some(ref v) = version_str {
                    return Some(format!("{lower}{v}"));
                }
            }
            Some(lower)
        });

    if version_str.is_none() {
        version_str = canonical_name.as_deref().and_then(trailing_version).map(str::to_string);
    }

    let product_build_version = plist_str(&sys_ver, "ProductBuildVersion")
        .or_else(|| plist_str(&sdk_plist, "ProductBuildVersion"))
        .or_else(|| json_str(&sdk_json, "ProductBuildVersion"));

    let mut set_default = |k: &str, v: String| {
        if !v.is_empty() && st.get(k).is_none_or(|cur| cur.is_null() || cur.as_str().is_some_and(str::is_empty)) {
            st.insert(k.to_string(), J::String(v));
        }
    };

    set_default("SDK_DIR", sdk_dir.clone());
    if let Some(ref canonical) = canonical_name {
        set_default("SDK_NAME", canonical.clone());
        set_default("SDK_NAMES", canonical.clone());
        set_default(&format!("SDK_DIR_{}", as_legal_c_ident(canonical)), sdk_dir.clone());
        if let Some(base) = sdk_base_name(canonical) {
            set_default(&format!("SDK_DIR_{}", as_legal_c_ident(base)), sdk_dir.clone());
        }
    }
    if let Some(pbv) = product_build_version {
        set_default("SDK_PRODUCT_BUILD_VERSION", pbv);
    }
    if let Some((major, minor, patch)) = version_str.as_deref().and_then(parse_sdk_version) {
        set_default("SDK_VERSION", format!("{major}.{minor}"));
        set_default("SDK_VERSION_ACTUAL", format!("{major}{minor:02}{patch:02}"));
        let is_legacy_macos = canonical_name.as_deref().is_some_and(|c| c.starts_with("macosx")) && major <= 10;
        if is_legacy_macos {
            set_default("SDK_VERSION_MAJOR", format!("{major}{minor:02}00"));
            set_default("SDK_VERSION_MINOR", format!("{minor}{patch:02}"));
        } else {
            set_default("SDK_VERSION_MAJOR", format!("{major}0000"));
            set_default("SDK_VERSION_MINOR", format!("{major}{minor:02}00"));
        }
    }
}

/// Resolved build settings: {target name: settings} for the scheme, or for one target
#[cfg(unix)]
pub fn settings(x: &Ctx, target: Option<&str>) -> IndexMap<String, IndexMap<String, J>> {
    let Ok(Ok(ts)) = settings_show(x, target) else { return IndexMap::new() };
    ts.iter()
        .map(|t| {
            let mut st: IndexMap<String, J> = serde_json::from_value(t["settings"].clone()).unwrap_or_default();
            fill_sdk_settings(&mut st);
            (target_name(t), st)
        })
        .collect()
}

/// -showBuildSettings [-json]
#[cfg(unix)]
pub fn show_build_settings(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let targets = match settings_show(x, a.opt("-target"))? {
        Ok(t) => t,
        Err(text) => {
            if text.contains("no target matched scheme") && a.flag("-skipUnavailableActions") {
                return Ok(0); // a scheme that builds nothing (test-only): xcodebuild prints no settings for it
            }
            eprint!("{text}");
            return Ok(65);
        }
    };
    let action = a.actions.first().map(String::as_str).unwrap_or("build");
    let mut out = vec![];
    for t in &targets {
        let mut st: IndexMap<String, J> = serde_json::from_value(t["settings"].clone()).unwrap_or_default();
        // a generic build has no run destination: report the arm64 slice the build makes
        if matches!(st.get("ARCHS").and_then(J::as_str), Some("x86_64" | "")) {
            for k in ["ARCHS", "CURRENT_ARCH", "NATIVE_ARCH"] {
                st.insert(k.into(), "arm64".into());
            }
        }
        st.insert("ACTION".into(), action.into());
        // the SDK's default (SDKSettings DefaultProperties): sweetpad's settings dump leaves it empty
        if st.get("PLATFORM_NAME").and_then(J::as_str).is_some_and(|p| p.ends_with("simulator"))
            && st.get("LLVM_TARGET_TRIPLE_SUFFIX").is_none_or(|v| v.as_str().is_some_and(str::is_empty) || v.is_null())
        {
            st.insert("LLVM_TARGET_TRIPLE_SUFFIX".into(), "-simulator".into());
        }
        fill_sdk_settings(&mut st);
        out.push((target_name(t), st));
    }
    if a.flag("-json") {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            action: &'a str,
            target: &'a str,
            #[serde(rename = "buildSettings")]
            build_settings: &'a IndexMap<String, J>,
        }
        let rows: Vec<Row> = out.iter().map(|(t, st)| Row { action, target: t, build_settings: st }).collect();
        super::out(&py_json(&rows, 2));
    } else {
        for (t, st) in &out {
            super::out(&format!("Build settings for action {action} and target {t}:"));
            let mut keys: Vec<&String> = st.keys().collect();
            keys.sort();
            for k in keys {
                super::out(&format!("    {k} = {}", super::py_str(&st[k])));
            }
            super::out("");
        }
    }
    Ok(0)
}

#[cfg(not(unix))]
pub fn show_build_settings(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let mut xc_args: Vec<String> = Vec::new();
    for (k, v) in &a.opts {
        if matches!(k.as_str(), "-workspace" | "-project" | "-scheme" | "-target" | "-configuration" | "-sdk" | "-derivedDataPath") {
            xc_args.push(k.clone());
            xc_args.push(v.clone());
        }
    }
    for d in &a.destinations {
        xc_args.push("-destination".into());
        xc_args.push(d.clone());
    }
    xc_args.extend(a.settings.iter().cloned());
    xc_args.push("-showBuildSettings".into());
    // Resolve via our native xcbuild engine and enrich with fill_sdk_settings.
    let out_cmd = std::process::Command::new(crate::dev::current_bin())
        .args(["tool", "xcbuild"])
        .args(&xc_args)
        .output()?;
    if !out_cmd.status.success() {
        eprint!("{}", String::from_utf8_lossy(&out_cmd.stderr));
        return Ok(65);
    }
    let mut st: IndexMap<String, J> = IndexMap::new();
    for line in String::from_utf8_lossy(&out_cmd.stdout).lines() {
        if let Some((k, v)) = line.trim().split_once(" = ") {
            st.insert(k.trim().to_string(), J::String(v.trim().to_string()));
        }
    }
    let action = a.actions.first().map(String::as_str).unwrap_or("build");
    st.insert("ACTION".into(), action.into());
    fill_sdk_settings(&mut st);
    let target = st
        .get("TARGET_NAME")
        .and_then(J::as_str)
        .map(String::from)
        .or_else(|| a.opt("-target").or_else(|| a.scheme()).map(String::from))
        .unwrap_or_else(|| "Target".into());
    if a.flag("-json") {
        #[derive(serde::Serialize)]
        struct Row<'a> {
            action: &'a str,
            target: &'a str,
            #[serde(rename = "buildSettings")]
            build_settings: &'a IndexMap<String, J>,
        }
        let rows = vec![Row { action, target: &target, build_settings: &st }];
        super::out(&py_json(&rows, 2));
    } else {
        super::out(&format!("Build settings for action {action} and target {target}:"));
        let mut keys: Vec<&String> = st.keys().collect();
        keys.sort();
        for k in keys {
            super::out(&format!("    {k} = {}", super::py_str(&st[k])));
        }
        super::out("");
    }
    Ok(0)
}

/// -list [-json]: the schemes (sweetpad scheme list), and a project's targets and configurations (its pbxproj)
pub fn list_project(x: &Ctx) -> Result<i32> {
    let a = &x.a;
    let Some((kind, path)) = a.container()? else { return die("the directory does not contain an Xcode project or workspace", 66) };
    #[cfg(unix)]
    let schemes: Vec<String> = {
        let o = Command::new(sweetpad()?).args(["-o", "json", "scheme", "list", kind.opt(), &path]).envs(build_env()?).stdin(Stdio::null()).output()?;
        let text = String::from_utf8_lossy(&o.stdout);
        match serde_json::from_str::<J>(&text) {
            Ok(j) => j["data"]["schemes"].as_array().into_iter().flatten().map(|s| s.get("name").and_then(J::as_str).map(String::from).unwrap_or_else(|| super::py_str(s))).collect(),
            Err(_) => text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect(),
        }
    };
    #[cfg(not(unix))]
    let schemes: Vec<String> = {
        let mut found: Vec<String> = super::args::glob(Path::new(&path).join("xcshareddata/xcschemes/*.xcscheme"))
            .into_iter()
            .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .collect();
        found.sort();
        found.dedup();
        found
    };
    let name = super::args::stem(&path);
    let (mut targets, mut configs) = (vec![], vec![]);
    if kind == super::args::Kind::Project {
        let p = crate::dev::pbxproj::read(&Path::new(&path).join("project.pbxproj"))?;
        let root = p.root().ok_or_else(|| anyhow::anyhow!("{path}: no rootObject"))?;
        let ids: Vec<&str> = root.get("targets").and_then(plist::Value::as_array).into_iter().flatten().filter_map(plist::Value::as_string).collect();
        targets = ids.iter().map(|id| p.object(id).and_then(|t| crate::dev::pbxproj::str(t, "name")).unwrap_or(id).to_string()).collect();
        configs = p
            .get(root, "buildConfigurationList")
            .map(|l| p.refs(l, "buildConfigurations").iter().map(|(_, c)| crate::dev::pbxproj::str(c, "name").unwrap_or("").to_string()).collect())
            .unwrap_or_default();
    }
    if a.flag("-json") {
        // (keys in xcodebuild's order: name, schemes, targets, configurations)
        let mut body: IndexMap<&str, J> = IndexMap::from([("name", J::from(name)), ("schemes", json!(schemes))]);
        if kind == super::args::Kind::Project {
            body.extend([("targets", json!(targets)), ("configurations", json!(configs))]);
        }
        let top: IndexMap<&str, IndexMap<&str, J>> = IndexMap::from([(kind.word(), body)]);
        super::out(&py_json(&top, 2));
        return Ok(0);
    }
    if kind == super::args::Kind::Project {
        super::out(&format!("Information about project \"{name}\":\n    Targets:"));
        targets.iter().for_each(|t| super::out(&format!("        {t}")));
        super::out("\n    Build Configurations:");
        configs.iter().for_each(|c| super::out(&format!("        {c}")));
        super::out(&format!("\n    If no build configuration is specified and -scheme is not passed then \"{}\" is used.\n", configs.last().map_or("Release", String::as_str)));
        super::out("    Schemes:");
    } else {
        super::out(&format!("Information about workspace \"{name}\":\n    Schemes:"));
    }
    schemes.iter().for_each(|s| super::out(&format!("        {s}")));
    Ok(0)
}

/// RAII guard that temporarily augments `project.pbxproj` files whose `PBXNativeTarget`s link SwiftPM products
/// via `PBXFrameworksBuildPhase` `PBXBuildFile.productRef` without listing them in `packageProductDependencies`
/// (which Apple Xcode supports, e.g. VLC for iOS, but Swift Build / sweetpad PIF generation omits). Restores the
/// exact original bytes on drop so the source checkout is never left dirty.
struct PbxprojPkgDepGuard(Vec<(PathBuf, Vec<u8>)>);

impl Drop for PbxprojPkgDepGuard {
    fn drop(&mut self) {
        for (path, orig) in self.0.drain(..) {
            let _ = std::fs::write(&path, orig);
        }
    }
}

fn find_pbx_object_span(text: &str, id: &str) -> Option<(usize, usize)> {
    let re = Regex::new(&format!(r"(?m)^\s*{}(?:\s*/\*[^*]*\*/)?\s*=\s*\{{", regex_lite::escape(id))).ok()?;
    let m = re.find(text)?;
    let open = m.end() - 1;
    let bytes = text.as_bytes();
    let mut i = open;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((open, i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn synthesize_missing_package_product_dependencies(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut patches: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for (tid, target) in pbx.of_isa("PBXNativeTarget") {
        let mut existing: std::collections::BTreeSet<String> = target
            .get("packageProductDependencies")
            .and_then(plist::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(plist::Value::as_string)
            .map(String::from)
            .collect();
        let mut missing: Vec<(String, String)> = Vec::new();
        for (_, phase) in pbx.refs(target, "buildPhases") {
            if crate::dev::pbxproj::str(phase, "isa") != Some("PBXFrameworksBuildPhase") {
                continue;
            }
            for (_, bf) in pbx.refs(phase, "files") {
                let Some(pref) = crate::dev::pbxproj::str(bf, "productRef").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(dep) = pbx.object(pref) else { continue };
                if crate::dev::pbxproj::str(dep, "isa") != Some("XCSwiftPackageProductDependency") {
                    continue;
                }
                if existing.insert(pref.to_string()) {
                    let name = crate::dev::pbxproj::str(dep, "productName").unwrap_or("").to_string();
                    missing.push((pref.to_string(), name));
                }
            }
        }
        if !missing.is_empty() {
            patches.push((tid.to_string(), missing));
        }
    }
    if patches.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    let mut applied = false;
    for (tid, missing) in patches {
        let Some((start, end)) = find_pbx_object_span(&out, &tid) else {
            continue;
        };
        let block = &out[start..end];
        let entries: String = missing
            .iter()
            .map(|(id, name)| {
                if name.is_empty() {
                    format!("\t\t\t\t{id},\n")
                } else {
                    format!("\t\t\t\t{id} /* {name} */,\n")
                }
            })
            .collect();
        if let Some(re) = Regex::new(r"packageProductDependencies\s*=\s*\(").ok() {
            if let Some(m) = re.find(block) {
                if let Some(close_rel) = block[m.end()..].find(");") {
                    let ins = start + m.end() + close_rel;
                    let prefix = if ins > 0 && !out.as_bytes()[ins - 1].is_ascii_whitespace() { "\n" } else { "" };
                    out.insert_str(ins, &format!("{prefix}{entries}"));
                    applied = true;
                    continue;
                }
            }
        }
        if let Some(isa_pos) = block.find("isa = PBXNativeTarget;") {
            let line_end = block[isa_pos..].find('\n').map(|o| isa_pos + o + 1).unwrap_or(isa_pos + "isa = PBXNativeTarget;".len());
            let ins = start + line_end;
            out.insert_str(ins, &format!("\t\t\tpackageProductDependencies = (\n{entries}\t\t\t);\n"));
            applied = true;
        }
    }
    applied.then_some(out)
}

/// Neutralizes macOS-only Firebase Crashlytics dSYM upload script phases (`Crashlytics/run` or
/// `Crashlytics/upload-symbols`, which invoke a Darwin Mach-O binary on Linux) with a warning-only
/// script during the build; `PbxprojPkgDepGuard` restores the exact original bytes on drop.
pub(crate) fn skip_macos_crashlytics_script_phases(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut phase_ids: Vec<String> = Vec::new();
    for (pid, phase) in pbx.of_isa("PBXShellScriptBuildPhase") {
        let Some(script) = crate::dev::pbxproj::str(phase, "shellScript") else {
            continue;
        };
        if script.contains("Crashlytics/run") || script.contains("Crashlytics/upload-symbols") {
            phase_ids.push(pid.to_string());
        }
    }
    if phase_ids.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    let mut applied = false;
    let field_re = Regex::new(r"shellScript\s*=\s*").ok()?;
    for pid in phase_ids {
        let Some((start, end)) = find_pbx_object_span(&out, &pid) else {
            continue;
        };
        let block = &out[start..end];
        let Some(m) = field_re.find(block) else {
            continue;
        };
        let val_start = start + m.end();
        let bytes = out.as_bytes();
        let mut i = val_start;
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
        }
        let replacement = "\"echo \\\"warning: x86sim xcodebuild: skipping macOS-only Crashlytics dSYM upload script phase on Linux\\\"\\n\"";
        out.replace_range(val_start..i, replacement);
        applied = true;
    }
    applied.then_some(out)
}

/// Removes references to watchOS companion targets (`watchapp` / `watchapp2` / `watchkit2-extension` or
/// `SDKROOT = watchos`) and `Embed Watch Content` copy-files phases from host iOS targets when the installed
/// slim Darwin SDK omits `WatchOS.platform` / `WatchSimulator.platform`. `PbxprojPkgDepGuard` restores exact
/// original bytes on drop.
pub(crate) fn skip_missing_watchos_targets(text: &str) -> Option<String> {
    let doc = match crate::dev::pbxproj::parse(text).ok()? {
        plist::Value::Dictionary(d) => d,
        _ => return None,
    };
    let pbx = crate::dev::pbxproj::Pbxproj { doc };
    let mut watch_targets: HashSet<String> = HashSet::new();
    for (tid, target) in pbx.of_isa("PBXNativeTarget") {
        let ptype = crate::dev::pbxproj::str(target, "productType").unwrap_or("");
        let is_watch_type = matches!(
            ptype,
            "com.apple.product-type.application.watchapp"
                | "com.apple.product-type.application.watchapp2"
                | "com.apple.product-type.watchkit-extension"
                | "com.apple.product-type.watchkit2-extension"
        );
        let is_watch_sdk = crate::dev::pbxproj::str(target, "buildConfigurationList")
            .and_then(|id| pbx.object(id))
            .and_then(|cl| cl.get("buildConfigurations"))
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_string())
            .filter_map(|id| pbx.object(id))
            .any(|cfg| {
                cfg.get("buildSettings")
                    .and_then(|v| v.as_dictionary())
                    .and_then(|bs| bs.get("SDKROOT"))
                    .and_then(|v| v.as_string())
                    .is_some_and(|s| s.eq_ignore_ascii_case("watchos"))
            });
        if is_watch_type || is_watch_sdk {
            watch_targets.insert(tid.to_string());
        }
    }
    if watch_targets.is_empty() {
        return None;
    }
    let mut drop_dep_ids: HashSet<String> = HashSet::new();
    for (did, dep) in pbx.of_isa("PBXTargetDependency") {
        if crate::dev::pbxproj::str(dep, "target").is_some_and(|t| watch_targets.contains(t)) {
            drop_dep_ids.insert(did.to_string());
        }
    }
    let mut drop_phase_ids: HashSet<String> = HashSet::new();
    for (pid, phase) in pbx.of_isa("PBXCopyFilesBuildPhase") {
        let name = crate::dev::pbxproj::str(phase, "name").unwrap_or("");
        let dst = crate::dev::pbxproj::str(phase, "dstPath").unwrap_or("");
        if name.contains("Embed Watch Content") || dst.contains("$(CONTENTS_FOLDER_PATH)/Watch") {
            drop_phase_ids.insert(pid.to_string());
        }
    }
    if drop_dep_ids.is_empty() && drop_phase_ids.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut applied = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let tok = trimmed.split(|c: char| c.is_whitespace() || c == ',' || c == ';').next().unwrap_or("");
        if (!drop_dep_ids.is_empty() && drop_dep_ids.contains(tok) && trimmed.contains(','))
            || (!drop_phase_ids.is_empty() && drop_phase_ids.contains(tok) && trimmed.contains(','))
        {
            applied = true;
            continue;
        }
        out.push_str(line);
    }
    applied.then_some(out)
}

fn stage_missing_package_product_dependencies(project_files: &[PathBuf], watch_sdk_missing: bool) -> PbxprojPkgDepGuard {
    let mut saved = Vec::new();
    for path in project_files {
        let Ok(orig) = std::fs::read(path) else { continue };
        let Ok(text) = std::str::from_utf8(&orig) else { continue };
        let mut current = text.to_string();
        let mut changed = false;
        if let Some(patched) = synthesize_missing_package_product_dependencies(&current) {
            say(&format!(
                "synthesizing missing packageProductDependencies from Frameworks productRef entries in {} (restored after build)",
                path.display()
            ));
            current = patched;
            changed = true;
        }
        if let Some(patched) = skip_macos_crashlytics_script_phases(&current) {
            say(&format!(
                "skipping macOS-only Crashlytics dSYM upload script phase(s) in {} (restored after build)",
                path.display()
            ));
            current = patched;
            changed = true;
        }
        if watch_sdk_missing {
            if let Some(patched) = skip_missing_watchos_targets(&current) {
                say(&format!(
                    "pruning watchOS companion target dependencies in {} because WatchOS SDK is not installed (restored after build)",
                    path.display()
                ));
                current = patched;
                changed = true;
            }
        }
        if changed && std::fs::write(path, current.as_bytes()).is_ok() {
            saved.push((path.clone(), orig));
        }
    }
    PbxprojPkgDepGuard(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn case_framework_aliases_symlinks_mismatched_case_outside_products() {
        let diag = "NCEndToEndEncryption.m:12:9: error: 'openssl/provider.h' file not found";
        let missing = extract_missing_framework_headers(diag);
        assert_eq!(missing, vec![("openssl".to_string(), "provider.h".to_string())]);

        let tmp = std::env::temp_dir().join(format!("x86sim-case-fw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let fw_headers = tmp.join("Build/Products/Debug-iphonesimulator/OpenSSL.framework/Headers");
        std::fs::create_dir_all(&fw_headers).unwrap();
        std::fs::write(fw_headers.join("provider.h"), "// test").unwrap();

        let (alias_dir, created) = create_case_framework_aliases(&tmp, &missing).expect("alias created");
        assert!(alias_dir.ends_with("Build/Intermediates.noindex/x86sim-case-frameworks"));
        assert_eq!(created, vec!["openssl.framework->OpenSSL.framework".to_string()]);
        assert!(alias_dir.join("openssl.framework/Headers/provider.h").is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn synthesizes_missing_package_product_dependencies_from_product_ref() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		BF0001 /* PCloudSDKSwift in Frameworks */ = {isa = PBXBuildFile; productRef = PD0001 /* PCloudSDKSwift */; };
		BF0002 /* MarqueeLabel in Frameworks */ = {isa = PBXBuildFile; productRef = PD0002 /* MarqueeLabel */; };
		FW0001 /* Frameworks */ = {
			isa = PBXFrameworksBuildPhase;
			files = (
				BF0001 /* PCloudSDKSwift in Frameworks */,
				BF0002 /* MarqueeLabel in Frameworks */,
			);
		};
		TG0001 /* App */ = {
			isa = PBXNativeTarget;
			buildPhases = (
				FW0001 /* Frameworks */,
			);
			name = App;
		};
		PD0001 /* PCloudSDKSwift */ = {
			isa = XCSwiftPackageProductDependency;
			productName = PCloudSDKSwift;
		};
		PD0002 /* MarqueeLabel */ = {
			isa = XCSwiftPackageProductDependency;
			productName = MarqueeLabel;
		};
	};
}
"#;
        let patched = synthesize_missing_package_product_dependencies(pbx).expect("should synthesize missing deps");
        assert!(patched.contains("packageProductDependencies = ("));
        assert!(patched.contains("PD0001 /* PCloudSDKSwift */,"));
        assert!(patched.contains("PD0002 /* MarqueeLabel */,"));
        // Parsed output must remain valid OpenStep pbxproj with both product deps on TG0001.
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let tg = parsed.object("TG0001").expect("target exists");
        let deps: Vec<&str> = tg
            .get("packageProductDependencies")
            .and_then(plist::Value::as_array)
            .unwrap()
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(deps, vec!["PD0001", "PD0002"]);
        // Idempotent on second pass.
        assert!(synthesize_missing_package_product_dependencies(&patched).is_none());
    }

    #[test]
    fn skips_macos_crashlytics_script_phases_preserving_valid_pbxproj() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		SH0001 /* Crashlytics dSYM Upload */ = {
			isa = PBXShellScriptBuildPhase;
			name = "Crashlytics dSYM Upload";
			shellPath = /bin/sh;
			shellScript = "\"${BUILD_DIR%/Build/*}/SourcePackages/checkouts/firebase-ios-sdk/Crashlytics/run\"\n";
		};
		SH0002 /* Other Script */ = {
			isa = PBXShellScriptBuildPhase;
			name = "Other Script";
			shellPath = /bin/sh;
			shellScript = "echo ok\n";
		};
	};
}
"#;
        let patched = skip_macos_crashlytics_script_phases(pbx).expect("should neutralize Crashlytics phase");
        assert!(!patched.contains("Crashlytics/run"));
        assert!(patched.contains("echo ok"));
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let sh1 = parsed.object("SH0001").expect("SH0001 exists");
        assert!(crate::dev::pbxproj::str(sh1, "shellScript").unwrap().contains("skipping macOS-only Crashlytics"));
        // Idempotent on second pass.
        assert!(skip_macos_crashlytics_script_phases(&patched).is_none());
    }

    #[test]
    fn prunes_missing_watchos_companion_targets_only() {
        let pbx = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	objects = {
		APP001 /* App */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.application";
			buildPhases = (
				PH0001 /* Sources */,
				CP0001 /* Embed Watch Content */,
			);
			dependencies = (
				DEP001 /* WatchApp */,
				DEP002 /* WidgetExt */,
			);
		};
		WCH001 /* WatchApp */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.application.watchapp2";
		};
		WDG001 /* WidgetExt */ = {
			isa = PBXNativeTarget;
			productType = "com.apple.product-type.app-extension";
		};
		DEP001 /* WatchApp */ = {
			isa = PBXTargetDependency;
			target = WCH001;
		};
		DEP002 /* WidgetExt */ = {
			isa = PBXTargetDependency;
			target = WDG001;
		};
		CP0001 /* Embed Watch Content */ = {
			isa = PBXCopyFilesBuildPhase;
			name = "Embed Watch Content";
			dstPath = "$(CONTENTS_FOLDER_PATH)/Watch";
		};
	};
}
"#;
        let patched = skip_missing_watchos_targets(pbx).expect("should prune watchOS dependency and copy phase");
        assert!(!patched.contains("DEP001 /* WatchApp */,"));
        assert!(!patched.contains("CP0001 /* Embed Watch Content */,"));
        assert!(patched.contains("DEP002 /* WidgetExt */,"));
        assert!(patched.contains("PH0001 /* Sources */,"));
        let doc = match crate::dev::pbxproj::parse(&patched).expect("valid pbxproj") {
            plist::Value::Dictionary(d) => d,
            _ => panic!("expected dictionary"),
        };
        let parsed = crate::dev::pbxproj::Pbxproj { doc };
        let app = parsed.object("APP001").expect("APP001 exists");
        assert_eq!(app.get("dependencies").and_then(|v| v.as_array()).map(|a| a.len()), Some(1));
        assert_eq!(app.get("buildPhases").and_then(|v| v.as_array()).map(|a| a.len()), Some(1));
    }

    #[test]
    fn fill_sdk_settings_populates_identity_from_binary_plist_and_system_version() {
        let tmp = std::env::temp_dir().join(format!("x86sim-sdk-settings-plist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let sdk = tmp.join("iPhoneSimulator27.2.sdk");
        std::fs::create_dir_all(sdk.join("System/Library/CoreServices")).unwrap();

        let mut sdk_dict = plist::Dictionary::new();
        sdk_dict.insert("CanonicalName".into(), plist::Value::String("iphonesimulator27.2".into()));
        sdk_dict.insert("Version".into(), plist::Value::String("27.2".into()));
        plist::Value::Dictionary(sdk_dict).to_file_binary(sdk.join("SDKSettings.plist")).unwrap();

        let mut sys_dict = plist::Dictionary::new();
        sys_dict.insert("ProductBuildVersion".into(), plist::Value::String("24B8117".into()));
        sys_dict.insert("ProductVersion".into(), plist::Value::String("27.2".into()));
        plist::Value::Dictionary(sys_dict)
            .to_file_xml(sdk.join("System/Library/CoreServices/SystemVersion.plist"))
            .unwrap();

        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String(sdk.display().to_string()));
        st.insert("PLATFORM_NAME".into(), J::String("iphonesimulator".into()));
        st.insert("SDK_NAME".into(), J::String(String::new())); // empty string must be filled

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_DIR"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_iphonesimulator"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_iphonesimulator27_2"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_NAME"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_NAMES"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_VERSION"), Some("27.2"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("270200"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("270000"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("270200"));
        assert_eq!(get("SDK_PRODUCT_BUILD_VERSION"), Some("24B8117"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fill_sdk_settings_falls_back_to_json_and_preserves_existing_overrides() {
        let tmp = std::env::temp_dir().join(format!("x86sim-sdk-settings-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let sdk = tmp.join("MacOSX10.15.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(sdk.join("SDKSettings.json"), r#"{"CanonicalName":"macosx10.15","Version":"10.15.4"}"#).unwrap();

        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String(sdk.display().to_string()));
        st.insert("SDK_NAME".into(), J::String("custom-override".into()));

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_NAME"), Some("custom-override"));
        assert_eq!(get("SDK_NAMES"), Some("macosx10.15"));
        assert_eq!(get("SDK_DIR"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_macosx"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_DIR_macosx10_15"), Some(sdk.to_str().unwrap()));
        assert_eq!(get("SDK_VERSION"), Some("10.15"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("101504"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("101500"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("1504"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fill_sdk_settings_derives_from_sdk_directory_basename_without_manifest() {
        let mut st: IndexMap<String, J> = IndexMap::new();
        st.insert("SDKROOT".into(), J::String("/opt/sdks/iPhoneSimulator27.2.sdk".into()));

        fill_sdk_settings(&mut st);

        let get = |k: &str| st.get(k).and_then(J::as_str);
        assert_eq!(get("SDK_DIR"), Some("/opt/sdks/iPhoneSimulator27.2.sdk"));
        assert_eq!(get("SDK_NAME"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_NAMES"), Some("iphonesimulator27.2"));
        assert_eq!(get("SDK_VERSION"), Some("27.2"));
        assert_eq!(get("SDK_VERSION_ACTUAL"), Some("270200"));
        assert_eq!(get("SDK_VERSION_MAJOR"), Some("270000"));
        assert_eq!(get("SDK_VERSION_MINOR"), Some("270200"));
    }
}
