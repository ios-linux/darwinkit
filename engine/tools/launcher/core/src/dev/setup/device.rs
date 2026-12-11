//! What real iPhones need: rcodesign (signs App Store builds), ipsw (the Swift runtime from a phone's shared cache for
//! LLDB; Apple's iOS update for the no-Xcode sysroot), both pinned and checksummed into ~/.local/bin, and
//! pymobiledevice3 in its own venv (~/pymobile3-venv: device installs, tunnels, the ship tools' `cryptography`)
use super::super::{home, pins, stream};
use super::pods::{sh, tempdir};
use super::{download, Say};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn bin(name: &str) -> PathBuf {
    home().join(".local/bin").join(name)
}

/// A pinned release binary into ~/.local/bin unless `check` (its version command) already names the pinned version
fn release(name: &str, check: &str, member: &str, say: Say) -> Result<()> {
    let p = pins::get(name);
    let has = Command::new(bin(name)).arg(check).stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).contains(&p.version)).unwrap_or(false);
    if !has {
        let tmp = tempdir(&std::env::temp_dir(), &format!("x86sim-{name}"))?;
        download(p, &tmp.0.join("a.tar.gz"), say)?;
        sh(Command::new("tar").arg("-xzf").arg(tmp.0.join("a.tar.gz")).arg("-C").arg(&tmp.0).arg(member))?;
        std::fs::create_dir_all(bin(name).parent().unwrap())?;
        super::sdk::install(&tmp.0.join(member), &bin(name), 0o755)?;
    }
    let mut c = Command::new(bin(name));
    c.arg(check);
    let mut first = None;
    stream(c, &mut |l| {
        first.get_or_insert_with(|| l.to_string());
    })?;
    say(&first.unwrap_or_default());
    Ok(())
}

pub fn install_rcodesign(say: Say) -> Result<()> {
    let v = &pins::get("rcodesign").version;
    release("rcodesign", "--version", &format!("apple-codesign-{v}-{}-unknown-linux-musl/rcodesign", pins::arch()), say)
}

pub fn install_ipsw(say: Say) -> Result<()> {
    release("ipsw", "version", "ipsw", say)
}

pub fn venv() -> PathBuf {
    home().join("pymobile3-venv")
}

fn healthy() -> bool {
    Command::new(venv().join("bin/python")).args(["-c", "import cryptography, pymobiledevice3"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// The venv's path, raw and resolved, must be under HOME before it is removed
fn under_home(p: &Path) -> bool {
    let h = home();
    let resolved = |p: &Path| std::fs::canonicalize(p).ok();
    p.starts_with(&h) && p != h && resolved(p).zip(resolved(&h)).is_some_and(|(r, hr)| r.starts_with(&hr) && r != hr)
}

/// pymobiledevice3 in its venv: a healthy one stays; else it is made again from the python3 on PATH (its real path:
/// a mise / asdf "latest" link moves on every update and strands the packages in the venv)
pub fn ensure_venv(say: Say) -> Result<()> {
    if healthy() {
        say(&format!("venv ok: {}", venv().display()));
        return Ok(());
    }
    let v = venv();
    if v.exists() {
        anyhow::ensure!(under_home(&v), "refusing to remove '{}': not a non-empty absolute path under $HOME", v.display());
        std::fs::remove_dir_all(&v)?;
    }
    let py3 = super::super::which("python3").context("python3 not found on PATH (pymobiledevice3 runs on Python): install python, then run this again")?;
    let o = Command::new(&py3).args(["-c", "import os,sys; print(os.path.realpath(sys.executable))"]).output()?;
    let py = String::from_utf8_lossy(&o.stdout).trim().to_string();
    say(&format!("venv python: {py}"));
    sh(Command::new(&py).args(["-m", "venv"]).arg(&v))?;
    let mut c = Command::new(v.join("bin/pip"));
    c.args(["install", "pymobiledevice3"]);
    anyhow::ensure!(stream(c, say)? == 0, "pip install pymobiledevice3 failed");
    let o = Command::new(v.join("bin/pip")).args(["show", "pymobiledevice3"]).output()?;
    if let Some(ver) = String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.strip_prefix("Version: ")) {
        say(&format!("pymobiledevice3 {ver}"));
    }
    Ok(())
}
