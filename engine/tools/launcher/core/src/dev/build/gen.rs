//! Dependency managers and project generators before the Xcode build: Carthage (a Cartfile), Tuist (Project.swift:
//! tuist.rs) and XcodeGen (project.yml), each as `x86sim dev setup` built it. Bazel rules_apple workspaces are
//! recognised and refused with the reason (tools/dev/bazel/README.md).
use super::Say;
use crate::dev::setup::gen::current;
use crate::dev::tools::{self, Place};
use crate::dev::{assets, stream, xdg, Kind};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn bazel_blocker() -> String {
    format!(
        "Bazel rules_apple apps do not build on Linux yet: apple_support registers its Apple C/Swift toolchains for macOS hosts only and its tools run /usr/bin/xcrun; where it stops and what a Linux path needs: {}",
        assets().join("bazel/README.md").display()
    )
}

/// The installed tool's binary (current/NAME); an error naming its setup step when it is not installed
fn installed(id: &str) -> Result<PathBuf> {
    let title = match id {
        "carthage" => "Carthage",
        "xcodegen" => "XcodeGen",
        _ => "Tuist",
    };
    current(id).map(|d| d.join(id)).with_context(|| format!("{title} is not installed: x86sim dev setup {id}"))
}

/// Carthage with Linux stand-ins for the Xcode tools it runs first on PATH: its xcrun and lipo (the carthage shims),
/// then xcodebuild and the other bin tools; its archives staged off /tmp (often RAM)
pub fn carthage(args: &[&str]) -> Result<Command> {
    let mut c = Command::new(installed("carthage")?);
    c.envs(crate::dev::env()).args(args);
    super::path_first(&mut c, &[tools::ready(Place::Shims("carthage"))?, tools::ready(Place::Bin)?]);
    if std::env::var_os("TMPDIR").is_none_or(|t| t.is_empty()) {
        let t = xdg("XDG_CACHE_HOME", ".cache").join("omarchy-apple-dev/tmp");
        std::fs::create_dir_all(&t)?;
        c.env("TMPDIR", t);
    }
    Ok(c)
}

/// `x86sim tool carthage ARGS`: Carthage as the build runs it
pub fn carthage_main(args: Vec<OsString>) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    let mut c = carthage(&[])?;
    Err(anyhow::Error::from(c.args(args).exec()))
}

/// XcodeGen as setup built it
pub fn xcodegen() -> Result<Command> {
    let mut c = Command::new(installed("xcodegen")?);
    c.envs(crate::dev::env());
    Ok(c)
}

/// `carthage bootstrap` when there is a Cartfile (xcframeworks, cached builds: a dependency is built again only when
/// its version changes), then `tuist generate` / `xcodegen generate` (after Carthage: XcodeGen's Carthage dependencies
/// look at Carthage/Build)
pub fn prepare(d: &Path, kind: Kind, platform: &str, say: Say) -> Result<()> {
    if d.join("Cartfile").is_file() {
        let plat = crate::sim::platform_name(platform);
        let mut c = carthage(&["bootstrap", "--use-xcframeworks", "--cache-builds", "--platform", plat])?;
        c.current_dir(d);
        say(&format!("== carthage bootstrap ({plat})"));
        let rc = stream(c, say)?;
        anyhow::ensure!(rc == 0, "carthage bootstrap failed (exit {rc}; its xcodebuild log is named above)");
    }
    match kind {
        Kind::Tuist => {
            installed("tuist")?;
            installed("xcodegen")?;
            say("== tuist generate");
            super::tuist::generate(d, say)
        }
        Kind::Xcodegen => {
            let mut c = xcodegen()?;
            c.arg("generate").current_dir(d);
            super::titled(c, "xcodegen generate", say)
        }
        _ => Ok(()),
    }
}
