//! Signing identities and the per-bundle entitlements signed with them: the Apple Distribution identity through the
//! API (asc.rs), one made elsewhere (`given`), the local TEST stand-in; the team-prefix fill; rcodesign driven
//! inside-out; development signing (`sign-dev`). Platform-neutral but for the profile kinds asc.rs asks for.
//!
//! Environment (as the fork's asc.py read it): APP_GROUPS (comma-separated groups to grant), ASC_ENTITLEMENTS_PATH
//! (the app's requested entitlements: push, Sign in with Apple, Associated Domains), ASC_EXPORT_OPTIONS (an Xcode
//! ExportOptions.plist), ASC_SIGNING_KEY / ASC_SIGNING_CERT / ASC_PROFILE (`given`), ASC_IDENTITY_DIR.
use super::{asc, crypto, dict, xml};
use crate::dev::home;
use anyhow::{bail, ensure, Context, Result};
use plist::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

pub const TEST_TEAM: &str = "TEST000000";
pub const APS: &str = "aps-environment";
pub const SIWA: &str = "com.apple.developer.applesignin";
pub const DOMAINS: &str = "com.apple.developer.associated-domains";
pub const GROUPS: &str = "com.apple.security.application-groups";

pub fn config_dir(name: &str) -> PathBuf {
    home().join(".config/omarchy-apple-dev").join(name)
}

pub fn app_groups() -> Vec<String> {
    std::env::var("APP_GROUPS").unwrap_or_default().split(',').filter(|g| !g.is_empty()).map(str::to_string).collect()
}

/// The app and each PlugIns/*.appex with its bundle id
pub fn bundles(app: &Path) -> Result<Vec<(PathBuf, String)>> {
    super::stamp::bundles(app)
        .into_iter()
        .map(|b| {
            let id = dict(&b.join("Info.plist"))?.get("CFBundleIdentifier").and_then(Value::as_string).with_context(|| format!("{} has no CFBundleIdentifier", b.display()))?.to_string();
            Ok((b, id))
        })
        .collect()
}

// --- what the app requests (ASC_ENTITLEMENTS_PATH) -------------------------------------------------------------------

fn requested() -> Result<Option<plist::Dictionary>> {
    let Some(p) = std::env::var_os("ASC_ENTITLEMENTS_PATH").filter(|p| !p.is_empty()) else { return Ok(None) };
    let v = plist::Value::from_file(&p).with_context(|| format!("reading {}", Path::new(&p).display()))?;
    Ok(Some(v.into_dictionary().context("ASC_ENTITLEMENTS_PATH must contain an entitlements dictionary")?))
}

/// Only concrete applinks: / webcredentials: domains, each granted (an App Store profile grants "*" as a string)
pub fn domains_allowed(requested: &Value, granted: &Value) -> bool {
    let granted: Vec<&str> = match granted {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().filter_map(Value::as_string).collect(),
        _ => return false,
    };
    requested.as_array().is_some_and(|r| {
        r.iter().all(|v| {
            v.as_string().is_some_and(|v| {
                (v.starts_with("applinks:") || v.starts_with("webcredentials:"))
                    && v.split_once(':').is_some_and(|(_, d)| !d.is_empty())
                    && !v.contains('*')
                    && !v.chars().any(char::is_whitespace)
                    && (granted.contains(&v) || granted.contains(&"*"))
            })
        })
    })
}

pub fn requested_domains() -> Result<Vec<Value>> {
    let Some(r) = requested()? else { return Ok(vec![]) };
    let v = r.get(DOMAINS).cloned().unwrap_or(Value::Array(vec![]));
    ensure!(domains_allowed(&v, &Value::from("*")), "requested Associated Domains must be concrete applinks: or webcredentials: values");
    Ok(v.into_array().unwrap_or_default())
}

/// The push and Sign in with Apple entitlements requested: (aps-environment, Sign in with Apple)
pub fn requested_capabilities() -> Result<(Option<String>, bool)> {
    requested_capabilities_from(requested()?.as_ref())
}

fn requested_capabilities_from(r: Option<&plist::Dictionary>) -> Result<(Option<String>, bool)> {
    let Some(r) = r else { return Ok((None, false)) };
    let aps = match r.get(APS) {
        None => None,
        Some(v) => Some(v.as_string().filter(|s| *s == "development" || *s == "production").context("requested aps-environment must be development or production")?.to_string()),
    };
    let siwa = match r.get(SIWA) {
        None => false,
        Some(v) => {
            ensure!(*v == Value::Array(vec!["Default".into()]), "requested com.apple.developer.applesignin must be [\"Default\"]");
            true
        }
    };
    Ok((aps, siwa))
}

pub(crate) fn siwa_granted(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => s == "Default",
        Some(Value::Array(a)) => a.iter().any(|x| x.as_string() == Some("Default")),
        _ => false,
    }
}

/// Signed values for the requested capabilities: push takes the profile's environment (as Xcode signs), Sign in
/// with Apple must be granted; a missing grant fails
fn capability_entitlements_from(granted: &plist::Dictionary, req: Option<&plist::Dictionary>, ident: &str) -> Result<plist::Dictionary> {
    let (aps, siwa) = requested_capabilities_from(req)?;
    let mut out = plist::Dictionary::new();
    if aps.is_some() {
        let g = granted.get(APS).and_then(Value::as_string).filter(|s| *s == "development" || *s == "production");
        let g = g.with_context(|| format!("profile for {ident} does not grant aps-environment; enable PUSH_NOTIFICATIONS for the bundle ID and recreate its profile"))?;
        out.insert(APS.into(), g.into());
    }
    if siwa {
        ensure!(siwa_granted(granted.get(SIWA)), "profile for {ident} does not grant Sign in with Apple; enable APPLE_ID_AUTH for the bundle ID and recreate its profile");
        out.insert(SIWA.into(), Value::Array(vec!["Default".into()]));
    }
    Ok(out)
}

fn expand_team_prefix_value(v: &Value, team: &str) -> Value {
    if team.is_empty() {
        return v.clone();
    }
    let prefix = format!("{team}.");
    match v {
        Value::String(s) => Value::String(s.replace("$(AppIdentifierPrefix)", &prefix).replace("$(TeamIdentifierPrefix)", &prefix)),
        Value::Array(a) => Value::Array(a.iter().map(|x| expand_team_prefix_value(x, team)).collect()),
        Value::Dictionary(d) => Value::Dictionary(d.iter().map(|(k, x)| (k.clone(), expand_team_prefix_value(x, team))).collect()),
        other => other.clone(),
    }
}

fn string_matches_grant(req: &str, grant: &str) -> bool {
    grant == "*" || req == grant || (grant.ends_with('*') && req.starts_with(&grant[..grant.len() - 1]))
}

fn entitlement_value_granted(req: &Value, granted: &Value) -> bool {
    if req == granted {
        return true;
    }
    if let Some(gs) = granted.as_string() {
        if gs == "*" {
            return true;
        }
        if let Some(rs) = req.as_string() {
            return string_matches_grant(rs, gs);
        }
    }
    if let Some(ga) = granted.as_array() {
        if ga.iter().any(|x| x.as_string() == Some("*")) {
            return true;
        }
        if let Some(ra) = req.as_array() {
            return ra.iter().all(|r| {
                ga.iter().any(|g| {
                    r == g
                        || matches!((r.as_string(), g.as_string()), (Some(rs), Some(gs)) if string_matches_grant(rs, gs))
                })
            });
        }
        if let Some(rs) = req.as_string() {
            return ga.iter().any(|g| g.as_string().is_some_and(|gs| string_matches_grant(rs, gs)));
        }
    }
    false
}

/// Builds the signed entitlements dictionary for a bundle by combining mandatory profile entitlements
/// with all profile-granted entitlements requested via `ASC_ENTITLEMENTS_PATH` (including iCloud,
/// HealthKit, NFC, NetworkExtension, custom keychain-access-groups, and extension capabilities).
fn merge_entitlements(
    granted: &plist::Dictionary,
    req: Option<&plist::Dictionary>,
    is_app: bool,
    ident: &str,
    domains: &[Value],
    groups: &[String],
    warned: &mut bool,
) -> Result<plist::Dictionary> {
    let mut e: plist::Dictionary = ["application-identifier", "com.apple.developer.team-identifier", "beta-reports-active", "keychain-access-groups"]
        .iter()
        .filter_map(|k| Some((k.to_string(), granted.get(k)?.clone())))
        .collect();
    e.insert("get-task-allow".into(), false.into());
    if is_app && !domains.is_empty() {
        ensure!(
            domains_allowed(&Value::Array(domains.to_vec()), granted.get(DOMAINS).unwrap_or(&Value::Array(vec![]))),
            "profile for {ident} does not grant the app's requested Associated Domains; enable ASSOCIATED_DOMAINS for the bundle ID and recreate its profile"
        );
        e.insert(DOMAINS.into(), Value::Array(domains.to_vec()));
    }
    if is_app {
        e.extend(capability_entitlements_from(granted, req, ident)?);
    }
    let g: BTreeSet<&str> = granted.get(GROUPS).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_string).collect();
    if !g.is_empty() {
        e.insert(GROUPS.into(), Value::Array(g.into_iter().map(Value::from).collect()));
    } else if !groups.is_empty() && !*warned {
        println!("warning: {GROUPS} dropped for {ident} (profile grants none; requested {})", groups.join(", "));
        *warned = true;
    }
    if let Some(req) = req {
        let team = granted
            .get("com.apple.developer.team-identifier")
            .and_then(Value::as_string)
            .or_else(|| granted.get("application-identifier").and_then(Value::as_string).and_then(|s| s.split_once('.').map(|(t, _)| t)))
            .unwrap_or("");
        for (k, v) in req {
            match k.as_str() {
                "application-identifier" | "com.apple.developer.team-identifier" | "beta-reports-active" | "get-task-allow" | GROUPS => {}
                DOMAINS => {
                    if !is_app {
                        if let Some(gd) = granted.get(DOMAINS) {
                            if domains_allowed(v, gd) {
                                e.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                APS => {
                    if !is_app {
                        if let Some(ga) = granted.get(APS).and_then(Value::as_string).filter(|s| *s == "development" || *s == "production") {
                            e.insert(k.clone(), ga.into());
                        }
                    }
                }
                SIWA => {
                    if !is_app && siwa_granted(granted.get(SIWA)) {
                        e.insert(k.clone(), Value::Array(vec!["Default".into()]));
                    }
                }
                _ => {
                    let expanded = expand_team_prefix_value(v, team);
                    if let Some(gv) = granted.get(k) {
                        if entitlement_value_granted(&expanded, gv) {
                            e.insert(k.clone(), expanded);
                        }
                    }
                }
            }
        }
    }
    Ok(e)
}

// --- export options --------------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct ExportOptions {
    pub team: Option<String>,
    /// bundle id -> profile name or UUID
    pub profiles: Vec<(String, String)>,
    pub certificate: Option<String>,
}

/// What ASC_EXPORT_OPTIONS (an Xcode ExportOptions.plist) says for App Store signing; None when unset
pub fn export_options() -> Result<Option<ExportOptions>> {
    let Some(p) = std::env::var_os("ASC_EXPORT_OPTIONS").filter(|p| !p.is_empty()) else { return Ok(None) };
    let d = plist::Value::from_file(&p)?.into_dictionary().context("ASC_EXPORT_OPTIONS must contain an export options dictionary")?;
    // xcodebuild -exportArchive defaults to development
    let method = d.get("method").map(|m| m.as_string().unwrap_or("?")).unwrap_or("development");
    ensure!(
        method == "app-store-connect" || method == "app-store",
        "export method '{method}' is not supported: App Store distribution only (method app-store-connect); for development use `x86sim dev ship provision-dev` and `sign-dev`"
    );
    let team = match d.get("teamID") {
        None => None,
        Some(t) => {
            Some(t.as_string().filter(|t| super::archive::is_team(t)).with_context(|| format!("export options teamID '{}' is not a 10-character team id", t.as_string().unwrap_or("?")))?.to_string())
        }
    };
    let mut profiles = vec![];
    if let Some(v) = d.get("provisioningProfiles") {
        let m = v.as_dictionary().context("export options provisioningProfiles must map bundle ids to profile names or UUIDs")?;
        for (k, v) in m {
            let v = v.as_string().filter(|s| !s.is_empty()).context("export options provisioningProfiles must map bundle ids to profile names or UUIDs")?;
            profiles.push((k.clone(), v.to_string()));
        }
    }
    let certificate = match d.get("signingCertificate") {
        None => None,
        Some(c) => Some(c.as_string().context("export options signingCertificate must be a string")?.to_string()),
    };
    let ignored: Vec<&str> = d.keys().map(String::as_str).filter(|k| !["method", "teamID", "provisioningProfiles", "signingCertificate"].contains(k)).collect();
    if !ignored.is_empty() {
        println!("export options: ignored {} (Xcode export settings)", ignored.join(", "));
    }
    Ok(Some(ExportOptions { team, profiles, certificate }))
}

/// signingCertificate: a certificate kind ("Apple Distribution", optionally ": Name (TEAM)") or a SHA-1 fingerprint
pub fn check_signing_certificate(wanted: Option<&str>, cert_der: &[u8]) -> Result<()> {
    let Some(w) = wanted.filter(|w| !w.is_empty()) else { return Ok(()) };
    if w.len() == 40 && w.bytes().all(|b| b.is_ascii_hexdigit()) {
        ensure!(crypto::sha1_hex(cert_der) == w.to_uppercase(), "export options signingCertificate {w} is not the local Apple Distribution certificate; its private key is not on this machine");
    } else {
        ensure!(["Apple Distribution", "iOS Distribution"].iter().any(|k| w == *k || w.starts_with(&format!("{k}:"))), "export options signingCertificate '{w}' is not a distribution certificate");
    }
    Ok(())
}

/// A profile picked by name must be for this bundle id and list the local certificate (rcodesign signs with its key)
pub fn check_named_profile(p: &plist::Dictionary, wanted: &str, ident: &str, cert_der: &[u8]) -> Result<()> {
    let app_id = p.get("Entitlements").and_then(|e| e.as_dictionary()?.get("application-identifier")?.as_string()).unwrap_or_default();
    let pattern = app_id.split_once('.').map(|x| x.1).unwrap_or_default();
    ensure!(
        pattern == ident || (pattern.ends_with('*') && ident.starts_with(&pattern[..pattern.len() - 1])),
        "profile '{wanted}' is for {}, not {ident}",
        if app_id.is_empty() { "no app id" } else { app_id }
    );
    ensure!(
        p.get("DeveloperCertificates").and_then(Value::as_array).is_some_and(|c| c.iter().any(|c| c.as_data() == Some(cert_der))),
        "profile '{wanted}' does not list the local Apple Distribution certificate; add it to the profile in Apple Developer, or drop the provisioningProfiles entry so one is made"
    );
    Ok(())
}

pub fn profile_team(p: &plist::Dictionary) -> Option<&str> {
    p.get("TeamIdentifier").and_then(|t| t.as_array()?.first()?.as_string())
}

pub fn check_profile_team(p: &plist::Dictionary, team: Option<&str>, ident: &str) -> Result<()> {
    if let Some(t) = team {
        ensure!(profile_team(p) == Some(t), "profile for {ident} is in team {}, export options teamID is {t}", profile_team(p).unwrap_or("?"));
    }
    Ok(())
}

// --- identities ------------------------------------------------------------------------------------------------------

/// Makes DEST a link to SRC (absolute); one that already is SRC stays, a regular file that is not is refused
fn link_signing_file(dest: &Path, src: &Path) -> Result<()> {
    let src = std::path::absolute(src)?;
    if dest.exists() && src.exists() && same_file(dest, &src) {
        return Ok(());
    }
    ensure!(!dest.exists() || dest.is_symlink(), "{} is a file that is not {}; remove it or give that path, nothing was replaced", dest.display(), src.display());
    let _ = std::fs::remove_file(dest);
    std::os::unix::fs::symlink(&src, dest)?;
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((std::fs::metadata(a), std::fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev() && x.ino() == y.ino())
}

/// For every bundle: the profile embedded, its entitlements written into OUT (entitlements.plist for the app,
/// <Name>-entitlements.plist for an extension), and OUT/key.pem, cert.der linked to the signing files
pub fn install_all(app: &Path, out: &Path, prov_for: &mut dyn FnMut(&str) -> Result<Vec<u8>>, key: &Path, cert: &Path) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let groups = app_groups();
    let domains = requested_domains()?;
    let req = requested()?;
    let mut warned = false;
    for (b, ident) in bundles(app)? {
        let prov = prov_for(&ident)?;
        std::fs::write(b.join("embedded.mobileprovision"), &prov)?;
        let p = crypto::profile_payload(&prov)?;
        let granted = p.get("Entitlements").and_then(Value::as_dictionary).cloned().unwrap_or_default();
        let is_app = b == app;
        let e = merge_entitlements(&granted, req.as_ref(), is_app, &ident, &domains, &groups, &mut warned)?;
        let name = if is_app { "entitlements.plist".to_string() } else { format!("{}-entitlements.plist", b.file_stem().unwrap().to_string_lossy()) };
        std::fs::write(out.join(name), xml(Value::Dictionary(e.clone()))?)?;
        let expires = p.get("ExpirationDate").and_then(Value::as_date).map(|d| d.to_xml_format()[..10].to_string()).unwrap_or_default();
        println!("identity for {}: profile {}, expires {expires}", e.get("application-identifier").and_then(Value::as_string).unwrap_or("?"), p.get("UUID").and_then(Value::as_string).unwrap_or("?"));
    }
    link_signing_file(&out.join("key.pem"), key)?;
    link_signing_file(&out.join("cert.der"), cert)
}

/// The Apple Distribution identity through the API: bundle ids registered, capabilities the app requests enabled,
/// App Store profiles made (or the ones ASC_EXPORT_OPTIONS names), all installed (install_all)
pub fn identity(app: &Path, out: &Path) -> Result<()> {
    let api = asc::Api::from_env()?;
    let opts = export_options()?.unwrap_or_default();
    let (cert_id, key, cert) = api.certificate()?;
    let cert_der = std::fs::read(&cert)?;
    check_signing_certificate(opts.certificate.as_deref(), &cert_der)?;
    let idents: Vec<String> = bundles(app)?.into_iter().map(|b| b.1).collect();
    let mut attached = api.ensure_app_groups(&idents)?;
    if api.ensure_requested_capabilities(&idents[0])? {
        attached.insert(idents[0].clone());
    }
    let mut listed: Option<Vec<serde_json::Value>> = None;
    let mut prov_for = |ident: &str| -> Result<Vec<u8>> {
        let prov = if let Some((_, wanted)) = opts.profiles.iter().find(|(k, _)| k == ident) {
            if listed.is_none() {
                listed = Some(api.list("/v1/profiles?filter[profileType]=IOS_APP_STORE&filter[profileState]=ACTIVE&limit=200")?);
            }
            let found = listed.as_ref().unwrap().iter().find(|p| [&p["attributes"]["name"], &p["attributes"]["uuid"]].iter().any(|v| v.as_str() == Some(wanted)));
            let prov = asc::profile_content(found.with_context(|| format!("no active App Store profile named or with UUID '{wanted}' (export options provisioningProfiles for {ident})"))?)?;
            check_named_profile(&crypto::profile_payload(&prov)?, wanted, ident, &cert_der)?;
            prov
        } else {
            api.profile(ident, &cert_id, attached.contains(ident))?
        };
        check_profile_team(&crypto::profile_payload(&prov)?, opts.team.as_deref(), ident)?;
        Ok(prov)
    };
    install_all(app, out, &mut prov_for, &key, &cert)
}

/// An identity and App Store profile made elsewhere (a release server keeping the API key): ASC_SIGNING_KEY (PEM
/// key file), ASC_SIGNING_CERT (DER), ASC_PROFILE. No API call. The app only: extensions would need profiles too.
pub fn given(app: &Path, out: &Path) -> Result<()> {
    let opts = export_options()?.unwrap_or_default();
    let names = ["ASC_SIGNING_KEY", "ASC_SIGNING_CERT", "ASC_PROFILE"];
    let missing: Vec<&str> = names.iter().copied().filter(|n| std::env::var_os(n).is_none_or(|v| v.is_empty())).collect();
    ensure!(missing.is_empty(), "given-identity needs {}", missing.join(", "));
    let paths: Vec<PathBuf> = names.iter().map(|n| PathBuf::from(std::env::var_os(n).unwrap())).collect();
    // a read error names the variable, never its value (the key text given instead of its path)
    let read = |i: usize| {
        std::fs::read(&paths[i]).map_err(|e| {
            let why = e.to_string();
            anyhow::anyhow!("{} must be the path of a readable file ({}); the value is not shown", names[i], why.split(" (os error").next().unwrap_or(&why))
        })
    };
    let (key_pem, cert_der, prov) = (read(0)?, read(1)?, read(2)?);
    check_signing_certificate(opts.certificate.as_deref(), &cert_der)?;
    let same = crypto::public_key_of(&String::from_utf8_lossy(&key_pem)).ok() == crypto::cert_info(&cert_der).ok().map(|c| c.spki);
    ensure!(same, "ASC_SIGNING_KEY is not the private key of ASC_SIGNING_CERT");
    let found = bundles(app)?;
    if found.len() > 1 {
        bail!("given-identity signs the app only; {} would need a profile of its own", found[1..].iter().map(|b| b.1.as_str()).collect::<Vec<_>>().join(", "));
    }
    let p = crypto::profile_payload(&prov)?;
    check_named_profile(&p, &paths[2].file_name().unwrap_or_default().to_string_lossy(), &found[0].1, &cert_der)?;
    check_profile_team(&p, opts.team.as_deref(), &found[0].1)?;
    install_all(app, out, &mut |_| Ok(prov.clone()), &paths[0], &paths[1])
}

/// The local TEST identity: a self-made certificate (kept in ~/.config/omarchy-apple-dev/test-identity) and App Store
/// shaped profiles granting what the app requests. Exercises signing and validation; Apple rejects it.
pub fn test(app: &Path, out: &Path) -> Result<()> {
    if export_options()?.is_some() {
        println!("export options: teamID, signingCertificate and provisioningProfiles are not applied to the TEST identity");
    }
    let dir = config_dir("test-identity");
    let (key_p, cert_p) = (dir.join("key.pem"), dir.join("cert.der"));
    if !cert_p.exists() {
        private_dir(&dir)?;
        let (key, pem) = crypto::new_key()?;
        let der = crypto::self_signed(&key, &format!("Apple Distribution: omarchy-apple-dev TEST ({TEST_TEAM})"), TEST_TEAM)?;
        write_private(&key_p, pem.as_bytes())?;
        std::fs::write(&cert_p, der)?;
    }
    let key = crypto::rsa_key(&std::fs::read_to_string(&key_p)?)?;
    let cert = std::fs::read(&cert_p)?;
    let not_after = crypto::cert_info(&cert)?.not_after;
    install_all(app, out, &mut |ident| test_profile(ident, &key, &cert, not_after), &key_p, &cert_p)?;
    println!("TEST identity (self-signed, team {TEST_TEAM}): Apple will reject this signature; use it to check the pipeline");
    Ok(())
}

fn whole_seconds(t: SystemTime) -> plist::Date {
    let s = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    (SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s)).into()
}

pub fn uuid4() -> String {
    use rand_core::RngCore;
    let mut b = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// An App Store shaped profile for IDENT signed by the TEST identity, granting what the app requests
fn test_profile(ident: &str, key: &rsa::RsaPrivateKey, cert: &[u8], not_after: SystemTime) -> Result<Vec<u8>> {
    let mut e = plist::Dictionary::new();
    e.insert("application-identifier".into(), format!("{TEST_TEAM}.{ident}").into());
    e.insert("com.apple.developer.team-identifier".into(), TEST_TEAM.into());
    e.insert("beta-reports-active".into(), true.into());
    e.insert("get-task-allow".into(), false.into());
    e.insert("keychain-access-groups".into(), Value::Array(vec![format!("{TEST_TEAM}.*").into()]));
    let groups = app_groups();
    if !groups.is_empty() {
        e.insert(GROUPS.into(), Value::Array(groups.into_iter().map(Value::from).collect()));
    }
    let (aps, siwa) = requested_capabilities()?;
    if aps.is_some() {
        e.insert(APS.into(), "production".into());
    }
    if siwa {
        e.insert(SIWA.into(), Value::Array(vec!["Default".into()]));
    }
    if !requested_domains()?.is_empty() {
        e.insert(DOMAINS.into(), "*".into());
    }
    let mut p = plist::Dictionary::new();
    p.insert("AppIDName".into(), ident.into());
    p.insert("ApplicationIdentifierPrefix".into(), Value::Array(vec![TEST_TEAM.into()]));
    p.insert("Platform".into(), Value::Array(vec!["iOS".into()]));
    p.insert("CreationDate".into(), Value::Date(whole_seconds(SystemTime::now())));
    p.insert("ExpirationDate".into(), Value::Date(whole_seconds(not_after)));
    p.insert("DeveloperCertificates".into(), Value::Array(vec![Value::Data(cert.to_vec())]));
    p.insert("Entitlements".into(), Value::Dictionary(e));
    p.insert("Name".into(), format!("omarchy-apple-dev TEST profile {ident} (not from Apple)").into());
    p.insert("TeamIdentifier".into(), Value::Array(vec![TEST_TEAM.into()]));
    p.insert("TeamName".into(), "omarchy-apple-dev TEST".into());
    p.insert("TimeToLive".into(), 365.into());
    p.insert("UUID".into(), uuid4().into());
    p.insert("Version".into(), 1.into());
    crypto::cms_sign(&xml(Value::Dictionary(p))?, key, cert)
}

pub fn private_dir(d: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).with_context(|| d.display().to_string())
}

/// A file only its owner reads (a private key)
pub fn write_private(p: &Path, b: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)?;
    std::io::Write::write_all(&mut f, b)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

// --- team prefix -----------------------------------------------------------------------------------------------------

/// Where the team comes from (`x86sim dev ship fill-team-prefix`)
#[derive(clap::Args, Debug)]
#[group(required = true, multiple = false)]
pub struct TeamSource {
    /// the team id, e.g. Z6P74P6T99
    #[arg(long)]
    pub team: Option<String>,
    /// the team of the key xtool signs device installs with (`xtool auth`)
    #[arg(long)]
    pub from_xtool_auth: bool,
    /// the team of a .mobileprovision
    #[arg(long, value_name = "FILE")]
    pub profile: Option<PathBuf>,
}

impl TeamSource {
    pub fn team(&self) -> Result<String> {
        if let Some(t) = &self.team {
            return Ok(t.clone());
        }
        if let Some(p) = &self.profile {
            let d = crypto::profile_payload(&std::fs::read(p)?)?;
            let t = ["ApplicationIdentifierPrefix", "TeamIdentifier"].iter().find_map(|k| d.get(k)?.as_array()?.first()?.as_string());
            return Ok(t.with_context(|| format!("{} carries no team identifier", p.display()))?.to_string());
        }
        let xtool = crate::dev::which("xtool").context("xtool is not installed")?;
        let o = crate::dev::command(xtool).arg("auth").output()?;
        ensure!(o.status.success(), "xtool auth failed");
        let re = regex_lite::Regex::new(r"Team ID: (\w+)").unwrap();
        Ok(re.captures(&String::from_utf8_lossy(&o.stdout)).context("`xtool auth` shows no Team ID; log in once or pass --team")?[1].to_string())
    }
}

/// The Info.plists the fill reaches: a built bundle's and its extensions', or an xtool project's Info.plist and its
/// xtool.yml infoPath ones (so a fill before `xtool dev build` reaches the installed app)
fn team_plists(b: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = if let Ok(yml) = std::fs::read_to_string(b.join("xtool.yml")) {
        let mut v = vec![b.join("Info.plist")];
        v.extend(yml.lines().filter_map(|l| l.trim().strip_prefix("infoPath:")).map(|p| b.join(p.trim().trim_matches('"').trim_matches('\''))));
        v.sort();
        v.dedup();
        v
    } else {
        super::stamp::bundles(b).iter().map(|x| x.join("Info.plist")).collect()
    };
    v.retain(|p| p.exists());
    v
}

fn fill(v: &mut Value, team: &str, at: &str, filled: &mut BTreeSet<String>) {
    match v {
        Value::String(s) => {
            for p in ["$(AppIdentifierPrefix)", "$(TeamIdentifierPrefix)"] {
                if s.contains(p) {
                    filled.insert(at.to_string());
                    *s = s.replace(p, &format!("{team}."));
                }
            }
        }
        Value::Array(a) => a.iter_mut().enumerate().for_each(|(i, x)| fill(x, team, &format!("{at}[{i}]"), filled)),
        Value::Dictionary(d) => d.iter_mut().for_each(|(k, x)| fill(x, team, &if at.is_empty() { k.clone() } else { format!("{at}.{k}") }, filled)),
        _ => {}
    }
}

/// Xcode's $(AppIdentifierPrefix) / $(TeamIdentifierPrefix) ("<TEAM>.") filled in each bundle's Info.plists
pub fn fill_team_prefix(bundles: &[PathBuf], team: &str) -> Result<()> {
    for b in bundles {
        for p in team_plists(b) {
            let mut v = Value::from_file(&p).with_context(|| format!("reading {}", p.display()))?;
            let mut filled = BTreeSet::new();
            fill(&mut v, team, "", &mut filled);
            if filled.is_empty() {
                println!("{}: nothing to fill", p.display());
            } else {
                std::fs::write(&p, xml(v)?)?;
                println!("{}: filled {}", p.display(), filled.into_iter().collect::<Vec<_>>().join(", "));
            }
        }
    }
    Ok(())
}

// --- rcodesign -------------------------------------------------------------------------------------------------------

pub fn rcodesign() -> Result<PathBuf> {
    crate::dev::which("rcodesign").context("rcodesign is not installed: x86sim dev setup toolchain")
}

fn run(mut c: Command) -> Result<()> {
    let s = c.status().with_context(|| format!("running {:?}", c.get_program()))?;
    ensure!(s.success(), "{:?} failed ({s})", c.get_args().last().unwrap_or_default());
    Ok(())
}

fn sign_jobs() -> Result<usize> {
    let default = std::thread::available_parallelism().map_or(1, |n| n.get()).min(6).max(1);
    match std::env::var("SIGN_JOBS") {
        Ok(v) if !v.is_empty() => {
            let n: usize = v.trim().parse().ok().filter(|&n| n >= 1).with_context(|| format!("SIGN_JOBS must be a positive integer (got {v:?})"))?;
            Ok(n)
        }
        _ => Ok(default),
    }
}

/// Runs independent signing commands in parallel (bounded by `SIGN_JOBS`), printing stderr in input
/// order and failing fast on the first signing error (#245).
fn run_parallel(cmds: Vec<Command>) -> Result<()> {
    if cmds.len() <= 1 {
        for c in cmds {
            run(c)?;
        }
        return Ok(());
    }
    let workers = sign_jobs()?.min(cmds.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let results: std::sync::Mutex<Vec<Option<(String, Result<()>)>>> = std::sync::Mutex::new((0..cmds.len()).map(|_| None).collect());
    let cmds = std::sync::Mutex::new(cmds.into_iter().map(Some).collect::<Vec<_>>());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if failed.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let cmd = {
                    let mut g = cmds.lock().unwrap();
                    if i >= g.len() {
                        break;
                    }
                    g[i].take()
                };
                let Some(mut c) = cmd else { break };
                let label = c.get_args().last().unwrap_or_default().to_string_lossy().into_owned();
                let res = match c.stdin(std::process::Stdio::null()).output() {
                    Ok(o) => {
                        let out = String::from_utf8_lossy(&o.stderr).into_owned();
                        if o.status.success() {
                            (out, Ok(()))
                        } else {
                            failed.store(true, std::sync::atomic::Ordering::Release);
                            (out, Err(anyhow::anyhow!("{label:?} failed ({})", o.status)))
                        }
                    }
                    Err(e) => {
                        failed.store(true, std::sync::atomic::Ordering::Release);
                        (String::new(), Err(anyhow::Error::from(e).context(format!("{:?}", c.get_program()))))
                    }
                };
                results.lock().unwrap()[i] = Some(res);
            });
        }
    });
    let mut first_err: Option<anyhow::Error> = None;
    for entry in results.into_inner().unwrap().into_iter().flatten() {
        if !entry.0.is_empty() {
            eprint!("{}", entry.0);
        }
        if first_err.is_none() {
            if let Err(e) = entry.1 {
                first_err = Some(e);
            }
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(())
}

/// Prefixes `@main:` onto `--entitlements-xml-file` paths so rcodesign never misparses colons
/// (e.g. Windows drive letters `C:\...` or timestamped directories) as `<scope>:<path>`.
fn scoped_entitlement_arg(ent: &Path) -> std::ffi::OsString {
    let mut arg = std::ffi::OsString::from("@main:");
    arg.push(ent.as_os_str());
    arg
}

fn build_sign_args(key: &Path, cert: &Path, team: Option<&str>, target: &Path, ent: Option<&Path>, shallow: bool) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec!["sign".into()];
    if shallow {
        args.push("--shallow".into());
    }
    args.push("--pem-file".into());
    args.push(key.as_os_str().to_os_string());
    args.push("--certificate-der-file".into());
    args.push(cert.as_os_str().to_os_string());
    if let Some(team) = team {
        args.push("--team-name".into());
        args.push(team.into());
    }
    if let Some(e) = ent {
        args.push("--entitlements-xml-file".into());
        args.push(scoped_entitlement_arg(e));
    }
    args.push(target.as_os_str().to_os_string());
    args
}

/// Signs APP inside-out with the identity in SIGN_DIR (key.pem, cert.der, entitlements.plist, <Ext>-entitlements.plist):
/// each framework, dylib, XPC service, and extension in parallel deepest-first, then the outer app with `--shallow`
/// so its seal covers signed nested code without wiping PlugIns/*.appex entitlements (#245).
pub fn sign_app(app: &Path, sign_dir: &Path, team: &str) -> Result<()> {
    let rc = rcodesign()?;
    let key = sign_dir.join("key.pem");
    let cert = sign_dir.join("cert.der");
    let make_cmd = |target: &Path, ent: Option<&Path>, shallow: bool| {
        let mut c = Command::new(&rc);
        c.args(build_sign_args(&key, &cert, Some(team), target, ent, shallow));
        c
    };
    // Group nested targets by directory depth and sign each level deepest-first (inside-out)
    // so an extension containing its own nested framework or appex never races with its child.
    let mut by_depth: std::collections::BTreeMap<usize, Vec<Command>> = std::collections::BTreeMap::new();
    for fw in super::glob_dir(&app.join("Frameworks"), "", ".framework")
        .into_iter()
        .chain(super::glob_dir(&app.join("Frameworks"), "", ".dylib"))
        .chain(super::glob_dir(&app.join("XPCServices"), "", ".xpc"))
    {
        let depth = fw.components().count();
        by_depth.entry(depth).or_default().push(make_cmd(&fw, None, false));
    }
    for appex in super::stamp::bundles(app).into_iter().skip(1) {
        let mut has_nested = false;
        for nested_fw in super::glob_dir(&appex.join("Frameworks"), "", ".framework")
            .into_iter()
            .chain(super::glob_dir(&appex.join("Frameworks"), "", ".dylib"))
        {
            has_nested = true;
            let depth = nested_fw.components().count();
            by_depth.entry(depth).or_default().push(make_cmd(&nested_fw, None, false));
        }
        let depth = appex.components().count();
        let ent = sign_dir.join(format!("{}-entitlements.plist", appex.file_stem().unwrap().to_string_lossy()));
        by_depth.entry(depth).or_default().push(make_cmd(&appex, Some(&ent), has_nested));
    }
    for (_, cmds) in by_depth.into_iter().rev() {
        run_parallel(cmds)?;
    }
    let app_ent = sign_dir.join("entitlements.plist");
    run(make_cmd(app, Some(&app_ent), true))
}

/// `sign-dev`: a copy of APP signed with an iOS Development identity and its profiles (DEV holds key.pem, cert.der,
/// <bundle id>.mobileprovision: `provision-dev` writes them), packed as an .ipa `pymobiledevice3 apps install` takes
pub fn sign_dev(app: &Path, ipa: &Path, dev: &Path) -> Result<()> {
    ensure!(app.is_dir(), "no such app: {}", app.display());
    let rc = rcodesign()?;
    let ipa = std::path::absolute(ipa)?;
    let stage = tempfile_dir()?;
    let payload = stage.join("Payload");
    std::fs::create_dir(&payload)?;
    super::copy_tree(app, &payload.join(app.file_name().unwrap()))?;
    // SwiftPM's outputs are read-only; rcodesign writes _CodeSignature into each bundle
    super::make_writable(&payload)?;
    let app = payload.join(app.file_name().unwrap());
    let key = dev.join("key.pem");
    let cert = dev.join("cert.der");
    let app_id = dict(&app.join("Info.plist"))?.get("CFBundleIdentifier").and_then(Value::as_string).context("no CFBundleIdentifier")?.to_string();
    let app_prof = dev.join(format!("{app_id}.mobileprovision"));
    let app_team = if app_prof.is_file() {
        let p = crypto::profile_payload(&std::fs::read(&app_prof)?)?;
        profile_team(&p).filter(|t| super::archive::is_team(t)).map(str::to_string)
    } else {
        None
    };
    let mut nested = super::glob_dir(&app.join("Frameworks"), "", ".framework");
    nested.extend(super::glob_dir(&app.join("Frameworks"), "", ".dylib"));
    nested.extend(super::glob_dir(&app.join("XPCServices"), "", ".xpc"));
    let nested_cmds: Vec<Command> = nested
        .into_iter()
        .map(|f| {
            let mut c = Command::new(&rc);
            c.args(build_sign_args(&key, &cert, app_team.as_deref(), &f, None, false));
            c
        })
        .collect();
    run_parallel(nested_cmds)?;
    for b in super::stamp::bundles(&app).into_iter().skip(1).chain([app.clone()]) {
        let is_outer = b == app;
        let id = dict(&b.join("Info.plist"))?.get("CFBundleIdentifier").and_then(Value::as_string).context("no CFBundleIdentifier")?.to_string();
        let prof = dev.join(format!("{id}.mobileprovision"));
        ensure!(prof.is_file(), "no profile for {id} in {}", dev.display());
        let raw = std::fs::read(&prof)?;
        let p = crypto::profile_payload(&raw)?;
        let team = profile_team(&p).unwrap_or_default().to_string();
        ensure!(super::archive::is_team(&team), "bad team id '{team}'");
        let ent = stage.join(format!("{id}.entitlements.plist"));
        std::fs::write(&ent, xml(p.get("Entitlements").cloned().unwrap_or(Value::Dictionary(Default::default())))?)?;
        std::fs::write(b.join("embedded.mobileprovision"), &raw)?;
        let mut c = Command::new(&rc);
        c.args(build_sign_args(&key, &cert, Some(&team), &b, Some(&ent), is_outer));
        run(c)?;
        std::fs::remove_file(&ent)?;
    }
    super::zip_tree(&stage, "Payload", &ipa)?;
    println!("wrote {} (signed copy left in {})", ipa.display(), stage.display());
    Ok(())
}

/// A new directory under the temp dir that is left behind (sign-dev keeps its signed copy for inspection)
fn tempfile_dir() -> Result<PathBuf> {
    let d = std::env::temp_dir().join(format!("x86sim-sign-dev.{}.{}", std::process::id(), uuid4()[..8].to_lowercase()));
    std::fs::create_dir(&d)?;
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        let r = |v: &[&str]| Value::Array(v.iter().map(|s| Value::from(*s)).collect());
        let star = Value::from("*");
        assert!(domains_allowed(&r(&["applinks:example.com", "webcredentials:example.com"]), &star));
        assert!(domains_allowed(&r(&[]), &star));
        assert!(!domains_allowed(&r(&["applinks:*.example.com"]), &star));
        assert!(!domains_allowed(&r(&["applinks:"]), &star));
        assert!(!domains_allowed(&r(&["appclips:example.com"]), &star));
        assert!(!domains_allowed(&r(&["applinks:a b"]), &star));
        assert!(domains_allowed(&r(&["applinks:a.com"]), &r(&["applinks:a.com"])));
        assert!(!domains_allowed(&r(&["applinks:b.com"]), &r(&["applinks:a.com"])));
        assert!(!domains_allowed(&Value::from("applinks:a.com"), &star));
        assert!(siwa_granted(Some(&Value::from("Default"))) && !siwa_granted(Some(&Value::from("DefaultX"))) && !siwa_granted(None));
    }

    #[test]
    fn team_prefix() {
        let mut v = Value::Dictionary(
            [("a".to_string(), Value::from("$(AppIdentifierPrefix)com.x")), ("b".to_string(), Value::Array(vec!["x".into(), "$(TeamIdentifierPrefix)g".into()]))].into_iter().collect(),
        );
        let mut filled = BTreeSet::new();
        fill(&mut v, "ABCDE12345", "", &mut filled);
        assert_eq!(filled.into_iter().collect::<Vec<_>>(), vec!["a", "b[1]"]);
        assert_eq!(v.as_dictionary().unwrap()["a"].as_string(), Some("ABCDE12345.com.x"));
    }

    #[test]
    fn signing_certificate_option() {
        assert!(check_signing_certificate(Some("Apple Distribution"), b"x").is_ok());
        assert!(check_signing_certificate(Some("iOS Distribution: Me (ABCDE12345)"), b"x").is_ok());
        assert!(check_signing_certificate(Some("Apple Development"), b"x").is_err());
        let fp = crypto::sha1_hex(b"x");
        assert!(check_signing_certificate(Some(&fp.to_lowercase()), b"x").is_ok());
        assert!(check_signing_certificate(Some(&fp), b"y").is_err());
        assert_eq!(uuid4().len(), 36);
    }

    #[test]
    fn sign_args_use_shallow_and_main_entitlement_scope() {
        let outer = build_sign_args(Path::new("/tmp/key.pem"), Path::new("/tmp/cert.der"), Some("ABCDE12345"), Path::new("/tmp/My.app"), Some(Path::new("C:\\work\\entitlements.plist")), true);
        let strs: Vec<String> = outer.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(strs[0], "sign");
        assert!(strs.contains(&"--shallow".to_string()));
        assert!(strs.contains(&"@main:C:\\work\\entitlements.plist".to_string()));

        let inner = build_sign_args(Path::new("/tmp/key.pem"), Path::new("/tmp/cert.der"), Some("ABCDE12345"), Path::new("/tmp/My.app/Frameworks/Foo.framework"), None, false);
        let inner_strs: Vec<String> = inner.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert!(!inner_strs.contains(&"--shallow".to_string()));
    }

    #[test]
    fn merge_entitlements_keeps_granted_extra_capabilities_and_extensions() {
        let mut granted = plist::Dictionary::new();
        granted.insert("application-identifier".into(), "ABCDE12345.com.example.app".into());
        granted.insert("com.apple.developer.team-identifier".into(), "ABCDE12345".into());
        granted.insert("keychain-access-groups".into(), Value::Array(vec!["ABCDE12345.*".into()]));
        granted.insert("com.apple.developer.icloud-container-identifiers".into(), Value::Array(vec!["iCloud.com.example.app".into()]));
        granted.insert("com.apple.developer.healthkit".into(), true.into());
        granted.insert(APS.into(), "production".into());
        granted.insert(DOMAINS.into(), "*".into());

        let mut req = plist::Dictionary::new();
        req.insert("keychain-access-groups".into(), Value::Array(vec!["$(AppIdentifierPrefix)com.example.shared".into()]));
        req.insert("com.apple.developer.icloud-container-identifiers".into(), Value::Array(vec!["iCloud.com.example.app".into()]));
        req.insert("com.apple.developer.healthkit".into(), true.into());
        req.insert("com.apple.developer.nfc.readersession.formats".into(), Value::Array(vec!["NDEF".into()]));
        req.insert(APS.into(), "development".into());
        req.insert(DOMAINS.into(), Value::Array(vec!["applinks:example.com".into()]));

        let mut warned = false;
        let app_e = merge_entitlements(&granted, Some(&req), true, "com.example.app", &[Value::from("applinks:example.com")], &[], &mut warned).unwrap();
        assert_eq!(app_e.get("keychain-access-groups"), Some(&Value::Array(vec!["ABCDE12345.com.example.shared".into()])));
        assert_eq!(app_e.get("com.apple.developer.icloud-container-identifiers"), Some(&Value::Array(vec!["iCloud.com.example.app".into()])));
        assert_eq!(app_e.get("com.apple.developer.healthkit"), Some(&Value::Boolean(true)));
        assert!(app_e.get("com.apple.developer.nfc.readersession.formats").is_none());

        let ext_e = merge_entitlements(&granted, Some(&req), false, "com.example.app.ext", &[], &[], &mut warned).unwrap();
        assert_eq!(ext_e.get(APS).and_then(Value::as_string), Some("production"));
        assert_eq!(ext_e.get(DOMAINS), Some(&Value::Array(vec!["applinks:example.com".into()])));
    }
}
