//! `validate`: an .ipa checked offline against what App Store Connect rejects at upload. One `ok  ` / `FAIL` line per
//! check, then "N/M checks passed"; any FAIL exits 1.
use super::{car, crypto, dict, sign};
use anyhow::{Context, Result};
use plist::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const REQUIRED: &str = "CFBundleIdentifier CFBundleExecutable CFBundleName CFBundleShortVersionString CFBundleVersion CFBundlePackageType \
    CFBundleSupportedPlatforms CFBundleInfoDictionaryVersion MinimumOSVersion UIDeviceFamily UIRequiredDeviceCapabilities CFBundleIcons DTCompiler \
    DTPlatformBuild DTPlatformName DTPlatformVersion DTSDKBuild DTSDKName DTXcode DTXcodeBuild";

/// Protocol descriptors a binary imports when it declares an AppIntent, AppEntity, AppEnum or EntityQuery
const APP_INTENTS_SYMBOLS: [&[u8]; 4] = [b"_$s10AppIntents0A6IntentMp", b"_$s10AppIntents0A6EntityMp", b"_$s10AppIntents0A4EnumMp", b"_$s10AppIntents11EntityQueryMp"];

struct Checks {
    results: Vec<bool>,
}

impl Checks {
    fn check(&mut self, ok: bool, msg: impl AsRef<str>) -> bool {
        self.results.push(ok);
        println!("{} {}", if ok { "ok  " } else { "FAIL" }, msg.as_ref());
        ok
    }
}

/// A Python-style list of strings: ['a', 'b']
fn pylist<S: AsRef<str>>(v: &[S]) -> String {
    format!("[{}]", v.iter().map(|s| format!("'{}'", s.as_ref())).collect::<Vec<_>>().join(", "))
}

fn s<'a>(d: &'a plist::Dictionary, k: &str) -> &'a str {
    d.get(k).and_then(Value::as_string).unwrap_or_default()
}

/// A plist value as Python printed it in the messages
fn show(v: Option<&Value>) -> String {
    match v {
        None => "None".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Array(a)) => format!("[{}]", a.iter().map(|x| if let Value::String(s) = x { format!("'{s}'") } else { show(Some(x)) }).collect::<Vec<_>>().join(", ")),
        Some(v) => format!("{v:?}"),
    }
}

fn version(raw: u32) -> (u32, u32, u32) {
    (raw >> 16, (raw >> 8) & 0xff, raw & 0xff)
}

fn tuple(v: Option<(u32, u32, u32)>) -> String {
    v.map_or("None".into(), |(a, b, c)| format!("({a}, {b}, {c})"))
}

fn version_tuple(s: &str) -> (u32, u32, u32) {
    let mut p: Vec<u32> = s.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    p.resize(3, 0);
    (p[0], p[1], p[2])
}

/// Every regular file under D, relative
fn rel_files(d: &Path) -> Vec<String> {
    super::files(d).into_iter().map(|f| f.strip_prefix(d).unwrap().to_string_lossy().into_owned()).collect()
}

fn loads_app_intents(d: &[u8]) -> bool {
    super::stamp::load_commands(d)
        .into_iter()
        .any(|(off, cmd, size)| cmd != 0xD && super::stamp::DYLIB_COMMANDS.contains(&cmd) && memchr::memmem::find(super::stamp::dylib_name(d, off, size), b"/AppIntents.framework/").is_some())
}

/// Xcode writes Metadata.appintents for a bundle that links AppIntents and declares App Intents types
fn app_intents(c: &mut Checks, bundle: &Path, exe: &Path) {
    let Ok(d) = std::fs::read(exe) else { return };
    if !loads_app_intents(&d) {
        return;
    }
    let meta = bundle.join("Metadata.appintents");
    if APP_INTENTS_SYMBOLS.iter().any(|s| memchr::memmem::find(&d, s).is_some()) || meta.exists() {
        c.check(
            meta.join("extract.actionsdata").is_file() && meta.join("version.json").is_file(),
            format!("{} declares App Intents types and has Metadata.appintents/extract.actionsdata + version.json", bundle.file_name().unwrap().to_string_lossy()),
        );
    }
}

/// (width, height) of every CSI header in an Assets.car
fn car_sizes(d: &[u8]) -> BTreeSet<(u32, u32)> {
    memchr::memmem::find_iter(d, b"ISTC").filter_map(|i| Some((u32::from_le_bytes(d.get(i + 12..i + 16)?.try_into().ok()?), u32::from_le_bytes(d.get(i + 16..i + 20)?.try_into().ok()?)))).collect()
}

fn rcodesign_out(rc: &Path, args: &[&str], f: &Path) -> Result<(bool, Vec<u8>, String)> {
    let o = Command::new(rc).args(args).arg(f).output()?;
    Ok((o.status.success(), o.stdout, String::from_utf8_lossy(&o.stderr).into_owned()))
}

/// Pre-runs `rcodesign verify` concurrently across frameworks, app executable, and extensions
/// (up to `min(len, nproc, 8)` workers) so validation output order stays identical while overlapping
/// signature verification (#245).
fn verify_executables_parallel(app: &Path, rc: &Path) -> Result<std::collections::HashMap<PathBuf, (bool, String)>> {
    let mut targets: Vec<PathBuf> = vec![];
    for fw in super::glob_dir(&app.join("Frameworks"), "", ".framework") {
        let fi = dict(&fw.join("Info.plist")).unwrap_or_default();
        if s(&fi, "CFBundlePackageType") == "FMWK" {
            let fexe = fw.join(s(&fi, "CFBundleExecutable"));
            if fexe.is_file() {
                targets.push(fexe);
            }
        }
    }
    if app.join("embedded.mobileprovision").exists() {
        if let Ok(info) = dict(&app.join("Info.plist")) {
            let exe = app.join(s(&info, "CFBundleExecutable"));
            if exe.is_file() {
                targets.push(exe);
            }
        }
    }
    for appex in super::glob_dir(&app.join("PlugIns"), "", ".appex") {
        if appex.join("embedded.mobileprovision").exists() {
            if let Ok(a) = dict(&appex.join("Info.plist")) {
                let exe = appex.join(s(&a, "CFBundleExecutable"));
                if exe.is_file() {
                    targets.push(exe);
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    targets.retain(|p| seen.insert(p.clone()));
    let mut verified = std::collections::HashMap::with_capacity(targets.len());
    if targets.len() <= 1 {
        for t in targets {
            let (ok, _, err) = rcodesign_out(rc, &["verify"], &t)?;
            verified.insert(t, (ok, err));
        }
        return Ok(verified);
    }
    let workers = targets
        .len()
        .min(std::thread::available_parallelism().map_or(4, |n| n.get()))
        .min(8);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out: std::sync::Mutex<Vec<Option<Result<(PathBuf, bool, String)>>>> = std::sync::Mutex::new((0..targets.len()).map(|_| None).collect());
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(t) = targets.get(i) else { break };
                let r = rcodesign_out(rc, &["verify"], t).map(|(ok, _, err)| (t.clone(), ok, err));
                out.lock().unwrap()[i] = Some(r);
            });
        }
    });
    for entry in out.into_inner().unwrap().into_iter().flatten() {
        let (path, ok, err) = entry?;
        verified.insert(path, (ok, err));
    }
    Ok(verified)
}

/// What one bundle's signature is checked against: its profile's team, grants and certificates
struct Signed<'a> {
    rc: &'a Path,
    root: &'a Path,
    exe: &'a Path,
    prov: &'a plist::Dictionary,
    team: &'a str,
    app_id: &'a str,
    /// "" for the app, "appex X.appex: " for an extension
    label: String,
    verified: &'a std::collections::HashMap<PathBuf, (bool, String)>,
}

fn seals(c: &mut Checks, g: &Signed) -> Result<()> {
    let granted = g.prov.get("Entitlements").and_then(Value::as_dictionary).cloned().unwrap_or_default();
    let (ok, err) = match g.verified.get(g.exe) {
        Some((ok, err)) => (*ok, err.clone()),
        None => {
            let (ok, _, err) = rcodesign_out(g.rc, &["verify"], g.exe)?;
            (ok, err)
        }
    };
    let name = g.exe.file_name().unwrap().to_string_lossy();
    let tail: String = err.trim().chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect();
    c.check(ok, format!("{}rcodesign verify {name}{}", g.label, if ok { String::new() } else { format!(": {tail}") }));
    let (_, cd, _) = rcodesign_out(g.rc, &["extract", "code-directory"], g.exe)?;
    let cd = String::from_utf8_lossy(&cd);
    let cd_team = regex_lite::Regex::new(r#"team_name: Some\(\s*"([^"]*)""#).unwrap().captures(&cd).map(|m| m[1].to_string());
    if g.label.is_empty() {
        c.check(cd_team.as_deref() == Some(g.team), format!("CodeDirectory team id {} matches the profile", cd_team.as_deref().unwrap_or("None")));
    } else {
        c.check(cd_team.as_deref() == Some(g.team), format!("{}CodeDirectory team id matches profile", g.label));
    }
    let slots: std::collections::BTreeMap<String, String> =
        regex_lite::Regex::new(r"(Info|Resources) \(\d\): ([0-9a-f]{64})").unwrap().captures_iter(&cd).map(|m| (m[1].to_string(), m[2].to_string())).collect();
    let hex = |b: &[u8]| format!("{:x}", Sha256::digest(b));
    let seal = g.root.join("_CodeSignature/CodeResources");
    c.check(slots.get("Info") == std::fs::read(g.root.join("Info.plist")).ok().map(|b| hex(&b)).as_ref(), format!("{}Info.plist matches its sealed hash", g.label));
    let seal_bytes = std::fs::read(&seal).ok();
    c.check(seal_bytes.is_some() && slots.get("Resources") == seal_bytes.as_ref().map(|b| hex(b)).as_ref(), format!("{}_CodeSignature/CodeResources matches its sealed hash", g.label));
    let files2 = seal_bytes.and_then(|b| plist::from_bytes::<plist::Dictionary>(&b).ok()).and_then(|d| d.get("files2")?.as_dictionary().cloned()).unwrap_or_default();
    let mut changed = vec![];
    for (p, v) in &files2 {
        if v.as_dictionary().is_some_and(|d| d.get("optional").and_then(Value::as_boolean) == Some(true)) {
            continue;
        }
        let want = match v {
            Value::Dictionary(d) => d.get("hash2").and_then(Value::as_data),
            v => v.as_data(),
        };
        let f = g.root.join(p);
        if !f.is_file() || want != std::fs::read(&f).ok().map(|b| Sha256::digest(&b).to_vec()).as_deref() {
            changed.push(p.clone());
        }
    }
    let exe_rel = g.exe.strip_prefix(g.root).unwrap().to_string_lossy().into_owned();
    let unsealed: Vec<String> =
        rel_files(g.root).into_iter().filter(|r| !files2.contains_key(r) && *r != exe_rel && r != "Info.plist" && r != "PkgInfo" && !r.starts_with("_CodeSignature/")).collect();
    let detail = format!(
        "{}{}",
        if changed.is_empty() { String::new() } else { format!("; changed {}", pylist(&changed)) },
        if unsealed.is_empty() { String::new() } else { format!("; unsealed {}", pylist(&unsealed)) }
    );
    c.check(changed.is_empty() && unsealed.is_empty(), format!("{}{}{detail}", g.label, if g.label.is_empty() { "every bundle file is sealed with a matching hash" } else { "every file is sealed" }));
    let (_, raw, _) = rcodesign_out(g.rc, &["extract", "signature-raw"], g.exe)?;
    let ent: plist::Dictionary = memchr::memmem::find(&raw, b"\xfa\xde\x71\x71")
        .and_then(|i| {
            let len = u32::from_be_bytes(raw.get(i + 4..i + 8)?.try_into().ok()?) as usize;
            plist::from_bytes(raw.get(i + 8..i + len)?).ok()
        })
        .unwrap_or_default();
    let app_id = s(&ent, "application-identifier");
    let matches = ent.get("application-identifier").and_then(Value::as_string) == Some(g.app_id) && ent.get("com.apple.developer.team-identifier").and_then(Value::as_string) == Some(g.team);
    c.check(
        matches,
        if g.label.is_empty() {
            format!("signed entitlements match the profile: {}", if ent.contains_key("application-identifier") { app_id } else { "None" })
        } else {
            format!("{}signed entitlements match its profile", g.label)
        },
    );
    c.check(ent.get("get-task-allow").and_then(Value::as_boolean) == Some(false), format!("{}signed get-task-allow is false", g.label));
    let extra: Vec<&String> = ent.keys().filter(|k| !granted.contains_key(k)).collect();
    let extra_s = format!("{{{}}}", extra.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(", "));
    c.check(
        extra.is_empty(),
        format!(
            "{}signed entitlements are a subset of {}{}",
            g.label,
            if g.label.is_empty() { "the profile" } else { "its profile" },
            if extra.is_empty() { String::new() } else { format!(": extra {extra_s}") }
        ),
    );
    if let Some(d) = ent.get(sign::DOMAINS) {
        c.check(sign::domains_allowed(d, granted.get(sign::DOMAINS).unwrap_or(&Value::Array(vec![]))), format!("{}signed Associated Domains match the profile grant", g.label));
    }
    if g.label.is_empty() && std::env::var_os("ASC_ENTITLEMENTS_PATH").is_some_and(|p| !p.is_empty()) {
        c.check(ent.get(sign::DOMAINS).cloned().unwrap_or(Value::Array(vec![])) == Value::Array(sign::requested_domains()?), "signed Associated Domains match the app request");
        let (aps, siwa) = sign::requested_capabilities()?;
        if aps.is_some() {
            let g_aps = granted.get(sign::APS).and_then(Value::as_string);
            c.check(g_aps.is_some_and(|a| a == "development" || a == "production") && ent.get(sign::APS).and_then(Value::as_string) == g_aps, "signed aps-environment matches the profile grant");
        }
        if siwa {
            c.check(ent.get(sign::SIWA) == Some(&Value::Array(vec!["Default".into()])) && sign::siwa_granted(granted.get(sign::SIWA)), "signed Sign in with Apple matches the app request");
        }
    }
    let (_, pem, _) = rcodesign_out(g.rc, &["extract", "cms-pem"], g.exe)?;
    let signers = crypto::cms_certificates(&pem).unwrap_or_default();
    let devs: Vec<&[u8]> = g.prov.get("DeveloperCertificates").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_data).collect();
    c.check(signers.iter().any(|s| devs.contains(&s.as_slice())), format!("{}signing certificate is one of the profile's DeveloperCertificates", g.label));
    Ok(())
}

fn profile_of(c: &mut Checks, bundle: &Path, label: &str) -> Result<Option<plist::Dictionary>> {
    let p = bundle.join("embedded.mobileprovision");
    if !c.check(p.exists(), format!("{label}embedded.mobileprovision present")) {
        return Ok(None);
    }
    Ok(Some(crypto::profile_payload(&std::fs::read(&p)?)?))
}

fn app_store_profile(p: &plist::Dictionary) -> bool {
    !p.contains_key("ProvisionedDevices") && p.get("ProvisionsAllDevices").and_then(Value::as_boolean) != Some(true)
}

fn check_app(c: &mut Checks, app: &Path, rc: &Path) -> Result<()> {
    let verified = verify_executables_parallel(app, rc)?;
    let nested: Vec<String> =
        super::glob_dir(&app.join("PlugIns"), "", ".appex").into_iter().filter(|a| a.join("Frameworks").exists()).map(|a| a.file_name().unwrap().to_string_lossy().into_owned()).collect();
    c.check(nested.is_empty(), format!("app extensions carry no Frameworks/ (ITMS-90206){}", if nested.is_empty() { String::new() } else { format!(": {}", nested.join(", ")) }));
    let loose: Vec<String> = super::glob_dir(&app.join("Frameworks"), "", ".dylib").iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    c.check(loose.is_empty(), format!("no loose dylibs in Frameworks/ (ITMS-90426){}", if loose.is_empty() { String::new() } else { format!(": {}", loose.join(", ")) }));
    for fw in super::glob_dir(&app.join("Frameworks"), "", ".framework") {
        let fi = dict(&fw.join("Info.plist")).unwrap_or_default();
        let fexe = fw.join(s(&fi, "CFBundleExecutable"));
        let sig_ok = match verified.get(&fexe) {
            Some((ok, _)) => *ok,
            None => fexe.is_file() && rcodesign_out(rc, &["verify"], &fexe)?.0,
        };
        let ok = s(&fi, "CFBundlePackageType") == "FMWK" && fexe.is_file() && sig_ok;
        c.check(ok, format!("framework {}: FMWK Info.plist, signed executable", fw.file_name().unwrap().to_string_lossy()));
    }

    let info = dict(&app.join("Info.plist"))?;
    let missing: Vec<&str> = REQUIRED.split_whitespace().filter(|k| !info.contains_key(k)).collect();
    c.check(missing.is_empty(), format!("Info.plist has the required keys{}", if missing.is_empty() { String::new() } else { format!(": missing {}", missing.join(", ")) }));
    let mut unresolved = vec![];
    for p in super::files(app).into_iter().filter(|p| p.file_name().is_some_and(|n| n == "Info.plist")) {
        for w in crate::dev::build::xtool::placeholders(&Value::from_file(&p)?) {
            unresolved.push(format!("{}:{}", p.strip_prefix(app).unwrap().display(), if w.is_empty() { "/" } else { &w }));
        }
    }
    c.check(unresolved.is_empty(), format!("Info.plists have no unresolved $(...) placeholders{}", if unresolved.is_empty() { String::new() } else { format!(": {}", unresolved.join("; ")) }));
    let number = regex_lite::Regex::new(r"^\d+(\.\d+){0,2}$").unwrap();
    let (short, build) = (s(&info, "CFBundleShortVersionString"), s(&info, "CFBundleVersion"));
    c.check(number.is_match(short), format!("CFBundleShortVersionString '{short}' is up to three integers"));
    c.check(number.is_match(build), format!("CFBundleVersion '{build}' is up to three integers"));
    c.check(s(&info, "CFBundlePackageType") == "APPL", "CFBundlePackageType is APPL");
    c.check(info.get("CFBundleSupportedPlatforms") == Some(&Value::Array(vec!["iPhoneOS".into()])), "CFBundleSupportedPlatforms is [iPhoneOS]");
    c.check(s(&info, "DTPlatformName") == "iphoneos" && s(&info, "DTSDKName").starts_with("iphoneos"), format!("built against the device SDK: {}", show(info.get("DTSDKName"))));
    let dtx = s(&info, "DTXcode");
    c.check(!dtx.is_empty() && dtx.bytes().all(|b| b.is_ascii_digit()), format!("DTXcode {} / {}", show(info.get("DTXcode")), show(info.get("DTXcodeBuild"))));
    c.check(info.contains_key("UILaunchScreen") || info.contains_key("UILaunchStoryboardName"), "launch screen declared");
    let boards: BTreeSet<&str> = info.iter().filter(|(k, _)| k.split('~').next() == Some("UIMainStoryboardFile")).filter_map(|(_, v)| v.as_string()).collect();
    let all = rel_dirs(app);
    for name in boards {
        let ok = all.iter().any(|p| {
            [format!("{name}.storyboardc"), format!("{name}~iphone.storyboardc"), format!("{name}~ipad.storyboardc")]
                .iter()
                .any(|n| p.ends_with(n.as_str()) && (p.len() == n.len() || p.as_bytes()[p.len() - n.len() - 1] == b'/'))
        });
        c.check(ok, format!("UIMainStoryboardFile '{name}' is compiled in the bundle (ITMS-90029)"));
    }
    let families: Vec<i64> = info.get("UIDeviceFamily").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_signed_integer()).collect();
    c.check(
        !families.is_empty() && families.iter().all(|f| *f == 1 || *f == 2),
        format!("UIDeviceFamily {} has only iPhone/iPad (ITMS-90100)", show(info.get("UIDeviceFamily").or(Some(&Value::Array(vec![]))))),
    );
    let ipad = families.contains(&2);
    if ipad && info.get("UIRequiresFullScreen").and_then(Value::as_boolean) != Some(true) {
        let o: BTreeSet<&str> = info.get("UISupportedInterfaceOrientations~ipad").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_string).collect();
        let all4 =
            ["UIInterfaceOrientationPortrait", "UIInterfaceOrientationPortraitUpsideDown", "UIInterfaceOrientationLandscapeLeft", "UIInterfaceOrientationLandscapeRight"].iter().all(|x| o.contains(x));
        c.check(all4, "iPad multitasking: all four iPad orientations declared");
    }

    // the executable
    let exe = app.join(s(&info, "CFBundleExecutable"));
    let d = std::fs::read(&exe).ok().filter(|_| exe.is_file());
    let header = d.as_deref().filter(|d| d.starts_with(b"\xcf\xfa\xed\xfe") && d.len() >= 32);
    if c.check(header.is_some(), format!("executable {} is a thin 64-bit Mach-O", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())) {
        let d = header.unwrap();
        let w = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
        c.check(w(4) == 0x0100000C && w(12) == 2, "arm64 MH_EXECUTE");
        c.check(w(24) & 0x200000 != 0, "position independent (MH_PIE)");
        let (mut minos, mut sdk, mut signed) = (None, None, false);
        for (off, cmd, _) in super::stamp::load_commands(d) {
            if cmd == 0x32 && w(off + 8) == 2 {
                minos = Some(version(w(off + 12)));
                sdk = Some(version(w(off + 16)));
            } else if cmd == 0x1D {
                signed = true;
            }
        }
        let min_plist = s(&info, "MinimumOSVersion");
        c.check(
            minos.is_some_and(|m| m <= version_tuple(if min_plist.is_empty() { "0" } else { min_plist })),
            format!("LC_BUILD_VERSION iOS minos {} <= MinimumOSVersion {}", tuple(minos), show(info.get("MinimumOSVersion"))),
        );
        c.check(sdk.is_some_and(|s| s >= (26, 0, 0)), format!("LC_BUILD_VERSION sdk {} is iOS 26 or later (ITMS-90725)", tuple(sdk)));
        c.check(signed, "LC_CODE_SIGNATURE present");
    }
    app_intents(c, app, &exe);

    // assets
    let car_p = app.join("Assets.car");
    let sizes = std::fs::read(&car_p).map(|d| car_sizes(&d)).unwrap_or_default();
    c.check(car_p.exists(), format!("Assets.car present ({} rendition sizes)", sizes.len()));
    for cf in super::files(app).into_iter().filter(|p| p.extension().is_some_and(|e| e == "car")) {
        let problems = car::check_car(&std::fs::read(&cf)?);
        c.check(
            problems.is_empty(),
            format!("{} structural check {}", cf.strip_prefix(app).unwrap().display(), if problems.is_empty() { "passed".into() } else { format!("failed: {}", problems.join("; ")) }),
        );
    }
    // actool 27 stores only the 1024 icon for a single-size AppIcon; a multi-size set must then be complete
    let mut needed = vec![((1024, 1024), "App Store 1024")];
    if [(120, 120), (180, 180), (152, 152), (167, 167)].iter().any(|s| sizes.contains(s)) {
        needed.push(((120, 120), "iPhone 60@2x"));
        if ipad {
            needed.extend([((152, 152), "iPad 76@2x"), ((167, 167), "iPad Pro 83.5@2x")]);
        }
    }
    for ((w, h), label) in needed {
        c.check(sizes.contains(&(w, h)), format!("Assets.car has the {label} icon ({w}x{h})"));
    }
    let primary = info.get("CFBundleIcons").and_then(|v| v.as_dictionary()?.get("CFBundlePrimaryIcon")?.as_dictionary()).cloned().unwrap_or_default();
    c.check(!s(&primary, "CFBundleIconName").is_empty(), "CFBundleIcons names the primary icon (CFBundleIconName)");
    let marketing = app.join(format!("{}1024x1024.png", primary.get("CFBundleIconName").and_then(Value::as_string).unwrap_or("AppIcon")));
    if let Ok(d) = std::fs::read(&marketing) {
        c.check(d.len() >= 26 && !(d[25] == 4 || d[25] == 6), "App Store icon has no alpha channel");
    }
    let top: Vec<String> = crate::dev::project::entries(app).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    for stem in primary.get("CFBundleIconFiles").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_string) {
        c.check(top.iter().any(|n| n.starts_with(stem) && n.ends_with(".png")), format!("declared icon file {stem}*.png is in the bundle"));
    }

    // the profile and the signature
    if let Some(prov) = profile_of(c, app, "")? {
        let team = profile_team_or_empty(&prov);
        let app_id = prov.get("Entitlements").and_then(|e| e.as_dictionary()?.get("application-identifier")?.as_string()).unwrap_or_default().to_string();
        let ident = s(&info, "CFBundleIdentifier");
        c.check(app_id == format!("{team}.{ident}") || app_id == format!("{team}.*"), format!("profile app id {app_id} covers {}", show(info.get("CFBundleIdentifier"))));
        c.check(app_store_profile(&prov), "App Store profile (no device list, not enterprise)");
        let gta = prov.get("Entitlements").and_then(|e| e.as_dictionary()?.get("get-task-allow")?.as_boolean());
        c.check(gta == Some(false), "profile get-task-allow is false");
        let exp = prov.get("ExpirationDate").and_then(Value::as_date).context("the profile has no ExpirationDate")?;
        c.check(std::time::SystemTime::from(exp) > std::time::SystemTime::now(), format!("profile valid until {}", &exp.to_xml_format()[..10]));
        if s(&prov, "TeamName") == "omarchy-apple-dev TEST" {
            println!("note TEST identity: structure only; Apple rejects this signature");
        }
        seals(c, &Signed { rc, root: app, exe: &exe, prov: &prov, team: &team, app_id: &app_id, label: String::new(), verified: &verified })?;
    }

    for appex in super::glob_dir(&app.join("PlugIns"), "", ".appex") {
        check_appex(c, &info, &appex, rc, &verified)?;
    }
    Ok(())
}

fn profile_team_or_empty(p: &plist::Dictionary) -> String {
    sign::profile_team(p).unwrap_or_default().to_string()
}

/// Every directory under D, relative
fn rel_dirs(d: &Path) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![d.to_path_buf()];
    while let Some(x) = stack.pop() {
        for e in crate::dev::project::entries(&x) {
            if e.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                out.push(e.strip_prefix(d).unwrap().to_string_lossy().into_owned());
                stack.push(e);
            }
        }
    }
    out
}

fn check_appex(c: &mut Checks, info: &plist::Dictionary, appex: &Path, rc: &Path, verified: &std::collections::HashMap<PathBuf, (bool, String)>) -> Result<()> {
    let n = appex.file_name().unwrap().to_string_lossy().into_owned();
    let a = dict(&appex.join("Info.plist"))?;
    c.check(s(&a, "DTPlatformName") == "iphoneos" && a.get("DTXcode") == info.get("DTXcode"), format!("appex {n}: build-environment keys (ITMS-90507)"));
    c.check(
        a.get("CFBundleVersion") == info.get("CFBundleVersion") && a.get("CFBundleShortVersionString") == info.get("CFBundleShortVersionString"),
        format!("appex {n}: versions match the app (ITMS-90473)"),
    );
    c.check(
        a.get("UIRequiredDeviceCapabilities").and_then(Value::as_array).is_some_and(|v| v.iter().any(|x| x.as_string() == Some("arm64"))),
        format!("appex {n}: UIRequiredDeviceCapabilities has arm64 (ITMS-90502)"),
    );
    let ext = a.get("NSExtension").and_then(Value::as_dictionary).cloned().unwrap_or_default();
    if let Some(board) = ext.get("NSExtensionMainStoryboard").and_then(Value::as_string).filter(|b| !b.is_empty()) {
        let want = format!("{board}.storyboardc");
        let ok = rel_dirs(appex).iter().any(|p| p == &want || p.ends_with(&format!("/{want}")));
        c.check(ok, format!("appex {n}: NSExtensionMainStoryboard '{board}' is compiled in it (ITMS-90357)"));
    }
    if let Some(js) = ext.get("NSExtensionAttributes").and_then(|v| v.as_dictionary()?.get("NSExtensionJavaScriptPreprocessingFile")?.as_string()).filter(|j| !j.is_empty()) {
        c.check(appex.join(format!("{js}.js")).is_file(), format!("appex {n}: NSExtensionJavaScriptPreprocessingFile {js}.js at its root (ITMS-90362)"));
    }
    let exe = appex.join(s(&a, "CFBundleExecutable"));
    app_intents(c, appex, &exe);
    let label = format!("appex {n}: ");
    let Some(prov) = profile_of(c, appex, &label)? else { return Ok(()) };
    let team = profile_team_or_empty(&prov);
    let app_id = prov.get("Entitlements").and_then(|e| e.as_dictionary()?.get("application-identifier")?.as_string()).unwrap_or_default().to_string();
    c.check(app_store_profile(&prov), format!("appex {n}: App Store profile"));
    let ident = s(&a, "CFBundleIdentifier");
    c.check(app_id == format!("{team}.{ident}") || app_id == format!("{team}.*"), format!("appex {n}: profile app id {app_id} covers {}", show(a.get("CFBundleIdentifier"))));
    seals(c, &Signed { rc, root: appex, exe: &exe, prov: &prov, team: &team, app_id: &app_id, label, verified })
}

/// Validates IPA; the exit status: 0 when every check passed, else 1
pub fn validate(ipa: &Path) -> Result<i32> {
    let rc = sign::rcodesign()?;
    let mut c = Checks { results: vec![] };
    let mut z = zip::ZipArchive::new(std::fs::File::open(ipa).with_context(|| ipa.display().to_string())?)?;
    let names: Vec<String> = z.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).collect();
    let apps: Vec<&str> = names.iter().filter(|n| n.matches('/').count() >= 2).map(|n| n.split('/').nth(1).unwrap()).filter(|a| a.ends_with(".app")).collect::<BTreeSet<_>>().into_iter().collect();
    c.check(names.iter().all(|n| n.starts_with("Payload/")), "every entry is under Payload/");
    c.check(!names.iter().any(|n| n.contains("__MACOSX") || n.ends_with(".DS_Store")), "no __MACOSX or .DS_Store");
    if !c.check(apps.len() == 1, format!("exactly one app bundle in Payload/: {}", pylist(&apps))) {
        return Ok(1);
    }
    let tmp = crate::dev::setup::pods::tempdir(&std::env::temp_dir(), &format!("x86sim-validate.{}", sign::uuid4()))?;
    z.extract(&tmp.0)?;
    check_app(&mut c, &tmp.0.join("Payload").join(apps[0]), &rc)?;
    let failed = c.results.iter().filter(|r| !**r).count();
    println!("{}/{} checks passed", c.results.len() - failed, c.results.len());
    Ok(if failed > 0 { 1 } else { 0 })
}
