//! Xcode's simulator device types read on Linux from Xcode.xip (its XcodeSystemResources.pkg, the package Xcode
//! installs /Library/Developer/CoreSimulator/Profiles/DeviceTypes from), written as cli/lib/devicetypes-a64.json and
//! devicetype-<model>.json. Only data derived from the plists is written, no Apple binaries.
//!
//! devicetypes-a64.json maps a name to model (modelIdentifier), class (productClass), w/h/pitch (capabilities
//! ScreenDimensionsCapability), scale, suffix (SIMULATOR_LEGACY_ASSET_SUFFIX) and json (its devicetype-<model>.json,
//! the capabilities.plist as JSON: what SIMULATOR_CAPABILITIES carries; device types sharing a model share the first
//! one's). Which iPhones / iPads the iOS runtime takes comes from the installed runtime's profile.plist
//! (supportedProductFamilyIDs, unsupportedDeviceTypes) and each type's min/maxRuntimeVersion; `include_unsupported`
//! also takes the ones it refuses (iPhone Duo on 27.2) with a "note". Apple TV, Watch and Vision Pro follow with a
//! "platform". The order is the committed file's (CoreSimulator's own, not in the plists); a new type goes before
//! the first of its family with an older minRuntimeVersion.
use anyhow::{bail, Context, Result};
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// x86Sim's own device types, not Apple's: (name, the Apple type it is drawn from, divisor of its pixels, scale and
/// pitch). Apple Vision Pro (at 1080p): the same points at scale 1, as Apple's Apple TV "(at 1080p)" variants.
const X86SIM_TYPES: [(&str, &str, u32); 1] = [("Apple Vision Pro (at 1080p)", "Apple Vision Pro", 2)];
/// The iOS runtime the committed files are made for
pub const RUNTIME: &str = "27.2";
/// The other platforms' product families
const PLATFORMS: [(u64, &str); 3] = [(3, "tvos"), (4, "watchos"), (7, "xros")];

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    model: String,
    class: String,
    w: String,
    h: String,
    scale: String,
    pitch: String,
    suffix: String,
    json: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// A device type's profile.plist and capabilities.plist
#[derive(Default)]
struct DeviceType {
    profile: Dictionary,
    caps: Option<Dictionary>,
}

impl DeviceType {
    fn str(&self, k: &str) -> Option<&str> {
        self.profile.get(k).and_then(Value::as_string)
    }
    fn ints(&self, k: &str) -> Vec<u64> {
        self.profile.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_unsigned_integer).collect()).unwrap_or_default()
    }
    fn min(&self) -> Vec<u64> {
        ver(self.str("minRuntimeVersion").unwrap_or("0"))
    }
    fn arm64(&self) -> bool {
        self.profile.get("supportedArchs").and_then(Value::as_array).is_none_or(|a| a.iter().any(|x| x.as_string() == Some("arm64")))
    }
    fn allowed(&self, rt: &[u64]) -> bool {
        self.min().as_slice() <= rt && rt <= ver(self.str("maxRuntimeVersion").unwrap_or("99.99")).as_slice()
    }
}

fn ver(s: &str) -> Vec<u64> {
    s.split('.').map(|x| x.parse().unwrap_or(0)).collect()
}

/// The device types in a .xip, a .pkg or an Xcode.app, by bundle name ("iPhone 17 Pro.simdevicetype")
fn load(src: &Path, say: &mut dyn FnMut(&str)) -> Result<BTreeMap<String, DeviceType>> {
    let re = regex_lite::Regex::new(r"(?:^|/)DeviceTypes/([^/]+\.simdevicetype)/Contents/Resources/(profile|capabilities)\.plist$")?;
    let pkg = if src.is_dir() { src.join(crate::xip::SYSTEM_RESOURCES) } else { src.to_path_buf() };
    say(&format!("reading {} (the archive is streamed until XcodeSystemResources.pkg)", src.display()));
    let mut types: BTreeMap<String, DeviceType> = BTreeMap::new();
    crate::xip::system_resources(
        &pkg,
        &mut |e, r| {
            if let Some(m) = re.captures(&e.name) {
                let d = plist::from_bytes::<Dictionary>(&crate::xip::read_all(r)?).with_context(|| e.name.clone())?;
                let t = types.entry(m[1].to_string()).or_default();
                if &m[2] == "profile" {
                    t.profile = d;
                } else {
                    t.caps = Some(d);
                }
            }
            Ok(true)
        },
        &mut |_, _| Ok(false),
    )?;
    Ok(types)
}

/// (build, profile.plist) of the newest installed iOS `rtver` runtime that takes every device type (no
/// restrictedToDeviceTypes: a device-specific build like 24B91016s is left out)
fn ios_runtime(rtver: &str) -> Result<(String, Dictionary)> {
    let mut found = vec![];
    let runtimes = crate::aot::repo_root().join("runtimes");
    let want = format!("ios-{rtver}-");
    let mut dirs: Vec<_> = std::fs::read_dir(&runtimes)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(&want)).collect();
    dirs.sort();
    for d in dirs {
        let rts = runtimes.join(&d).join("extracted/Library/Developer/CoreSimulator/Profiles/Runtimes");
        let mut rt: Vec<_> = std::fs::read_dir(&rts).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "simruntime")).collect();
        rt.sort();
        for r in rt {
            let Ok(prof) = plist::from_file::<_, Dictionary>(r.join("Contents/Resources/profile.plist")) else { continue };
            if prof.get("restrictedToDeviceTypes").and_then(Value::as_array).is_none_or(|a| a.is_empty()) {
                found.push((d.split('-').nth(2).unwrap_or("").to_string(), prof));
            }
        }
    }
    found.pop().with_context(|| format!("no iOS {rtver} runtime in runtimes/ (x86sim runtime list ios; x86sim runtime fetch BUILD)"))
}

/// A plist value as JSON the way `plutil -convert json` writes it (integral reals as integers), dictionaries sorted
fn json(v: &Value) -> Result<serde_json::Value> {
    use serde_json::Value as J;
    Ok(match v {
        Value::Dictionary(d) => J::Object(d.iter().map(|(k, v)| Ok((k.clone(), json(v)?))).collect::<Result<_>>()?),
        Value::Array(a) => J::Array(a.iter().map(json).collect::<Result<_>>()?),
        Value::Boolean(b) => J::Bool(*b),
        Value::Integer(i) => i.as_signed().map(J::from).or(i.as_unsigned().map(J::from)).context("integer")?,
        Value::Real(r) if r.fract() == 0.0 && r.abs() < 9e15 => J::from(*r as i64),
        Value::Real(r) => J::from(*r),
        Value::String(s) => J::from(s.as_str()),
        _ => bail!("a plist value JSON has no form for: {v:?}"),
    })
}

/// A number or string plist value as text ("3840", "460", "1.5")
fn text(v: Option<&Value>) -> String {
    match json(v.unwrap_or(&Value::Integer(0.into()))) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(n) => n.to_string(),
        Err(_) => String::new(),
    }
}

fn number(v: Option<&Value>) -> f64 {
    v.and_then(|v| v.as_real().or(v.as_signed_integer().map(|i| i as f64)).or(v.as_string().and_then(|s| s.parse().ok()))).unwrap_or(0.0)
}

/// JSON with one-space indents and non-ASCII escaped (  in "Apple TV"), as the committed files are
/// A model identifier that can name a file: letters, digits and `,._-`, not starting with a dot
fn model_name_ok(m: &str) -> bool {
    !m.is_empty() && m.len() <= 64 && !m.starts_with('.') && m.chars().all(|c| c.is_ascii_alphanumeric() || ",._-".contains(c))
}

fn write_json(p: &Path, v: &impl Serialize, newline: bool) -> Result<()> {
    let mut b = vec![];
    v.serialize(&mut serde_json::Serializer::with_formatter(&mut b, serde_json::ser::PrettyFormatter::with_indent(b" ")))?;
    let mut s = String::with_capacity(b.len());
    for c in String::from_utf8(b)?.chars() {
        if c.is_ascii() {
            s.push(c);
        } else {
            for u in c.encode_utf16(&mut [0; 2]) {
                s += &format!("\\u{u:04x}");
            }
        }
    }
    if newline {
        s.push('\n');
    }
    std::fs::write(p, s).with_context(|| p.display().to_string())
}

/// Writes devicetypes-a64.json and the devicetype-<model>.json files for iOS `rtver` into `out`; `lib` has the
/// committed devicetypes-a64.json whose order is kept. Returns what it wrote, in a line or two.
pub fn extract(src: &Path, out: &Path, lib: &Path, rtver: &str, include_unsupported: bool, say: &mut dyn FnMut(&str)) -> Result<String> {
    let types = load(src, say)?;
    if types.is_empty() {
        bail!("{}: no device types found", src.display());
    }
    std::fs::create_dir_all(out)?;
    let (build, rprof) = ios_runtime(rtver)?;
    let rt = ver(rtver);
    let rfams: Vec<u64> =
        rprof.get("supportedProductFamilyIDs").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_unsigned_integer).filter(|f| *f == 1 || *f == 2).collect()).unwrap_or_default();
    let refused: HashSet<&str> = rprof.get("unsupportedDeviceTypes").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_string).collect()).unwrap_or_default();
    let none = DeviceType::default();
    let t = |b: &str| types.get(b).unwrap_or(&none);
    let (mut supported, mut bundles) = (HashSet::new(), vec![]);
    for (b, d) in &types {
        if !(d.ints("supportedProductFamilyIDs").iter().any(|f| rfams.contains(f)) && (b.starts_with("iPhone") || b.starts_with("iPad")) && d.allowed(&rt)) {
            continue;
        }
        if !refused.contains(d.str("modelIdentifier").unwrap_or("")) && d.arm64() {
            supported.insert(b.as_str());
            bundles.push(b.as_str());
        } else if include_unsupported {
            bundles.push(b.as_str());
        }
    }
    // CoreSimulator's order: the committed file's; a new one before the first of its family with an older minimum
    let order: Vec<String> = std::fs::read(lib.join("devicetypes-a64.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<IndexMap<String, serde_json::Value>>(&b).ok())
        .map(|m| m.into_iter().filter(|(_, v)| v.get("platform").is_none()).map(|(k, _)| k + ".simdevicetype").collect())
        .unwrap_or_default();
    let ipad = |b: &str| b.starts_with("iPad");
    let mut ordered: Vec<&str> = order.iter().map(String::as_str).filter(|b| bundles.contains(b)).collect();
    let mut new: Vec<&str> = bundles.iter().copied().filter(|b| !order.iter().any(|o| o == b)).collect();
    new.sort_by_key(|b| std::cmp::Reverse(t(b).min()));
    for b in new {
        let same: Vec<usize> = (0..ordered.len()).filter(|&i| ipad(ordered[i]) == ipad(b)).collect();
        let at = match (same.iter().find(|&&i| t(ordered[i]).min() < t(b).min()), same.last()) {
            (Some(&i), _) => i,
            (None, Some(&i)) => i + 1,
            (None, None) if ipad(b) => ordered.len(),
            (None, None) => ordered.iter().position(|x| ipad(x)).unwrap_or(ordered.len()),
        };
        ordered.insert(at, b);
    }
    // the other platforms, newest first as Xcode lists them (model identifier generation, then name)
    let mut plat: IndexMap<&str, Option<&str>> = ordered.iter().map(|b| (*b, None)).collect();
    for (fam, key) in PLATFORMS {
        let gen = |b: &str| -> Vec<u64> { t(b).str("modelIdentifier").unwrap_or("").split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).map(|s| s.parse().unwrap_or(0)).collect() };
        let mut c: Vec<&str> = types.iter().filter(|(_, d)| d.ints("supportedProductFamilyIDs").contains(&fam) && d.allowed(&rt) && d.arm64()).map(|(b, _)| b.as_str()).collect();
        c.sort_by_key(|b| std::cmp::Reverse((gen(b), *b)));
        for b in c {
            plat.insert(b, Some(key));
        }
    }
    let (mut all, mut written) = (IndexMap::new(), HashSet::new());
    for (b, platform) in plat {
        let d = t(b);
        let caps = d.caps.as_ref().with_context(|| format!("{b}: no capabilities.plist"))?;
        let c = caps.get("capabilities").and_then(Value::as_dictionary).with_context(|| format!("{b}: no capabilities"))?;
        let sd = c.get("ScreenDimensionsCapability").and_then(Value::as_dictionary).with_context(|| format!("{b}: no ScreenDimensionsCapability"))?;
        let model = d.str("modelIdentifier").with_context(|| format!("{b}: no modelIdentifier"))?.to_string();
        // it names a file: Apple's are like iPhone18,3 or RealityDevice14,1
        if !model_name_ok(&model) {
            bail!("{b}: modelIdentifier {model:?} is not a model name");
        }
        let js = format!("devicetype-{}.json", model.to_lowercase());
        let tv = c.get("ArtworkTraits").and_then(Value::as_dictionary).and_then(|a| a.get("ArtworkDeviceIdiom")).and_then(Value::as_string) == Some("tv");
        // tvOS lays out 1920x1080 points: a 3840x2160 Apple TV's scale is 2 (MobileGestalt's main-screen-scale says 1,
        // and the UI filled a quarter of the screen), its "(at 1080p)" variant's 1
        let scale = if tv { number(sd.get("main-screen-width")) / 1920.0 } else { number(sd.get("main-screen-scale")) };
        let fams = d.ints("supportedProductFamilyIDs");
        let suffix = match d.profile.get("environment").and_then(Value::as_dictionary).and_then(|e| e.get("SIMULATOR_LEGACY_ASSET_SUFFIX")).and_then(Value::as_string) {
            Some(s) => s,
            None if platform.is_some() => "",
            None if fams.contains(&2) => "ipad",
            None => "iphone",
        };
        let note = (platform.is_none() && !supported.contains(b))
            .then(|| format!("iOS {rtver} lists it as unsupported (Xcode can't create it on this runtime); it has a build of its own (iPhone Duo: 27.2 24B91016s, x86sim runtime fetch 24B91016s)"));
        let e = Entry {
            model,
            class: d.str("productClass").unwrap_or("").to_string(),
            w: text(sd.get("main-screen-width")),
            h: text(sd.get("main-screen-height")),
            scale: format!("{scale:.6}"),
            pitch: format!("{:.6}", number(sd.get("main-screen-pitch"))),
            suffix: suffix.to_string(),
            json: js.clone(),
            platform: platform.map(String::from),
            note,
        };
        if written.insert(js.clone()) {
            write_json(&out.join(&js), &json(&Value::Dictionary(caps.clone()))?, false)?;
        }
        let name = b.trim_end_matches(".simdevicetype");
        all.insert(name.to_string(), e.clone());
        // x86Sim's own device types: a variant of an Apple one right after it
        for (xname, _, div) in X86SIM_TYPES.iter().filter(|x| x.1 == name) {
            let f = |s: &str| s.parse::<f64>().unwrap_or(0.0) / *div as f64;
            let x = Entry {
                w: (e.w.parse::<u32>().unwrap_or(0) / div).to_string(),
                h: (e.h.parse::<u32>().unwrap_or(0) / div).to_string(),
                scale: format!("{:.6}", f(&e.scale)),
                pitch: format!("{:.6}", f(&e.pitch)),
                ..e.clone()
            };
            all.insert(xname.to_string(), x);
        }
    }
    write_json(&out.join("devicetypes-a64.json"), &all, true)?;
    let others = all.values().filter(|e| e.platform.is_some()).count();
    Ok(format!("{others} of them Apple TV / Apple Watch / Apple Vision Pro\n{} device types ({} capability files) for iOS {rtver} {build}", all.len(), written.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_numbers_as_plutil_json() {
        assert_eq!(json(&Value::Real(326.0)).unwrap(), serde_json::json!(326));
        assert_eq!(json(&Value::Real(47.33333206176758)).unwrap().to_string(), "47.33333206176758");
        assert_eq!(text(Some(&Value::String("1920".into()))), "1920");
        assert_eq!(text(Some(&Value::Real(2622.0))), "2622");
        assert_eq!(number(Some(&Value::String("2".into()))), 2.0);
    }

    #[test]
    fn json_escapes_non_ascii() {
        let p = std::env::temp_dir().join(format!("x86sim-dt-{}.json", std::process::id()));
        write_json(&p, &serde_json::json!({"b": "Apple\u{a0}TV", "a": [1, {}]}), true).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{\n \"a\": [\n  1,\n  {}\n ],\n \"b\": \"Apple\\u00a0TV\"\n}\n");
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn versions_compare_as_lists() {
        assert!(ver("27.2") > ver("27"));
        assert!(ver("9.0") < ver("27.0"));
    }

    #[test]
    fn model_identifiers_that_are_not_file_names_are_refused() {
        assert!(super::model_name_ok("iPhone18,3"));
        assert!(super::model_name_ok("RealityDevice14,1"));
        for bad in ["", "../x", "a/b", ".hidden", "iPhone 18"] {
            assert!(!super::model_name_ok(bad), "{bad}");
        }
    }
}
