//! The external tools' versions, commits and checksums (tools/dev/pins.toml, built into the binary)
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Pin {
    pub repo: String,
    pub version: String,
    pub commit: String,
    /// xtool: the stamp its SDKs carry
    pub sdk_stamp: String,
    /// with {version}, {commit}, {arch}, {arch_NAME}
    pub url: String,
    /// per machine (x86_64, aarch64)
    pub sha256: BTreeMap<String, String>,
    /// NAME -> machine -> what that project calls it ({arch_NAME} in url)
    pub arch_names: BTreeMap<String, BTreeMap<String, String>>,
    /// several repositories' tags (oss)
    pub tags: BTreeMap<String, String>,
    /// files under url and their SHA-256 (the Developer Disk Image)
    pub files: BTreeMap<String, String>,
}

/// This machine as the pins name it
pub fn arch() -> &'static str {
    std::env::consts::ARCH
}

impl Pin {
    /// The download URL for this machine
    pub fn url(&self) -> String {
        let mut u = self.url.replace("{version}", &self.version).replace("{commit}", &self.commit).replace("{arch}", arch());
        for (name, m) in &self.arch_names {
            if let Some(v) = m.get(arch()) {
                u = u.replace(&format!("{{arch_{name}}}"), v);
            }
        }
        u
    }

    /// The download's SHA-256 for this machine
    pub fn sha256(&self) -> Result<&str> {
        self.sha256.get(arch()).map(String::as_str).with_context(|| format!("no build of {} for {}", self.url, arch()))
    }
}

/// Every pin
pub fn all() -> &'static BTreeMap<String, Pin> {
    static P: std::sync::OnceLock<BTreeMap<String, Pin>> = std::sync::OnceLock::new();
    P.get_or_init(|| toml::from_str(include_str!("../../../../dev/pins.toml")).expect("tools/dev/pins.toml"))
}

/// One pin (a section of pins.toml: its absence is a build mistake)
pub fn get(name: &str) -> &'static Pin {
    all().get(name).unwrap_or_else(|| panic!("tools/dev/pins.toml has no [{name}]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_expands() {
        let p = get("ipsw");
        let u = p.url();
        assert!(!u.contains('{'), "{u}");
        assert!(u.contains(&p.version));
        assert_eq!(p.sha256().unwrap().len(), 64);
        for (n, p) in all() {
            assert!(!p.url().contains('{'), "[{n}] {}", p.url());
            assert!(p.sha256.values().all(|s| s.len() == 64), "[{n}]");
        }
        assert_eq!(get("xtool").commit.len(), 40);
    }
}
