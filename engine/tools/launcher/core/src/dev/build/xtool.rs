//! xtool apps for a simulator: `xtool dev build`, then the bundle laid out as Xcode lays out an app (what the fork's
//! `ship.sh --simulator` did; ship/ goes on from steps 1-3 for the App Store and device builds):
//!   2. compiled storyboards / nibs, the privacy manifest, an action extension's JavaScript and ROOT_RESOURCES move
//!      from each target's SwiftPM resource bundle (<Package>_<Target>.bundle) to the target's root;
//!   3. the app icon (actool, `compile_icon`);
//!   4. the rest of each resource bundle copied to its target's root (`cp -an`), and the bundle's Info.plist given
//!      the keys of its target's that it lacks (SwiftGen's PlistFiles reads it through Bundle.module);
//!   6. no unresolved `$(...)` build-setting placeholder may survive in any Info.plist.
//! xtool.env (APP_ICON, ALTERNATE_APP_ICONS, INCLUDE_ALL_APP_ICONS, STANDALONE_ICON_BEHAVIOR, EXTENSION_APP_ICONS,
//! ROOT_RESOURCES, TRIPLE, CONFIGURATION) is read as the fork read it: its values win over the environment's.
use super::super::project::{entries, env_file, env_setting};
use super::super::{command, sdk_bundle, which};
use super::{path_first, Say};
use anyhow::{ensure, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Builds the xtool app in D for TRIPLE (a *-simulator one; xtool.env's TRIPLE wins); returns the .app
pub fn build(d: &Path, triple: &str, release: bool, say: Say) -> Result<PathBuf> {
    let env = env_file(d);
    let triple = env_setting(&env, "TRIPLE").unwrap_or(triple.to_string());
    ensure!(triple.ends_with("-simulator"), "a simulator build needs a *-simulator TRIPLE (got {triple})");
    let conf = env_setting(&env, "CONFIGURATION").unwrap_or_else(|| if release { "release" } else { "debug" }.into());
    build_simulator(d, &triple, &conf, say)
}

/// Steps 1-4 and 6 for a simulator
pub fn build_simulator(d: &Path, triple: &str, conf: &str, say: Say) -> Result<PathBuf> {
    let app = build_bundle(d, Some(triple), conf, say)?;
    say("== 4. Root-level resources");
    for t in targets(&app) {
        root_resources(&t)?;
    }
    say("== 6. Placeholder check");
    check_placeholders(&app)?;
    say(&format!("no unresolved $(...) placeholders in {}", app.display()));
    Ok(app)
}

/// Steps 1-3: `xtool dev build` (TRIPLE: xtool's default when None), Interface Builder and extension files placed,
/// the app icon; the .app (ship's App Store and device paths go on from here)
pub fn build_bundle(d: &Path, triple: Option<&str>, conf: &str, say: Say) -> Result<PathBuf> {
    let env = env_file(d);
    say("== 1. xtool build");
    let xtool = which("xtool").context("xtool is not installed: x86sim dev setup toolchain")?;
    let mut c = command(xtool);
    c.args(["dev", "build", "--configuration", conf]).current_dir(d);
    if let Some(t) = triple {
        c.args(["--triple", t]);
    }
    // the real swift's own directory first, as xtool expects of its toolchain
    if let Some(s) = which("swift").and_then(|s| s.canonicalize().ok()) {
        path_first(&mut c, &[s.parent().unwrap().to_path_buf()]);
    }
    super::step(c, "xtool dev build", say)?;
    let app = entries(&d.join("xtool")).into_iter().find(|a| a.extension().is_some_and(|e| e == "app")).context("no .app under xtool/")?;
    say("== 2. Interface Builder and extension file placement");
    let roots = env_setting(&env, "ROOT_RESOURCES").unwrap_or_default();
    for t in targets(&app) {
        place(&t, &roots)?;
    }
    say("== 3. App icon catalog");
    compile_icon(d, &app, &env, say)?;
    Ok(app)
}

/// The app and its extensions
fn targets(app: &Path) -> Vec<PathBuf> {
    let mut v = vec![app.to_path_buf()];
    v.extend(entries(&app.join("PlugIns")).into_iter().filter(|p| p.extension().is_some_and(|e| e == "appex") && p.is_dir()));
    v
}

/// A target's SwiftPM resource bundle (<Package>_<Target>.bundle)
fn resource_bundle(target: &Path) -> Option<PathBuf> {
    let name = target.file_stem()?.to_string_lossy().into_owned();
    entries(target).into_iter().find(|p| p.is_dir() && p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&format!("_{name}.bundle"))))
}

fn dict(p: &Path) -> Result<plist::Dictionary> {
    plist::Value::from_file(p).with_context(|| format!("reading {}", p.display()))?.into_dictionary().with_context(|| format!("{} is not a dictionary", p.display()))
}

/// Writes a plist as plistlib did: binary, keys sorted at every level
pub(crate) fn write_binary(p: &Path, d: plist::Dictionary) -> Result<()> {
    sorted(plist::Value::Dictionary(d)).to_file_binary(p).with_context(|| format!("writing {}", p.display()))
}

/// An XML plist as plistlib writes it: keys sorted at every level, a newline at the end
pub(crate) fn xml(v: plist::Value) -> Result<Vec<u8>> {
    let mut b = vec![];
    sorted(v).to_writer_xml(&mut b)?;
    b.push(b'\n');
    Ok(b)
}

pub(crate) fn sorted(v: plist::Value) -> plist::Value {
    match v {
        plist::Value::Dictionary(d) => {
            let mut d: plist::Dictionary = d.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            d.sort_keys();
            plist::Value::Dictionary(d)
        }
        plist::Value::Array(a) => plist::Value::Array(a.into_iter().map(sorted).collect()),
        v => v,
    }
}

/// A shell glob (*, ?, [...]) as a regex
fn glob(pat: &str) -> Option<regex_lite::Regex> {
    let mut re = String::from("^");
    let mut it = pat.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                re.push('[');
                if it.peek() == Some(&'!') {
                    it.next();
                    re.push('^');
                }
                for c in it.by_ref() {
                    if c == '\\' {
                        re.push_str("\\\\");
                        continue;
                    }
                    re.push(c);
                    if c == ']' {
                        break;
                    }
                }
            }
            c => re.push_str(&regex_lite::escape(&c.to_string())),
        }
    }
    regex_lite::Regex::new(&(re + "$")).ok()
}

/// Step 2: moves what UIKit and App Store processing look for at a target's root out of its resource bundle:
/// *.storyboardc, *.nib, the bundle's own PrivacyInfo.xcprivacy, the extension's JavaScript preprocessing file, and
/// top-level entries matching ROOT_RESOURCES (space-separated globs, e.g. "*.lproj *.wav")
pub fn place(target: &Path, root_resources: &str) -> Result<()> {
    let Some(b) = resource_bundle(target) else { return Ok(()) };
    let js = dict(&target.join("Info.plist"))
        .ok()
        .and_then(|d| d.get("NSExtension")?.as_dictionary()?.get("NSExtensionAttributes")?.as_dictionary()?.get("NSExtensionJavaScriptPreprocessingFile")?.as_string().map(|s| format!("{s}.js")))
        .filter(|s| s != ".js");
    let pats: Vec<_> = root_resources.split_whitespace().filter(|p| !p.contains('/')).filter_map(glob).collect();
    let mut moves = vec![];
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in entries(&b.join(&rel)) {
            let name = e.file_name().unwrap().to_string_lossy().into_owned();
            let r = rel.join(&name);
            let top = rel.as_os_str().is_empty();
            if name.ends_with(".storyboardc") || name.ends_with(".nib") || (top && name == "PrivacyInfo.xcprivacy") || js.as_deref() == Some(&name) || (top && pats.iter().any(|p| p.is_match(&name))) {
                moves.push(r);
            } else if e.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                stack.push(r);
            }
        }
    }
    for r in moves {
        let to = target.join(&r);
        std::fs::create_dir_all(to.parent().unwrap())?;
        std::fs::rename(b.join(&r), &to).with_context(|| format!("moving {} to {}", r.display(), target.display()))?;
    }
    Ok(())
}

/// Step 4: what is left of the resource bundle, copied to the target's root without replacing anything (Xcode's
/// layout; code reading Bundle.main finds it), and the target's Info.plist keys the bundle's lacks added to it
pub fn root_resources(target: &Path) -> Result<()> {
    let Some(b) = resource_bundle(target) else { return Ok(()) };
    let mut c = Command::new("cp");
    c.arg("-an").arg(b.join(".")).arg(format!("{}/", target.display()));
    super::super::setup::pods::sh(&mut c)?;
    let own_p = b.join("Info.plist");
    if !own_p.is_file() {
        return Ok(());
    }
    let own = dict(&own_p)?;
    let mut merged = dict(&target.join("Info.plist"))?;
    if merged.keys().any(|k| !own.contains_key(k)) {
        merged.extend(own);
        write_binary(&own_p, merged)?;
    }
    Ok(())
}

/// Paths of string values (at any depth) that still carry an unresolved $(BUILD_SETTING): Xcode resolves every one
fn placeholder_hits(v: &plist::Value, at: &str, out: &mut Vec<String>) {
    match v {
        plist::Value::String(s) if s.contains("$(") => out.push(at.to_string()),
        plist::Value::Array(a) => a.iter().enumerate().for_each(|(i, x)| placeholder_hits(x, &format!("{at}[{i}]"), out)),
        plist::Value::Dictionary(d) => d.iter().for_each(|(k, x)| placeholder_hits(x, &if at.is_empty() { k.clone() } else { format!("{at}.{k}") }, out)),
        _ => {}
    }
}

/// The paths of string values in V still carrying a $(...) placeholder ("" for V itself)
pub(crate) fn placeholders(v: &plist::Value) -> Vec<String> {
    let mut hits = vec![];
    placeholder_hits(v, "", &mut hits);
    hits
}

/// Step 6: every Info.plist in the app free of $(...) placeholders
pub fn check_placeholders(app: &Path) -> Result<()> {
    let mut plists = vec![];
    let mut stack = vec![app.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in entries(&d) {
            if e.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                stack.push(e);
            } else if e.file_name().is_some_and(|n| n == "Info.plist") {
                plists.push(e);
            }
        }
    }
    plists.sort();
    let mut bad = vec![];
    for p in plists {
        let hits = placeholders(&plist::Value::from_file(&p).with_context(|| format!("reading {}", p.display()))?);
        let rel = p.strip_prefix(app).unwrap_or(&p).display().to_string();
        bad.extend(hits.into_iter().map(|w| format!("{rel}:{}", if w.is_empty() { "/" } else { &w })));
    }
    ensure!(bad.is_empty(), "unresolved $(...) placeholders: {}", bad.join(", "));
    Ok(())
}

// --- the app icon ---------------------------------------------------------------------------------------------------

/// Directories under ROOT (following links; depth 1 = its entries) matching WANT, .build and xtool/ left out
fn find_dirs(root: &Path, max_depth: usize, want: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![(root.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        if depth >= max_depth {
            continue;
        }
        for e in entries(&d) {
            let n = e.file_name().unwrap().to_string_lossy().into_owned();
            if n == ".build" || n == "xtool" || !e.is_dir() {
                continue;
            }
            if want(&n) {
                out.push(e.clone());
            }
            stack.push((e, depth + 1));
        }
    }
    out.sort();
    out
}

/// actool's --platform and --target-device for a built app (its CFBundleSupportedPlatforms)
fn icon_platform(info: &plist::Dictionary) -> (&'static str, Option<&'static str>) {
    let p = info.get("CFBundleSupportedPlatforms").and_then(|v| v.as_array()?.first()?.as_string()).unwrap_or("iPhoneOS");
    match p {
        "AppleTVOS" => ("appletvos", Some("tv")),
        "AppleTVSimulator" => ("appletvsimulator", Some("tv")),
        "WatchOS" => ("watchos", Some("watch")),
        "WatchSimulator" => ("watchsimulator", Some("watch")),
        "XROS" => ("xros", Some("vision")),
        "XRSimulator" => ("xrsimulator", Some("vision")),
        "iPhoneSimulator" => ("iphonesimulator", None),
        _ => ("iphoneos", None),
    }
}

/// actool's partial Info.plist merged into the bundle's
fn actool(mut c: Command, bundle: &Path, say: Say) -> Result<()> {
    let partial = std::env::temp_dir().join(format!("x86sim-icon-{}.plist", std::process::id()));
    c.arg("--output-partial-info-plist").arg(&partial).args(["--output-format", "human-readable-text"]);
    let r = super::step(c, "actool", say);
    let merged = r.and_then(|_| {
        let mut d = dict(&bundle.join("Info.plist"))?;
        d.extend(dict(&partial)?);
        write_binary(&bundle.join("Info.plist"), d)
    });
    let _ = std::fs::remove_file(&partial);
    merged
}

/// Compiles the app icon of the xtool project in D into APP and its extensions, as Xcode's app target does (xtool
/// has no asset catalog support). The set is APP_ICON (default AppIcon), searched in Sources/<App>, then the top 4
/// levels of the project; with ALTERNATE_APP_ICONS / INCLUDE_ALL_APP_ICONS every icon-bearing catalog of the target
/// joins the one actool call, as Xcode passes them all. Extensions get theirs from EXTENSION_APP_ICONS (Name=Icon
/// lines). ACTOOL picks another actool, PLATFORM another --platform.
pub fn compile_icon(d: &Path, app: &Path, env: &HashMap<String, String>, say: Say) -> Result<()> {
    let tool = std::env::var_os("ACTOOL").map(PathBuf::from).unwrap_or_else(|| sdk_bundle().join("Developer/Platforms/iPhoneOS.platform/Developer/usr/bin/actool"));
    let icon = env_setting(env, "APP_ICON").unwrap_or("AppIcon".into());
    let info = dict(&app.join("Info.plist"))?;
    let (plat, device) = icon_platform(&info);
    let plat = std::env::var("PLATFORM").ok().filter(|p| !p.is_empty()).unwrap_or(plat.into());
    let min = info.get("MinimumOSVersion").and_then(|v| v.as_string()).context("the app's Info.plist has no MinimumOSVersion")?.to_string();
    let base = |c: &mut Command| {
        c.args(["--platform", &plat]);
        if let Some(dv) = device {
            c.args(["--target-device", dv]);
        }
    };
    let mut alt: Vec<String> = vec![];
    for n in env_setting(env, "ALTERNATE_APP_ICONS").unwrap_or_default().split_whitespace() {
        alt.extend(["--alternate-app-icon".into(), n.into()]);
    }
    if env_setting(env, "INCLUDE_ALL_APP_ICONS").as_deref() == Some("YES") {
        alt.push("--include-all-app-icons".into());
    }
    if let Some(b) = env_setting(env, "STANDALONE_ICON_BEHAVIOR").filter(|b| b == "all" || b == "none") {
        alt.extend(["--standalone-icon-behavior".into(), b]);
    }
    let mut catalogs = vec![];
    let app_name = app.file_stem().unwrap().to_string_lossy().into_owned();
    for (src, depth) in [(d.join("Sources").join(&app_name), 64), (d.to_path_buf(), 4)] {
        for f in find_dirs(&src, depth, &|n| n.ends_with(".appiconset") || n.ends_with(".brandassets") || n.ends_with(".icon")) {
            catalogs.push(if f.extension().is_some_and(|e| e == "icon") { f } else { f.parent().unwrap().to_path_buf() });
        }
        if !catalogs.is_empty() {
            break;
        }
    }
    // Icon Composer icons the generator links into the project root
    catalogs.extend(entries(d).into_iter().filter(|f| f.extension().is_some_and(|e| e == "icon") && f.is_dir()));
    let mut catalogs: Vec<PathBuf> = catalogs.into_iter().map(|c| c.canonicalize().unwrap_or(c)).collect();
    catalogs.sort();
    catalogs.dedup();
    if catalogs.is_empty() {
        say(&format!("no {icon}.appiconset, {icon}.brandassets (tvOS) or {icon}.icon in the project; App Store upload needs an app icon (APP_ICON in xtool.env names the set)"));
    } else {
        let mut c = Command::new(&tool);
        c.args(&catalogs).arg("--compile").arg(app);
        base(&mut c);
        c.args(["--app-icon", &icon]).args(&alt).args(["--minimum-deployment-target", &min]);
        actool(c, app, say)?;
    }
    let ext_icons = env_setting(env, "EXTENSION_APP_ICONS").unwrap_or_default();
    for appex in targets(app).into_iter().skip(1) {
        let name = appex.file_stem().unwrap().to_string_lossy().into_owned();
        let Some(exicon) = ext_icons.lines().rev().find_map(|l| l.strip_prefix(&format!("{name}="))).filter(|s| !s.is_empty()) else { continue };
        let set_name = format!("{exicon}.appiconset");
        let Some(set) = find_dirs(&d.join("Sources").join(&name), 64, &|n| n == set_name).into_iter().next() else { continue };
        // an empty placeholder set (a widget's) compiles to nothing in Xcode
        if !std::fs::read_to_string(set.join("Contents.json")).unwrap_or_default().contains("\"filename\"") {
            say(&format!("  {name}: {exicon}.appiconset is an empty placeholder; nothing to compile"));
            continue;
        }
        let mut c = Command::new(&tool);
        c.arg(set.parent().unwrap()).arg("--compile").arg(&appex);
        base(&mut c);
        c.args(["--app-icon", exicon, "--minimum-deployment-target", &min]);
        actool(c, &appex, say)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn plist_file(p: &Path, kv: &[(&str, plist::Value)]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        plist::Value::Dictionary(kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()).to_file_xml(p).unwrap();
    }

    /// The fork's tests/ship-root-resources rows: an app with an extension, each with a resource bundle
    fn mkproj(root: &Path) -> (PathBuf, PathBuf) {
        let _ = std::fs::remove_dir_all(root);
        let app = root.join("xtool/Demo.app");
        let appex = app.join("PlugIns/DemoExt.appex");
        let (b, eb) = (app.join("Pkg_Demo.bundle"), appex.join("Pkg_DemoExt.bundle"));
        plist_file(&app.join("Info.plist"), &[("CFBundleIdentifier", "com.example.demo".into())]);
        let attrs: plist::Dictionary = [("NSExtensionJavaScriptPreprocessingFile".to_string(), plist::Value::from("Inject"))].into_iter().collect();
        let ext: plist::Dictionary = [("NSExtensionAttributes".to_string(), plist::Value::Dictionary(attrs))].into_iter().collect();
        plist_file(&appex.join("Info.plist"), &[("CFBundleIdentifier", "com.example.demo.ext".into()), ("NSExtension", plist::Value::Dictionary(ext))]);
        for (f, s) in [
            ("PrivacyInfo.xcprivacy", "m"),
            ("en.lproj/Localizable.strings", "s"),
            ("es.lproj/InfoPlist.strings", "s"),
            ("sound.wav", "w"),
            ("data.json", "{}"),
            ("Base.lproj/Main.storyboardc/Info.plist", "i"),
            ("Sub/en.lproj/x.strings", "s"),
            ("Sub/PrivacyInfo.xcprivacy", "m"),
        ] {
            w(&b.join(f), s);
        }
        for (f, s) in [("PrivacyInfo.xcprivacy", "m"), ("Inject.js", "j"), ("en.lproj/Localizable.strings", "s"), ("tone.wav", "t")] {
            w(&eb.join(f), s);
        }
        (app, appex)
    }

    #[test]
    fn placement_rows() {
        let tmp = std::env::temp_dir().join(format!("x86sim-ship-{}", std::process::id()));
        // row 1: the default moves
        let (app, appex) = mkproj(&tmp.join("r1"));
        let (b, eb) = (app.join("Pkg_Demo.bundle"), appex.join("Pkg_DemoExt.bundle"));
        for t in targets(&app) {
            place(&t, "").unwrap();
        }
        for p in [app.join("PrivacyInfo.xcprivacy"), appex.join("PrivacyInfo.xcprivacy"), app.join("Base.lproj/Main.storyboardc"), appex.join("Inject.js")] {
            assert!(p.exists(), "{}", p.display());
        }
        for p in ["PrivacyInfo.xcprivacy", "Base.lproj/Main.storyboardc"] {
            assert!(!b.join(p).exists(), "{p}");
        }
        assert!(!eb.join("PrivacyInfo.xcprivacy").exists());
        for p in ["en.lproj/Localizable.strings", "es.lproj/InfoPlist.strings", "sound.wav", "data.json", "Sub/PrivacyInfo.xcprivacy", "Sub/en.lproj/x.strings"] {
            assert!(b.join(p).exists(), "{p}");
        }
        // rows 2 and 5: ROOT_RESOURCES, top level only, extensions too
        let (app, appex) = mkproj(&tmp.join("r2"));
        for t in targets(&app) {
            place(&t, "*.lproj *.wav").unwrap();
        }
        for p in ["en.lproj/Localizable.strings", "es.lproj/InfoPlist.strings", "sound.wav", "Base.lproj/Main.storyboardc"] {
            assert!(app.join(p).exists(), "{p}");
        }
        assert!(app.join("Pkg_Demo.bundle/Sub/en.lproj/x.strings").exists() && !app.join("Sub").exists());
        assert!(!app.join("Pkg_Demo.bundle/en.lproj").exists());
        assert!(appex.join("tone.wav").exists() && !appex.join("Pkg_DemoExt.bundle/tone.wav").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn bundle_info_plist_rows() {
        let tmp = std::env::temp_dir().join(format!("x86sim-ship4-{}", std::process::id()));
        let app = tmp.join("Demo.app");
        plist_file(&app.join("Info.plist"), &[("CFBundleIdentifier", "net.example.demo".into()), ("CFBundleShortVersionString", "2.0".into()), ("ApiKey", "k".into())]);
        plist_file(&app.join("Demo_Demo.bundle/Info.plist"), &[("CFBundleIdentifier", "demo.resources".into()), ("CFBundlePackageType", "BNDL".into())]);
        w(&app.join("Demo_Demo.bundle/data.json"), "{}");
        root_resources(&app).unwrap();
        let b = dict(&app.join("Demo_Demo.bundle/Info.plist")).unwrap();
        assert_eq!(b.get("CFBundleIdentifier").unwrap().as_string(), Some("demo.resources"));
        assert_eq!(b.get("ApiKey").unwrap().as_string(), Some("k"));
        assert!(app.join("data.json").is_file());
        // the app's own Info.plist is kept (no clobber)
        assert_eq!(dict(&app.join("Info.plist")).unwrap().get("CFBundleIdentifier").unwrap().as_string(), Some("net.example.demo"));
        // a rerun changes nothing
        let before = std::fs::read(app.join("Demo_Demo.bundle/Info.plist")).unwrap();
        root_resources(&app).unwrap();
        assert_eq!(before, std::fs::read(app.join("Demo_Demo.bundle/Info.plist")).unwrap());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn placeholders() {
        let tmp = std::env::temp_dir().join(format!("x86sim-ph-{}", std::process::id()));
        let arr = plist::Value::Array(vec!["ok".into(), "$(TeamIdentifierPrefix)x".into()]);
        plist_file(&tmp.join("A.app/Info.plist"), &[("K", arr), ("CFBundleIdentifier", "$(PRODUCT_BUNDLE_IDENTIFIER)".into())]);
        let e = check_placeholders(&tmp.join("A.app")).unwrap_err().to_string();
        assert!(e.contains("Info.plist:K[1]") && e.contains("Info.plist:CFBundleIdentifier"), "{e}");
        std::fs::remove_dir_all(&tmp).unwrap();
        assert!(glob("[!a]b?.wav").unwrap().is_match("xbc.wav"));
    }
}
