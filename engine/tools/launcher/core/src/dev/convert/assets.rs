//! The asset symbol extensions Xcode writes when ASSETCATALOG_COMPILER_GENERATE_SWIFT_ASSET_SYMBOL_EXTENSIONS = YES
//! (Color.brandBlue, UIColor(.brandBlue), Image.logo): a package target gets the symbols only, so code using the
//! shortcuts would not build. Named as actool (tools/dev/actool's AssetSymbols.swiftName) names the symbols.
use super::{is_dir, listdir, repr_str, setting, Generator, Layer, Line, Platform};
use crate::exit::fail;
use anyhow::Result;
use unicode_general_category::{get_general_category as cat, GeneralCategory as G};

/// Members the SDK has already: Xcode leaves an asset of that name out of the shortcuts
fn sdk_members(kind: &str) -> &'static str {
    match kind {
        "Color" => "accentColor black blue brown clear cyan gray green indigo mint orange pink primary purple red secondary teal white yellow",
        "UIColor" => "black blue brown clear cyan darkGray darkText gray green label lightGray lightText link magenta orange placeholderText purple red separator tintColor white yellow",
        "NSColor" => "black blue brown clear cyan darkGray gray green labelColor lightGray magenta orange purple red white yellow",
        "UIImage" => "actions add checkmark remove strokedCheckmark",
        _ => "",
    }
}

/// Swift keywords a member declaration escapes
const KEYWORDS: &str = "associatedtype class deinit enum extension fileprivate func import init inout internal let open operator private precedencegroup protocol public rethrows static struct subscript typealias var break case catch continue default defer do else fallthrough for guard if in repeat return throw switch where while Any as await false is nil self Self super throws true try";

/// CJK ideographs Unicode gives a numeric value (Numeric_Type=Numeric): Swift's Character.isNumber sees them
const CJK_NUMERIC: &str =
    "㐅㒃㠪㭍一七万三两九二五亖京亿什仟仨伍佰俩倆億兆兩八六十千卄卅卌叁参參叄四壱壹幺廾廿弌弍弎弐拐拾捌柒洞漆玖百皕秭肆萬貮貳贰鈎钩阡陆陌陸零參拾兩零六陸什𠀁𠁤𠃢𠄡𠤪𠦃𠦌𠦜𠫪𠫽𠬙𢎐𢦘𣬛𦉭廾";

fn is_mark(c: char) -> bool {
    matches!(cat(c), G::NonspacingMark | G::SpacingMark | G::EnclosingMark)
}

fn is_number(c: char) -> bool {
    matches!(cat(c), G::DecimalNumber | G::LetterNumber | G::OtherNumber) || CJK_NUMERIC.contains(c)
}

/// Character.isLetter || isNumber of a character's first code point (Alphabetic includes the circled and squared
/// letter symbols)
fn letter_or_number(c: char) -> bool {
    let n = c as u32;
    matches!(cat(c), G::UppercaseLetter | G::LowercaseLetter | G::TitlecaseLetter | G::ModifierLetter | G::OtherLetter)
        || is_number(c)
        || [(0x24B6, 0x24E9), (0x1F130, 0x1F149), (0x1F150, 0x1F169), (0x1F170, 0x1F189)].iter().any(|(lo, hi)| (*lo..=*hi).contains(&n))
}

/// Approximate Swift Characters: a code point with the marks after it (format characters are refused before)
fn characters(s: &str) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    for c in s.chars() {
        match v.last_mut() {
            Some(l) if is_mark(c) => l.push(c),
            _ => v.push(c.into()),
        }
    }
    v
}

/// The name actool gives an asset's symbol: "brand-blue" -> brandBlue, "URL" -> url, "Icons/Star" -> iconsStar.
/// Words are the runs of letters and numbers. Refused when the mapping cannot be told (a leading combining mark, a
/// format character such as U+200D, an unassigned code point).
pub fn asset_symbol_name(name: &str) -> Result<String> {
    let chars = characters(name);
    let lead = chars.first().and_then(|c| c.chars().next()).filter(|c| matches!(cat(*c), G::NonspacingMark | G::SpacingMark));
    if let Some(c) = lead.or_else(|| name.chars().find(|c| matches!(cat(*c), G::Unassigned | G::Format))) {
        anyhow::bail!(
            "asset {}: cannot tell the name actool gives it (U+{:04X}: a leading combining mark, a format character such as U+200D, or a code point Unicode 16.0 does not know); rename it, or convert with ASSETCATALOG_COMPILER_GENERATE_SWIFT_ASSET_SYMBOL_EXTENSIONS = NO",
            repr_str(name),
            c as u32
        );
    }
    let mut parts: Vec<Vec<String>> = vec![];
    let mut word = vec![];
    for c in chars {
        if letter_or_number(c.chars().next().unwrap()) {
            word.push(c);
        } else if !word.is_empty() {
            parts.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        parts.push(word);
    }
    let Some(first) = parts.first() else { return Ok("_".into()) };
    let f = first.concat();
    let head = if f == f.to_uppercase() { f.to_lowercase() } else { first[0].to_lowercase() + &first[1..].concat() };
    let out = head + &parts[1..].iter().map(|p| p[0].to_uppercase() + &p[1..].concat()).collect::<String>();
    Ok(if out.chars().next().is_some_and(is_number) { format!("_{out}") } else { out })
}

/// A symbol as a member declaration and reference (keywords in backticks); `_`, Type and Protocol cannot be one
pub fn swift_member(name: &str) -> Result<String> {
    if matches!(name, "_" | "Type" | "Protocol") {
        anyhow::bail!("symbol name {} cannot be a Swift member", repr_str(name));
    }
    Ok(if KEYWORDS.split_whitespace().any(|k| k == name) { format!("`{name}`") } else { name.into() })
}

/// (name, is a color) of every color set and image set of a catalog, with the folder namespaces actool uses
pub fn catalog_names(catalog: &str) -> Vec<(String, bool)> {
    fn namespaced(dir: &str) -> bool {
        let v: Option<serde_json::Value> = std::fs::read(format!("{dir}/Contents.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        v.is_some_and(|v| v["properties"]["provides-namespace"].as_bool() == Some(true))
    }
    fn walk(dir: &str, prefix: &str, out: &mut Vec<(String, bool)>) {
        for child in listdir(dir) {
            let p = format!("{dir}/{child}");
            let (base, ext) = crate::dev::xcbuild::path::splitext(&child);
            match ext {
                ".colorset" => out.push((format!("{prefix}{base}"), true)),
                ".imageset" => out.push((format!("{prefix}{base}"), false)),
                "" if is_dir(&p) => walk(&p, &if namespaced(&p) { format!("{prefix}{base}/") } else { prefix.into() }, out),
                _ => {}
            }
        }
    }
    let mut out = vec![];
    walk(catalog, "", &mut out);
    out
}

/// The Swift of the asset symbol extensions
pub fn symbol_extensions(assets: &[(String, bool)], platform: Platform) -> Result<String> {
    for (n, _) in assets {
        asset_symbol_name(n).and_then(|s| swift_member(&s)).map_err(|e| anyhow::anyhow!("asset {}: {e}; rename it", repr_str(n)))?;
    }
    let names = |color: bool| -> std::collections::BTreeSet<String> { assets.iter().filter(|(_, c)| *c == color).map(|(n, _)| asset_symbol_name(n).unwrap()).collect() };
    let (colors, images) = (names(true), names(false));
    let (kit, color, image) = if platform == Platform::Macos { ("AppKit", "NSColor", "NSImage") } else { ("UIKit", "UIColor", "UIImage") };
    let mut l: Vec<String> = [
        "// Generated by x86sim dev convert: the asset symbol extensions Xcode",
        "// writes (ASSETCATALOG_COMPILER_GENERATE_SWIFT_ASSET_SYMBOL_EXTENSIONS).",
        "// Guarded as the asset symbols themselves: nothing on a toolchain without",
        "// DeveloperToolsSupport.",
        "#if canImport(DeveloperToolsSupport)",
        "import DeveloperToolsSupport",
        "import SwiftUI",
    ]
    .map(String::from)
    .into();
    l.extend([format!("#if canImport({kit})"), format!("import {kit}"), "#endif".into(), String::new()]);
    let mut block = |kind: &str, resource: &str, names: &std::collections::BTreeSet<String>, init: &dyn Fn(&str) -> String, guard: Option<&str>| {
        let names: Vec<&String> = names.iter().filter(|n| !sdk_members(kind).split_whitespace().any(|m| m == n.as_str())).collect();
        if names.is_empty() {
            return;
        }
        if let Some(g) = guard {
            l.push(format!("#if canImport({g})"));
        }
        l.push("@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, *)".into());
        l.push(format!("extension {kind} {{"));
        for n in names {
            let m = swift_member(n).unwrap();
            l.push(format!("    static var {m}: {kind} {{ {} }}", init(&format!("DeveloperToolsSupport.{resource}.{m}"))));
        }
        l.push("}".into());
        if guard.is_some() {
            l.push("#endif".into());
        }
        l.push(String::new());
    };
    block("Color", "ColorResource", &colors, &|r| format!("Color({r})"), None);
    block(color, "ColorResource", &colors, &|r| format!("{color}(resource: {r})"), Some(kit));
    block("Image", "ImageResource", &images, &|r| format!("Image({r})"), None);
    block(image, "ImageResource", &images, &|r| format!("{image}(resource: {r})"), Some(kit));
    l.push("#endif  // canImport(DeveloperToolsSupport)".into());
    Ok(l.join("\n") + "\n")
}

impl Generator {
    pub(super) fn write_asset_symbol_extensions(&self, name: &str, layers: &[Layer], resources: &[(String, String)]) -> Result<()> {
        const KEY: &str = "ASSETCATALOG_COMPILER_GENERATE_SWIFT_ASSET_SYMBOL_EXTENSIONS";
        if setting(layers, KEY).unwrap_or_default().to_uppercase() != "YES" {
            return Ok(());
        }
        let src = format!("{}/Sources/{name}", self.out_dir);
        let mut assets: Vec<(String, bool)> =
            resources.iter().filter(|(k, r)| k == ".process" && r.ends_with(".xcassets")).map(|(_, r)| format!("{src}/{r}")).filter(|c| is_dir(c)).flat_map(|c| catalog_names(&c)).collect();
        assets.sort();
        assets.dedup();
        if assets.is_empty() {
            return Ok(());
        }
        let txt = symbol_extensions(&assets, self.platform.get()).map_err(|e| fail(1, format!("error: asset symbol extensions: {e}")))?;
        std::fs::write(format!("{src}/GeneratedAssetSymbolExtensions.swift"), txt)?;
        self.say(Line::Out(format!("wrote Sources/{name}/GeneratedAssetSymbolExtensions.swift ({KEY} = YES, {} assets)", assets.len())));
        Ok(())
    }
}
