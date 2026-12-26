//! The App Store Connect API (curl): the Apple Distribution certificate (the key never leaves this machine), bundle
//! ids, App Store profiles, capabilities, development identities (`provision-dev`), the TestFlight upload and
//! `publish` (version, build, What's New). Key: ASC_KEY_ID, ASC_ISSUER_ID, ASC_KEY_PATH (default
//! ~/.appstoreconnect/AuthKey_<ASC_KEY_ID>.p8); the key needs the App Manager role with Certificates, Identifiers &
//! Profiles, or Admin. X86SIM_ASC_API points the client at another server (tests).
use super::{car, crypto, sign};
use crate::dev::home;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Api {
    base: String,
    key_id: String,
    issuer: String,
    key: String,
}

pub(crate) fn rel(kind: &str, id: &str) -> Value {
    json!({"data": {"type": kind, "id": id}})
}

/// A query value as Python's urllib quote() writes it
pub(crate) fn quote(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

pub fn profile_content(p: &Value) -> Result<Vec<u8>> {
    use base64::Engine;
    let s = p["attributes"]["profileContent"].as_str().context("a profile without profileContent")?;
    Ok(base64::engine::general_purpose::STANDARD.decode(s)?)
}

/// Runs curl with its options on stdin (the token never shows in the process list), BODY from a private file
fn curl(cfg: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>)> {
    let tmp = std::env::temp_dir().join(format!("x86sim-asc.{}.{}", std::process::id(), sign::uuid4()));
    let mut cfg = cfg.to_string();
    if let Some(b) = body {
        sign::write_private(&tmp, b)?;
        cfg += &format!("data-binary = \"@{}\"\n", tmp.display());
    }
    // Keep `--max-time 120` and `--speed-time 60` before `-K -` so per-call configs (such as
    // `upload()`'s `max-time = 600` / `speed-time = 120`) override the defaults.
    let mut c = Command::new("curl")
        .args(["-sS", "--connect-timeout", "30", "--max-time", "120", "--speed-limit", "1024", "--speed-time", "60", "--globoff", "-K", "-", "-w", "\n%{http_code}"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("curl")?;
    c.stdin.take().unwrap().write_all(cfg.as_bytes())?;
    let o = c.wait_with_output()?;
    let _ = std::fs::remove_file(&tmp);
    ensure!(o.status.success(), "curl failed ({})", o.status);
    let split = o.stdout.iter().rposition(|&b| b == b'\n').context("curl gave no status")?;
    Ok((String::from_utf8_lossy(&o.stdout[split + 1..]).trim().parse()?, o.stdout[..split].to_vec()))
}

fn q(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Api {
    pub fn from_env() -> Result<Api> {
        let (key_id, issuer) = (std::env::var("ASC_KEY_ID").unwrap_or_default(), std::env::var("ASC_ISSUER_ID").unwrap_or_default());
        ensure!(!key_id.is_empty() && !issuer.is_empty(), "set ASC_KEY_ID and ASC_ISSUER_ID (App Store Connect > Users and Access > Integrations)");
        let path = std::env::var_os("ASC_KEY_PATH").filter(|p| !p.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(format!(".appstoreconnect/AuthKey_{key_id}.p8")));
        let key = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let base = std::env::var("X86SIM_ASC_API").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "https://api.appstoreconnect.apple.com".into());
        Ok(Api { base, key_id, issuer, key })
    }

    pub fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let token = crypto::asc_token(&self.key, &self.key_id, &self.issuer)?;
        let cfg = format!(
            "url = {}\nrequest = {}\nheader = {}\nheader = \"Content-Type: application/json\"\nmax-time = 60\n",
            q(&format!("{}{path}", self.base)),
            q(method),
            q(&format!("Authorization: Bearer {token}"))
        );
        let body = body.map(|b| b.to_string().into_bytes());
        let (code, out) = curl(&cfg, body.as_deref())?;
        ensure!((200..300).contains(&code), "{method} {path}: HTTP {code}\n{}", String::from_utf8_lossy(&out));
        Ok(if out.is_empty() { json!({}) } else { serde_json::from_slice(&out).with_context(|| format!("{method} {path}: not JSON"))? })
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        self.call("GET", path, None)
    }

    /// A GET's data array
    pub fn list(&self, path: &str) -> Result<Vec<Value>> {
        Ok(self.get(path)?["data"].as_array().cloned().unwrap_or_default())
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self.call("POST", path, Some(body))?["data"].clone())
    }

    /// A certificate of KIND for the key in DIR (key.pem, cert.der), reused while Apple lists it (and it has not
    /// expired), else a new one from a new key: (certificate id, key path, certificate path)
    fn cert_in(&self, dir: &Path, kind: &str, cn: &str, check_expiry: bool) -> Result<(String, PathBuf, PathBuf, bool)> {
        let (key_p, cert_p) = (dir.join("key.pem"), dir.join("cert.der"));
        if cert_p.exists() && key_p.exists() {
            let info = crypto::cert_info(&std::fs::read(&cert_p)?)?;
            let listed = self.list(&format!("/v1/certificates?filter[certificateType]={kind}&limit=200"))?;
            let found = listed.iter().find(|c| c["attributes"]["serialNumber"].as_str().unwrap_or_default().to_uppercase().trim_start_matches('0') == info.serial);
            match found {
                Some(c) if !check_expiry || info.not_after > std::time::SystemTime::now() => return Ok((c["id"].as_str().unwrap_or_default().into(), key_p, cert_p, false)),
                _ if check_expiry => println!("local certificate {} is expired or revoked; creating a new one", info.serial),
                _ => {}
            }
        }
        sign::private_dir(dir)?;
        let (key, pem) = crypto::new_key()?;
        let made = self.post("/v1/certificates", json!({"data": {"type": "certificates", "attributes": {"certificateType": kind, "csrContent": crypto::csr(&key, cn)?}}}))?;
        sign::write_private(&key_p, pem.as_bytes())?;
        use base64::Engine;
        std::fs::write(&cert_p, base64::engine::general_purpose::STANDARD.decode(made["attributes"]["certificateContent"].as_str().context("no certificateContent")?)?)?;
        Ok((made["id"].as_str().unwrap_or_default().into(), key_p, cert_p, true))
    }

    /// The local Apple Distribution identity ($ASC_IDENTITY_DIR, default ~/.config/omarchy-apple-dev/distribution)
    pub fn certificate(&self) -> Result<(String, PathBuf, PathBuf)> {
        let dir = std::env::var_os("ASC_IDENTITY_DIR").map(PathBuf::from).unwrap_or_else(|| sign::config_dir("distribution"));
        let (id, k, c, new) = self.cert_in(&dir, "DISTRIBUTION", "omarchy-apple-dev", true)?;
        if new {
            println!("created Apple Distribution certificate {}", crypto::cert_info(&std::fs::read(&c)?)?.serial);
        }
        Ok((id, k, c))
    }

    /// The bundle id's resource id, registered first (IOS) if Apple has none
    pub fn bundle_id(&self, ident: &str) -> Result<String> {
        self.bundle_id_on(ident, "IOS")
    }

    /// The same for a PLATFORM (MAC_OS: ship-mac's provisioning, which asks for up to 200 matches)
    pub fn bundle_id_on(&self, ident: &str, platform: &str) -> Result<String> {
        let (limit, note) = if platform == "IOS" { ("", String::new()) } else { ("&limit=200", format!(" ({platform})")) };
        if let Some(b) = self.list(&format!("/v1/bundleIds?filter[identifier]={ident}{limit}"))?.iter().find(|b| b["attributes"]["identifier"] == ident) {
            return Ok(b["id"].as_str().unwrap_or_default().into());
        }
        println!("registering bundle id {ident}{note}");
        let made = self.post("/v1/bundleIds", json!({"data": {"type": "bundleIds", "attributes": {"identifier": ident, "name": ident.replace('.', " "), "platform": platform}}}))?;
        Ok(made["id"].as_str().unwrap_or_default().into())
    }

    /// The App Store profile for IDENT with the certificate: the active one, else (or when RECREATE: a capability was
    /// just enabled) a new one
    pub fn profile(&self, ident: &str, cert_id: &str, recreate: bool) -> Result<Vec<u8>> {
        let name = format!("omarchy-apple-dev {ident} {}", &cert_id[..cert_id.len().min(8)]);
        let found = self.list(&format!("/v1/profiles?filter[name]={}&filter[profileType]=IOS_APP_STORE&filter[profileState]=ACTIVE", quote(&name)))?;
        if let Some(f) = found.first() {
            if !recreate {
                return profile_content(f);
            }
            println!("recreating App Store profile '{name}' to pick up newly enabled capabilities");
            self.call("DELETE", &format!("/v1/profiles/{}", f["id"].as_str().unwrap_or_default()), None)?;
        }
        println!("creating App Store profile '{name}'");
        let made = self.post(
            "/v1/profiles",
            json!({"data": {"type": "profiles", "attributes": {"name": name, "profileType": "IOS_APP_STORE"},
                "relationships": {"bundleId": rel("bundleIds", &self.bundle_id(ident)?), "certificates": {"data": [{"type": "certificates", "id": cert_id}]}}}}),
        )?;
        profile_content(&made)
    }

    pub(crate) fn capabilities(&self, bid: &str) -> Result<BTreeSet<String>> {
        Ok(self.list(&format!("/v1/bundleIds/{bid}/bundleIdCapabilities"))?.iter().filter_map(|c| c["attributes"]["capabilityType"].as_str().map(str::to_string)).collect())
    }

    pub(crate) fn enable(&self, bid: &str, cap: &str, settings: Option<Value>) -> Result<()> {
        let mut attrs = json!({"capabilityType": cap});
        if let Some(s) = settings {
            attrs["settings"] = s;
        }
        self.post("/v1/bundleIdCapabilities", json!({"data": {"type": "bundleIdCapabilities", "attributes": attrs, "relationships": {"bundleId": rel("bundleIds", bid)}}}))?;
        Ok(())
    }

    /// APP_GROUPS: the capability enabled on each bundle id (a refusal stops: signing without the grant would drop
    /// the entitlement); the ids whose profile must be remade to carry it
    pub fn ensure_app_groups(&self, idents: &[String]) -> Result<BTreeSet<String>> {
        let mut attached = BTreeSet::new();
        if sign::app_groups().is_empty() {
            return Ok(attached);
        }
        for ident in idents {
            let bid = self.bundle_id(ident)?;
            if self.capabilities(&bid)?.contains("APP_GROUPS") {
                println!("APP_GROUPS capability already enabled for {ident}");
            } else {
                self.enable(&bid, "APP_GROUPS", None)?;
                println!("enabled APP_GROUPS capability for {ident}");
            }
            attached.insert(ident.clone());
        }
        Ok(attached)
    }

    /// The capabilities the app's entitlements request (push, Sign in with Apple, Associated Domains) enabled on its
    /// bundle id, as Xcode's automatic signing does; true when one was enabled now (its profile must be remade)
    pub fn ensure_requested_capabilities(&self, ident: &str) -> Result<bool> {
        let (aps, siwa) = sign::requested_capabilities()?;
        let mut wanted = vec![];
        if aps.is_some() {
            wanted.push(("PUSH_NOTIFICATIONS", None));
        }
        if siwa {
            // the consent mode the developer portal defaults to for a new App ID
            wanted.push(("APPLE_ID_AUTH", Some(json!([{"key": "APPLE_ID_AUTH_APP_CONSENT", "options": [{"key": "PRIMARY_APP_CONSENT"}]}]))));
        }
        if !sign::requested_domains()?.is_empty() {
            wanted.push(("ASSOCIATED_DOMAINS", None));
        }
        if wanted.is_empty() {
            return Ok(false);
        }
        let bid = self.bundle_id(ident)?;
        let have = self.capabilities(&bid)?;
        let mut enabled = false;
        for (cap, settings) in wanted {
            if !have.contains(cap) {
                self.enable(&bid, cap, settings)?;
                println!("enabled {cap} for {ident} (requested by the app's entitlements)");
                enabled = true;
            }
        }
        Ok(enabled)
    }
}

/// The Info.plist of an .ipa's app, or of an .app
pub fn read_info(target: &Path) -> Result<plist::Dictionary> {
    if target.extension().is_none_or(|e| e != "ipa") {
        return super::dict(&target.join("Info.plist"));
    }
    let mut z = zip::ZipArchive::new(std::fs::File::open(target)?)?;
    let name = z.file_names().filter_map(|n| n.ok().map(|n| n.into_owned())).find(|n| n.matches('/').count() == 2 && n.ends_with(".app/Info.plist")).context("no app Info.plist in the .ipa")?;
    let mut b = vec![];
    std::io::Read::read_to_end(&mut z.by_name(&name)?, &mut b)?;
    Ok(plist::from_bytes(&b)?)
}

fn info_str(d: &plist::Dictionary, k: &str) -> Result<String> {
    match d.get(k) {
        Some(plist::Value::String(s)) => Ok(s.clone()),
        Some(plist::Value::Integer(i)) => Ok(i.to_string()),
        _ => bail!("the app's Info.plist has no {k}"),
    }
}

/// `upload`: the .ipa to App Store Connect as a build upload (its .car files checked first), then its processing
/// state; fails unless COMPLETE
pub fn upload(ipa: &Path) -> Result<()> {
    let broken: Vec<_> = car::check_ipa(ipa)?.into_iter().filter(|(_, p)| !p.is_empty()).collect();
    if !broken.is_empty() {
        for (n, p) in &broken {
            eprintln!("FAIL {n}: {}", p.join("; "));
        }
        bail!("{} .car file(s) in {} fail the structural check; nothing was sent to App Store Connect", broken.len(), ipa.file_name().unwrap().to_string_lossy());
    }
    let info = read_info(ipa)?;
    let ident = info_str(&info, "CFBundleIdentifier")?;
    let api = Api::from_env()?;
    let apps = api.list(&format!("/v1/apps?filter[bundleId]={ident}"))?;
    let app = apps.first().with_context(|| format!("no App Store Connect app for {ident}. Create it once in the web UI (Apps > + > New App); the API cannot create apps."))?;
    let up = api.post(
        "/v1/buildUploads",
        json!({"data": {"type": "buildUploads", "attributes": {"cfBundleShortVersionString": info_str(&info, "CFBundleShortVersionString")?, "cfBundleVersion": info_str(&info, "CFBundleVersion")?, "platform": "IOS"},
            "relationships": {"app": rel("apps", app["id"].as_str().unwrap_or_default())}}}),
    )?;
    let upload_id = up["id"].as_str().unwrap_or_default().to_string();
    let data = std::fs::read(ipa)?;
    let file = api.post(
        "/v1/buildUploadFiles",
        json!({"data": {"type": "buildUploadFiles", "attributes": {"assetType": "ASSET", "fileName": ipa.file_name().unwrap().to_string_lossy(), "fileSize": data.len(), "uti": "com.apple.ipa"},
            "relationships": {"buildUpload": rel("buildUploads", &upload_id)}}}),
    )?;
    let ops = file["attributes"]["uploadOperations"].as_array().cloned().unwrap_or_default();
    // #245: upload multi-part PUTs concurrently (up to 4 workers), aborting pending parts on first failure.
    if ops.len() <= 1 {
        for op in &ops {
            let (off, len) = (op["offset"].as_u64().unwrap_or(0) as usize, op["length"].as_u64().unwrap_or(0) as usize);
            let mut cfg = format!("url = {}\nrequest = {}\nmax-time = 600\nspeed-time = 120\n", q(op["url"].as_str().unwrap_or_default()), q(op["method"].as_str().unwrap_or("PUT")));
            for h in op["requestHeaders"].as_array().into_iter().flatten() {
                cfg += &format!("header = {}\n", q(&format!("{}: {}", h["name"].as_str().unwrap_or_default(), h["value"].as_str().unwrap_or_default())));
            }
            let slice = off.checked_add(len).and_then(|end| data.get(off..end)).context("an upload operation past the file's end")?;
            let (code, out) = curl(&cfg, Some(slice))?;
            ensure!((200..300).contains(&code), "upload part at {off}: HTTP {code}\n{}", String::from_utf8_lossy(&out));
        }
    } else {
        let workers = ops.len().min(4);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed = std::sync::atomic::AtomicBool::new(false);
        let first_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    if failed.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(op) = ops.get(idx) else { break };
                    let (off, len) = (op["offset"].as_u64().unwrap_or(0) as usize, op["length"].as_u64().unwrap_or(0) as usize);
                    let res: Result<()> = (|| {
                        let mut cfg = format!("url = {}\nrequest = {}\nmax-time = 600\nspeed-time = 120\n", q(op["url"].as_str().unwrap_or_default()), q(op["method"].as_str().unwrap_or("PUT")));
                        for h in op["requestHeaders"].as_array().into_iter().flatten() {
                            cfg += &format!("header = {}\n", q(&format!("{}: {}", h["name"].as_str().unwrap_or_default(), h["value"].as_str().unwrap_or_default())));
                        }
                        let slice = off.checked_add(len).and_then(|end| data.get(off..end)).context("an upload operation past the file's end")?;
                        let (code, out) = curl(&cfg, Some(slice))?;
                        ensure!((200..300).contains(&code), "upload part at {off}: HTTP {code}\n{}", String::from_utf8_lossy(&out));
                        Ok(())
                    })();
                    if let Err(e) = res {
                        failed.store(true, std::sync::atomic::Ordering::Release);
                        let mut g = first_err.lock().unwrap();
                        if g.is_none() {
                            *g = Some(e);
                        }
                        break;
                    }
                });
            }
        });
        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }
    }
    println!("uploaded {} bytes in {} part(s)", data.len(), ops.len());
    let fid = file["id"].as_str().unwrap_or_default();
    let md5 = format!("{:x}", <md5::Md5 as md5::Digest>::digest(&data));
    api.call(
        "PATCH",
        &format!("/v1/buildUploadFiles/{fid}"),
        Some(json!({"data": {"type": "buildUploadFiles", "id": fid, "attributes": {"uploaded": true, "sourceFileChecksums": {"file": {"hash": md5, "algorithm": "MD5"}}}}})),
    )?;
    let mut state = json!({});
    for i in 0..120 {
        state = api.get(&format!("/v1/buildUploads/{upload_id}"))?["data"]["attributes"]["state"].clone();
        if matches!(state["state"].as_str(), Some("COMPLETE" | "FAILED")) {
            break;
        }
        if i < 119 {
            std::thread::sleep(std::time::Duration::from_secs(poll_secs()));
        }
    }
    println!("buildUpload {upload_id}: {}", state["state"].as_str().unwrap_or("None"));
    for kind in ["errors", "warnings", "infos"] {
        for item in state[kind].as_array().into_iter().flatten() {
            println!("  {} {}: {}", &kind[..kind.len() - 1], item["code"].as_str().unwrap_or("None"), item["description"].as_str().unwrap_or("None"));
        }
    }
    if state["state"] != "COMPLETE" {
        return Err(crate::exit::fail(1, ""));
    }
    Ok(())
}

fn poll_secs() -> u64 {
    std::env::var("X86SIM_ASC_POLL").ok().and_then(|s| s.parse().ok()).unwrap_or(15)
}

// --- publish ---------------------------------------------------------------------------------------------------------

/// Play locale codes the notes file uses for the store's names
const NOTES_ALIASES: [(&str, &str); 4] = [("he", "iw"), ("id", "in"), ("zh-Hans", "zh-CN"), ("zh-Hant", "zh-TW")];

fn alias(l: &str) -> Option<&'static str> {
    NOTES_ALIASES.iter().find(|(a, _)| *a == l).map(|x| x.1)
}

/// Store locale -> (notes key, text): exact, the Play alias, the base language, its alias, then en-US, en, ru, ru-RU
pub fn note_for<'a>(locale: &str, notes: &'a [(String, String)]) -> Option<(&'a str, &'a str)> {
    let base = locale.split('-').next().unwrap_or(locale);
    [Some(locale), alias(locale), Some(base), alias(base), Some("en-US"), Some("en"), Some("ru"), Some("ru-RU")]
        .into_iter()
        .flatten()
        .find_map(|c| notes.iter().rev().find(|(k, _)| k == c).map(|(k, t)| (k.as_str(), t.as_str())))
}

fn is_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE0F | 0x200D | 0x20E3)
}

/// App Review refuses emoji in What's New: (text without them, the removed characters, sorted)
pub fn strip_emoji(text: &str, locale: &str) -> Result<(String, Vec<char>)> {
    let removed: BTreeSet<char> = text.chars().filter(|&c| is_emoji(c)).collect();
    let t: String = text.chars().filter(|&c| !is_emoji(c)).collect();
    let t = regex_lite::Regex::new(r"[ \t]{2,}").unwrap().replace_all(&t, " ");
    let t = regex_lite::Regex::new(r" +\n").unwrap().replace_all(&t, "\n");
    let t = t.trim().to_string();
    ensure!(!t.is_empty(), "{locale}: release notes are empty once emoji are stripped");
    Ok((t, removed.into_iter().collect()))
}

/// `publish`: the uploaded build made a submittable release: the App Store version found or made, the build
/// attached, What's New filled in every store locale from a Play-style release_notes.json ([{language, text}]).
/// Submitting for review stays manual.
pub fn publish(target: &Path, notes_path: &Path) -> Result<()> {
    let info = read_info(target)?;
    let notes: Vec<(String, String)> = std::fs::read(notes_path)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(serde_json::from_slice::<Vec<Value>>(&b)?))
        .and_then(|v| v.iter().map(|e| Ok((e["language"].as_str().context("language")?.to_string(), e["text"].as_str().context("text")?.to_string()))).collect())
        .with_context(|| format!("{}: not a usable release_notes.json (a list of {{language, text}} objects is expected)", notes_path.display()))?;
    let (ident, version, build) = (info_str(&info, "CFBundleIdentifier")?, info_str(&info, "CFBundleShortVersionString")?, info_str(&info, "CFBundleVersion")?);
    println!("== publish {ident} {version} ({build}) ==");
    let api = Api::from_env()?;
    let apps = api.list(&format!("/v1/apps?filter[bundleId]={ident}"))?;
    let app_id = apps.first().with_context(|| format!("no App Store Connect app for {ident}"))?["id"].as_str().unwrap_or_default().to_string();
    let editable_states = ["PREPARE_FOR_SUBMISSION", "READY_FOR_REVIEW", "WAITING_FOR_REVIEW", "REJECTED", "METADATA_REJECTED", "DEVELOPER_REJECTED", "INVALID_BINARY"];
    let versions = api.list(&format!("/v1/apps/{app_id}/appStoreVersions?filter[platform]=IOS&filter[versionString]={version}&limit=50"))?;
    let state_of = |v: &Value| v["attributes"]["appStoreState"].as_str().unwrap_or_default().to_string();
    let mut editable: Vec<&Value> = versions.iter().filter(|v| editable_states.contains(&state_of(v).as_str())).collect();
    // PREPARE_FOR_SUBMISSION wins over already-submitted states
    editable.sort_by_key(|v| state_of(v) != "PREPARE_FOR_SUBMISSION");
    let v = match editable.first() {
        Some(v) => (*v).clone(),
        None if !versions.is_empty() => {
            let got: BTreeSet<String> = versions.iter().map(state_of).collect();
            bail!("version {version} already exists but is not editable (state: {}); it is in Apple's hands: ship the next version string instead", got.into_iter().collect::<Vec<_>>().join(", "));
        }
        None => {
            println!("no editable version {version}; creating one");
            api.post(
                "/v1/appStoreVersions",
                json!({"data": {"type": "appStoreVersions", "attributes": {"platform": "IOS", "versionString": version, "releaseType": "MANUAL"}, "relationships": {"app": rel("apps", &app_id)}}}),
            )?
        }
    };
    let vid = v["id"].as_str().unwrap_or_default().to_string();
    let state = state_of(&v);
    println!("version {version}: {vid} [{state}]");
    if state == "WAITING_FOR_REVIEW" {
        println!("version is already waiting for review; leaving whatsNew untouched");
        return Ok(());
    }
    let attached = api.get(&format!("/v1/appStoreVersions/{vid}/build"))?["data"].clone();
    if attached.is_object() {
        let got = match &attached["attributes"]["version"] {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        println!("build {} #{got} already attached: {}", attached["id"].as_str().unwrap_or_default(), if got == build { "ok".to_string() } else { format!("MISMATCH (version wants {build})") });
        ensure!(got == build, "attached build #{got} does not match the bundle's {build}");
    } else {
        let builds = api.list(&format!("/v1/builds?filter[app]={app_id}&filter[version]={build}&limit=10"))?;
        let ready = builds.iter().find(|b| b["attributes"]["processingState"] == "VALID" && !b["attributes"]["expired"].as_bool().unwrap_or(false));
        let Some(b) = ready else {
            let states: BTreeSet<&str> = builds.iter().filter_map(|b| b["attributes"]["processingState"].as_str()).collect();
            bail!(
                "build #{build} not attachable (states: {}); wait until TestFlight shows it VALID",
                if states.is_empty() { "not found".into() } else { states.into_iter().collect::<Vec<_>>().join(", ") }
            );
        };
        let bid = b["id"].as_str().unwrap_or_default();
        api.call("PATCH", &format!("/v1/appStoreVersions/{vid}"), Some(json!({"data": {"type": "appStoreVersions", "id": vid, "relationships": {"build": rel("builds", bid)}}})))?;
        println!("build {bid} #{build} attached");
    }
    // #245: precompute localization plan, dispatch changed PATCH calls concurrently (max 4 workers),
    // and print every locale's outcome in deterministic input order.
    let (mut used, mut missing) = (BTreeSet::new(), vec![]);
    struct LocPlan {
        locale: String,
        removed: Vec<char>,
        patch: Option<(String, String)>, // (lid, clean)
    }
    let mut plans: Vec<LocPlan> = vec![];
    for loc in api.list(&format!("/v1/appStoreVersions/{vid}/appStoreVersionLocalizations?limit=200"))? {
        let locale = loc["attributes"]["locale"].as_str().unwrap_or_default().to_string();
        let Some((key, text)) = note_for(&locale, &notes) else {
            missing.push(locale);
            continue;
        };
        used.insert(key.to_string());
        let (clean, removed) = strip_emoji(text, &locale)?;
        let patch = if loc["attributes"]["whatsNew"].as_str() == Some(clean.as_str()) {
            None
        } else {
            Some((loc["id"].as_str().unwrap_or_default().to_string(), clean))
        };
        plans.push(LocPlan { locale, removed, patch });
    }
    let to_patch: Vec<usize> = plans.iter().enumerate().filter(|(_, p)| p.patch.is_some()).map(|(i, _)| i).collect();
    let patch_res: std::sync::Mutex<Vec<Option<Result<()>>>> = std::sync::Mutex::new((0..plans.len()).map(|_| None).collect());
    if !to_patch.is_empty() {
        let workers = to_patch.len().min(4);
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let k = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&idx) = to_patch.get(k) else { break };
                    let (lid, clean) = plans[idx].patch.as_ref().unwrap();
                    let r = api
                        .call("PATCH", &format!("/v1/appStoreVersionLocalizations/{lid}"), Some(json!({"data": {"type": "appStoreVersionLocalizations", "id": lid, "attributes": {"whatsNew": clean}}})))
                        .map(|_| ());
                    patch_res.lock().unwrap()[idx] = Some(r);
                });
            }
        });
    }
    let mut patch_res = patch_res.into_inner().unwrap();
    let mut first_patch_err: Option<anyhow::Error> = None;
    for (idx, p) in plans.iter().enumerate() {
        if !p.removed.is_empty() {
            println!("  {}: stripped {} symbol kind(s): {}", p.locale, p.removed.len(), p.removed.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(" "));
        }
        match &p.patch {
            None => println!("  {}: whatsNew already up to date", p.locale),
            Some((_, clean)) => match patch_res[idx].take() {
                Some(Ok(())) => println!("  {}: whatsNew set ({} chars)", p.locale, clean.chars().count()),
                Some(Err(e)) => {
                    eprintln!("  {}: PATCH failed: {e}", p.locale);
                    if first_patch_err.is_none() {
                        first_patch_err = Some(e);
                    }
                }
                None => {}
            },
        }
    }
    if let Some(e) = first_patch_err {
        return Err(e);
    }
    let unused: BTreeSet<&str> = notes.iter().map(|(k, _)| k.as_str()).filter(|k| !used.contains(*k)).collect();
    if !unused.is_empty() {
        println!("  notes locales with no store localization: {}", unused.into_iter().collect::<Vec<_>>().join(", "));
    }
    if !missing.is_empty() {
        println!("  store locales with no notes text, left empty: {}", missing.join(", "));
    }
    println!("publish stops here: review submission is a manual step in App Store Connect");
    Ok(())
}

// --- development identity --------------------------------------------------------------------------------------------

#[derive(clap::Args, Debug)]
pub struct ProvisionDev {
    /// the bundle ids to make profiles for
    #[arg(long = "bundle-id", required = true, num_args = 1..)]
    pub bundle_ids: Vec<String>,
    /// devices to register and include (default: every enabled iOS device of the team)
    #[arg(long, num_args = 1..)]
    pub udid: Vec<String>,
    /// the portal name of every new device
    #[arg(long, default_value = "iPhone")]
    pub name: String,
    /// where key.pem, cert.der, cert.pem, certificate-id and <bundle id>.mobileprovision go
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// fail unless every new profile grants this application group
    #[arg(long)]
    pub expect_group: Option<String>,
}

/// `provision-dev`: an iOS Development certificate (key made here, reused while Apple lists it), the devices, the
/// bundle ids, and IOS_APP_DEVELOPMENT profiles deleted and remade (how a profile picks up a capability configured
/// in the portal since)
pub fn provision_dev(a: &ProvisionDev) -> Result<()> {
    let api = Api::from_env()?;
    let out = a.out.clone().unwrap_or_else(|| sign::config_dir("development"));
    sign::private_dir(&out)?;
    let (cert_id, _, cert_p, new) = api.cert_in(&out, "IOS_DEVELOPMENT", "omarchy-apple-dev development", false)?;
    if new {
        let der = std::fs::read(&cert_p)?;
        std::fs::write(out.join("cert.pem"), x509_cert::der::pem::encode_string("CERTIFICATE", x509_cert::der::pem::LineEnding::LF, &der).map_err(|e| anyhow::anyhow!("{e}"))?)?;
        std::fs::write(out.join("certificate-id"), format!("{cert_id}\n"))?;
    }
    let devices: Vec<String> = if a.udid.is_empty() {
        api.list("/v1/devices?filter[platform]=IOS&filter[status]=ENABLED&limit=200")?.iter().filter_map(|d| d["id"].as_str().map(str::to_string)).collect()
    } else {
        a.udid
            .iter()
            .map(|u| match api.list(&format!("/v1/devices?filter[udid]={u}"))?.first() {
                Some(d) => Ok(d["id"].as_str().unwrap_or_default().to_string()),
                None => Ok(api.post("/v1/devices", json!({"data": {"type": "devices", "attributes": {"name": a.name, "udid": u, "platform": "IOS"}}}))?["id"].as_str().unwrap_or_default().to_string()),
            })
            .collect::<Result<_>>()?
    };
    println!("certificate {cert_id}, {} device(s)", devices.len());
    let mut missing = vec![];
    for ident in &a.bundle_ids {
        let name = format!("omarchy-apple-dev development {ident}");
        for p in api.list("/v1/profiles?filter[profileType]=IOS_APP_DEVELOPMENT&limit=200")? {
            if p["attributes"]["name"] == name.as_str() {
                api.call("DELETE", &format!("/v1/profiles/{}", p["id"].as_str().unwrap_or_default()), None)?;
            }
        }
        let made = api.post(
            "/v1/profiles",
            json!({"data": {"type": "profiles", "attributes": {"name": name, "profileType": "IOS_APP_DEVELOPMENT"},
                "relationships": {"bundleId": rel("bundleIds", &api.bundle_id(ident)?), "certificates": {"data": [{"type": "certificates", "id": cert_id}]},
                    "devices": {"data": devices.iter().map(|d| json!({"type": "devices", "id": d})).collect::<Vec<_>>()}}}}),
        )?;
        let path = out.join(format!("{ident}.mobileprovision"));
        let prov = profile_content(&made)?;
        std::fs::write(&path, &prov)?;
        let p = crypto::profile_payload(&prov)?;
        let ents = p.get("Entitlements").and_then(plist::Value::as_dictionary).cloned().unwrap_or_default();
        let expires = p.get("ExpirationDate").and_then(plist::Value::as_date).map(|d| d.to_xml_format()[..10].to_string()).unwrap_or_default();
        println!("profile {} -> {}, expires {expires}", made["id"].as_str().unwrap_or_default(), path.display());
        println!("  Entitlements: {}", serde_json::to_string(&ents).unwrap_or_default());
        let groups = ents.get(sign::GROUPS).and_then(plist::Value::as_array);
        if let Some(g) = &a.expect_group {
            if !groups.is_some_and(|v| v.iter().any(|x| x.as_string() == Some(g))) {
                missing.push(ident.clone());
            }
        }
    }
    ensure!(missing.is_empty(), "{} profile(s) lack group {}: {}", missing.len(), a.expect_group.as_deref().unwrap_or_default(), missing.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes() {
        let n: Vec<(String, String)> = [("iw", "he text"), ("en-US", "en text"), ("nl", "nl text"), ("zh-CN", "zh")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(note_for("he", &n), Some(("iw", "he text")));
        assert_eq!(note_for("nl-NL", &n), Some(("nl", "nl text")));
        assert_eq!(note_for("zh-Hans", &n), Some(("zh-CN", "zh")));
        assert_eq!(note_for("fr-FR", &n), Some(("en-US", "en text")));
        assert_eq!(note_for("fr-FR", &[]), None);
        let (t, r) = strip_emoji("New 🎁  gifts ✨ \nand ❤️ more", "en-US").unwrap();
        assert_eq!(t, "New gifts\nand more");
        assert_eq!(r, vec!['✨', '❤', '\u{fe0f}', '🎁']);
        assert!(strip_emoji("🎁 ✨", "x").is_err());
        assert_eq!(quote("omarchy-apple-dev a.b 1234"), "omarchy-apple-dev%20a.b%201234");
    }
}
