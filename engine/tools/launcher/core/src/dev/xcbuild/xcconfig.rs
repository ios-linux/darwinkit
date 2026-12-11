//! .xcconfig files: `KEY = value` and `KEY[cond] = value` assignments in order, `#include` / `#include?` followed,
//! `//` comments (not a URL's `://`). Each assignment of a key already set starts a new settings level, so its
//! `$(inherited)` is the earlier assignment, as in Xcode.
use super::path;
use super::settings::{cond_match, Ctx, Layer};
use regex_lite::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

static INCLUDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^#include\??\s+"([^"]+)""#).unwrap());
static ASSIGN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])*)\s*=\s*(.*)$").unwrap());

/// The (KEY, VALUE) assignments of an xcconfig and what it includes, conditions as written
pub fn load(file: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    read(file, &mut HashSet::new(), &mut out);
    out
}

fn read(file: &str, seen: &mut HashSet<String>, out: &mut Vec<(String, String)>) {
    let file = path::normpath(file);
    if !std::path::Path::new(&file).is_file() || !seen.insert(file.clone()) {
        return;
    }
    let text = String::from_utf8_lossy(&std::fs::read(&file).unwrap_or_default()).replace("\r\n", "\n").replace('\r', "\n");
    for line in text.lines().map(str::trim) {
        if let Some(c) = INCLUDE.captures(line) {
            read(&path::join(path::dirname(&file), &c[1]), seen, out);
            continue;
        }
        if line.starts_with("//") || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        // a // comment ends the line, except a URL's ://
        let b = line.as_bytes();
        let cut = (0..b.len()).find(|&i| b[i..].starts_with(b"//") && (i == 0 || b[i - 1] != b':'));
        if let Some(c) = ASSIGN.captures(&line[..cut.unwrap_or(line.len())]) {
            out.push((c[1].to_string(), c[2].trim_end_matches(';').trim().to_string()));
        }
    }
}

/// An xcconfig's assignments as settings levels (only conditions that match the build)
pub fn layers(assignments: &[(String, String)], ctx: &Ctx) -> Vec<Layer> {
    let mut layers = vec![Layer::new()];
    for (k, v) in assignments {
        let (base, cond) = k.split_once('[').map_or((k.as_str(), ""), |(b, c)| (b, c));
        if !cond.is_empty() && !cond_match(&format!("[{cond}"), ctx) {
            continue;
        }
        if layers.last().unwrap().contains_key(base) {
            layers.push(Layer::new());
        }
        layers.last_mut().unwrap().insert(base.to_string(), v.clone());
    }
    layers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::xcbuild::settings::Settings;

    #[test]
    fn levels() {
        let d = std::env::temp_dir().join(format!("x86sim-xcconfig-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("base.xcconfig"), "FLAGS = -base\n").unwrap();
        std::fs::write(
            d.join("a.xcconfig"),
            "#include \"base.xcconfig\"\n#include? \"missing.xcconfig\"\n// comment = no\nFLAGS = $(inherited) -a // a comment\nURL = https://x.org/y;\nFLAGS[sdk=iphonesimulator*] = $(inherited) -sim\nFLAGS[sdk=iphoneos*] = -dev\nOTHER=1;\n",
        )
        .unwrap();
        let a = load(d.join("a.xcconfig").to_str().unwrap());
        assert_eq!(a.len(), 6);
        assert_eq!(a[4], ("FLAGS[sdk=iphoneos*]".to_string(), "-dev".to_string()));
        let ctx = [("sdk", "iphonesimulator27.2".to_string())];
        let mut l = vec![[("FLAGS".to_string(), "-default".to_string())].into_iter().collect()];
        l.extend(layers(&a, &ctx));
        let s = Settings::new(l);
        assert_eq!(s.get("FLAGS"), "-base -a -sim");
        assert_eq!((s.get("URL"), s.get("OTHER")), ("https://x.org/y".to_string(), "1".to_string()));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
