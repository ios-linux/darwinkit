//! archive, -exportArchive, -create-xcframework, and what the Darwin SDK bundle answers (-version, -showsdks).
use super::args::{glob, sim_platform};
#[cfg(unix)]
use super::{die, out, py_json, say, sweetpad, Ctx};
#[cfg(not(unix))]
use super::{die, out, py_json, sweetpad};
use anyhow::{Context, Result};
use plist::{Dictionary, Value};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

/// (Xcode version, build) of the SDK bundle's version.plist, else xtool's cache's
pub fn xcode_version() -> (String, String) {
    let mut cands: Vec<PathBuf> = sweetpad::sdk_bundle().map(|b| vec![b.join("version.plist")]).unwrap_or_default();
    cands.extend(glob(crate::dev::home().join(".cache/xtool/darwin-*.xtoolsdk.version.plist")));
    for v in cands {
        if let Ok(d) = plist::from_file::<_, Dictionary>(&v) {
            let g = |k: &str, dflt: &str| d.get(k).and_then(Value::as_string).unwrap_or(dflt).to_string();
            return (g("CFBundleShortVersionString", "27.0"), g("ProductBuildVersion", "27A0"));
        }
    }
    ("27.0".into(), "27A266a".into())
}

/// The SDK's version as Xcode names .xctestrun files (iPhoneSimulator27.2.sdk -> 27.2)
pub fn sdk_version(sdk: &str) -> String {
    let vs: Vec<String> = sim_platform(sdk)
        .and_then(|plat| {
            let d = sweetpad::sdk_bundle().ok()?.join(format!("Developer/Platforms/{plat}.platform/Developer/SDKs"));
            Some(
                std::fs::read_dir(d)
                    .ok()?
                    .flatten()
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().into_owned();
                        let v = n.strip_prefix(plat)?.strip_suffix(".sdk")?.to_string();
                        (!v.is_empty() && v.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))).then_some(v)
                    })
                    .collect(),
            )
        })
        .unwrap_or_default();
    vs.into_iter()
        .max_by_key(|v| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>())
        .unwrap_or_else(|| xcode_version().0)
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Sdk {
    pub canonical_name: String,
    pub display_name: String,
    pub is_base_sdk: bool,
    pub platform: String,
    pub platform_path: String,
    pub platform_version: String,
    pub sdk_path: String,
    pub sdk_version: String,
}

/// The SDK bundle's SDKs, as -showsdks lists them
pub fn sdks() -> Vec<Sdk> {
    let Ok(b) = sweetpad::sdk_bundle() else { return vec![] };
    let mut found = vec![];
    for (plat, title, sdk) in [
        ("iPhoneOS", "iOS", "iphoneos"),
        ("iPhoneSimulator", "Simulator - iOS", "iphonesimulator"),
        ("AppleTVOS", "tvOS", "appletvos"),
        ("AppleTVSimulator", "Simulator - tvOS", "appletvsimulator"),
        ("WatchOS", "watchOS", "watchos"),
        ("WatchSimulator", "Simulator - watchOS", "watchsimulator"),
        ("XROS", "visionOS", "xros"),
        ("XRSimulator", "Simulator - visionOS", "xrsimulator"),
        ("MacOSX", "macOS", "macosx"),
    ] {
        let pp = b.join(format!("Developer/Platforms/{plat}.platform"));
        for s in glob(pp.join(format!("Developer/SDKs/{plat}*.sdk"))) {
            let n = s.file_name().unwrap().to_string_lossy();
            if !n[plat.len()..].starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            let ver = n[plat.len()..n.len() - 4].to_string();
            found.push(Sdk {
                canonical_name: format!("{sdk}{ver}"),
                display_name: format!("{title} {ver}"),
                is_base_sdk: true,
                platform: sdk.into(),
                platform_path: pp.display().to_string(),
                platform_version: ver.clone(),
                sdk_path: s.display().to_string(),
                sdk_version: ver,
            });
        }
    }
    found
}

pub fn show_sdks(json: bool) -> Result<()> {
    sweetpad::sdk_bundle()?;
    if json {
        out(&py_json(&sdks(), 2));
    } else {
        print!("{}", sdks_text());
    }
    Ok(())
}

fn sdks_text() -> String {
    sdks()
        .iter()
        .map(|f| {
            let title = f.display_name.rsplit_once(' ').map_or(f.display_name.as_str(), |x| x.0);
            format!("{title} SDKs:\n\t{}  \t-sdk {}\n\n", f.display_name, f.canonical_name)
        })
        .collect()
}

/// `xcodebuild -version`, a blank line, `xcodebuild -showsdks` (x86sim diagnose's xcode_version.log)
pub fn version_and_sdks() -> String {
    if sweetpad::sdk_bundle().is_err() {
        return "\n".into();
    }
    let (v, b) = xcode_version();
    format!("Xcode {v}\nBuild version {b}\n\n{}", sdks_text())
}

// ------------------------------------------------------------------------------------------------ archive / export

#[cfg(unix)]
fn rmtree(p: &Path) {
    let _ = std::fs::remove_dir_all(p);
}

/// `cp -a SRC DST` (shutil.copytree with links kept; DST/. merges into an existing folder)
fn copy_tree(src: &Path, dst: &Path, merge: bool) -> Result<()> {
    #[cfg(unix)]
    {
        let s = if merge { src.join(".") } else { src.to_path_buf() };
        if merge {
            std::fs::create_dir_all(dst)?;
        }
        let ok = Command::new("cp").arg("-a").arg(&s).arg(dst).status()?.success();
        anyhow::ensure!(ok, "copying {} to {}", src.display(), dst.display());
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = merge;
        if src.is_dir() {
            crate::dev::xcbuild::steps::copy_tree(src, dst)
        } else {
            if let Some(p) = dst.parent() {
                std::fs::create_dir_all(p)?;
            }
            crate::dev::xcbuild::steps::copy2(src, dst)
        }
    }
}

#[cfg(unix)]
pub fn archive(x: &mut Ctx) -> Result<i32> {
    let Some(p) = x.a.opt("-archivePath").map(String::from) else { return die("archive needs -archivePath", 64) };
    let path = PathBuf::from(if p.ends_with(".xcarchive") { p } else { format!("{p}.xcarchive") });
    // sweetpad writes <scheme>.xcarchive into a directory and will not overwrite it: a fresh one per attempt
    let out_dir = super::args::parent_abs(&path).join(".xcodebuild-archive");
    if x.a.destinations.is_empty() && x.a.opt("-sdk").is_none() {
        x.a.destinations.push("generic/platform=iOS".into());
    }
    let od = out_dir.display().to_string();
    let clean = || rmtree(&out_dir);
    let (mut ok, mut data) = sweetpad::build_with_retries(x, &["archive", "--output-file", &od, "--no-export"], Some(&clean))?;
    if !ok && x.last_diags.contains("0 applications") {
        // a framework / library scheme (Carthage: SKIP_INSTALL=YES): built, but Swift Build's archive step wants an app
        rmtree(&out_dir);
        ok = framework_archive(x, &path)?;
        data = serde_json::json!({});
    }
    let made = ["archivePath", "archive"].iter().find_map(|k| data[*k].as_str().filter(|s| !s.is_empty()).map(PathBuf::from)).or_else(|| glob(out_dir.join("*.xcarchive")).into_iter().next());
    if let (true, Some(m)) = (ok, made) {
        if std::path::absolute(&m)? != std::path::absolute(&path)? {
            rmtree(&path);
            std::fs::create_dir_all(super::args::parent_abs(&path))?;
            if std::fs::rename(&m, &path).is_err() {
                copy_tree(&m, &path, false)?;
                rmtree(&m);
            }
            rmtree(&out_dir);
            out(&format!("archive: {}", std::path::absolute(&path)?.display()));
        }
    }
    out(if ok { "** ARCHIVE SUCCEEDED **" } else { "** ARCHIVE FAILED **" });
    Ok(if ok { 0 } else { 65 })
}

/// A non-app archive as Xcode lays it out: the .xcarchive (its Products only when SKIP_INSTALL is not YES) and
/// DerivedData's ArchiveIntermediates/<scheme>/BuildProductsPath/<config>-<sdk>, where Carthage and other tools pick
/// the built frameworks up
#[cfg(unix)]
fn framework_archive(x: &Ctx, path: &Path) -> Result<bool> {
    let Some(derived) = x.a.opt("-derivedDataPath") else { return Ok(false) };
    let derived = std::path::absolute(derived)?;
    let sub = format!("{}-{}", x.a.opt("-configuration").unwrap_or("Release"), x.a.sdk());
    let products = derived.join("Build/Products").join(&sub);
    if !products.is_dir() {
        say(&format!("archive: no build products in {}", products.display()));
        return Ok(false);
    }
    let scheme = x.a.opts.get("-scheme").cloned().unwrap_or_default();
    let bpp = derived.join("Build/Intermediates.noindex/ArchiveIntermediates").join(&scheme).join("BuildProductsPath");
    std::fs::create_dir_all(&bpp)?;
    let link = bpp.join(&sub);
    if link.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::remove_file(&link)?;
    } else if link.exists() {
        rmtree(&link);
    }
    std::os::unix::fs::symlink(&products, &link)?;
    std::fs::create_dir_all(path.join("Products"))?;
    if !x.a.settings.iter().any(|s| s == "SKIP_INSTALL=YES") {
        let dst = path.join("Products/Library/Frameworks");
        std::fs::create_dir_all(&dst)?;
        for f in glob(products.join("*.framework")) {
            copy_tree(&f, &dst.join(f.file_name().unwrap()), true)?;
        }
    }
    let info: Dictionary = [
        ("ArchiveVersion".to_string(), Value::Integer(2.into())),
        ("CreationDate".to_string(), Value::Date(std::time::SystemTime::now().into())),
        ("Name".to_string(), Value::String(scheme.clone())),
        ("SchemeName".to_string(), Value::String(scheme.clone())),
    ]
    .into_iter()
    .collect();
    super::xctestrun::write_plist(&path.join("Info.plist"), &Value::Dictionary(info))?;
    say(&format!("archive: {scheme} is not an app; its products are in {}", link.display()));
    Ok(true)
}

#[cfg(unix)]
pub fn export(x: &Ctx) -> Result<i32> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let (Some(arc), Some(dest)) = (x.a.opt("-archivePath"), x.a.opt("-exportPath")) else { return die("-exportArchive needs -archivePath and -exportPath", 64) };
    let (r, w) = std::io::pipe()?;
    let mut child = {
        let mut c = Command::new(sweetpad::sweetpad()?);
        c.args(["archive", "export", arc, "--output-file", dest])
            .envs(sweetpad::build_env()?)
            .stdin(std::process::Stdio::null())
            .stdout(w.try_clone()?)
            .stderr(w)
            .process_group(0);
        if let Some(o) = x.a.opt("-exportOptionsPlist") {
            c.args(["--export-options", o]);
        }
        c.spawn()?
    };
    let pgid = child.id() as libc::pid_t;
    let mut sink = std::io::stdout().lock();
    let ok = sweetpad::drain_child_lines(
        &mut child,
        r,
        Some(pgid),
        sweetpad::sweetpad_idle_timeout(),
        sweetpad::ORPHAN_PIPE_EOF_GRACE,
        |line| {
            let _ = sink.write_all(line);
            let _ = sink.flush();
            Ok(())
        },
    )?
    .success();
    drop(sink);
    out(if ok { "** EXPORT SUCCEEDED **" } else { "** EXPORT FAILED **" });
    Ok(if ok { 0 } else { 70 })
}

// ------------------------------------------------------------------------------------------------ -create-xcframework

fn llvm(name: &str) -> Result<PathBuf> {
    match crate::dev::which(&format!("llvm-{name}")).or_else(|| crate::dev::which(name)) {
        Some(p) => Ok(p),
        None => die(&format!("{name} not found (LLVM's llvm-{name})"), 64),
    }
}

/// a binary's architectures (llvm-lipo), arm64 first
fn archs(binary: &Path) -> Result<Vec<String>> {
    let r = Command::new(llvm("lipo")?).arg("-archs").arg(binary).output()?;
    if !r.status.success() {
        return die(&format!("{}: not a Mach-O binary ({})", binary.display(), String::from_utf8_lossy(&r.stderr).trim()), 64);
    }
    let mut v: Vec<String> = String::from_utf8_lossy(&r.stdout).split_whitespace().map(String::from).collect();
    v.sort_by_key(|a| (a != "arm64", a.clone()));
    Ok(v)
}

/// (SupportedPlatform, SupportedPlatformVariant) of a slice: its LC_BUILD_VERSION, else an older LC_VERSION_MIN_* (its
/// simulator slices told by their x86_64 / i386 arch)
fn platform(binary: &Path, arch: &str) -> Result<(String, Option<String>)> {
    let text = String::from_utf8_lossy(&Command::new(llvm("otool")?).args(["-arch", arch, "-l"]).arg(binary).output()?.stdout).into_owned();
    static BV: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| regex_lite::Regex::new(r"(?s)cmd LC_BUILD_VERSION\s.*?\n\s*platform (\S+)").unwrap());
    // LC_BUILD_VERSION platform (number or otool's name) -> (SupportedPlatform, SupportedPlatformVariant)
    const P: [(&str, &str, &str, &str); 10] = [
        ("1", "MACOS", "macos", ""),
        ("2", "IOS", "ios", ""),
        ("3", "TVOS", "tvos", ""),
        ("4", "WATCHOS", "watchos", ""),
        ("6", "MACCATALYST", "ios", "maccatalyst"),
        ("7", "IOSSIMULATOR", "ios", "simulator"),
        ("8", "TVOSSIMULATOR", "tvos", "simulator"),
        ("9", "WATCHOSSIMULATOR", "watchos", "simulator"),
        ("11", "XROS", "xros", ""),
        ("12", "XROSSIMULATOR", "xros", "simulator"),
    ];
    if let Some(p) = BV.captures(&text).and_then(|m| P.iter().find(|p| p.0 == &m[1] || p.1 == m[1].to_uppercase())) {
        return Ok((p.2.into(), Some(p.3.to_string()).filter(|v| !v.is_empty())));
    }
    for (cmd, plat) in [("LC_VERSION_MIN_MACOSX", "macos"), ("LC_VERSION_MIN_IPHONEOS", "ios"), ("LC_VERSION_MIN_TVOS", "tvos"), ("LC_VERSION_MIN_WATCHOS", "watchos")] {
        if text.contains(&format!("cmd {cmd}")) {
            return Ok((plat.into(), (plat != "macos" && matches!(arch, "x86_64" | "i386")).then(|| "simulator".into())));
        }
    }
    die(&format!("{}: no platform in its load commands", binary.display()), 64)
}

/// A framework's executable, relative to it
fn framework_binary(fw: &Path) -> Result<String> {
    let name = fw.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let info = ["Info.plist", "Resources/Info.plist", "Versions/A/Resources/Info.plist"].iter().map(|p| fw.join(p)).find(|p| p.is_file()).map(|p| plist::from_file::<_, Dictionary>(&p)).transpose()?;
    let exe = info.as_ref().and_then(|d| d.get("CFBundleExecutable")?.as_string().map(String::from)).unwrap_or(name);
    for rel in [exe.clone(), format!("Versions/A/{exe}")] {
        if fw.join(&rel).is_file() {
            return Ok(rel);
        }
    }
    die(&format!("{}: no executable {exe}", fw.display()), 64)
}

/// xcodebuild -create-xcframework: an .xcframework from frameworks or libraries built for several platforms, laid out
/// as Xcode lays it out (each slice's identifier from its Mach-O: ios-arm64, ios-arm64_x86_64-simulator, ...)
pub fn create_xcframework(argv: &[String]) -> Result<i32> {
    struct Item {
        library: bool,
        path: PathBuf,
        symbols: Vec<PathBuf>,
        headers: Option<PathBuf>,
    }
    let abs = |p: &str| std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    let (mut items, mut out_path): (Vec<Item>, Option<PathBuf>) = (vec![], None);
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().unwrap_or_default();
        match a.as_str() {
            "-framework" | "-library" => items.push(Item { library: a == "-library", path: abs(&val()), symbols: vec![], headers: None }),
            "-debug-symbols" => {
                let v = abs(&val());
                let Some(last) = items.last_mut() else { return die("-debug-symbols must follow a -framework or -library", 64) };
                last.symbols.push(v);
            }
            "-headers" => {
                let v = abs(&val());
                match items.last_mut().filter(|l| l.library) {
                    Some(l) => l.headers = Some(v),
                    None => return die("-headers must follow a -library", 64),
                }
            }
            "-output" => out_path = Some(abs(&val())),
            "-create-xcframework" | "-allow-internal-distribution" => {}
            _ => return die(&format!("unknown argument {a}"), 64),
        }
    }
    let Some(out_path) = out_path.filter(|_| !items.is_empty()) else { return die("-create-xcframework needs at least one -framework or -library and -output", 64) };
    if out_path.extension().is_none_or(|e| e != "xcframework") {
        return die("the -output path must end in .xcframework", 64);
    }
    if out_path.exists() {
        return die(&format!("the path does not point to a valid location: {} already exists", out_path.display()), 64);
    }
    std::fs::create_dir_all(&out_path)?;
    let mut libs: Vec<serde_json::Value> = vec![];
    for it in &items {
        let src = PathBuf::from(it.path.to_string_lossy().trim_end_matches('/'));
        let rel_bin = if it.library { String::new() } else { framework_binary(&src)? };
        let binary = if rel_bin.is_empty() { src.clone() } else { src.join(&rel_bin) };
        let arch_list = archs(&binary)?;
        let (plat, variant) = platform(&binary, &arch_list[0])?;
        let ident = format!("{plat}-{}{}", arch_list.join("_"), variant.as_ref().map(|v| format!("-{v}")).unwrap_or_default());
        if libs.iter().any(|l| l["LibraryIdentifier"] == ident.as_str()) {
            return die(&format!("both {} and another item represent two equivalent library definitions ({ident})", src.display()), 64);
        }
        let dest = out_path.join(&ident);
        std::fs::create_dir_all(&dest)?;
        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        copy_tree(&src, &dest.join(&name), false)?;
        let bin = if rel_bin.is_empty() { name.clone() } else { format!("{name}/{rel_bin}") };
        let mut lib = json!({"LibraryIdentifier": ident, "LibraryPath": name, "SupportedArchitectures": arch_list, "SupportedPlatform": plat, "BinaryPath": bin});
        if let Some(v) = variant {
            lib["SupportedPlatformVariant"] = v.into();
        }
        if let Some(h) = &it.headers {
            copy_tree(h, &dest.join("Headers"), false)?;
            lib["HeadersPath"] = "Headers".into();
        }
        for sym in &it.symbols {
            let s = sym.to_string_lossy();
            let (sub, key) = if s.ends_with(".dSYM") {
                ("dSYMs", "DebugSymbolsPath")
            } else if s.ends_with(".bcsymbolmap") {
                ("BCSymbolMaps", "BitcodeSymbolMapsPath")
            } else {
                return die(&format!("{s}: debug symbols must be a .dSYM or a .bcsymbolmap"), 64);
            };
            std::fs::create_dir_all(dest.join(sub))?;
            copy_tree(sym, &dest.join(sub).join(sym.file_name().unwrap()), false)?;
            if lib.get(key).is_none() {
                lib[key] = sub.into();
            }
        }
        libs.push(lib);
    }
    libs.sort_by(|a, b| a["LibraryIdentifier"].as_str().cmp(&b["LibraryIdentifier"].as_str()));
    let info = json!({"AvailableLibraries": libs, "CFBundlePackageType": "XFWK", "XCFrameworkFormatVersion": "1.0"});
    #[cfg(unix)]
    super::xctestrun::write_json(&out_path.join("Info.plist"), &info).context("Info.plist")?;
    #[cfg(not(unix))]
    {
        let v: Value = serde_json::from_value(info).context("Info.plist")?;
        crate::dev::sorted_plist(v).to_file_xml(&out_path.join("Info.plist")).context("Info.plist")?;
    }
    out(&format!("xcframework successfully written out to: {}", out_path.display()));
    Ok(0)
}
