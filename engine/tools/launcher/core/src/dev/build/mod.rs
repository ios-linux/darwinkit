//! Building a project for a simulator, by kind (project.rs detects it): xtool apps (xtool.rs; a Kotlin Multiplatform
//! app's shared framework first: kmp.rs), Rust (rust.rs), .NET for iOS (dotnet.rs), Flutter (flutter.rs: debug for the
//! simulator, release for a device),
//! Xcode projects (xcode.rs; Carthage, XcodeGen and Tuist first: gen.rs, tuist.rs), the shells and engines that write
//! one (shells.rs), React Native / Expo (pods.rs).
pub mod dotnet;
pub mod flutter;
pub mod gen;
pub mod kmp;
pub mod pods;
pub mod rust;
pub mod shells;
pub mod tuist;
pub mod xcode;
pub mod xtool;

use super::project::{Kind, Project};
use super::stream;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Command;

pub type Say<'a> = &'a mut dyn FnMut(&str);

/// Runs a step with its output passed to `say`; a failure ends the build ("WHAT failed (exit N)")
pub fn step(c: Command, what: &str, say: Say) -> Result<()> {
    let rc = stream(c, say)?;
    anyhow::ensure!(rc == 0, "{what} failed (exit {rc})");
    Ok(())
}

/// KEY:VALUE in a table of them (whitespace between)
pub fn lookup(table: &'static str, key: &str) -> Option<&'static str> {
    table.split_whitespace().find_map(|kv| kv.strip_prefix(key)?.strip_prefix(':'))
}

/// "== WHAT", then the step
pub fn titled(c: Command, what: &str, say: Say) -> Result<()> {
    say(&format!("== {what}"));
    step(c, what, say)
}

/// `x86sim tool NAME` (the dev environment), as a child: its console is part of the build's
pub fn tool(name: &str) -> Command {
    let mut c = super::command(crate::aot::bin());
    c.args(["tool", name]);
    c
}

/// DIRS first on the command's PATH (dev::env()'s PATH after them)
pub fn path_first(c: &mut Command, dirs: &[PathBuf]) {
    let cur = c.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v.map(|v| v.to_os_string())).or_else(|| std::env::var_os("PATH")).unwrap_or_default();
    let mut v: Vec<PathBuf> = dirs.to_vec();
    v.extend(std::env::split_paths(&cur));
    c.env("PATH", std::env::join_paths(v).unwrap_or(cur));
}

/// The simulator target triple of a platform
pub fn triple(platform: &str) -> String {
    match platform {
        "tvos" | "watchos" | "xros" => format!("arm64-apple-{platform}-simulator"),
        _ => "arm64-apple-ios-simulator".into(),
    }
}

/// Builds P for PLATFORM (a simulator; DEVICE: an unsigned device build, for the kinds that make one); the .app
pub fn build(p: &Project, platform: &str, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    let d = &p.dir;
    match p.kind {
        Kind::Flutter if device => return flutter::build(d, &[], false, say),
        Kind::Flutter => {
            anyhow::ensure!(platform == "ios", "{}: Flutter apps build for iPhone and iPad here (not {platform})", d.display());
            // as on a Mac: the simulator runs Flutter's JIT engine, in debug mode only
            anyhow::ensure!(!release, "{}: Flutter runs on simulators in debug mode only (as on a Mac); a release build is a device build: x86sim dev flutter build", d.display());
            return flutter::build_sim(d, &[], say);
        }
        Kind::Swiftpm => bail!("{}: a SwiftPM package without xtool.yml (add one: `version: 1` and `bundleID: com.you.App`)", d.display()),
        Kind::Bazel => bail!("{}: {}", d.display(), gen::bazel_blocker()),
        k if k.is_js() => {
            anyhow::ensure!(platform == "ios", "React Native and Expo apps build for iPhone and iPad devices here (not {platform})");
            return pods::build(d, k, device, release, say);
        }
        k if k.is_shell() => return shells::build(d, k, platform, device, release, say),
        k if k.is_xcode() => {
            // Cartfile: the dependencies first (carthage bootstrap); project.yml / Project.swift: the project
            gen::prepare(d, k, platform, say)?;
            return xcode::build(d, platform, device, release, say);
        }
        Kind::Dotnet | Kind::Rust if platform != "ios" => {
            bail!("{}: {} apps build for iOS phones only; this phone runs {platform}", d.display(), if p.kind == Kind::Rust { "Rust" } else { ".NET for iOS" })
        }
        Kind::Xtool if device => bail!("{}: device builds of xtool apps: x86sim dev device / ship", d.display()),
        _ => {}
    }
    let t = triple(platform);
    say(&format!("== build {} for {t} ({})", p.name, if release { "release" } else { "debug" }));
    match p.kind {
        Kind::Rust => rust::build(d, device, release, say),
        Kind::Dotnet => dotnet::build(d, device, release, say),
        _ if kmp::gradle_root(d).is_some() => kmp::build(d, &t, release, say),
        _ => xtool::build(d, &t, release, say),
    }
}

/// dev_home()/shims/NAME with the wrappers of TOOLS and the xcrun of that dir (xcrun@dotnet for "dotnet", ...),
/// which callers find there on PATH
pub fn shim_dir(name: &'static str, tools: &[&str]) -> Result<PathBuf> {
    let dir = super::tools::dirs(super::tools::Place::Shims(name)).remove(0);
    for t in tools {
        super::tools::write_wrapper(&dir, t)?;
    }
    super::tools::shim_path(name, "xcrun").with_context(|| format!("no xcrun for the {name} shims"))?;
    Ok(dir)
}
