//! Dependency managers and project generators, built here from source with the Linux Swift toolchain: Carthage (a
//! Cartfile; with tools/dev/carthage/patches for macOS-only APIs), XcodeGen (project.yml), Tuist's ProjectDescription
//! (Project.swift; the project is written by XcodeGen). Each lives in $XDG_DATA_HOME/omarchy-apple-dev/NAME/NAME-<version>
//! with `current` pointing at it.
use super::super::status::Piece;
use super::super::{assets, data_dir, pins, stream, which};
use super::pods::{sh, tempdir};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A tool: its setup id, title, the file that says it is installed (in current/), what it is for
struct Tool {
    id: &'static str,
    title: &'static str,
    marker: &'static str,
    needed_for: &'static str,
}

const TOOLS: &[Tool] = &[
    Tool { id: "carthage", title: "Carthage", marker: "carthage", needed_for: "apps with a Cartfile need it; built here from source, about 12 MB" },
    Tool { id: "xcodegen", title: "XcodeGen", marker: "xcodegen", needed_for: "apps with a project.yml need it; built here from source, about 30 MB" },
    Tool { id: "tuist", title: "Tuist", marker: "lib/libProjectDescription.so", needed_for: "apps with a Tuist Project.swift need it (and XcodeGen); about 10 MB" },
];

/// The setup steps this module installs
pub fn is_tool(id: &str) -> bool {
    TOOLS.iter().any(|t| t.id == id)
}

/// A setup job's "== " headings, for its progress
pub fn job_steps(id: &str) -> &'static [&'static str] {
    match id {
        "carthage" => &["== carthage: fetch", "== carthage: patch", "== carthage: build"],
        "xcodegen" => &["== xcodegen: fetch", "== xcodegen: build"],
        "tuist" => &["== tuist: fetch", "== tuist: build"],
        _ => &[],
    }
}

/// The installed tool's dir (NAME/current), when installed
pub fn current(id: &str) -> Option<PathBuf> {
    let t = TOOLS.iter().find(|t| t.id == id)?;
    let d = data_dir(id).join("current");
    d.join(t.marker).exists().then_some(d)
}

/// What the installed one says it is
fn version(id: &str, d: &Path) -> String {
    let out =
        |args: &[&str]| Command::new(d.join(id)).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    match id {
        "carthage" => format!("carthage {}", out(&["version"])),
        "xcodegen" => format!("xcodegen {}", out(&["version"]).trim_start_matches("Version: ")),
        _ => format!("tuist {} (ProjectDescription for Linux, projects written by XcodeGen)", std::fs::read_to_string(d.join("version")).unwrap_or_default().trim()),
    }
}

pub fn pieces() -> Vec<Piece> {
    TOOLS
        .iter()
        .map(|t| match current(t.id) {
            Some(d) => Piece::new(t.id, t.title, "ok", version(t.id, &d), ""),
            None => Piece::new(t.id, t.title, "warn", format!("not installed ({})", t.needed_for), format!("x86sim dev setup {}", t.id)),
        })
        .collect()
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).stdin(Stdio::null());
    c
}

/// `swift build -c release -j 4` in DIR (nice), its output to `say`
fn swift_build(dir: &Path, extra: &[&str], say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let swift = which("swift").context("needs the Linux Swift toolchain: x86sim dev setup swift")?;
    let mut c = super::super::command("nice");
    c.arg(&swift).args(["build", "-c", "release", "-j", "4"]).args(extra).current_dir(dir);
    anyhow::ensure!(stream(c, say)? == 0, "swift build failed in {}", dir.display());
    let o = super::super::command(&swift).args(["build", "-c", "release", "--show-bin-path"]).current_dir(dir).output()?;
    Ok(PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

/// Clones REPO at its release tag and checks the pinned commit
fn clone(id: &str, into: &Path, say: &mut dyn FnMut(&str)) -> Result<()> {
    let p = pins::get(id);
    say(&format!("== {id}: fetch {}", p.version));
    sh(Command::new("git").args(["-c", "advice.detachedHead=false", "clone", "-q", "--depth", "1", "-b", &p.version, &p.repo]).arg(into))?;
    let head = git(into).args(["rev-parse", "HEAD"]).output()?;
    anyhow::ensure!(String::from_utf8_lossy(&head.stdout).trim() == p.commit, "{id}: {} is not commit {}", p.version, p.commit);
    Ok(())
}

/// Copies a file or directory tree
fn copy(from: &Path, to: &Path) -> Result<()> {
    sh(Command::new("cp").arg("-R").arg(from).arg(to))
}

/// `x86sim dev setup carthage|xcodegen|tuist`
pub fn install(id: &str, say: &mut dyn FnMut(&str)) -> Result<i32> {
    anyhow::ensure!(is_tool(id), "unknown tool {id}");
    say(&format!("== {id}: install"));
    let p = pins::get(id);
    let root = data_dir(id);
    let name = format!("{id}-{}", p.version);
    let dest = root.join(&name);
    let marker = TOOLS.iter().find(|t| t.id == id).unwrap().marker;
    if !dest.join(marker).exists() {
        which("swift").context("needs the Linux Swift toolchain: x86sim dev setup swift")?;
        std::fs::create_dir_all(&root)?;
        let src = tempdir(&root, ".build")?;
        let out = PathBuf::from(format!("{}.tmp", dest.display()));
        let _ = std::fs::remove_dir_all(&out);
        match id {
            "carthage" => {
                let s = src.0.join("Carthage");
                clone(id, &s, say)?;
                sh(super::super::command("swift").args(["package", "resolve"]).current_dir(&s))?;
                say("== carthage: patch for Linux");
                let patches = assets().join("carthage/patches");
                sh(git(&s).arg("apply").arg(patches.join("Carthage.patch")))?;
                sh(Command::new("chmod").args(["-R", "u+w"]).arg(s.join(".build/checkouts")))?;
                for dep in ["ReactiveSwift", "ReactiveTask", "Tentacle"] {
                    sh(git(&s.join(".build/checkouts").join(dep)).arg("apply").arg(patches.join(format!("{dep}.patch"))))?;
                }
                say("== carthage: build");
                let bin = swift_build(&s, &["--product", "carthage"], say)?;
                std::fs::create_dir_all(&out)?;
                std::fs::copy(bin.join("carthage"), out.join("carthage"))?;
            }
            "xcodegen" => {
                let s = src.0.join("XcodeGen");
                clone(id, &s, say)?;
                say("== xcodegen: build");
                let bin = swift_build(&s, &["--product", "xcodegen"], say)?;
                std::fs::create_dir_all(&out)?;
                std::fs::copy(bin.join("xcodegen"), out.join("xcodegen"))?;
                for e in std::fs::read_dir(&bin)?.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("XcodeGen_") && e.file_name().to_string_lossy().ends_with(".bundle")) {
                    copy(&e.path(), &out)?;
                }
            }
            _ => {
                // Tuist runs on macOS only, but the library its manifests are written against is plain Swift: just
                // ProjectDescription, as a shared library
                say(&format!("== tuist: fetch ProjectDescription {}", p.version));
                let t = src.0.join("tuist");
                sh(Command::new("git").args(["init", "-q"]).arg(&t))?;
                sh(git(&t).args(["sparse-checkout", "set", "--no-cone", "/cli/Sources/ProjectDescription"]))?;
                sh(git(&t).args(["fetch", "-q", "--depth", "1", &p.repo, &format!("refs/tags/{}", p.version)]))?;
                let head = git(&t).args(["rev-parse", "FETCH_HEAD^{commit}"]).output()?;
                anyhow::ensure!(String::from_utf8_lossy(&head.stdout).trim() == p.commit, "tuist: {} is not {}", p.version, p.commit);
                sh(git(&t).args(["-c", "advice.detachedHead=false", "checkout", "-q", "FETCH_HEAD"]))?;
                let pd = src.0.join("pd");
                std::fs::create_dir_all(pd.join("Sources"))?;
                copy(&t.join("cli/Sources/ProjectDescription"), &pd.join("Sources"))?;
                let _ = std::fs::remove_dir_all(pd.join("Sources/ProjectDescription/ProjectDescription.docc"));
                let _ = std::fs::remove_file(pd.join("Sources/ProjectDescription/AGENTS.md"));
                std::fs::write(pd.join("Package.swift"), TUIST_PACKAGE)?;
                say("== tuist: build ProjectDescription");
                let bin = swift_build(&pd, &[], say)?;
                std::fs::create_dir_all(out.join("lib"))?;
                std::fs::create_dir_all(out.join("modules"))?;
                std::fs::copy(bin.join("libProjectDescription.so"), out.join("lib/libProjectDescription.so"))?;
                // the module: next to the library (Swift Build) or in Modules/ (SwiftPM's native build)
                let m = bin.join("ProjectDescription.swiftmodule");
                let m = if m.exists() { m } else { bin.join("Modules/ProjectDescription.swiftmodule") };
                copy(&m, &out.join("modules"))?;
                std::fs::write(out.join("version"), format!("{}\n", p.version))?;
            }
        }
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::rename(&out, &dest)?;
    }
    let cur = root.join("current");
    let _ = std::fs::remove_file(&cur);
    std::os::unix::fs::symlink(&name, &cur)?;
    say(&format!("{id}: {}", version(id, &cur)));
    Ok(0)
}

const TUIST_PACKAGE: &str = r#"// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "ProjectDescription",
    products: [.library(name: "ProjectDescription", type: .dynamic, targets: ["ProjectDescription"])],
    targets: [.target(name: "ProjectDescription")]
)
"#;
