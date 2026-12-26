//! Xcode projects and workspaces: built with Swift Build by the xcodebuild stand-in (`x86sim tool xcodebuild`, a child
//! process: its console is the build log), products in DIR/build/x86sim (the derived data dir).
use super::{tool, Say};
use crate::dev::project::{entries, xcode_last_app};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// The workspace or project in D, as xcodebuild picks it: the .xcworkspace (a CocoaPods workspace sits next to its
/// project: the workspace wins), else the .xcodeproj. (flag, path)
pub fn container(d: &Path) -> Option<(&'static str, PathBuf)> {
    let e = entries(d);
    let with = |x: &str| e.iter().find(|p| p.extension().is_some_and(|v| v == x)).cloned();
    with("xcworkspace").map(|p| ("-workspace", p)).or_else(|| with("xcodeproj").map(|p| ("-project", p)))
}

#[derive(serde::Deserialize, Default)]
struct List {
    #[serde(default)]
    project: Schemes,
    #[serde(default)]
    workspace: Schemes,
}

#[derive(serde::Deserialize, Default)]
struct Schemes {
    #[serde(default)]
    schemes: Vec<serde_json::Value>,
}

/// The scheme to build: $XCODE_SCHEME, else the one named like the project / workspace, else the first
pub fn scheme(d: &Path, flag: &str, path: &Path) -> Result<String> {
    if let Some(s) = std::env::var("XCODE_SCHEME").ok().filter(|s| !s.is_empty()) {
        return Ok(s);
    }
    let mut cmd = tool("xcodebuild");
    cmd.arg(flag).arg(path).args(["-list", "-json"]).current_dir(d).stdin(std::process::Stdio::null());
    let o = crate::cancel::output(&mut cmd)?;
    let l: List = serde_json::from_slice(&o.stdout).with_context(|| format!("xcodebuild -list: {}", String::from_utf8_lossy(&o.stderr).trim()))?;
    let schemes: Vec<&str> = l.project.schemes.iter().chain(&l.workspace.schemes).filter_map(|s| s.as_str()).collect();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    match schemes.iter().find(|s| **s == stem).or(schemes.first()) {
        Some(s) => Ok(s.to_string()),
        None => bail!("the project has no scheme"),
    }
}

/// A build of the project in D for PLATFORM (ios, tvos, watchos, xros): a simulator's, or (DEVICE) an unsigned device
/// build that x86Sim converts for its simulator at install. The .app
pub fn build(d: &Path, platform: &str, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    let (flag, path) = container(d).context("no .xcodeproj or .xcworkspace")?;
    anyhow::ensure!(crate::dev::setup::swiftbuild::sweetpad().is_some(), "Swift Build is not installed: x86sim dev setup swiftbuild");
    let s = scheme(d, flag, &path)?;
    let dest = format!("generic/platform={}{}", crate::sim::platform_name(platform), if device { "" } else { " Simulator" });
    let cfg = if release { "Release" } else { "Debug" };
    say(&format!("== build {s} ({dest}, {cfg}{})", if device { ", unsigned: converted for the simulator at install" } else { "" }));
    let mut c = tool("xcodebuild");
    c.arg(flag).arg(&path).args(["-scheme", &s, "-configuration", cfg, "-destination", &dest, "-derivedDataPath"]).arg(d.join("build/x86sim")).current_dir(d);
    if device {
        c.arg("CODE_SIGNING_ALLOWED=NO");
    }
    c.arg("build");
    let mut product = None;
    let rc = crate::dev::stream(c, &mut |l: &str| {
        if let Some(p) = l.strip_prefix("product: ") {
            product = Some(PathBuf::from(p.trim()));
        }
        say(l);
    })?;
    anyhow::ensure!(rc == 0, "the build failed (exit {rc})");
    let app = product.filter(|p| p.extension().is_some_and(|e| e == "app"));
    match app.or_else(|| (!device).then(|| xcode_last_app(d)).flatten()) {
        Some(a) => Ok(a),
        None => bail!("the build named no .app (is the scheme an app?)"),
    }
}
