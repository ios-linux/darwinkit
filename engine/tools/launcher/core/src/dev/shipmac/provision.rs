//! `x86sim dev ship-mac provision`: Developer ID provisioning through the App Store Connect API, run in the package
//! directory. Each bundle (the app, then each xtool.yml extension) gets its bundle id registered (MAC_OS), the
//! capabilities its entitlements claim enabled (ICLOUD for icloud-*, PUSH_NOTIFICATIONS for aps-environment,
//! APP_GROUPS for an AppGroup), and a MAC_APP_DIRECT profile for the Developer ID certificate written to
//! build/provision/ (app.provisionprofile, <product>.provisionprofile: the names ship-mac embeds). Apple's API cannot
//! attach specific App Group or iCloud container ids, so the profile's grants are compared with the claims and what
//! lacks backing is listed (ship without those keys).
use super::super::py::repr_list;
use super::super::ship::{asc, crypto, sign};
use super::{env, expand, Package};
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(clap::Args, Debug)]
pub struct Opts {
    /// the app's entitlements (default: an *.entitlements file in its target)
    entitlements: Option<PathBuf>,
    /// delete and remake active profiles too
    #[arg(long)]
    force: bool,
}

/// Restricted keys outside com.apple.developer.* that need profile backing
const RESTRICTED: [&str; 3] = ["com.apple.developer.aps-environment", "com.apple.developer.ubiquity-kvstore-identifier", "com.apple.security.application-groups"];

/// (product, bundle id, Info.plist path) for the app, then each extension
fn yml_entries(text: &str) -> Vec<[String; 3]> {
    let item = regex_lite::Regex::new(r"^\s*-\s*product:\s*(.+?)\s*$").unwrap();
    let field = regex_lite::Regex::new(r"^\s*(bundleID|infoPath|product):\s*(.+?)\s*$").unwrap();
    let exts = regex_lite::Regex::new(r"^\s*extensions:").unwrap();
    let (mut rows, mut in_ext): (Vec<[String; 3]>, bool) = (vec![], false);
    for line in text.lines() {
        if exts.is_match(line) {
            in_ext = true;
            continue;
        }
        if let Some(m) = item.captures(line).filter(|_| in_ext) {
            rows.push([m[1].to_string(), String::new(), String::new()]);
            continue;
        }
        let Some(m) = field.captures(line) else { continue };
        let (k, v) = (&m[1], m[2].to_string());
        if !in_ext {
            // the app header: bundleID, product, infoPath in any order
            if k == "bundleID" && rows.is_empty() {
                rows.push([String::new(), v, String::new()]);
            } else if let Some(r) = rows.first_mut() {
                r[if k == "product" { 0 } else { 2 }] = v;
            }
        } else if let Some(r) = rows.last_mut() {
            r[if k == "bundleID" { 1 } else { 2 }] = v;
        }
    }
    rows.retain(|r| !r[1].is_empty());
    rows
}

fn info_string(d: &Path, path: &str, key: &str) -> String {
    super::super::ship::dict(&d.join(path)).ok().and_then(|p| p.get(key)?.as_string().map(str::to_string)).unwrap_or_default()
}

/// An entitlements file with $(APP_GROUP_ID) / $(ORGANIZATION_IDENTIFIER) from the package's Info.plist
fn expanded(d: &Path, ent: &Path) -> Result<String> {
    let vals = [("APP_GROUP_ID", info_string(d, "Info.plist", "AppGroup")), ("ORGANIZATION_IDENTIFIER", info_string(d, "Info.plist", "OrganizationIdentifier"))];
    Ok(expand(&std::fs::read_to_string(d.join(ent)).with_context(|| ent.display().to_string())?, &vals))
}

fn keys(text: &str) -> Result<Vec<String>> {
    Ok(plist::Value::from_reader_xml(text.as_bytes()).context("entitlements: not a plist")?.into_dictionary().context("entitlements: not a dictionary")?.keys().cloned().collect())
}

fn enable(api: &asc::Api, bid: &str, kind: &str, ident: &str) -> Result<()> {
    if api.capabilities(bid)?.contains(kind) {
        println!("{kind} already enabled for {ident}");
        return Ok(());
    }
    // a bare iCLOUD create is refused (CloudkitVersion 'null')
    let mut tries = vec![None];
    if kind == "ICLOUD" {
        tries.insert(0, Some(json!([{"key": "ICLOUD_VERSION", "options": [{"key": "XCODE_6"}]}])));
    }
    let mut err = String::new();
    for settings in tries {
        match api.enable(bid, kind, settings) {
            Ok(()) => {
                println!("enabled {kind} for {ident}");
                return Ok(());
            }
            Err(e) => err = format!("{e:#}").chars().take(200).collect(),
        }
    }
    println!("CAPABILITY REFUSED: {kind} for {ident}: {err}");
    Ok(())
}

/// The active MAC_APP_DIRECT profile `DevID <ident> <cert id[:8]>`, else (or with FORCE) a new one
fn profile(api: &asc::Api, ident: &str, cid: &str, force: bool) -> Result<Vec<u8>> {
    let name = format!("DevID {ident} {}", &cid[..cid.len().min(8)]);
    let found = api.list(&format!("/v1/profiles?filter[name]={}&filter[profileType]=MAC_APP_DIRECT", asc::quote(&name)))?;
    if let Some(p) = found.iter().find(|p| p["attributes"]["profileState"] == "ACTIVE").filter(|_| !force) {
        return asc::profile_content(p);
    }
    if let Some(p) = found.first() {
        api.call("DELETE", &format!("/v1/profiles/{}", p["id"].as_str().unwrap_or_default()), None)?;
        println!("recreating profile '{name}'");
    }
    println!("creating MAC_APP_DIRECT profile '{name}'");
    let made = api.call(
        "POST",
        "/v1/profiles",
        Some(json!({"data": {"type": "profiles", "attributes": {"name": name, "profileType": "MAC_APP_DIRECT"},
            "relationships": {"bundleId": asc::rel("bundleIds", &api.bundle_id_on(ident, "MAC_OS")?), "certificates": {"data": [{"type": "certificates", "id": cid}]}}}})),
    )?;
    asc::profile_content(&made["data"])
}

/// What the profile grants against what the entitlements claim
fn report(prov: &[u8], claims: &str, label: &str) -> Result<()> {
    let granted = crypto::profile_payload(prov).ok().and_then(|p| p.get("Entitlements")?.as_dictionary().cloned()).unwrap_or_default();
    let mut have: Vec<&String> = granted.keys().filter(|k| k.starts_with("com.apple.")).collect();
    have.sort();
    let want = keys(claims)?;
    let mut missing: Vec<&String> = want.iter().filter(|k| k.starts_with("com.apple.") && (k.starts_with("com.apple.developer.") || RESTRICTED.contains(&k.as_str())) && !have.contains(k)).collect();
    missing.sort();
    println!("{label}: profile grants {}", if have.is_empty() { "(nothing)".into() } else { repr_list(&have) });
    if missing.is_empty() {
        println!("{label}: profile backs every claimed com.apple.* entitlement");
    } else {
        println!("{label}: NOT backed by the profile, ship without these keys: {}", repr_list(&missing));
    }
    Ok(())
}

fn entitlements_in(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => entitlements_in(&p, out),
            _ if p.extension().is_some_and(|x| x == "entitlements") && !super::name_of(&p).contains("-dev") => out.push(p),
            _ => {}
        }
    }
}

pub fn run(d: &Path, o: &Opts) -> Result<()> {
    let out = d.join("build/provision");
    std::fs::create_dir_all(&out)?;
    let cid = match env("DEVELOPER_ID_CERT_ID") {
        Some(c) => c,
        None => {
            let dir = env("DEVELOPER_ID_DIR").map(PathBuf::from).unwrap_or_else(|| sign::config_dir("developer-id"));
            std::fs::read_to_string(dir.join("certificate-id")).with_context(|| format!("reading {}", dir.join("certificate-id").display()))?.trim().to_string()
        }
    };
    let entries = yml_entries(&std::fs::read_to_string(d.join("xtool.yml")).unwrap_or_default());
    if entries.is_empty() {
        bail!("no bundleID in xtool.yml");
    }
    let api = asc::Api::from_env()?;
    let pkg = Package::read(d)?;
    let app_id = entries[0][1].clone();
    for [product, ident, info] in &entries {
        let bid = api.bundle_id_on(ident, "MAC_OS")?;
        let mut ent = o.entitlements.clone().filter(|_| *ident == app_id);
        if ent.is_none() && !product.is_empty() {
            if let Some(t) = pkg.target_path(product).map(|t| d.join(t)).filter(|t| t.is_dir()) {
                let mut all = vec![];
                entitlements_in(&t, &mut all);
                ent = all.into_iter().min();
            }
        }
        let claims = ent.as_ref().map(|e| expanded(d, e)).transpose()?;
        if let Some(c) = &claims {
            let wants = keys(c)?;
            if wants.iter().any(|k| k.starts_with("com.apple.developer.icloud-")) {
                enable(&api, &bid, "ICLOUD", ident)?;
            }
            if wants.iter().any(|k| k == "com.apple.developer.aps-environment") {
                enable(&api, &bid, "PUSH_NOTIFICATIONS", ident)?;
            }
        }
        if !info_string(d, info, "AppGroup").is_empty() {
            enable(&api, &bid, "APP_GROUPS", ident)?;
        }
        let prov = profile(&api, ident, &cid, o.force)?;
        let name = if *ident == app_id { "app" } else { product };
        let dest = out.join(format!("{name}.provisionprofile"));
        std::fs::write(&dest, &prov)?;
        println!("wrote {} for {ident}", dest.strip_prefix(d).unwrap_or(&dest).display());
        if let Some(c) = &claims {
            report(&prov, c, name)?;
        }
    }
    if o.entitlements.is_none() {
        println!("no app entitlements given: created the app profile from the bundle id alone");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries() {
        let y = "bundleID: com.a.app\nproduct: App\ninfoPath: Info.plist\nextensions:\n  - product: Share\n    bundleID: com.a.app.share\n    infoPath: Share/Info.plist\n  - product: NoId\n";
        let e = yml_entries(y);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0], ["App".to_string(), "com.a.app".into(), "Info.plist".into()]);
        assert_eq!(e[1], ["Share".to_string(), "com.a.app.share".into(), "Share/Info.plist".into()]);
    }
}
