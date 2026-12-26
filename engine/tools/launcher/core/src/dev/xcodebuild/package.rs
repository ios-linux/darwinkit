//! xcodebuild test / build-for-testing / test-without-building in a Swift package's directory, as on a Mac. By default
//! the package builds as Xcode builds one (XCODEBUILD_PACKAGE_ENGINE=swiftbuild): SwiftPM's package PIF (`swift package
//! dump-pif`) fed to Swift Build with the build parameters, tools and environment sweetpad gives an Xcode project (sweetpad
//! has no package mode: they come from a recorded "build" of a template project, tools/dev/pkgtemplate), the configured
//! targets in Xcode's scheme order; its build log and console from Swift Build's events; each test target's bundle run
//! on the device. XCODEBUILD_PACKAGE_ENGINE=swiftpm: the test engine's own `--spm` (SwiftPM's build).
use super::{console, destinations, die, invocation, out, say, sweetpad, Ctx};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value as J};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn swiftbuild_engine() -> bool {
    std::env::var("XCODEBUILD_PACKAGE_ENGINE").map_or(true, |e| e == "swiftbuild")
}

pub fn test(x: &mut Ctx, argv: &[String]) -> Result<i32> {
    let quiet = x.a.quiet();
    let cwd = std::env::current_dir()?;
    if !quiet {
        out(&invocation(argv));
    }
    static NAME: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| regex_lite::Regex::new(r#"Package\s*\(\s*name\s*:\s*"([^"]+)""#).unwrap());
    let manifest = std::fs::read_to_string("Package.swift").unwrap_or_default();
    let name = NAME.captures(&manifest).map(|m| m[1].to_string()).unwrap_or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    if !quiet {
        out(&format!("Resolve Package Graph\n\n\nResolved source packages:\n  {name}: {}\n", cwd.display()));
    }
    // (Xcode 27.2 on a package's scheme, stderr: its run destination lookup finds no platforms in the buildables)
    let now = super::now();
    // SAFETY: plain syscall
    let tid = unsafe { libc::syscall(libc::SYS_gettid) };
    eprintln!("{} xcodebuild[{}:{tid}] [MT] IDERunDestination: Supported platforms for the buildables in the current scheme is empty.", crate::xctest::local_ms(now), std::process::id());
    let swb = swiftbuild_engine() && x.a.has_action(&["test", "build-for-testing"]);
    let phones = destinations::phones(x, !swb)?;
    if swb {
        return swiftbuild(x, &name, phones);
    }
    let spm = cwd.display().to_string();
    if x.a.actions == ["build-for-testing"] {
        let mut argv = vec!["--spm".to_string(), spm, "--build-only".into()];
        if x.coverage_on() {
            argv.push("--coverage".into());
        }
        let r = super::xctest_run(phones.first().map(String::as_str), argv, &x.xcb);
        out(&format!("** TEST BUILD {} **", if r == 0 { "SUCCEEDED" } else { "FAILED" }));
        return Ok(if r == 0 { 0 } else { 65 });
    }
    let build = x.a.has_action(&["test"]);
    let rb = result_bundle(x, true)?;
    super::run_tests(x, &phones, vec!["--spm".into(), spm], build, None, rb, None)
}

fn result_bundle(x: &Ctx, say_it: bool) -> Result<Option<String>> {
    let rb = x.a.opt("-resultBundlePath").map(|r| r.trim_end_matches('/').to_string()).filter(|r| !r.is_empty());
    if let Some(r) = &rb {
        if Path::new(r).exists() {
            return die(&format!("{r} already exists (xcodebuild refuses to write over a result bundle too)"), 65);
        }
        if say_it && !x.a.quiet() {
            out(&format!("Writing result bundle at path:\n\t{r}\n"));
        }
    }
    Ok(rb)
}

/// xcodebuild test / build-for-testing of a package as Xcode builds one, then each test target's bundle on the device
fn swiftbuild(x: &mut Ctx, name: &str, phones: Vec<String>) -> Result<i32> {
    x.a.package_name = Some(name.into());
    x.xcb.package = Some(name.into()); // (the result bundle's project)
    if let Some(s) = x.a.scheme() {
        x.xcb.scheme = Some(s.into()); // (the result bundle's scheme, its test targets' XCODE_SCHEME_NAME)
    }
    let quiet = x.a.quiet();
    let config = x.a.opt("-configuration").unwrap_or("Debug").to_string();
    let dd = x.a.opt("-derivedDataPath").map(PathBuf::from).unwrap_or_else(|| crate::dev::home().join(format!("Library/Developer/Xcode/DerivedData/{name}-x86sim")));
    let run = x.a.has_action(&["test"]);
    let rb = result_bundle(x, run)?;
    let env = sweetpad::build_env()?;
    let tmp = sweetpad::tmpdir(&env);
    let events = tmp.join(format!("xcodebuild-{}-swbuild-events.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&events);
    x.temp_events.push(events.clone());
    x.last = super::LastBuild { started: Some(super::now()), events: Some(events.clone()), ..Default::default() };
    let settings = sweetpad::passthrough(x)?;
    let rc = match build(&std::env::current_dir()?, &dd, x.a.destination(), &sweetpad::sweetpad()?, &env, &events, &settings, &config) {
        Ok(rc) => rc,
        Err(e) if sweetpad::signal_interrupt(&e).is_some() || crate::cancel::requested() => return Err(e),
        Err(e) => {
            say(&format!("{e:#}"));
            1
        }
    };
    x.last.ended = Some(super::now());
    let ok = rc == 0;
    let side = PathBuf::from(format!("{}.x86sim", rb.clone().unwrap_or_else(|| tmp.join(format!("xcodebuild-{}", std::process::id())).display().to_string())));
    let build_log = console::write_build_log(x, ok, &side)?;
    if !quiet {
        console::build_console(build_log.as_deref(), &[]);
    }
    if !ok {
        if let (true, Some(r), Some(bl)) = (run, &rb, &build_log) {
            let argv = vec!["--build-log".into(), bl.display().to_string(), "--result-bundle".into(), r.clone(), "--out".into(), format!("{r}.x86sim"), "--quiet".into()];
            super::xctest_run(phones.first().map(String::as_str), argv, &x.xcb);
        }
        if run && !quiet {
            console::failed_test_build(rb.as_deref(), build_log.as_deref());
        } else {
            console::chained_build_failed(x, build_log.as_deref(), "TEST BUILD", "for testing ");
        }
        return Ok(65);
    }
    if !run {
        out(if quiet { "** TEST BUILD SUCCEEDED **" } else { "** TEST BUILD SUCCEEDED **\n" });
        return Ok(0);
    }
    let prod = dd.join("Build/Products").join(format!("{config}-{}", x.a.sdk()));
    // (in the scheme's order as Xcode runs a package's test targets: by name, last first)
    let mut bundles = super::args::glob(prod.join("*.xctest"));
    bundles.reverse();
    if bundles.is_empty() {
        return die(&format!("the package built no test bundle ({})", prod.display()), 65);
    }
    let phones = destinations::phones(x, true)?; // (booted now, as Xcode boots its simulator for the run)
    let src = bundles.iter().flat_map(|b| ["--test-bundle".to_string(), b.display().to_string()]).collect();
    super::run_tests(x, &phones, src, true, build_log.as_deref(), rb, None)
}

/// sweetpad's build of the template into the derived data with a recording swbuild: (its swbuild arguments, its
/// environment)
fn sweetpad_setup(sweetpad: &Path, dd: &Path, destination: &str, env: &[(String, String)]) -> Result<(Vec<String>, HashMap<String, String>)> {
    let sp = dd.join("Build/Intermediates.noindex/SweetPadPackage");
    let tpl = sp.join("template");
    let _ = std::fs::remove_dir_all(&tpl);
    std::fs::create_dir_all(&sp)?;
    let st = Command::new("cp").arg("-a").arg(crate::dev::assets().join("pkgtemplate")).arg(&tpl).status()?;
    anyhow::ensure!(st.success(), "copying {}", crate::dev::assets().join("pkgtemplate").display());
    let out = sp.join("sweetpad-swbuild.json");
    let rec = sp.join("record-swbuild");
    std::fs::write(&rec, format!("#!/bin/sh\nexec \"{}\" tool swbuild-events --record \"{}\" \"$@\"\n", crate::dev::tools::exe().display(), out.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o755))?;
    let _ = std::fs::remove_file(&out);
    let mut cmd = Command::new(sweetpad);
    cmd.args(["-o", "ndjson", "build", "--project", "Template.xcodeproj", "--scheme", "Template", "--destination", destination, "--non-interactive", "--", "-derivedDataPath"])
        .arg(dd)
        .current_dir(&tpl)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("SWEETPAD_SWBUILD", &rec);
    let (_, stdout, stderr) = super::sweetpad::run_captured_output(cmd, super::sweetpad::sweetpad_idle_timeout())?;
    let Ok(text) = std::fs::read(&out) else {
        let so = String::from_utf8_lossy(&stdout);
        let last = so.trim().lines().last().map(String::from).unwrap_or_else(|| String::from_utf8_lossy(&stderr).trim().to_string());
        bail!("sweetpad gave no build setup: {last}");
    };
    #[derive(serde::Deserialize)]
    struct Rec {
        argv: Vec<String>,
        env: HashMap<String, String>,
    }
    let rec: Rec = serde_json::from_slice(&text)?;
    Ok((rec.argv, rec.env))
}

/// `x86sim tool swbuild-events --record OUT ARGS`: the template build's swbuild, recorded (its arguments and
/// environment as JSON), nothing built
pub fn record(args: &[String]) -> Result<i32> {
    let (out, rest) = args.split_first().context("--record OUT")?;
    let env: HashMap<String, String> = std::env::vars().collect();
    std::fs::write(out, serde_json::to_vec(&json!({"argv": rest, "env": env}))?)?;
    Ok(0)
}

/// SwiftPM's package PIF; its dependencies are checked out where Xcode keeps them (<derived data>/SourcePackages)
fn package_pif(pkg: &Path, out: &Path, env: &[(String, String)], dd: &Path) -> Result<J> {
    let mut cmd = Command::new("swift");
    cmd.args(["package", "--package-path"])
        .arg(pkg)
        .arg("--scratch-path")
        .arg(dd.join("SourcePackages"))
        .arg("dump-pif")
        .envs(env.iter().map(|(k, v)| (k, v)));
    let (status, stdout, stderr) = super::sweetpad::run_captured_output(cmd, super::sweetpad::sweetpad_idle_timeout())
        .context("swift package dump-pif")?;
    if !status.success() {
        let e = String::from_utf8_lossy(&stderr).trim().to_string();
        bail!("swift package dump-pif: {}", tail(&e, 400));
    }
    std::fs::write(out, &stdout)?;
    Ok(serde_json::from_slice(&stdout)?)
}

/// the last n characters of a text
fn tail(s: &str, n: usize) -> String {
    let skip = s.chars().count().saturating_sub(n);
    s.chars().skip(skip).collect()
}

/// Xcode's package scheme as its build request lists it: the test products, then the libraries, each in the
/// package's order; only the package's own products (its dependencies' are built only as far as they are needed)
fn scheme_targets(pif: &J, pkg: &Path) -> Vec<String> {
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let me = real(&pkg.to_string_lossy());
    let objs = pif.as_array().map_or(&[][..], Vec::as_slice);
    let mut mine: Option<HashSet<String>> = None;
    let mut order: HashMap<String, (usize, usize)> = HashMap::new();
    for o in objs {
        let c = &o["contents"];
        if o["type"] == "project" && real(c["projectDirectory"].as_str().unwrap_or("")) == me {
            let ts: Vec<String> = c["targets"].as_array().into_iter().flatten().filter_map(J::as_str).map(String::from).collect();
            mine.get_or_insert_with(HashSet::new).extend(ts.iter().cloned());
            for (k, s) in ts.into_iter().enumerate() {
                let n = order.len();
                order.entry(s).or_insert((n, k));
            }
        }
    }
    let (mut libs, mut tests) = (vec![], vec![]);
    for o in objs {
        let c = &o["contents"];
        let name = c["name"].as_str().unwrap_or("");
        if o["type"] != "target" || !name.ends_with("-product") {
            continue;
        }
        let sig = o["signature"].as_str().unwrap_or("");
        if mine.as_ref().is_some_and(|m| !m.contains(sig)) {
            continue;
        }
        let stem = &name[..name.len() - "-product".len()];
        if stem.to_lowercase().contains("dynamic") && name.to_lowercase().ends_with("dynamic-product") || name.ends_with("PackageTests-product") {
            continue; // (the dynamic variant SwiftPM adds next to a library product; SwiftPM's own all-tests product)
        }
        let row = (order.get(sig).copied(), name.to_string(), c["guid"].as_str().unwrap_or("").to_string());
        if c["productTypeIdentifier"] == "com.apple.product-type.bundle.unit-test" {
            tests.push(row);
        } else {
            libs.push(row);
        }
    }
    if mine.is_some() {
        tests.sort_by_key(|r| r.0.unwrap_or((0, 0)));
        libs.sort_by_key(|r| r.0.unwrap_or((0, 0)));
    } else {
        tests.sort_by(|a, b| b.1.cmp(&a.1));
        libs.sort_by(|a, b| b.1.cmp(&a.1));
    }
    tests.into_iter().chain(libs).map(|r| r.2).collect()
}

/// The package built by Swift Build: its exit status
#[allow(clippy::too_many_arguments)]
fn build(pkg: &Path, dd: &Path, destination: &str, sweetpad: &Path, env: &[(String, String)], events: &Path, settings: &[String], config: &str) -> Result<i32> {
    let pkg = std::path::absolute(pkg)?;
    let dd = std::path::absolute(dd)?;
    let (argv, senv) = sweetpad_setup(sweetpad, &dd, destination, env)?;
    let after = |k: &str| argv.iter().position(|a| a == k).and_then(|i| argv.get(i + 1)).cloned().with_context(|| format!("sweetpad's swbuild had no {k}"));
    let (params_file, req_file) = (after("--buildParametersFile")?, after("--buildRequestFile")?);
    let sp = dd.join("Build/Intermediates.noindex/SweetPadPackage");
    let pif_file = sp.join("package.pif.json");
    let pif = package_pif(&pkg, &pif_file, env, &dd)?;
    let mut req: J = serde_json::from_slice(&std::fs::read(&req_file)?)?;
    req["configuredTargets"] = scheme_targets(&pif, &pkg).into_iter().map(|g| json!({"guid": g})).collect();
    req["containerPath"] = pkg.display().to_string().into();
    req["schemeCommand"] = "launch".into();
    // (KEY=VALUE from the command line, as xcodebuild takes them)
    let table: serde_json::Map<String, J> = settings.iter().map(|s| s.split_once('=').map_or((s.clone(), String::new()), |(k, v)| (k.into(), v.into()))).map(|(k, v)| (k, J::String(v))).collect();
    let at = |v: &mut J| -> Option<()> {
        let o = v.as_object_mut()?.entry("overrides").or_insert(json!({})).as_object_mut()?.entry("commandLine").or_insert(json!({})).as_object_mut()?.entry("table").or_insert(json!({}));
        o.as_object_mut()?.extend(table.clone());
        Some(())
    };
    let _ = req.as_object_mut().map(|r| r.entry("parameters").or_insert(json!({}))).map(at);
    let mut params: J = serde_json::from_slice(&std::fs::read(&params_file)?)?;
    let _ = at(&mut params);
    let (p_out, r_out) = (sp.join("build-parameters.json"), sp.join("build-request.json"));
    std::fs::write(&p_out, params.to_string())?;
    std::fs::write(&r_out, req.to_string())?;
    let mut e: HashMap<String, String> = senv;
    // (the recorder ran through a shell, which sets these: this process's, as the stand-in's recorder kept them)
    for k in ["PWD", "OLDPWD", "SHLVL", "_"] {
        match std::env::var(k) {
            Ok(v) => drop(e.insert(k.into(), v)),
            Err(_) => drop(e.remove(k)),
        }
    }
    let get = |k: &str| env.iter().rev().find(|(x, _)| x == k).map(|(_, v)| v.clone()).or_else(|| std::env::var(k).ok()).filter(|v| !v.is_empty());
    let real = get("X86SIM_SWBUILD_REAL").map(PathBuf::from).unwrap_or_else(|| std::fs::canonicalize(sweetpad).unwrap_or(sweetpad.to_path_buf()).with_file_name("libexec/sweetpad/swbuild"));
    e.insert("X86SIM_SWBUILD_REAL".into(), real.display().to_string());
    e.insert("X86SIM_SWBUILD_EVENTS".into(), events.display().to_string());
    for k in ["X86SIM_PROVISIONING_LOG", "XCODEBUILD_SWBUILD_EVENTS"] {
        if let Some(v) = get(k) {
            e.insert(k.into(), v);
        }
    }
    // Stream `swbuild-events` stdout through `run_with_stderr_file` (discarding bytes) so every live
    // Swift Build event resets the idle watchdog while stderr is preserved for non-zero exits.
    let mut cmd = Command::new(super::helpers::swbuild_events()?);
    cmd.args(["build", "--configuration", config, "--buildParametersFile"])
        .arg(&p_out)
        .arg("--buildRequestFile")
        .arg(&r_out)
        .arg(&pif_file)
        .current_dir(&pkg)
        .env_clear()
        .envs(&e);
    let (status, stderr_buf) = super::sweetpad::run_with_stderr_file(cmd, super::sweetpad::sweetpad_idle_timeout(), |_| Ok(()))?;
    let rc = status.code().unwrap_or(1);
    if rc != 0 && !stderr_buf.is_empty() {
        eprint!("{}", tail(&String::from_utf8_lossy(&stderr_buf), 2000));
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_order() {
        let pif = json!([
            {"type": "project", "contents": {"projectDirectory": "/nonexistent/pkg", "targets": ["s-lib", "s-tests", "s-dyn"]}},
            {"type": "target", "signature": "s-tests", "contents": {"name": "PkgTests-product", "guid": "g-tests", "productTypeIdentifier": "com.apple.product-type.bundle.unit-test"}},
            {"type": "target", "signature": "s-lib", "contents": {"name": "Pkg-product", "guid": "g-lib", "productTypeIdentifier": "com.apple.product-type.library"}},
            {"type": "target", "signature": "s-dyn", "contents": {"name": "Pkg-dynamic-product", "guid": "g-dyn"}},
            {"type": "target", "signature": "other", "contents": {"name": "Dep-product", "guid": "g-dep"}}
        ]);
        assert_eq!(scheme_targets(&pif, Path::new("/nonexistent/pkg")), ["g-tests", "g-lib"]);
    }
}
