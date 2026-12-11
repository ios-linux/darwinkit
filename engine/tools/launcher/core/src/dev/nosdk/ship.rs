//! ship: flutter-build's release Runner.app for the App Store: the build keys stamped, signed with an Apple
//! Distribution identity and an App Store profile (or the local TEST identity without ASC_KEY_ID), packed, validated
//! offline, uploaded to TestFlight with --upload. The App Store Connect record must exist once for the bundle id
//! (docs/NO-XCODE.md). The steps are `x86sim dev ship`'s (dev/ship/). Account: ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH; BUILD_NUMBER (default UTC yyyymmddHHMM);
//! ASC_ENTITLEMENTS_PATH (capability entitlements); XCODE_VERSION / XCODE_BUILD.
use super::{home, tmp};
use crate::dev::ship::{archive, asc, copy_tree, dict, sign, stamp, validate, zip_tree};
use crate::exit::Exit;
use anyhow::{ensure, Result};
use std::path::Path;

fn set(k: &str) -> bool {
    std::env::var_os(k).is_some_and(|v| !v.is_empty())
}

pub fn ship(app: &Path, upload: bool) -> Result<i32> {
    let app = std::fs::canonicalize(app).unwrap_or_else(|_| app.to_path_buf());
    let out = app.join("build/ios-sdkfree/release");
    let bundle = out.join("Runner.app");
    ensure!(bundle.is_dir(), Exit(1, format!("no {}: run x86sim dev nosdk flutter-build first", bundle.display())));
    if upload {
        ensure!(set("ASC_KEY_ID"), Exit(1, "--upload needs ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH".into()));
    } else if !set("ASC_KEY_ID") {
        eprintln!("warning: no ASC_KEY_ID: signing with the TEST identity (Apple rejects it)");
    }
    // the stamp reads the SDK version from the sysroot and Xcode's from these when setup recorded none
    for (k, v) in [("DARWIN_SDK", home().to_string_lossy().into_owned()), ("XCODE_VERSION", "27.0".into()), ("XCODE_BUILD", "27A266a".into())] {
        if !set(k) {
            std::env::set_var(k, v);
        }
    }

    println!("== 1. App Store Info.plist keys and Mach-O sdk ==");
    let build = std::env::var("BUILD_NUMBER").ok().filter(|v| !v.is_empty()).unwrap_or_else(crate::dev::ship::utc_stamp);
    println!("{}", stamp::stamp(&bundle, &build)?);

    println!("== 2. Distribution identity and signature ==");
    if !set("ASC_ENTITLEMENTS_PATH") {
        eprintln!("warning: ASC_ENTITLEMENTS_PATH is not set: signing WITHOUT the Sign in with Apple, push (aps-environment) and Associated Domains entitlements — the capability entitlements come only from that file, never from the provisioning profile");
    }
    let sign_dir = out.join("ship-signing");
    if set("ASC_KEY_ID") {
        sign::identity(&bundle, &sign_dir)?;
    } else {
        sign::test(&bundle, &sign_dir)?;
    }
    let team = dict(&sign_dir.join("entitlements.plist"))?.get("com.apple.developer.team-identifier").and_then(plist::Value::as_string).unwrap_or_default().to_string();
    ensure!(archive::is_team(&team), Exit(1, format!("team id '{team}' is not a bare 10-character team id")));
    // inside out: the frameworks first, so the app seals signed nested code
    sign::sign_app(&bundle, &sign_dir, &team)?;

    println!("== 3. Package ==");
    let ipa = out.join("Runner-store.ipa");
    let stage = tmp("x86sim-nosdk-ship")?;
    std::fs::create_dir(stage.0.join("Payload"))?;
    copy_tree(&bundle, &stage.0.join("Payload/Runner.app"))?;
    zip_tree(&stage.0, "Payload", &ipa)?;
    println!("wrote {}", ipa.display());

    println!("== 4. Offline App Store validation ==");
    if validate::validate(&ipa)? != 0 {
        return Ok(1);
    }
    if upload {
        println!("== 5. Upload ==");
        asc::upload(&ipa)?;
    }
    Ok(0)
}
