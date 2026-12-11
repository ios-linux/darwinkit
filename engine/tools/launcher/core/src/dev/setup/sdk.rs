//! xtool (built from source) and the Darwin SDK: built by xtool from Xcode.xip (or an extracted Xcode.app), kept in
//! ~/.cache/xtool as a portable darwin.xtoolsdk and registered with SwiftPM; then completed for Swift Build (the SDK
//! tools in every platform's Developer/usr/bin, input encodings, cross-import overlays, no text-based stubs) and given
//! OpenAppleMacros (SwiftData, widget #Preview, #Predicate) as its macro plugin server.
//!
//! xtool stamps every SDK it builds (darwin-sdk-version.txt) and `xtool dev` refuses an SDK with another stamp. The
//! portable SDK registers "slim", which cannot be updated in place: after the xtool pin moves, only a rebuild from
//! Xcode.xip fixes a registered SDK.
use super::super::{assets, home, pins, sdk_bundle, stream, tools};
use super::{tc_command, Say};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The stamp inside an SDK bundle ("" when it has none, an SDK from before the stamp)
pub fn stamp(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("darwin-sdk-version.txt")).map(|s| s.trim_end_matches(['\r', '\n']).to_string()).unwrap_or_default()
}

/// Whether DIR carries the stamp the pinned xtool writes
pub fn current(dir: &Path, expected: &str) -> bool {
    stamp(dir) == expected
}

pub fn stale_note(has: &str, expected: &str) -> String {
    format!(
        "The Darwin SDK was built by an older xtool (stamp '{}'; the pinned xtool needs '{expected}'). xtool dev would stop with 'Darwin SDK is out of date, and was installed in slim mode'. A slim SDK cannot be updated in place, so it is rebuilt from Xcode.xip.",
        if has.is_empty() { "none" } else { has }
    )
}

pub fn cache_dir() -> PathBuf {
    home().join(".cache/xtool")
}

/// An extracted Xcode.app to build the SDK from when no .xip is given (~/xcode-apple-sdk-src/Xcode.app)
pub fn source_app() -> Option<PathBuf> {
    Some(home().join("xcode-apple-sdk-src/Xcode.app")).filter(|p| p.is_dir())
}

/// What builds the SDK
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Xip(PathBuf),
    App(PathBuf),
}

/// What setup does about the SDK
#[derive(Debug, PartialEq)]
pub enum Plan {
    /// registered and current
    Keep,
    Build(Source),
    /// a cached bundle with the right stamp (repair)
    Register(PathBuf),
    /// nothing to build from
    NoSource,
}

fn source(xip: Option<&Path>, app: Option<&Path>) -> Option<Source> {
    xip.filter(|x| x.is_file()).map(|x| Source::Xip(x.into())).or_else(|| app.map(|a| Source::App(a.into())))
}

/// Setup's SDK step: a registered SDK with the pinned stamp stays; else it is built (a stale one with a note)
pub fn plan(registered: bool, bundle: &Path, expected: &str, xip: Option<&Path>, app: Option<&Path>) -> (Option<String>, Plan) {
    let note = (registered && !current(bundle, expected)).then(|| stale_note(&stamp(bundle), expected));
    if registered && note.is_none() {
        return (None, Plan::Keep);
    }
    (note, source(xip, app).map_or(Plan::NoSource, Plan::Build))
}

/// Repair (after a toolchain swap): the newest cached bundle with the pinned stamp is registered again; else one is
/// built (a stale cached one is never registered: `xtool dev` would refuse it)
pub fn repair_plan(cache: &Path, expected: &str, xip: Option<&Path>, app: Option<&Path>) -> (Option<String>, Plan) {
    let mut cached: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(cache)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("darwin-") && e.file_name().to_string_lossy().ends_with(".xtoolsdk"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    cached.sort_by_key(|c| std::cmp::Reverse(c.0));
    if let Some((_, c)) = cached.iter().find(|(_, c)| current(c, expected)) {
        return (None, Plan::Register(c.clone()));
    }
    let note = cached.first().map(|(_, c)| format!("{} Not re-registering the cached bundle {}", stale_note(&stamp(c), expected), c.display()));
    (note, source(xip, app).map_or(Plan::NoSource, Plan::Build))
}

/// Shallow-fetches one commit into a cache dir (kept: the next build reuses it)
pub fn fetch_commit(repo: &str, sha: &str, dir: &Path) -> Result<()> {
    if dir.join(".git").is_dir() {
        return Ok(());
    }
    let git = |args: &[&str]| -> Result<()> {
        let s = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).status()?;
        anyhow::ensure!(s.success(), "git {} failed in {}", args.join(" "), dir.display());
        Ok(())
    };
    std::fs::create_dir_all(dir)?;
    git(&["init", "-q"])?;
    git(&["fetch", "-q", "--depth", "1", repo, sha])?;
    git(&["checkout", "-q", "FETCH_HEAD"])
}

/// `swift build ARGS` in DIR with the toolchain first on PATH, stdout dropped (its errors stay on stderr)
fn swift_build(dir: &Path, args: &[&str], say: Say) -> Result<()> {
    let mut c = tc_command("swift");
    c.arg("build").args(args).current_dir(dir);
    let mut out = vec![];
    let rc = stream(c, &mut |l| out.push(l.to_string()))?;
    if rc != 0 {
        for l in out.iter().rev().take(40).rev() {
            say(l);
        }
        bail!("swift build failed in {}", dir.display());
    }
    Ok(())
}

/// The Swift toolchain's root (its usr/bin/swift's parent's parent)
pub fn toolchain_root() -> Result<PathBuf> {
    let s = super::super::which("swift").context("no swift on PATH")?;
    let real = std::fs::canonicalize(&s)?;
    Ok(real.parent().and_then(Path::parent).and_then(Path::parent).context("swift's toolchain")?.to_path_buf())
}

/// xtool at the pinned commit, with the Swift runtime libraries next to it ($ORIGIN only); ~/.local/bin/xtool links to it
pub fn install_xtool(say: Say) -> Result<()> {
    let p = pins::get("xtool");
    let src = home().join(".cache/omarchy-apple-dev").join(format!("xtool-{}", p.commit));
    let dest = home().join(".local/lib/omarchy-apple-dev").join(format!("xtool-{}", p.commit));
    // the runtime libraries are copied after xtool: checking libswiftCore.so too finishes a run that stopped there
    if !dest.join("xtool").is_file() || !dest.join("libswiftCore.so").exists() {
        fetch_commit(&p.repo, &p.commit, &src)?;
        say(&format!("Building xtool {} (first run: about 7 minutes)", p.commit));
        swift_build(&src, &["-c", "release", "--product", "xtool", "-Xswiftc", "-no-toolchain-stdlib-rpath"], say)?;
        let o = tc_command("swift").args(["build", "-c", "release", "--show-bin-path"]).current_dir(&src).output()?;
        let bin = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
        let runtime = toolchain_root()?.join("usr/lib/swift/linux");
        std::fs::create_dir_all(&dest)?;
        install(&bin.join("xtool"), &dest.join("xtool"), 0o755)?;
        let ldd = Command::new("ldd").arg(dest.join("xtool")).env("LD_LIBRARY_PATH", &runtime).output()?;
        for l in String::from_utf8_lossy(&ldd.stdout).lines() {
            // "libX.so => /path (0x...)"
            if let Some(lib) = l.split_whitespace().nth(2).map(PathBuf::from).filter(|p| p.starts_with(&runtime)) {
                install(&lib, &dest.join(lib.file_name().unwrap()), 0o644)?;
            }
        }
    }
    link(&dest.join("xtool"), &home().join(".local/bin/xtool"))
}

/// cp + chmod (as install -m)
pub fn install(from: &Path, to: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = to.with_file_name(format!(".{}.tmp", to.file_name().unwrap().to_string_lossy()));
    std::fs::copy(from, &tmp).with_context(|| format!("copying {}", from.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    std::fs::rename(&tmp, to)?;
    Ok(())
}

/// A symlink at `at` (replacing what is there)
pub fn link(target: &Path, at: &Path) -> Result<()> {
    std::fs::create_dir_all(at.parent().unwrap())?;
    let _ = std::fs::remove_file(at);
    std::os::unix::fs::symlink(target, at).with_context(|| format!("linking {}", at.display()))
}

fn xtool() -> PathBuf {
    home().join(".local/bin/xtool")
}

/// Whether SwiftPM lists the darwin SDK (an exact line: a broken bundle's warning also contains "darwin")
pub fn registered() -> bool {
    tc_command("swift").args(["sdk", "list"]).stderr(Stdio::null()).output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l == "darwin"))
}

/// Registers the SDK bundle at DIR into the toolchain first on PATH (swift sdk install refuses to overwrite: cleared first)
pub fn register(dir: &Path, say: Say) -> Result<()> {
    let _ = tc_command("swift").args(["sdk", "remove", "darwin"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let mut c = tc_command(xtool());
    c.args(["sdk", "install"]).arg(dir);
    anyhow::ensure!(stream(c, say)? == 0, "xtool sdk install {} failed", dir.display());
    Ok(())
}

/// Builds the portable darwin.xtoolsdk from an Xcode.xip or Xcode.app, keeps it in the cache (it survives toolchain
/// swaps and re-registers with no .xip and no network) and registers it
pub fn build_and_register(src: &Source, say: Say) -> Result<PathBuf> {
    let (Source::Xip(from) | Source::App(from)) = src;
    let cache = cache_dir();
    std::fs::create_dir_all(&cache)?;
    let tmp = super::pods::tempdir(&cache, ".build")?;
    let mut c = tc_command(xtool());
    c.args(["sdk", "build"]).arg(from).arg(&tmp.0);
    anyhow::ensure!(stream(c, say)? == 0, "xtool sdk build failed");
    // named after the iOS SDK inside it
    let sdks = tmp.0.join("darwin.xtoolsdk/Developer/Platforms/iPhoneOS.platform/Developer/SDKs");
    let mut names: Vec<String> = std::fs::read_dir(&sdks)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("iPhoneOS") && n[8..].starts_with(|c: char| c.is_ascii_digit()) && n.ends_with(".sdk"))
        .collect();
    names.sort();
    let ver = names.last().map(|n| n.trim_end_matches(".sdk").to_string()).unwrap_or_else(|| "unknown".into());
    let cached = cache.join(format!("darwin-{ver}.xtoolsdk"));
    let _ = std::fs::remove_dir_all(&cached);
    std::fs::rename(tmp.0.join("darwin.xtoolsdk"), &cached)?;
    say(&format!("SDK cache kept at: {}", cached.display()));
    // ship builds stamp DTXcode / DTXcodeBuild from Xcode's version.plist and train App Shortcuts with its phrase lists
    let side = |ext: &str| PathBuf::from(format!("{}.{ext}", cached.display()));
    match src {
        Source::App(app) => {
            if app.join("Contents/version.plist").is_file() {
                std::fs::copy(app.join("Contents/version.plist"), side("version.plist"))?;
            }
            let ssu = app.join("Contents/Frameworks/SiriSSUKitModel.framework/Versions/A/Resources");
            if ssu.is_dir() {
                let _ = std::fs::remove_dir_all(side("SiriSSUKitModel"));
                super::pods::sh(Command::new("cp").arg("-R").arg(&ssu).arg(side("SiriSSUKitModel")))?;
            }
        }
        Source::Xip(x) => {
            match crate::xip::version_plist(x) {
                Ok((b, v)) => {
                    std::fs::write(side("version.plist"), b)?;
                    say(&format!("Xcode version recorded: {v}"));
                }
                Err(e) => say(&format!("could not read Xcode's version from the .xip ({e:#}); ship builds will ask for XCODE_VERSION and XCODE_BUILD")),
            }
            let _ = std::fs::remove_dir_all(side("SiriSSUKitModel"));
            if let Err(e) = crate::xip::siri_ssu(x, &side("SiriSSUKitModel")) {
                let _ = std::fs::remove_dir_all(side("SiriSSUKitModel"));
                say(&format!("could not read Xcode's SiriSSUKitModel resources from the .xip ({e:#}); ship builds with App Shortcuts need SSU_RESOURCES"));
            }
        }
    }
    register(&cached, say)?;
    Ok(cached)
}

fn read_plist(p: &Path) -> Result<plist::Dictionary> {
    plist::from_file(p).with_context(|| format!("reading {}", p.display()))
}

fn write_plist(p: &Path, d: &plist::Dictionary, binary: bool) -> Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp", p.display()));
    if binary {
        plist::to_file_binary(&tmp, d)?;
    } else {
        plist::to_file_xml(&tmp, d)?;
    }
    std::fs::rename(&tmp, p)?;
    Ok(())
}

fn dict<'a>(d: &'a mut plist::Dictionary, k: &str) -> &'a mut plist::Dictionary {
    if !d.get(k).is_some_and(|v| v.as_dictionary().is_some()) {
        d.insert(k.into(), plist::Dictionary::new().into());
    }
    d.get_mut(k).and_then(|v| v.as_dictionary_mut()).unwrap()
}

/// The SDK dirs of every platform (not the version-less links)
fn sdk_dirs(bundle: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    for p in tools::PLATFORMS {
        let sdks = bundle.join(format!("Developer/Platforms/{p}.platform/Developer/SDKs"));
        let mut d: Vec<PathBuf> = std::fs::read_dir(&sdks).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
        d.sort();
        v.extend(d);
    }
    v
}

/// Every SDK's SDKSettings.plist as a binary plist, the format Xcode ships (sweetpad's build-settings catalog reads
/// only that; Swift Build, xcrun and the rest read both)
pub fn binary_sdk_settings(bundle: &Path, say: Say) -> Result<()> {
    for sdk in sdk_dirs(bundle) {
        let p = sdk.join("SDKSettings.plist");
        if p.is_file() && !std::fs::read(&p)?.starts_with(b"bplist00") {
            write_plist(&p, &read_plist(&p)?, true)?;
            say(&format!("swiftbuild: {} now a binary plist", p.strip_prefix(bundle).unwrap_or(&p).display()));
        }
    }
    Ok(())
}

/// The SDK tools where Swift Build and xtool look for them: each platform's Developer/usr/bin. actool is built from
/// tools/dev/actool (Swift); ibtool, momc and xcstringstool are `x86sim tool` wrappers (tools.rs).
pub fn sdk_tools(bundle: &Path) -> Result<()> {
    let actool = actool_bin();
    let platforms = bundle.join("Developer/Platforms");
    for p in tools::PLATFORMS {
        // iPhoneOS and MacOSX always (xtool's own platforms); the others when the SDK has them
        if !matches!(*p, "iPhoneOS" | "MacOSX") && !platforms.join(format!("{p}.platform")).is_dir() {
            continue;
        }
        let bin = platforms.join(format!("{p}.platform/Developer/usr/bin"));
        std::fs::create_dir_all(&bin)?;
        if actool.is_file() {
            install(&actool, &bin.join("actool"), 0o755)?;
        }
        // the Python modules older installs put beside their Python ibtool
        for f in ["nibarchive.py", "keyorder.py", "xcstrings_symbols.py", "ibmac.py"] {
            let _ = std::fs::remove_file(bin.join(f));
        }
    }
    tools::write_wrappers()?;
    Ok(())
}

/// Where actool is built (out of the source tree, which an AppImage keeps read-only)
fn actool_build() -> PathBuf {
    home().join(".cache/omarchy-apple-dev/actool-build")
}

pub(crate) fn actool_bin() -> PathBuf {
    actool_build().join("release/actool")
}

/// A hash of tools/dev/actool's files: the built actool's stamp (actool_build()/stamp)
fn actool_source() -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    for (rel, f) in crate::diagnose::files_under(&assets().join("actool")) {
        h.update(rel.as_bytes());
        h.update(std::fs::read(&f).unwrap_or_default());
    }
    format!("{:x}", h.finalize())
}

/// Builds actool (tools/dev/actool, a Swift package) unless the build is of these sources; returns it
pub fn build_actool(say: Say) -> Result<PathBuf> {
    let (pkg, stamp, src) = (assets().join("actool"), actool_build().join("stamp"), actool_source());
    if !actool_bin().is_file() || std::fs::read_to_string(&stamp).ok().as_deref() != Some(src.as_str()) {
        swift_build(&pkg, &["-c", "release", "--product", "actool", "--package-path", &pkg.to_string_lossy(), "--scratch-path", &actool_build().to_string_lossy()], say)?;
        std::fs::write(&stamp, &src)?;
    }
    Ok(actool_bin())
}

/// An install made before actool moved to tools/dev built it from the same pinned sources into the SDK bundle: that
/// one is kept as this build (repair re-registers the bundle, and rebuilding would fetch its packages again)
pub fn keep_installed_actool() -> Result<()> {
    let have = tools::dirs(tools::Place::SdkPlatforms).into_iter().map(|d| d.join("actool")).find(|p| p.is_file());
    if let (false, Some(a)) = (actool_bin().is_file(), have) {
        std::fs::create_dir_all(actool_bin().parent().unwrap())?;
        install(&a, &actool_bin(), 0o755)?;
        std::fs::write(actool_build().join("stamp"), actool_source())?;
    }
    Ok(())
}

/// Builds actool and installs the SDK tools; patches the SDK and the toolchain for Swift Build on Linux
pub fn install_darwin_tools(say: Say) -> Result<()> {
    let bundle = sdk_bundle();
    build_actool(say)?;
    sdk_tools(&bundle)?;
    patch_sdk(&bundle)?;
    for w in patch_toolchain(&toolchain_root()?)? {
        say(&w);
    }
    say(&format!("Installed actool, xcstringstool, momc and ibtool into {}", bundle.join("Developer/Platforms/*.platform/Developer/usr/bin").display()));
    Ok(())
}

/// The SDK's settings for Swift Build on Linux: .strings copies get an input encoding (Swift Build detects encodings
/// only on macOS) and binary output; cross-import overlays on (StoreKit + SwiftUI = StoreView, ...); dylib links of
/// `type: .dynamic` products get the Swift runtime and -all_load (SwiftPM builds their modules as archives); no
/// text-based stubs (Linux has no tapi)
pub fn patch_sdk(bundle: &Path) -> Result<()> {
    for p in tools::PLATFORMS {
        let info = bundle.join(format!("Developer/Platforms/{p}.platform/Info.plist"));
        if info.is_file() {
            let mut d = read_plist(&info)?;
            dict(&mut d, "DefaultProperties").insert("STRINGS_FILE_INPUT_ENCODING".into(), "utf-8".into());
            d.sort_keys();
            write_plist(&info, &d, false)?;
        }
    }
    let toolset = bundle.join("toolset-swb.json");
    let mut t: serde_json::Value = serde_json::from_slice(&std::fs::read(&toolset).with_context(|| toolset.display().to_string())?)?;
    t["swiftCompiler"]["extraCLIOptions"] = serde_json::json!(["-Xfrontend", "-enable-cross-import-overlays"]);
    t["linker"]["extraCLIOptions"] = serde_json::json!(["-lswiftCore", "-L/usr/lib/swift", "-all_load"]);
    let mut out = vec![];
    serde::Serialize::serialize(&t, &mut serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(b"    ")))?;
    std::fs::write(&toolset, out)?;
    for sdk in sdk_dirs(bundle) {
        let j = sdk.join("SDKSettings.json");
        if j.is_file() {
            let mut d: serde_json::Value = serde_json::from_slice(&std::fs::read(&j)?)?;
            let dp = d.as_object_mut().context("SDKSettings.json")?.entry("DefaultProperties").or_insert_with(|| serde_json::json!({}));
            let dp = dp.as_object_mut().context("DefaultProperties")?;
            dp.insert("STRINGS_FILE_INPUT_ENCODING".into(), "utf-8".into());
            dp.insert("STRINGS_FILE_OUTPUT_ENCODING".into(), "binary".into());
            dp.entry("GENERATE_INTERMEDIATE_TEXT_BASED_STUBS").or_insert("NO".into());
            dp.entry("GENERATE_TEXT_BASED_STUBS").or_insert("NO".into());
            std::fs::write(&j, serde_json::to_vec(&d)?)?;
        }
        let p = sdk.join("SDKSettings.plist");
        let raw = std::fs::read(&p).unwrap_or_default();
        let mut d = if raw.is_empty() { plist::Dictionary::new() } else { plist::from_bytes(&raw)? };
        let dp = dict(&mut d, "DefaultProperties");
        if raw.starts_with(b"bplist00") && dp.get("GENERATE_INTERMEDIATE_TEXT_BASED_STUBS").and_then(|v| v.as_string()) == Some("NO") {
            continue;
        }
        dp.insert("GENERATE_INTERMEDIATE_TEXT_BASED_STUBS".into(), "NO".into());
        dp.insert("GENERATE_TEXT_BASED_STUBS".into(), "NO".into());
        // binary, as Xcode ships it
        write_plist(&p, &d, true)?;
    }
    Ok(())
}

/// The spec defaults inside the Swift toolchain: the CopyStrings task cannot re-encode outside Darwin, so the input
/// encoding is spelled out and the output is binary. A root-owned toolchain is not changed: the warnings say what to
/// set instead.
pub fn patch_toolchain(root: &Path) -> Result<Vec<String>> {
    const FIXES: &[(&str, &[(&str, &str)])] = &[
        ("usr/share/pm/SwiftBuild_SWBUniversalPlatform.bundle/CopyStringsFile.xcspec", &[("STRINGS_FILE_INPUT_ENCODING", "utf-8")]),
        ("usr/share/pm/SwiftBuild_SWBCore.bundle/CoreBuildSystem.xcspec", &[("STRINGS_FILE_OUTPUT_ENCODING", "binary")]),
        ("usr/share/pm/SwiftBuild_SWBCore.bundle/NativeBuildSystem.xcspec", &[("STRINGS_FILE_OUTPUT_ENCODING", "binary")]),
    ];
    let value = regex_lite::Regex::new(r#""[^"]*"\s*;"#).unwrap();
    let mut warn = vec![];
    for (rel, fixes) in FIXES {
        let p = root.join(rel);
        let Ok(old) = std::fs::read_to_string(&p) else { continue };
        let mut lines: Vec<String> = old.split('\n').map(String::from).collect();
        for (setting, v) in *fixes {
            let (quoted, bare) = (format!("Name = \"{setting}\";"), format!("Name = {setting};"));
            for i in 0..lines.len() {
                if lines[i].contains(&quoted) || lines[i].contains(&bare) {
                    if let Some(j) = (i + 1..(i + 12).min(lines.len())).find(|&j| lines[j].contains("DefaultValue =")) {
                        lines[j] = value.replace(&lines[j], format!("\"{v}\";").as_str()).into_owned();
                    }
                }
            }
        }
        let new = lines.join("\n");
        if new == old {
            continue;
        }
        if std::fs::write(&p, &new).is_err() {
            let (s, v): (Vec<_>, Vec<_>) = fixes.iter().copied().unzip();
            warn.push(format!("WARNING: {} is not writable; set its {} DefaultValue to {} as root", p.display(), s.join(", "), v.join(", ")));
        }
    }
    Ok(warn)
}

/// OpenAppleMacros at the pinned commit (+ tools/dev/patches: @State on a backticked property) as the SDK's macro
/// plugin server, its modules outranking the toolchain's through empty plugin stubs
pub fn install_oam(say: Say) -> Result<()> {
    let p = pins::get("oam");
    let bundle = sdk_bundle();
    let src = home().join(".cache/omarchy-apple-dev").join(format!("oam-{}", p.commit));
    fetch_commit(&p.repo, &p.commit, &src)?;
    let patch = assets().join("patches/OpenAppleMacros-backticked-state.patch");
    let applied = Command::new("git").arg("-C").arg(&src).args(["apply", "--reverse", "--check"]).arg(&patch).stderr(Stdio::null()).status()?.success();
    if !applied {
        super::pods::sh(Command::new("git").arg("-C").arg(&src).arg("apply").arg(&patch))?;
    }
    say(&format!("Building OpenAppleMacrosServer {} (first run: about 5 minutes)", p.commit));
    swift_build(&src, &["-c", "release", "--build-system", "native", "--static-swift-stdlib", "--product", "OpenAppleMacrosServer"], say)?;
    install(&src.join(".build/release/OpenAppleMacrosServer"), &bundle.join("OpenAppleMacrosServer"), 0o755)?;
    let plugins = bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/usr/lib/swift/host/plugins");
    let oam_plugins = bundle.join("OpenAppleMacrosPlugins");
    std::fs::create_dir_all(&plugins)?;
    std::fs::create_dir_all(&oam_plugins)?;
    for f in [
        "libAppIntentsMacros.so",
        "libFoundationMacros.so",
        "libFoundationModelsMacros.so",
        "libPreviewsMacros.so",
        "libSwiftDataMacros.so",
        "libSwiftUIMacros.so",
        "libTipKitMacros.so",
    ] {
        std::fs::write(plugins.join(f), b"")?;
        std::fs::write(oam_plugins.join(f), b"")?;
    }
    Ok(())
}

/// After an SDK registration: the tools, the patches, the macro server
pub fn complete(say: Say) -> Result<()> {
    let mut c = tc_command("swift");
    c.args(["sdk", "list"]);
    stream(c, say)?;
    install_darwin_tools(say)?;
    install_oam(say)
}

/// What a toolchain swap left behind
pub fn survive_status(from: &str, say: Say) {
    say("-- Survive status --");
    say(&format!("SDK: re-registered from {from}"));
    let paired = std::fs::read_dir(home().join(".pymobiledevice3")).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == "plist"));
    say(&if paired { format!("pairing: intact at {}", home().join(".pymobiledevice3").display()) } else { "pairing: no records yet (plug the iPhone once; nothing is lost here by a swap)".into() });
    // xtool reads its sign-in only from ~/.config/xtool/data/XTLAuthToken (not XDG_CONFIG_HOME)
    let token = home().join(".config/xtool/data/XTLAuthToken");
    say(&if token.exists() { format!("auth: token file at {}", token.display()) } else { "auth: missing — run: x86sim dev auth".into() });
    if std::fs::read_dir(home().join(".local/share/xtool")).is_ok_and(|mut d| d.next().is_some()) {
        say(&format!("auth: {} is an older xtool's sign-in, not read by this one", home().join(".local/share/xtool").display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXP: &str = "epoch=6,darwinTools=1.2.0-x86sim.1,oam=1.4.1";
    const STALE: &str = "epoch=3,darwinTools=1.0.0,oam=1.3.0";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("x86sim-sdkstate-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sdk(dir: &Path, stamp: Option<&str>) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        if let Some(s) = stamp {
            std::fs::write(dir.join("darwin-sdk-version.txt"), format!("{s}\n")).unwrap();
        }
        dir.to_path_buf()
    }

    // tools/sdk-state.sh and the fork's tests/sdk-state/check.sh cases
    #[test]
    fn stamps() {
        let t = tmp("stamps");
        assert_eq!(pins::get("xtool").sdk_stamp, EXP);
        let cur = sdk(&t.join("cur"), Some(EXP));
        assert!(current(&cur, EXP), "stamp equal: current");
        assert_eq!(stamp(&cur), EXP, "newline trimmed");
        assert!(!current(&sdk(&t.join("old"), Some(STALE)), EXP), "older stamp: stale");
        assert!(!current(&sdk(&t.join("nover"), None), EXP), "no stamp file: stale");
        assert!(!current(&t.join("absent"), EXP), "missing dir: stale");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn setup_step() {
        let t = tmp("step");
        let (cur, old, nover) = (sdk(&t.join("cur"), Some(EXP)), sdk(&t.join("old"), Some(STALE)), sdk(&t.join("nover"), None));
        let xip = t.join("Xcode.xip");
        std::fs::write(&xip, b"").unwrap();
        let app = sdk(&t.join("src/Xcode.app"), None);
        // current: skipped, no build
        assert_eq!(plan(true, &cur, EXP, Some(&xip), None), (None, Plan::Keep));
        // stale + xip: a note, rebuilt
        let (n, p) = plan(true, &old, EXP, Some(&xip), None);
        assert!(n.unwrap().contains("older xtool"));
        assert_eq!(p, Plan::Build(Source::Xip(xip.clone())));
        // stale + Xcode.app: rebuilt
        assert_eq!(plan(true, &old, EXP, None, Some(&app)).1, Plan::Build(Source::App(app.clone())));
        // stale, no source: asks for the xip (no skip)
        assert_eq!(plan(true, &old, EXP, None, None).1, Plan::NoSource);
        // no stamp + xip: rebuilt
        assert_eq!(plan(true, &nover, EXP, Some(&xip), None).1, Plan::Build(Source::Xip(xip.clone())));
        // none registered + xip: rebuilt, no stale note
        assert_eq!(plan(false, &t.join("absent"), EXP, Some(&xip), None), (None, Plan::Build(Source::Xip(xip.clone()))));
        // an xip path that is not a file is no source
        assert_eq!(plan(false, &t.join("absent"), EXP, Some(&t.join("nope.xip")), None).1, Plan::NoSource);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn repair_step() {
        let t = tmp("repair");
        let xip = t.join("Xcode.xip");
        std::fs::write(&xip, b"").unwrap();
        let app = sdk(&t.join("src/Xcode.app"), None);
        let cc = sdk(&t.join("cc/darwin-iPhoneOS99.xtoolsdk"), Some(EXP));
        sdk(&t.join("cs/darwin-iPhoneOS99.xtoolsdk"), Some(STALE));
        // cache current: registered
        assert_eq!(repair_plan(&t.join("cc"), EXP, None, None), (None, Plan::Register(cc)));
        // cache stale, no xip: not registered, says so
        let (n, p) = repair_plan(&t.join("cs"), EXP, None, None);
        assert!(n.unwrap().contains("older xtool"));
        assert_eq!(p, Plan::NoSource);
        // the newest stale, an older current: the older registered
        let older = sdk(&t.join("cm/darwin-iPhoneOS98.xtoolsdk"), Some(EXP));
        let f = std::fs::File::open(&older).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200)).unwrap();
        sdk(&t.join("cm/darwin-iPhoneOS99.xtoolsdk"), Some(STALE));
        assert_eq!(repair_plan(&t.join("cm"), EXP, None, None).1, Plan::Register(older));
        // cache stale + xip / Xcode.app: rebuilt, the stale one not registered
        assert_eq!(repair_plan(&t.join("cs"), EXP, Some(&xip), None).1, Plan::Build(Source::Xip(xip.clone())));
        assert_eq!(repair_plan(&t.join("cs"), EXP, None, Some(&app)).1, Plan::Build(Source::App(app.clone())));
        // no cache + Xcode.app: rebuilt
        assert_eq!(repair_plan(&t.join("cx"), EXP, None, Some(&app)).1, Plan::Build(Source::App(app)));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn toolchain_spec_defaults() {
        let t = tmp("xcspec");
        let p = t.join("usr/share/pm/SwiftBuild_SWBCore.bundle/CoreBuildSystem.xcspec");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let spec = "    {\n        Name = \"STRINGS_FILE_OUTPUT_ENCODING\";\n        Type = String;\n        DefaultValue = \"UTF-16\";\n    },\n    { Name = OTHER; DefaultValue = \"x\"; }";
        std::fs::write(&p, spec).unwrap();
        assert!(patch_toolchain(&t).unwrap().is_empty());
        let got = std::fs::read_to_string(&p).unwrap();
        assert!(got.contains("DefaultValue = \"binary\";") && got.contains("DefaultValue = \"x\";"), "{got}");
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn sdk_patches() {
        let t = tmp("patch");
        let plat = t.join("Developer/Platforms/iPhoneOS.platform");
        let sdkd = plat.join("Developer/SDKs/iPhoneOS27.2.sdk");
        std::fs::create_dir_all(&sdkd).unwrap();
        std::os::unix::fs::symlink("iPhoneOS27.2.sdk", plat.join("Developer/SDKs/iPhoneOS.sdk")).unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("Name".into(), "iphoneos".into());
        plist::to_file_xml(plat.join("Info.plist"), &info).unwrap();
        std::fs::write(t.join("toolset-swb.json"), r#"{"schemaVersion":"1.0","linker":{"path":"ld64.lld"}}"#).unwrap();
        std::fs::write(sdkd.join("SDKSettings.json"), r#"{"Version":"27.2","DefaultProperties":{"GENERATE_TEXT_BASED_STUBS":"YES"}}"#).unwrap();
        plist::to_file_xml(sdkd.join("SDKSettings.plist"), &info).unwrap();
        patch_sdk(&t).unwrap();
        let i: plist::Dictionary = plist::from_file(plat.join("Info.plist")).unwrap();
        assert_eq!(i["DefaultProperties"].as_dictionary().unwrap()["STRINGS_FILE_INPUT_ENCODING"].as_string(), Some("utf-8"));
        let ts: serde_json::Value = serde_json::from_slice(&std::fs::read(t.join("toolset-swb.json")).unwrap()).unwrap();
        assert_eq!(ts["linker"]["path"], "ld64.lld");
        assert_eq!(ts["linker"]["extraCLIOptions"][2], "-all_load");
        assert_eq!(ts["swiftCompiler"]["extraCLIOptions"][1], "-enable-cross-import-overlays");
        let j: serde_json::Value = serde_json::from_slice(&std::fs::read(sdkd.join("SDKSettings.json")).unwrap()).unwrap();
        // setdefault: a value already there stays
        assert_eq!(j["DefaultProperties"]["GENERATE_TEXT_BASED_STUBS"], "YES");
        assert_eq!(j["DefaultProperties"]["STRINGS_FILE_OUTPUT_ENCODING"], "binary");
        let raw = std::fs::read(sdkd.join("SDKSettings.plist")).unwrap();
        assert!(raw.starts_with(b"bplist00"));
        let s: plist::Dictionary = plist::from_bytes(&raw).unwrap();
        assert_eq!(s["Name"].as_string(), Some("iphoneos"));
        assert_eq!(s["DefaultProperties"].as_dictionary().unwrap()["GENERATE_TEXT_BASED_STUBS"].as_string(), Some("NO"));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
