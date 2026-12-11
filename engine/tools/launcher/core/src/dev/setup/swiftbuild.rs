//! Swift Build for Xcode projects: Apple's open-source Swift Build (Xcode's build system) through sweetpad's Linux CLI
//! (pinned, checksummed), in $XDG_DATA_HOME/omarchy-apple-dev/swiftbuild/sweetpad-<version> with `current` pointing at
//! it; and what Swift Build looks for in the Darwin SDK bundle besides what xtool puts there.
use super::super::status::Piece;
use super::super::{data_dir, home, pins, sdk_bundle, stream, which};
use super::{download, pods::sh, pods::tempdir, sdk};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn swiftbuild_dir() -> PathBuf {
    data_dir("swiftbuild")
}

/// The sweetpad that `current` names, if installed
pub fn sweetpad() -> Option<PathBuf> {
    let p = swiftbuild_dir().join("current/sweetpad");
    p.is_file().then_some(p)
}

pub fn piece() -> Piece {
    let v = sweetpad().and_then(|p| Command::new(p).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()).filter(|o| o.status.success());
    match v {
        Some(o) => Piece::new("swiftbuild", "Swift Build", "ok", format!("{} (Swift Build) in {}", String::from_utf8_lossy(&o.stdout).trim(), swiftbuild_dir().display()), ""),
        // optional: only Xcode projects need it (xtool packages, Flutter, React Native / Expo build without it)
        None => Piece::new("swiftbuild", "Swift Build", "warn", "not installed (Xcode projects and workspaces need it; about 220 MB, no root)", "x86sim dev setup swiftbuild"),
    }
}

/// `x86sim dev setup swiftbuild`
pub fn install(say: &mut dyn FnMut(&str)) -> Result<i32> {
    say("== swiftbuild: install");
    let pin = pins::get("sweetpad");
    let root = swiftbuild_dir();
    let name = format!("sweetpad-{}", pin.version);
    let dest = root.join(&name);
    if !dest.join("sweetpad").is_file() {
        std::fs::create_dir_all(&root)?;
        let tmp = tempdir(&root, ".download")?;
        say(&format!("== download sweetpad {}", pin.version));
        download(pin, &tmp.0.join("sp.tgz"), say)?;
        std::fs::create_dir(tmp.0.join("x"))?;
        sh(Command::new("tar").arg("-xzf").arg(tmp.0.join("sp.tgz")).arg("-C").arg(tmp.0.join("x")))?;
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::rename(tmp.0.join("x"), &dest)?;
    }
    let cur = root.join("current");
    let _ = std::fs::remove_file(&cur);
    std::os::unix::fs::symlink(&name, &cur)?;
    // problem reports to sweetpad's maintainer go out only on an explicit `sweetpad feedback`; off anyway
    let _ = Command::new(dest.join("sweetpad")).args(["feedback", "off"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let bundle = sdk_bundle();
    if bundle.join("Developer").is_dir() {
        complete_bundle(&bundle, say)?;
    }
    let mut c = Command::new(dest.join("sweetpad"));
    c.arg("doctor").env("SWEETPAD_DARWIN_SDK", &bundle);
    let mut lines = vec![];
    stream(c, &mut |l| lines.push(l.to_string()))?;
    for l in
        lines.iter().filter(|l| ["[ok] Swift Build", "[ok] Darwin SDK", "[ok] arm64-apple-ios", "[fail] Swift Build", "[fail] Darwin SDK", "[fail] arm64-apple-ios"].iter().any(|p| l.starts_with(p)))
    {
        say(l);
    }
    say(&format!("swiftbuild: {} (xcodebuild uses it)", dest.display()));
    Ok(0)
}

/// What Swift Build looks for in the SDK bundle besides what xtool puts there: Xcode's version.plist, the Swift
/// toolchain's <swift/bridging> headers, lib/swift/clang (the resource dir Xcode's swiftc uses for clang headers),
/// SDKSettings.plist as Xcode ships it (binary: sweetpad's build-settings catalog reads only that), and sweetpad next
/// to each platform's ibtool (what ours refuses goes to sweetpad's, run without our environment)
pub fn complete_bundle(bundle: &Path, say: &mut dyn FnMut(&str)) -> Result<()> {
    let tc = bundle.join("Developer/Toolchains/XcodeDefault.xctoolchain");
    if !bundle.join("version.plist").exists() {
        let mut v: Vec<_> =
            std::fs::read_dir(home().join(".cache/xtool")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(".xtoolsdk.version.plist")).collect();
        v.sort();
        if let Some(p) = v.last() {
            std::fs::copy(p, bundle.join("version.plist"))?;
        }
    }
    if let Some(swift) = which("swift").and_then(|s| std::fs::canonicalize(s).ok()) {
        let inc = swift.parent().unwrap().join("../include/swift");
        if !tc.join("usr/include/swift/bridging").exists() && inc.join("bridging").exists() {
            std::fs::create_dir_all(tc.join("usr/include"))?;
            if !tc.join("usr/include/swift").exists() {
                std::os::unix::fs::symlink(std::fs::canonicalize(&inc)?, tc.join("usr/include/swift"))?;
            }
        }
    }
    // (Developer/usr/bin as in Xcode: script phases run with it on PATH, and scripts ask `xcode-select -p` for it;
    // sdk_tools writes its xcodebuild and xcode-select wrappers, tools::Place::SdkDeveloper)
    if !tc.join("usr/lib/swift/clang").exists() {
        let mut v: Vec<_> = std::fs::read_dir(tc.join("usr/lib/clang"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(|c: char| c.is_ascii_digit()))
            .collect();
        v.sort_by_key(|a| crate::devices::vkey(a));
        if let Some(c) = v.first() {
            std::os::unix::fs::symlink(format!("../clang/{c}"), tc.join("usr/lib/swift/clang"))?;
        }
    }
    sdk::binary_sdk_settings(bundle, say)?;
    sdk::sdk_tools(bundle)?;
    for pbin in super::super::tools::dirs(super::super::tools::Place::SdkPlatforms) {
        if pbin.join("ibtool").exists() {
            let _ = std::fs::remove_file(pbin.join("sweetpad"));
            std::os::unix::fs::symlink(swiftbuild_dir().join("current/sweetpad"), pbin.join("sweetpad"))?;
        }
    }
    Ok(())
}
