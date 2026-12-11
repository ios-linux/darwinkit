//! React Native without Xcode: the app target (main.m, AppDelegate.mm, RCTAppDependencyProvider.mm, the codegen
//! providers, optionally react-native-safe-area-context) compiled with rncc and linked against Meta's prebuilt React,
//! ReactNativeDependencies and hermesvm frameworks (ios-arm64 slices); rn-js makes the Hermes bytecode and codegen.
//! The layout under --rn: app/ (the app sources and Info.plist) and artifacts/ (core/, deps/, hermes/ unpacked from
//! Maven Central; rn-build prints nothing to download, docs/NO-XCODE.md lists the archives).
use super::{clang_cmd, home, link, os, run_cmd, w};
use crate::exit::Exit;
use anyhow::{ensure, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(clap::Args, Debug)]
pub struct Build {
    /// the React Native dir: app/ and artifacts/
    #[arg(long)]
    rn: PathBuf,
    /// generate-codegen-artifacts.js's output (rn-js OUT/codegen/build/generated/ios)
    #[arg(long)]
    codegen: PathBuf,
    /// where objects, the executable and <Name>.app go (main.hbc there goes in as main.jsbundle)
    #[arg(long)]
    out: PathBuf,
    /// react-native-safe-area-context's ios/ sources, compiled in when given
    #[arg(long)]
    safe_area: Option<PathBuf>,
    /// the app's name
    #[arg(long, default_value = "RNProbe")]
    name: String,
}

fn rncc(args: &[OsString]) -> Result<()> {
    run_cmd(clang_cmd(true, None).args(args))
}

pub fn build(b: &Build) -> Result<i32> {
    let (app, fw, cg, out) = (b.rn.join("app"), b.rn.join("artifacts"), &b.codegen, &b.out);
    let hdrs = fw.join("core/ReactNativeHeaders.xcframework/ios-arm64/Headers");
    let third = fw.join("deps/packages/react-native/third-party");
    let deps_h = third.join("ReactNativeDependenciesHeaders.xcframework/ios-arm64/Headers");
    let core_fw = fw.join("core/React.xcframework/ios-arm64");
    let deps_fw = third.join("ReactNativeDependencies.xcframework/ios-arm64");
    let herm_fw = fw.join("hermes/destroot/Library/Frameworks/universal/hermesvm.xcframework/ios-arm64");
    std::fs::create_dir_all(out.join("obj"))?;
    let inc = |extra: &[&Path]| -> Vec<OsString> {
        let mut v: Vec<OsString> = [("-I", &hdrs), ("-I", &deps_h), ("-I", cg)].iter().flat_map(|(f, p)| [OsString::from(f), p.into()]).collect();
        v.extend(["-F".into(), core_fw.clone().into()]);
        v.extend(extra.iter().flat_map(|p| [OsString::from("-I"), p.into()]));
        v
    };
    let cxx = |src: &Path, obj: &str| -> Result<()> {
        rncc(&[os(&["-x", "objective-c++", "-std=gnu++20"]), inc(&[]), os(&["-c".as_ref(), src.as_os_str(), "-o".as_ref(), out.join("obj").join(obj).as_os_str()])].concat())
    };
    println!("== compile app sources");
    rncc(&[os(&["-x", "objective-c"]), inc(&[]), os(&["-c".as_ref(), app.join("main.m").as_os_str(), "-o".as_ref(), out.join("obj/main.o").as_os_str()])].concat())?;
    cxx(&app.join("AppDelegate.mm"), "AppDelegate.o")?;
    cxx(&app.join("RCTAppDependencyProvider.mm"), "RCTAppDependencyProvider.o")?;
    println!("== safe-area-context");
    if let Some(sac) = b.safe_area.as_deref().filter(|d| d.is_dir()) {
        let fab = sac.join("Fabric");
        let srcs = [super::glob(sac, "", ".m"), super::glob(sac, "", ".mm"), super::glob(&fab, "", ".mm")].concat();
        for f in srcs {
            let mut a = if f.extension().is_some_and(|x| x == "mm") { os(&["-std=gnu++20"]) } else { vec![] };
            a.extend([inc(&[sac, &fab]), os(&["-c".as_ref(), f.as_os_str(), "-o".as_ref(), out.join(format!("obj/sac-{}.o", f.file_stem().unwrap().to_string_lossy())).as_os_str()])].concat());
            rncc(&a).map_err(|e| anyhow::anyhow!("SAC FAILED: {}: {e:#}", f.display()))?;
        }
    }
    const PROVIDERS: &[&str] = &["RCTModulesConformingToProtocolsProvider", "RCTThirdPartyComponentsProvider", "RCTUnstableModulesRequiringMainQueueSetupProvider", "RCTModuleProviders"];
    for p in PROVIDERS {
        let mm = cg.join(format!("ReactCodegen/{p}.mm"));
        if mm.is_file() {
            cxx(&mm, &format!("{p}.o"))?;
        }
    }
    println!("== link");
    let exe = out.join(&b.name);
    let sr = home().join("iPhoneOS.sdk");
    let mut l = os(&["-arch", "arm64", "-platform_version", "ios", "17.0", "26.0", "-syslibroot"]);
    l.push(sr.into());
    l.extend([&core_fw, &deps_fw, &herm_fw].iter().map(|f| super::cat("-F", f)));
    l.extend(w("-framework React -framework ReactNativeDependencies -framework hermesvm -framework UIKit -framework Foundation -lSystem -lobjc -lc++ -rpath @executable_path/Frameworks -ObjC -o"));
    l.push(exe.clone().into());
    l.extend(super::glob(&out.join("obj"), "", ".o").into_iter().map(OsString::from));
    link(&l, &exe)?;
    println!("== app bundle");
    let bundle = out.join(format!("{}.app", b.name));
    let _ = std::fs::remove_dir_all(&bundle);
    std::fs::create_dir_all(bundle.join("Frameworks"))?;
    std::fs::copy(&exe, bundle.join(&b.name))?;
    std::fs::copy(app.join("Info.plist"), bundle.join("Info.plist"))?;
    std::fs::write(bundle.join("PkgInfo"), "APPL????")?;
    if out.join("main.hbc").is_file() {
        std::fs::copy(out.join("main.hbc"), bundle.join("main.jsbundle"))?;
    }
    run_cmd(
        Command::new("cp")
            .arg("-a")
            .arg(core_fw.join("React.framework"))
            .arg(deps_fw.join("ReactNativeDependencies.framework"))
            .arg(herm_fw.join("hermesvm.framework"))
            .arg(bundle.join("Frameworks/")),
    )?;
    println!("built {}", bundle.display());
    Ok(0)
}

/// A low-priority child (ionice idle, nice 19) whose last 3 output lines are shown
fn tail3(args: &[&str], dir: &Path) -> Result<()> {
    let o = Command::new("ionice").args(["-c3", "nice", "-n", "19"]).args(args).current_dir(dir).output()?;
    let text = [String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)].concat();
    let lines: Vec<&str> = text.lines().collect();
    println!("{}", lines[lines.len().saturating_sub(3)..].join("\n"));
    ensure!(o.status.success(), Exit(o.status.code().unwrap_or(1), String::new()));
    Ok(())
}

/// rn-js APP OUT: Metro's bundle, Hermes bytecode (HERMESC, else the app's hermes-compiler package), codegen
pub fn js(app: &Path, out: &Path) -> Result<i32> {
    std::fs::create_dir_all(out)?;
    let out = std::fs::canonicalize(out)?;
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    println!("== metro bundle");
    let (bundle, assets) = (s(out.join("main.jsbundle")), s(out.join("assets")));
    let mut args: Vec<&str> = "npx react-native bundle --platform ios --dev false --entry-file index.js --bundle-output".split(' ').collect();
    args.extend([bundle.as_str(), "--assets-dest", &assets]);
    tail3(&args, app)?;
    println!("== hermes bytecode");
    let hermesc = std::env::var_os("HERMESC").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| app.join("node_modules/hermes-compiler/hermesc/linux64-bin/hermesc"));
    run_cmd(Command::new(&hermesc).args(["-O", "-emit-binary", "-out"]).arg(out.join("main.hbc")).arg(out.join("main.jsbundle")))?;
    println!("== codegen");
    tail3(&["node", "node_modules/react-native/scripts/generate-codegen-artifacts.js", "-p", ".", "-o", &s(out.join("codegen")), "--platform", "ios"], app)?;
    println!("done");
    Ok(0)
}
