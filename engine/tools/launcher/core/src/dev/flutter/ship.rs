//! A Flutter app's device build (`x86sim dev flutter build`) for the App Store: on a copy of
//! build/ios-linux/Payload/Runner.app, the build keys stamped, SwiftPM dylibs wrapped as frameworks, signed inside out
//! with an Apple Distribution identity and an App Store profile, packed as build/ios-linux/Runner-store.ipa,
//! validated offline, uploaded with --upload. The steps are `x86sim dev ship`'s (dev/ship/).
//!
//! Without ASC_KEY_ID the app is signed with the local TEST identity (Apple rejects it); ASC_SIGNING_KEY,
//! ASC_SIGNING_CERT, ASC_PROFILE sign with an identity made elsewhere. BUILD_NUMBER overrides the build's
//! CFBundleVersion. ASC_ENTITLEMENTS_PATH requests capabilities; unset, the CODE_SIGN_ENTITLEMENTS of the configuration
//! the build recorded does (each flavor signs with its own).
use super::settings::Settings;
use crate::dev::ship::{archive, asc, copy_tree, dict, make_writable, sign, stamp, validate, zip_tree};
use crate::exit::Exit;
use anyhow::{ensure, Result};
use std::path::Path;

fn set(k: &str) -> bool {
    std::env::var_os(k).is_some_and(|v| !v.is_empty())
}

pub fn ship(app: &Path, upload: bool) -> Result<i32> {
    let app = std::fs::canonicalize(app).unwrap_or_else(|_| app.to_path_buf());
    let out = app.join("build/ios-linux");
    let built = out.join("Payload/Runner.app");
    ensure!(built.is_dir(), Exit(1, format!("no {}: run x86sim dev flutter build first", built.display())));
    // the entitlements the app requests, as Xcode signs with them: the recorded configuration's (a flavor's own)
    let conf = std::fs::read_to_string(out.join("configuration")).map(|s| s.trim_end_matches('\n').to_string());
    if let (false, Ok(conf)) = (set("ASC_ENTITLEMENTS_PATH"), conf) {
        let e = Settings::new(&app.join("ios"), &conf, "Runner")?.value("CODE_SIGN_ENTITLEMENTS");
        if !e.is_empty() {
            let p = crate::devlife::realpath(&app.join("ios").join(&e));
            ensure!(p.is_file(), Exit(1, format!("no {} (the {conf} configuration's CODE_SIGN_ENTITLEMENTS)", p.display())));
            std::env::set_var("ASC_ENTITLEMENTS_PATH", &p);
            println!("entitlements: {} ({conf})", p.display());
        }
    }
    if upload {
        for k in ["ASC_KEY_ID", "ASC_ISSUER_ID", "ASC_KEY_PATH"] {
            ensure!(set(k), Exit(1, format!("--upload needs {k}")));
        }
    }
    if !set("ASC_KEY_ID") && !set("ASC_PROFILE") {
        eprintln!("warning: no ASC_KEY_ID or ASC_PROFILE: signing with the TEST identity (Apple rejects it)");
    }
    let stage = crate::dev::setup::pods::tempdir(&std::env::temp_dir(), "x86sim-flutter-ship")?;
    std::fs::create_dir(stage.0.join("Payload"))?;
    copy_tree(&built, &stage.0.join("Payload/Runner.app"))?;
    // SwiftPM's outputs are read-only; every step below writes into the bundle
    make_writable(&stage.0.join("Payload"))?;
    let bundle = stage.0.join("Payload/Runner.app");

    println!("== 1. App Store Info.plist keys and Mach-O sdk ==");
    let build = match std::env::var("BUILD_NUMBER").ok().filter(|v| !v.is_empty()) {
        Some(b) => b,
        None => dict(&bundle.join("Info.plist"))?.get("CFBundleVersion").and_then(plist::Value::as_string).unwrap_or_default().to_string(),
    };
    println!("{}", stamp::stamp(&bundle, &build)?);

    println!("== 2. SwiftPM dylibs as frameworks ==");
    stamp::frameworks(&bundle)?.iter().for_each(|l| println!("{l}"));

    println!("== 3. Distribution identity and signature ==");
    if !set("ASC_ENTITLEMENTS_PATH") {
        eprintln!("warning: ASC_ENTITLEMENTS_PATH is not set (no CODE_SIGN_ENTITLEMENTS was detected for the built configuration): signing WITHOUT the Sign in with Apple, push (aps-environment) and Associated Domains entitlements — the capability entitlements come only from that file, never from the provisioning profile");
    }
    let sign_dir = out.join("ship-signing");
    if set("ASC_PROFILE") {
        sign::given(&bundle, &sign_dir)?;
    } else if set("ASC_KEY_ID") {
        sign::identity(&bundle, &sign_dir)?;
    } else {
        sign::test(&bundle, &sign_dir)?;
    }
    let team = dict(&sign_dir.join("entitlements.plist"))?.get("com.apple.developer.team-identifier").and_then(plist::Value::as_string).unwrap_or_default().to_string();
    ensure!(archive::is_team(&team), Exit(1, format!("team id '{team}' is not a bare 10-character team id")));
    sign::fill_team_prefix(std::slice::from_ref(&bundle), &team)?;
    for appex in stamp::bundles(&bundle).into_iter().skip(1) {
        let name = appex.file_stem().unwrap().to_string_lossy().into_owned();
        let ent = sign_dir.join(format!("{name}-entitlements.plist"));
        ensure!(ent.is_file(), Exit(1, format!("no {}: identity wrote none for {name}.appex", ent.display())));
    }
    // inside out: the frameworks, each extension with its own entitlements, then the app
    sign::sign_app(&bundle, &sign_dir, &team)?;

    println!("== 4. Package ==");
    let ipa = out.join("Runner-store.ipa");
    zip_tree(&stage.0, "Payload", &ipa)?;
    println!("wrote {}", ipa.display());

    println!("== 5. Offline App Store validation ==");
    let rc = validate::validate(&ipa)?;
    if rc != 0 {
        return Ok(rc);
    }
    if upload {
        println!("== 6. Upload to App Store Connect ==");
        asc::upload(&ipa)?;
    }
    Ok(0)
}
