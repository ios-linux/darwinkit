//! `x86sim dev ship`: an xtool project's App Store .ipa, signed and validated offline, optionally uploaded to
//! TestFlight; a device build (`--device`) or a simulator one (`--simulator`), or an .xcarchive beside the .ipa. The
//! fork's ship.sh steps 4-9 and its tools (asc.py, appintentsmeta.py, xcarchive, car_check.py, fill-team-prefix.py,
//! provision-dev.py, sign-dev.sh), in-process; rcodesign and xtool stay external.
//!
//! For ship-mac (macOS apps) the pieces are platform-neutral: crypto (keys, certificates, CMS, ES256), asc::Api (the
//! App Store Connect client: call/list, certificates, bundle ids, capabilities, upload, publish), sign (identities,
//! install_all, export options, the team-prefix fill, rcodesign), appintents::run, archive::write, car::check_car.
//! iOS-only: stamp (iPhoneOS keys), validate (App Store iOS rules), the profile kinds asc asks for.
pub mod appintents;
pub mod archive;
pub mod asc;
pub mod car;
pub mod crypto;
pub mod sign;
pub mod stamp;
pub mod validate;

use super::build::xtool;
use super::project::{entries, env_file, env_setting};
use anyhow::{ensure, Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Parser, Debug)]
#[command(name = "x86sim dev ship", args_override_self = true, args_conflicts_with_subcommands = true)]
/// Build the xtool project's App Store .ipa, sign it (TEST identity unless ASC_KEY_ID is set), validate it offline;
/// --upload sends it to TestFlight. Env: ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH, BUILD_NUMBER, TRIPLE, CONFIGURATION,
/// XCODE_VERSION / XCODE_BUILD, SSU_RESOURCES, DSYMS_DIR, APP_GROUPS, ASC_ENTITLEMENTS_PATH, ASC_EXPORT_OPTIONS
struct Args {
    /// then upload to App Store Connect (needs ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH and the app record)
    #[arg(long)]
    upload: bool,
    /// also an .xcarchive (default: xtool/<App>.xcarchive) for Xcode's Organizer and altool
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "PATH", conflicts_with_all = ["device", "simulator"])]
    xcarchive: Option<String>,
    /// a device build: the app laid out as Xcode does, the team-prefix filled with TEAMID, the SDK stamped; no
    /// signing (`xtool install` signs)
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "TEAMID", conflicts_with_all = ["upload", "simulator"])]
    device: Option<String>,
    /// the same layout built for a simulator (TRIPLE: a *-simulator one)
    #[arg(long, conflicts_with = "upload")]
    simulator: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// The App Store build-environment keys, SDK version and junk fixes, on a built .app
    Stamp { app: PathBuf, build_number: String },
    /// The SDK version in every LC_BUILD_VERSION (device installs)
    StampSdk { app: PathBuf },
    /// SwiftPM's Frameworks/lib*.dylib as frameworks
    Frameworks { app: PathBuf },
    /// The Apple Distribution identity through the API, installed into APP; entitlements and key links in OUT
    Identity { app: PathBuf, out: PathBuf },
    /// An identity and profile made elsewhere (ASC_SIGNING_KEY, ASC_SIGNING_CERT, ASC_PROFILE)
    GivenIdentity { app: PathBuf, out: PathBuf },
    /// The local TEST identity (Apple rejects it)
    TestIdentity { app: PathBuf, out: PathBuf },
    /// Check an .ipa offline against what App Store Connect rejects
    Validate { ipa: PathBuf },
    /// Upload an .ipa to App Store Connect (TestFlight)
    Upload { ipa: PathBuf },
    /// The uploaded build as a submittable release: version, build, What's New from a release_notes.json
    Publish { target: PathBuf, notes: PathBuf },
    /// An .app and its dSYMs as an .xcarchive
    Xcarchive(archive::Opts),
    /// App Intents metadata (Metadata.appintents) for a bundle, as Xcode writes it
    Appintents(appintents::Opts),
    /// Fill $(AppIdentifierPrefix) / $(TeamIdentifierPrefix) in bundles' (or xtool projects') Info.plists
    FillTeamPrefix {
        #[command(flatten)]
        source: sign::TeamSource,
        #[arg(required = true)]
        bundles: Vec<PathBuf>,
    },
    /// An iOS Development certificate and profiles through the API (ASC_KEY_ID, ...)
    ProvisionDev(asc::ProvisionDev),
    /// Sign an .app with the development identity and pack it as an .ipa
    SignDev {
        app: PathBuf,
        ipa: PathBuf,
        /// default: ~/.config/omarchy-apple-dev/development
        dev_dir: Option<PathBuf>,
    },
}

// --- helpers ---------------------------------------------------------------------------------------------------------

pub(crate) fn dict(p: &Path) -> Result<plist::Dictionary> {
    plist::Value::from_file(p).with_context(|| format!("reading {}", p.display()))?.into_dictionary().with_context(|| format!("{} is not a dictionary", p.display()))
}

pub(crate) use xtool::{write_binary, xml};

/// The entries of D named PREFIX*SUFFIX, sorted
pub(crate) fn glob_dir(d: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    entries(d).into_iter().filter(|p| p.file_name().is_some_and(|n| n.to_str().is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix) && n.len() >= prefix.len() + suffix.len()))).collect()
}

/// Every regular file under D (links not followed), sorted
pub(crate) fn files(d: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![d.to_path_buf()];
    while let Some(x) = stack.pop() {
        for e in entries(&x) {
            match e.symlink_metadata() {
                Ok(m) if m.is_dir() => stack.push(e),
                Ok(m) if m.is_file() => out.push(e),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

/// `cp -a --reflink=auto`: modes, links, and times kept; uses CoW reflinks when supported (#245).
pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    if Command::new("cp").args(["-a", "--reflink=auto"]).arg(from).arg(to).status().is_ok_and(|s| s.success()) {
        return Ok(());
    }
    super::setup::pods::sh(Command::new("cp").arg("-a").arg(from).arg(to))
}

pub(crate) fn make_writable(d: &Path) -> Result<()> {
    super::setup::pods::sh(Command::new("chmod").arg("-R").arg("u+w").arg(d))
}

/// Removes a tree, read-only parts too (SwiftPM's outputs are)
pub(crate) fn remove_tree(d: &Path) -> Result<()> {
    let _ = make_writable(d);
    std::fs::remove_dir_all(d).with_context(|| d.display().to_string())
}

/// STAGE/TOP packed as OUT (zip -ry: links kept as links, modes kept): an .ipa's Payload, ship-mac's .app
pub(crate) fn zip_tree(stage: &Path, top: &str, ipa: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(ipa);
    let mut z = zip::ZipWriter::new(std::fs::File::create(ipa).with_context(|| ipa.display().to_string())?);
    let mut stack = vec![stage.join(top)];
    let mut all = vec![];
    while let Some(d) = stack.pop() {
        all.push(d.clone());
        for e in entries(&d) {
            if e.symlink_metadata()?.is_dir() {
                stack.push(e);
            } else {
                all.push(e);
            }
        }
    }
    all.sort();
    for p in all {
        let rel = p.strip_prefix(stage)?.to_string_lossy().into_owned();
        let m = p.symlink_metadata()?;
        let o = zip::write::SimpleFileOptions::default().unix_permissions(m.permissions().mode() & 0o7777).large_file(m.len() >= u32::MAX as u64);
        if m.is_symlink() {
            z.add_symlink(rel, std::fs::read_link(&p)?.to_string_lossy(), o)?;
        } else if m.is_dir() {
            z.add_directory(format!("{rel}/"), o)?;
        } else {
            z.start_file(rel, o)?;
            std::io::copy(&mut std::fs::File::open(&p)?, &mut z)?;
        }
    }
    z.finish()?;
    Ok(())
}

// --- the pipelines ---------------------------------------------------------------------------------------------------

/// The newest SiriSSUKitModel resources setup kept beside an SDK cache, or SSU_RESOURCES
fn ssu_resources(env: &std::collections::HashMap<String, String>) -> Option<PathBuf> {
    if let Some(s) = env_setting(env, "SSU_RESOURCES") {
        return Some(s.into());
    }
    glob_dir(&super::home().join(".cache/xtool"), "darwin-", ".xtoolsdk.SiriSSUKitModel").into_iter().filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p))).max().map(|x| x.1)
}

/// Xcode's PRODUCT_MODULE_NAME for an executable name: a C99 identifier
fn module_name(exe: &str) -> String {
    let m: String = exe.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if m.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{m}")
    } else {
        m
    }
}

/// Step 5: Metadata.appintents for the app and each extension from swift-build's .swiftconstvalues
fn app_intents(d: &Path, app: &Path, env: &std::collections::HashMap<String, String>) -> Result<()> {
    let ssu = ssu_resources(env);
    let sdk_root = super::sdk_bundle().join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk");
    let inter = d.join(".build/out/Intermediates.noindex");
    let mut all = files(&inter);
    // the order find | sort gave (it orders the enums in the metadata)
    all.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    for b in stamp::bundles(app) {
        let info = dict(&b.join("Info.plist"))?;
        let s = |k: &str| info.get(k).and_then(plist::Value::as_string).unwrap_or_default().to_string();
        let exe = s("CFBundleExecutable");
        let tail = format!("/Release-iphoneos/{exe}-t.build/Objects-normal/arm64/");
        let consts: Vec<PathBuf> = all.iter().filter(|p| p.extension().is_some_and(|e| e == "swiftconstvalues") && p.to_string_lossy().contains(&tail)).cloned().collect();
        let xcbuild = s("DTXcodeBuild");
        let o = appintents::Opts {
            module_name: module_name(&exe),
            bundle_identifier: s("CFBundleIdentifier"),
            output: b.clone(),
            const_values: consts,
            binary_file: Some(b.join(&exe)),
            sdk_root: Some(sdk_root.clone()),
            xcode_version: if xcbuild.is_empty() { "27A266a".into() } else { xcbuild },
            ssu_resources: ssu.clone(),
            timestamp: Some(
                env_setting(env, "SOURCE_DATE_EPOCH").and_then(|s| s.parse().ok()).unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64),
            ),
            platform_family: "iOS".into(),
            ..Default::default()
        };
        appintents::run(&o)?.iter().for_each(|l| println!("{l}"));
    }
    Ok(())
}

/// dsymutil on each binary that has DWARF (when the build kept no .dSYM and DSYMS_DIR is unset), run in the project
/// D (the dSYM records the path it was given)
fn make_dsyms(d: &Path, app: &Path, out: &Path) -> Vec<PathBuf> {
    let Some(dsymutil) = super::which("dsymutil") else { return vec![] };
    let name = app.file_stem().unwrap().to_string_lossy().into_owned();
    let mut bins = vec![(app.join(&name), format!("{name}.app"))];
    for x in stamp::bundles(app).into_iter().skip(1).chain(glob_dir(&app.join("Frameworks"), "", ".framework")) {
        let stem = x.file_stem().unwrap().to_string_lossy().into_owned();
        bins.push((x.join(&stem), x.file_name().unwrap().to_string_lossy().into_owned()));
    }
    let mut v = vec![];
    for (bin, label) in bins {
        let dsym = out.join(format!("{label}.dSYM"));
        if !bin.is_file() {
            continue;
        }
        let mut c = super::command(&dsymutil);
        c.arg(bin.strip_prefix(d).unwrap_or(&bin)).arg("-o").arg(&dsym).current_dir(d);
        let ok = c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        if ok && !files(&dsym.join("Contents/Resources/DWARF")).is_empty() {
            v.push(dsym);
        } else {
            let _ = std::fs::remove_dir_all(&dsym);
        }
    }
    v
}

/// The default CFBundleVersion: UTC yyyymmddHHMM, always increasing
pub(crate) fn utc_stamp() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    crate::xctest::strftime(now as f64, "%Y%m%d%H%M", true)
}

fn ship(d: &Path, a: &Args) -> Result<i32> {
    let env = env_file(d);
    if a.upload {
        for k in ["ASC_KEY_ID", "ASC_ISSUER_ID", "ASC_KEY_PATH"] {
            ensure!(std::env::var_os(k).is_some_and(|v| !v.is_empty()), "--upload needs {k}{}", if k == "ASC_KEY_PATH" { " (the .p8 file)" } else { "" });
        }
    }
    let conf = env_setting(&env, "CONFIGURATION").unwrap_or_else(|| "release".into());
    let triple = env_setting(&env, "TRIPLE");
    if a.simulator {
        let t = triple.unwrap_or_else(|| "arm64-apple-ios-simulator".into());
        if !t.ends_with("-simulator") {
            return Err(crate::exit::fail(2, format!("--simulator needs a *-simulator TRIPLE (got {t})")));
        }
        let app = xtool::build_simulator(d, &t, &conf, &mut |l| println!("{l}"))?;
        println!("simulator app ready: {}", app.display());
        return Ok(0);
    }
    let mut out = |l: &str| println!("{l}");
    let app = xtool::build_bundle(d, triple.as_deref(), &conf, &mut out)?;
    if let Some(team) = &a.device {
        println!("== 4. Root-level resources");
        for t in stamp::bundles(&app) {
            xtool::root_resources(&t)?;
        }
        if !team.is_empty() {
            println!("== 5. Team prefix");
            ensure!(archive::is_team(team), "team id '{team}' is not a bare 10-character team id");
            sign::fill_team_prefix(std::slice::from_ref(&app), team)?;
        }
        println!("== 6. Placeholder check");
        xtool::check_placeholders(&app)?;
        println!("no unresolved $(...) placeholders in {}", app.display());
        println!("== 7. SDK stamp");
        println!("{}", stamp::stamp_sdk(&app)?);
        println!("device app ready: {}", app.display());
        println!("install with: xtool install {}", std::path::absolute(&app)?.display());
        return Ok(0);
    }

    println!("== 4. App Store Info.plist keys and frameworks");
    println!("{}", stamp::stamp(&app, &env_setting(&env, "BUILD_NUMBER").unwrap_or_else(utc_stamp))?);
    stamp::frameworks(&app)?.iter().for_each(|l| println!("{l}"));

    println!("== 5. App Intents metadata");
    app_intents(d, &app, &env)?;

    println!("== 6. Distribution identity and signature");
    let sign_dir = d.join("xtool/ship-signing");
    if std::env::var_os("ASC_KEY_ID").is_some_and(|v| !v.is_empty()) {
        sign::identity(&app, &sign_dir)?;
    } else {
        sign::test(&app, &sign_dir)?;
    }
    let team = dict(&sign_dir.join("entitlements.plist"))?.get("com.apple.developer.team-identifier").and_then(plist::Value::as_string).unwrap_or_default().to_string();
    // rcodesign --team-name wants the bare team id: a certificate name makes the app fail to exec on a device
    ensure!(archive::is_team(&team), "team id '{team}' is not a bare 10-character team id");
    // the team prefixes stay placeholders until the team is known; filled before the signature seals the plists
    sign::fill_team_prefix(std::slice::from_ref(&app), &team)?;
    sign::sign_app(&app, &sign_dir, &team)?;

    println!("== 7. Package");
    let name = app.file_stem().unwrap().to_string_lossy().into_owned();
    let ipa = std::path::absolute(d.join(format!("xtool/{name}.ipa")))?;
    let stage = super::setup::pods::tempdir(&std::env::temp_dir(), &format!("x86sim-ship.{}", sign::uuid4()))?;
    std::fs::create_dir(stage.0.join("Payload"))?;
    copy_tree(&app, &stage.0.join("Payload").join(app.file_name().unwrap()))?;
    zip_tree(&stage.0, "Payload", &ipa)?;
    println!("wrote {}", ipa.display());
    if let Some(x) = &a.xcarchive {
        let output = if x.is_empty() { std::path::absolute(d.join(format!("xtool/{name}.xcarchive")))? } else { std::path::absolute(x)? };
        let dsyms = match env_setting(&env, "DSYMS_DIR") {
            Some(s) => vec![PathBuf::from(s)],
            None => {
                let kept: Vec<PathBuf> = glob_dir(&d.join("xtool"), "", ".dSYM").into_iter().filter(|p| p.is_dir()).collect();
                if kept.is_empty() {
                    std::fs::create_dir_all(stage.0.join("dSYMs"))?;
                    make_dsyms(d, &app, &stage.0.join("dSYMs"))
                } else {
                    kept
                }
            }
        };
        println!("{}", archive::write(&archive::Opts { app, output: Some(output), dsyms, team: Some(team), ..Default::default() })?);
    }
    drop(make_writable(&stage.0));

    println!("== 8. Offline App Store validation");
    if validate::validate(&ipa)? != 0 {
        return Ok(1);
    }
    if a.upload {
        println!("== 9. Upload to App Store Connect");
        asc::upload(&ipa)?;
    }
    Ok(0)
}

/// `x86sim dev ship [DIR] ARGS`
pub fn main(dir: &Path, args: &[String]) -> Result<i32> {
    if args.first().map(String::as_str) == Some("symbols") {
        return crate::symbols::run(&args[1..]);
    }
    // a Flutter app's App Store build (a step on its own is ours for any app)
    if super::project(dir).is_ok_and(|p| p.kind == super::project::Kind::Flutter) && args.first().is_none_or(|a| a.starts_with('-')) {
        return super::flutter::ship_args(dir, args);
    }
    let a: Args = crate::exit::parse("x86sim dev ship", args)?;
    let Some(cmd) = a.cmd else { return ship(dir, &a) };
    let out = |r: Result<String>| r.map(|l| println!("{l}"));
    match cmd {
        Cmd::Stamp { app, build_number } => out(stamp::stamp(&app, &build_number))?,
        Cmd::StampSdk { app } => out(stamp::stamp_sdk(&app))?,
        Cmd::Frameworks { app } => stamp::frameworks(&app)?.iter().for_each(|l| println!("{l}")),
        Cmd::Identity { app, out } => sign::identity(&app, &out)?,
        Cmd::GivenIdentity { app, out } => sign::given(&app, &out)?,
        Cmd::TestIdentity { app, out } => sign::test(&app, &out)?,
        Cmd::Validate { ipa } => return validate::validate(&ipa),
        Cmd::Upload { ipa } => asc::upload(&ipa)?,
        Cmd::Publish { target, notes } => asc::publish(&target, &notes)?,
        Cmd::Xcarchive(o) => out(archive::write(&o))?,
        Cmd::Appintents(o) => appintents::run(&o)?.iter().for_each(|l| println!("{l}")),
        Cmd::FillTeamPrefix { source, bundles } => sign::fill_team_prefix(&bundles, &source.team()?)?,
        Cmd::ProvisionDev(p) => asc::provision_dev(&p)?,
        Cmd::SignDev { app, ipa, dev_dir } => sign::sign_dev(&app, &ipa, &dev_dir.unwrap_or_else(|| sign::config_dir("development")))?,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(args: &[&str]) -> i32 {
        let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        crate::exit::parse::<Args>("x", &a).map(|_| 0).unwrap_or_else(|e| crate::exit::code(&e))
    }

    #[test]
    fn arguments() {
        assert_eq!(code(&[]), 0);
        assert_eq!(code(&["--upload", "--xcarchive"]), 0);
        assert_eq!(code(&["--xcarchive", "out.xcarchive", "--upload"]), 0);
        assert_eq!(code(&["--device", "ABCDE12345"]), 0);
        assert_eq!(code(&["--device"]), 0);
        assert_eq!(code(&["--device", "--upload"]), 2);
        assert_eq!(code(&["--device", "--xcarchive"]), 2);
        assert_eq!(code(&["--device", "--simulator"]), 2);
        assert_eq!(code(&["--simulator", "--upload"]), 2);
        assert_eq!(code(&["--bogus"]), 2);
        assert_eq!(code(&["validate", "a.ipa"]), 0);
        assert_eq!(code(&["fill-team-prefix", "A.app"]), 2);
        assert_eq!(code(&["fill-team-prefix", "--team", "T", "--profile", "p", "A.app"]), 2);
        assert_eq!(module_name("My-App 2"), "My_App_2");
        assert_eq!(module_name("2fa"), "_2fa");
        assert_eq!(utc_stamp().len(), 12);
    }
}
