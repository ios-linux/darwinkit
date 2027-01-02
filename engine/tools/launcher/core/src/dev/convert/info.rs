//! A target's adapter Info.plist: the project's INFOPLIST_FILE, INFOPLIST_KEY_* settings when GENERATE_INFOPLIST_FILE
//! = YES (the file's keys win, as in Xcode), $(SETTING) placeholders resolved in every string
use super::{c99_identifier, expand, placeholder, repr_list, repr_str, setting, Generator, Layer, Platform};
use anyhow::{Context, Result};
use plist::{Dictionary, Value};
use std::collections::BTreeSet;

/// INFOPLIST_KEY_* settings Xcode types as Boolean: YES / NO become plist booleans (Xcode 27.0)
const BOOL_KEYS: &[&str] =
    &["LSRequiresIPhoneOS", "UIRequiresFullScreen", "NSSupportsLiveActivities", "NSSupportsLiveActivitiesFrequentUpdates", "UIFileSharingEnabled", "LSSupportsOpeningDocumentsInPlace"];

impl Generator {
    /// The Info.plist of a target (app or extension); None for an app with neither a file nor generated keys. Values
    /// with $(AppIdentifierPrefix) / $(TeamIdentifierPrefix) keep them (ship's signing step fills the team in);
    /// values with other settings it cannot resolve are dropped, and so are the keys xtool sets.
    pub fn target_infoplan(&self, layers: &[Layer], target: &str, dev_region: Option<&str>, extension: bool) -> Result<Option<Dictionary>> {
        let ipf = setting(layers, "INFOPLIST_FILE");
        let mut path = ipf.as_deref().map(super::normpath);
        if let (Some(i), Some(p)) = (&ipf, &path) {
            if !std::path::Path::new(&self.proj(p)).is_file() {
                self.warn(format!("INFOPLIST_FILE {} does not exist", repr_str(i)));
                path = None;
            }
        }
        let mut plist = match &path {
            Some(p) => Value::from_file(self.proj(p)).with_context(|| p.clone())?.into_dictionary().with_context(|| format!("{p}: not a dictionary"))?,
            None => Dictionary::new(),
        };
        let generate = setting(layers, "GENERATE_INFOPLIST_FILE").as_deref() == Some("YES");
        if generate {
            let mut merged = generated_keys(layers);
            for (k, v) in plist {
                merged.insert(k, v);
            }
            plist = merged;
            if path.is_none() {
                self.warn("wrote a minimal Info.plist from INFOPLIST_KEY_* settings; review it before shipping");
            }
        } else if path.is_none() && !extension {
            self.warn("no Info.plist file and GENERATE_INFOPLIST_FILE != YES; xtool.yml gets no infoPath");
            return Ok(None);
        }

        // UIDeviceFamily from TARGETED_DEVICE_FAMILY, iphoneos families only (7, visionOS, makes App Store reject an
        // iOS bundle: ITMS-90100); Mac targets get none
        if let Some(tdf) = setting(layers, "TARGETED_DEVICE_FAMILY").filter(|_| self.platform.get() != Platform::Macos).map(|t| expand(&t, layers)).filter(|t| !t.is_empty()) {
            if !plist.contains_key("UIDeviceFamily") {
                match tdf.split(',').filter(|s| !s.trim().is_empty()).map(|s| s.trim().parse::<i64>()).collect::<Result<Vec<_>, _>>() {
                    Ok(v) => drop(plist.insert("UIDeviceFamily".into(), Value::Array(v.into_iter().filter(|f| *f == 1 || *f == 2).map(|f| Value::Integer(f.into())).collect()))),
                    Err(_) => self.warn(format!("{target}: unresolvable TARGETED_DEVICE_FAMILY {}", repr_str(&tdf))),
                }
            }
        }
        if extension {
            for (s, k) in [("ASSETCATALOG_COMPILER_GLOBAL_ACCENT_COLOR_NAME", "NSAccentColorName"), ("ASSETCATALOG_COMPILER_WIDGET_BACKGROUND_COLOR_NAME", "NSWidgetBackgroundColorName")] {
                if let Some(v) = setting(layers, s).filter(|_| !plist.contains_key(k)) {
                    plist.insert(k.into(), Value::String(v));
                }
            }
        }

        let flat = self.flat_settings(layers, target, dev_region, extension);
        let dropped = self.resolve_values(&mut plist, &flat, target);
        // Xcode names the module PRODUCT_MODULE_NAME, SwiftPM after the target: "<Xcode module>.Class" would not
        // exist at run time (UIKit: "could not load class", a black screen)
        let xcode_module = expand(&setting(layers, "PRODUCT_MODULE_NAME").unwrap_or_default(), layers);
        let spm = &flat["PRODUCT_MODULE_NAME"];
        if !xcode_module.is_empty() && xcode_module != *spm {
            rename_classes(&mut plist, &format!("{xcode_module}."), spm);
        }
        let mut owned: Vec<String> = ["CFBundleExecutable", "CFBundleIdentifier"].into_iter().filter(|k| plist.remove(k).is_some()).map(String::from).collect();
        if !owned.is_empty() || !dropped.is_empty() {
            owned.extend(dropped);
            owned.sort();
            self.warn(format!(
                "{target} Info.plist dropped {} (the first two are set by xtool from the product name and bundleID; the rest use build settings the generator cannot resolve)",
                repr_list(&owned)
            ));
        }
        if extension && !plist.contains_key("NSExtension") {
            self.warn(format!("{target} Info.plist has no NSExtension dictionary; wrote an empty one - set NSExtensionPointIdentifier by hand"));
            plist.insert("NSExtension".into(), Value::Dictionary(Dictionary::new()));
        }
        Ok(Some(plist))
    }

    /// The settings plist placeholders resolve against: every layer's (highest precedence wins, with $(inherited)) and Xcode defaults
    fn flat_settings(&self, layers: &[Layer], target: &str, dev_region: Option<&str>, extension: bool) -> Layer {
        let mut flat = Layer::new();
        for (k, _) in layers.iter().flatten() {
            if !flat.contains_key(k) {
                if let Some(v) = setting(layers, k) {
                    flat.insert(k.clone(), v);
                }
            }
        }
        for (k, v) in [
            ("TARGET_NAME", target.to_string()),
            ("PRODUCT_NAME", "$(TARGET_NAME)".into()),
            ("EXECUTABLE_NAME", "$(PRODUCT_NAME)".into()),
            ("DEVELOPMENT_LANGUAGE", dev_region.unwrap_or("en").into()),
            ("PRODUCT_BUNDLE_PACKAGE_TYPE", if extension { "XPC!" } else { "APPL" }.into()),
        ] {
            flat.entry(k.into()).or_insert(v);
        }
        flat.insert("PRODUCT_MODULE_NAME".into(), c99_identifier(target));
        if let Some(forced) = &self.forced_bundle_id {
            // an App Group named after the original bundle id cannot be granted to another team: follow --bundle-id
            let orig = format!("{}.", self.bundle_id(layers));
            let keys: Vec<String> = flat.keys().cloned().collect();
            for k in keys {
                let g = expand(&flat[&k], std::slice::from_ref(&flat));
                if g.strip_prefix("group.").is_some_and(|rest| orig.starts_with(&format!("{rest}."))) {
                    flat.insert(k, format!("group.{forced}"));
                }
            }
        }
        flat
    }

    /// Expands the placeholders of every value; removes the top-level keys left with unresolvable ones (returned)
    fn resolve_values(&self, plist: &mut Dictionary, flat: &Layer, target: &str) -> Vec<String> {
        let flat = std::slice::from_ref(flat);
        let mut kept = vec![];
        fn resolve(v: &mut Value, at: &str, flat: &[Layer], kept: &mut Vec<String>) -> bool {
            match v {
                Value::String(s) => {
                    *s = expand(s, flat);
                    let left: BTreeSet<&str> = placeholder().captures_iter(s).map(|c| c.get(1).unwrap().as_str()).collect();
                    if !left.is_empty() && left.iter().all(|l| *l == "AppIdentifierPrefix" || *l == "TeamIdentifierPrefix") {
                        kept.push(at.to_string());
                        return true;
                    }
                    !s.contains("$(")
                }
                Value::Array(a) => a.iter_mut().enumerate().fold(true, |ok, (i, x)| resolve(x, &format!("{at}[{i}]"), flat, kept) && ok),
                Value::Dictionary(d) => d.iter_mut().fold(true, |ok, (k, x)| resolve(x, &if at.is_empty() { k.clone() } else { format!("{at}.{k}") }, flat, kept) && ok),
                _ => true,
            }
        }
        let mut dropped = vec![];
        for k in plist.keys().cloned().collect::<Vec<_>>() {
            if !resolve(plist.get_mut(&k).unwrap(), &k, flat, &mut kept) {
                plist.remove(&k);
                dropped.push(k);
            }
        }
        if !kept.is_empty() {
            kept.sort();
            kept.dedup();
            self.warn(format!("{target} Info.plist keeps {} with $(AppIdentifierPrefix)-style placeholders; fill-team-prefix.py fills them from the signing team before packaging", repr_list(&kept)));
        }
        dropped
    }
}

/// The INFOPLIST_KEY_* settings as plist keys (resolved via highest-precedence layer with `$(inherited)` expansion)
fn generated_keys(layers: &[Layer]) -> Dictionary {
    let mut g = Dictionary::new();
    let mut seen = std::collections::HashSet::new();
    for (k, _) in layers.iter().flatten() {
        let Some(key) = k.strip_prefix("INFOPLIST_KEY_").filter(|_| !k.contains("[sdk=")) else { continue };
        if !seen.insert(k.as_str()) {
            continue;
        }
        let Some(raw) = setting(layers, k) else { continue };
        let v = expand(&raw, layers);
        if key.starts_with("UISupportedInterfaceOrientations") {
            let name = if key.ends_with("_iPad") { "UISupportedInterfaceOrientations~ipad" } else { "UISupportedInterfaceOrientations" };
            g.insert(name.into(), Value::Array(v.split_whitespace().map(|s| Value::String(s.into())).collect()));
        } else if key == "UILaunchScreen_Generation" {
            if v == "YES" {
                g.insert("UILaunchScreen".into(), Value::Dictionary(Dictionary::new()));
            }
        } else if BOOL_KEYS.contains(&key) && (v == "YES" || v == "NO") {
            g.insert(key.into(), Value::Boolean(v == "YES"));
        } else {
            g.insert(key.into(), Value::String(v));
        }
    }
    g
}

/// Points the class keys at the SwiftPM module
fn rename_classes(d: &mut Dictionary, from: &str, to: &str) {
    fn go(v: &mut Value, from: &str, to: &str) {
        match v {
            Value::Dictionary(d) => rename_classes(d, from, to),
            Value::Array(a) => a.iter_mut().for_each(|x| go(x, from, to)),
            _ => {}
        }
    }
    for (k, v) in d.iter_mut() {
        match v {
            Value::String(s) if ["UISceneDelegateClassName", "NSPrincipalClass", "NSExtensionPrincipalClass"].contains(&k.as_str()) && s.starts_with(from) => {
                *s = format!("{to}.{}", &s[from.len()..]);
            }
            v => go(v, from, to),
        }
    }
}
