//! Rust for iOS: the two iOS targets in the rustup toolchain (setup), and whether cargo has them (status). Builds take
//! the linker and SDK from x86Sim, not from ~/.cargo/config.toml: nothing global changes.
use super::super::status::Piece;
use super::super::which;
use anyhow::Result;
use std::process::{Command, Stdio};

const TARGETS: &[&str] = &["aarch64-apple-ios-sim", "aarch64-apple-ios"];

fn installed() -> Vec<String> {
    which("rustup")
        .and_then(|r| Command::new(r).args(["target", "list", "--installed"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

/// cargo and the simulator target a build needs, as a list of what is missing (empty: ready)
pub fn missing() -> Vec<String> {
    let mut v = vec![];
    if which("cargo").is_none() {
        v.push("cargo (rustup.rs)".to_string());
    }
    if !installed().iter().any(|t| t == "aarch64-apple-ios-sim") {
        v.push("the aarch64-apple-ios-sim target (x86sim dev setup rust)".to_string());
    }
    v
}

/// Optional for x86Sim, so "warn" when missing
pub fn piece() -> Piece {
    let m = missing();
    if m.is_empty() {
        Piece::new("rust", "Rust", "ok", "cargo with aarch64-apple-ios-sim: Rust apps (cargo packages) build", "")
    } else {
        Piece::new("rust", "Rust", "warn", format!("only for Rust apps: missing {}", m.join("; ")), "x86sim dev setup rust")
    }
}

/// `x86sim dev setup rust` (and step all when rustup is there): the iOS targets, then a C program linked for both
/// through the build's cc wrappers
pub fn install(say: &mut dyn FnMut(&str)) -> Result<i32> {
    let Some(rustup) = which("rustup") else {
        say(if which("cargo").is_some() {
            "rust: cargo without rustup: add the iOS standard libraries yourself (aarch64-apple-ios-sim aarch64-apple-ios)"
        } else {
            "rust: no Rust toolchain; install rustup (https://rustup.rs or your package manager), then run this again"
        });
        return Ok(1);
    };
    let have = installed();
    let missing: Vec<&str> = TARGETS.iter().copied().filter(|t| !have.iter().any(|h| h == t)).collect();
    if !missing.is_empty() {
        say(&format!("rust: rustup target add {}", missing.join(" ")));
        let mut c = super::super::command(rustup);
        c.args(["target", "add"]).args(&missing);
        let rc = super::super::stream(c, say)?;
        if rc != 0 {
            return Ok(rc);
        }
    }
    let sdk = super::super::build::rust::link_check(say)?;
    say(&format!("rust: ready ({}, SDK {sdk})", TARGETS.join(", ")));
    Ok(0)
}
