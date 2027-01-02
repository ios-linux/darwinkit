//! Apple Account: one sign-in for Xcode downloads and the dev toolchain's signing.
//!
//! The sign-in is Apple's web sign-in for developer.apple.com (idmsa.apple.com, the one Xcode download tools use):
//! SRP-6a over the 2048-bit group with SHA-256, the password stretched with PBKDF2-SHA256 (protocol "s2k", or "s2k_fo"
//! with the hex of the password's hash), the same math as Apple's GrandSlam sign-in in Xcode and xtool. The password
//! never leaves this process and is never stored: Apple only gets the SRP proof. Two-factor: the code Apple pushes to
//! the account's trusted devices, or an SMS to a trusted number. The session (cookies, including the "trust this
//! browser" one that skips two-factor for a while) goes into the Secret Service keyring (secret-tool, libsecret's CLI,
//! org.freedesktop.secrets), else a 0600 file under ~/.config/x86sim. HTTP goes through curl, as everywhere in the
//! launcher (no HTTP or TLS crates); cookies live in a 0600 jar in the runtime dir only while a request runs.
//!
//! Downloads: developer.apple.com's download list (listDownloads.action), the ADCDownloadAuth cookie from
//! devcenter/download.action, then download.developer.apple.com with curl (resumable: a .part file). The .xip is
//! checked before use: its size, the xar table of contents' checksum, Apple's signature on it (the certificate chain
//! in the file up to Apple Root CA, pinned by fingerprint; openssl), and the archived checksum of its content.
//!
//! Renewal (opt-in, "renew on its own"): Apple ends the web session after about a day and has no way to extend it
//! (a GrandSlam token doesn't open developer downloads: measured 2026-12-01). With the user's consent the password is
//! kept in the Secret Service keyring (never in a file), and an ended session is signed in again with it, without a
//! prompt: only while this computer is trusted (no two-factor code); after that one sign-in with a code. Trusted means
//! Apple's trust token from the last two-factor sign-in (X-Apple-TwoSV-Trust-Token), sent back as `trustTokens`. A
//! renewal that meets a code request stops there (asking Apple for the code's options makes it send one to the user's
//! devices) and pauses renewal until a sign-in by hand.
//!
//! Signing (xtool) can't take these cookies: Apple's developer services want a GrandSlam token that needs anisette
//! data. So `login` can also drive xtool's own password sign-in once, with the user's consent, from the same entry of
//! the password (and a second code if Apple asks for one): one sign-in for the user.
use crate::hex;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use rsa::BigUint;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const IDMSA: &str = "https://idmsa.apple.com/appleauth/auth";
const OLYMPUS: &str = "https://appstoreconnect.apple.com/olympus/v1";
const LIST_DOWNLOADS: &str = "https://developer.apple.com/services-account/QH65B2/downloadws/listDownloads.action";
const DOWNLOAD_AUTH: &str = "https://developer.apple.com/devcenter/download.action?path=";
const DOWNLOAD_HOST: &str = "https://download.developer.apple.com";
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) x86Sim";
/// the keyring item's attributes (secret-tool)
const SECRET_ATTRS: [&str; 2] = ["service", "x86sim-apple-account"];
/// the saved password's (renewal; keyring only)
const PASSWORD_ATTRS: [&str; 2] = ["service", "x86sim-apple-account-password"];
/// Apple Root CA (the root of the certificate chain that signs Xcode.xip), SHA-256 of its DER
const APPLE_ROOT_CA_SHA256: &str = "b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024";
/// How long a two-factor prompt waits for the code
pub const CODE_TIMEOUT: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------------------------------------------------------
// the session and where it is kept

/// What a sign-in leaves: the cookies (the secret part) and what status shows
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Session {
    pub apple_id: String,
    /// curl's cookie jar (Netscape format)
    pub cookies: String,
    /// seconds since the epoch
    pub signed_in: u64,
    pub name: String,
    pub provider: String,
    /// Apple's two-factor trust token (the X-Apple-TwoSV-Trust-Token header of /2sv/trust after a code): sent back as
    /// `trustTokens` in later sign-ins, it is what lets them skip the code (the DES cookie alone doesn't)
    #[serde(default)]
    pub trust_token: String,
}

/// The non-secret part of the session, kept beside it so status needs no keyring unlock
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Meta {
    pub apple_id: String,
    pub name: String,
    /// "keyring" or "file"
    pub store: String,
    pub signed_in: u64,
    /// until when Apple skips two-factor for this computer (the trust cookie's expiry), seconds since the epoch
    pub trusted_until: u64,
    /// renewal is on: the password is in the keyring
    #[serde(default)]
    pub renew: bool,
    /// a renewal met Apple asking for a two-factor code: no more background tries (each would make Apple send one to
    /// the user's devices) until a sign-in by hand
    #[serde(default)]
    pub renew_paused: bool,
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("x86sim")
}
fn meta_path() -> PathBuf {
    config_dir().join("apple-account.json")
}
fn file_store_path() -> PathBuf {
    config_dir().join("apple-account.session")
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("account");
    let tmp = p.with_file_name(format!(".{fname}.{}.{n}.tmp", std::process::id()));
    let res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            f.write_all(data)?;
            f.sync_data()
        });
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("committing {}", p.display()));
    }
    Ok(())
}

fn secret_tool() -> Option<PathBuf> {
    crate::dev::which("secret-tool")
}

/// Keeps the session: the keyring when there is one, else a 0600 file. Returns where it went.
fn store_session(s: &Session) -> Result<&'static str> {
    // base64: secret-tool's round trip turns the JSON's \n / \t escapes into the characters themselves
    let data = B64.encode(serde_json::to_vec(s)?).into_bytes();
    if let Some(st) = secret_tool() {
        let mut c = Command::new(st);
        c.args(["store", "--label", "x86Sim Apple Account"]).args(SECRET_ATTRS).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        if let Ok(mut ch) = crate::proc_guard::spawn_guarded(&mut c) {
            if let Some(mut i) = ch.stdin.take() {
                let _ = i.write_all(&data);
            }
            if let Ok(o) = ch.wait_with_output() {
                if o.status.success() {
                    let _ = remove_if_exists(&file_store_path());
                    return Ok("keyring");
                }
            }
        }
    }
    write_private(&file_store_path(), &data)?;
    Ok("file")
}

/// The kept session, if any (the keyring first)
pub fn load_session() -> Option<Session> {
    if let Some(st) = secret_tool() {
        if let Ok(o) = Command::new(st).arg("lookup").args(SECRET_ATTRS).stdin(Stdio::null()).stderr(Stdio::null()).output() {
            if o.status.success() && !o.stdout.is_empty() {
                if let Some(s) = parse_stored(&o.stdout) {
                    return Some(s);
                }
            }
        }
    }
    std::fs::read(file_store_path()).ok().and_then(|b| parse_stored(&b))
}

/// A stored session: base64 of its JSON, or the JSON itself (with control characters a keyring round trip unescaped)
fn parse_stored(b: &[u8]) -> Option<Session> {
    let t = String::from_utf8_lossy(b);
    if let Ok(j) = B64.decode(t.trim()) {
        if let Ok(s) = serde_json::from_slice(&j) {
            return Some(s);
        }
    }
    let mut fixed = String::with_capacity(t.len());
    for c in t.trim_end_matches('\n').chars() {
        match c {
            '\n' => fixed.push_str("\\n"),
            '\t' => fixed.push_str("\\t"),
            '\r' => fixed.push_str("\\r"),
            c => fixed.push(c),
        }
    }
    serde_json::from_str(&fixed).ok()
}

pub fn load_meta() -> Option<Meta> {
    std::fs::read(meta_path()).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn save(s: &Session) -> Result<Meta> {
    let store = store_session(s)?;
    // renewal stays as it was for the same Apple ID
    let old = load_meta().filter(|m| m.apple_id.eq_ignore_ascii_case(&s.apple_id));
    let renew = old.as_ref().is_some_and(|m| m.renew);
    let renew_paused = old.as_ref().is_some_and(|m| m.renew_paused);
    let m = Meta { apple_id: s.apple_id.clone(), name: String::new(), store: store.into(), signed_in: s.signed_in, trusted_until: trust_expiry(&s.cookies), renew, renew_paused };
    write_private(&meta_path(), &serde_json::to_vec_pretty(&m)?)?;
    Ok(m)
}

// ---------------------------------------------------------------------------------------------------------------
// renewal: the password in the keyring (opt-in)

/// A Secret Service keyring to keep the password in (renewal needs one: a password never goes to a file)
pub fn keyring_available() -> bool {
    secret_tool().is_some() && load_meta().is_none_or(|m| m.store == "keyring")
}

fn save_password(apple_id: &str, password: &str) -> Result<()> {
    let st = secret_tool().context("renewal needs the Secret Service keyring (secret-tool, org.freedesktop.secrets)")?;
    let mut ch = Command::new(st)
        .args(["store", "--label", "x86Sim Apple Account password"])
        .args(PASSWORD_ATTRS)
        .args(["account", &apple_id.to_lowercase()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut i) = ch.stdin.take() {
        i.write_all(password.as_bytes())?;
    }
    let o = ch.wait_with_output()?;
    anyhow::ensure!(o.status.success(), "the keyring didn't keep the password: {}", String::from_utf8_lossy(&o.stderr).trim());
    Ok(())
}

fn load_password(apple_id: &str) -> Option<String> {
    let o = Command::new(secret_tool()?).arg("lookup").args(PASSWORD_ATTRS).args(["account", &apple_id.to_lowercase()]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    (o.status.success() && !o.stdout.is_empty()).then(|| String::from_utf8(o.stdout).ok()).flatten()
}

fn remove_if_exists(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", p.display())),
    }
}

fn forget_password() -> Result<()> {
    if let Some(st) = secret_tool() {
        let o = Command::new(st).arg("clear").args(PASSWORD_ATTRS).stdin(Stdio::null()).stderr(Stdio::piped()).output().context("clearing saved password from keyring")?;
        if !o.status.success() {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            bail!("could not clear saved password from keyring: {err}");
        }
    }
    Ok(())
}

fn set_meta_renew(on: bool) -> Result<()> {
    if let Some(mut m) = load_meta() {
        m.renew = on;
        m.renew_paused = false;
        write_private(&meta_path(), &serde_json::to_vec_pretty(&m)?)?;
    }
    Ok(())
}

/// Renewal on or off. Off forgets the password; on needs it (a sign-in with `remember`), so here only off is done.
pub fn set_renew(on: bool) -> Result<()> {
    anyhow::ensure!(!on, "renewal starts with a sign-in (the password is asked for once)");
    forget_password()?;
    set_meta_renew(false)
}

/// Renewal is on for the signed-in Apple ID
pub fn renews() -> bool {
    load_meta().is_some_and(|m| m.renew)
}

thread_local!(static RENEWING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

/// Why a renewal stops: Apple asks for a two-factor code (a background sign-in never asks for one)
const NEEDS_CODE: &str = "Apple wants a two-factor code: sign in once (renewal goes on after it)";

/// A sign-in nobody watches: a two-factor code or a choice ends it
struct Quiet;

impl Ask for Quiet {
    fn say(&mut self, line: &str) {
        eprintln!("apple account renewal: {line}");
    }
    fn code(&mut self, _: &CodePrompt) -> Result<CodeAnswer> {
        bail!("{NEEDS_CODE}")
    }
    fn choose(&mut self, title: &str, _: &[String]) -> Result<usize> {
        bail!("Apple asks something ({title}): sign in once")
    }
}

struct RenewingGuard;
impl RenewingGuard {
    fn enter() -> Self {
        RENEWING.with(|r| r.set(true));
        Self
    }
}
impl Drop for RenewingGuard {
    fn drop(&mut self) {
        RENEWING.with(|r| r.set(false));
    }
}

struct WipeGuard<'a>(&'a mut String);
impl Drop for WipeGuard<'_> {
    fn drop(&mut self) {
        wipe(self.0);
    }
}

/// Signs in again with the kept password once Apple has ended the session (renewal on). No prompt: only while this
/// computer is trusted; a code needed (or a wrong password, the password changed) ends it with the reason.
pub fn renew() -> Result<()> {
    let m = load_meta().filter(|m| m.renew).context("renewal is off")?;
    anyhow::ensure!(!m.renew_paused, "{NEEDS_CODE}");
    anyhow::ensure!(m.trusted_until > now(), "{NEEDS_CODE}");
    let mut pw = load_password(&m.apple_id).context("the saved password is gone from the keyring: sign in again")?;
    let pw_guard = WipeGuard(&mut pw);
    let _renew_guard = RenewingGuard::enter();
    let r = login_inner(&m.apple_id, pw_guard.0, false, false, &mut Quiet);
    // Apple wants a code: pause (another try would only make Apple send one again)
    if r.as_ref().err().is_some_and(|e| e.to_string() == NEEDS_CODE) {
        if let Some(mut m) = load_meta() {
            m.renew_paused = true;
            let _ = write_private(&meta_path(), &serde_json::to_vec_pretty(&m)?);
        }
    }
    r.map(|_| ())
}

/// Forgets the session (keyring item, file and the status file) and a saved password
pub fn logout() -> Result<bool> {
    let meta = load_meta();
    let had = meta.is_some() || load_session().is_some();
    let mut errs = Vec::new();
    if let Err(e) = forget_password() {
        if meta.as_ref().is_some_and(|m| m.renew) {
            errs.push(format!("{e:#}"));
        }
    }
    if let Some(st) = secret_tool() {
        match Command::new(st).arg("clear").args(SECRET_ATTRS).stdin(Stdio::null()).stderr(Stdio::piped()).output() {
            Ok(o) if !o.status.success() => {
                if meta.as_ref().is_some_and(|m| m.store == "keyring") {
                    errs.push(format!("clearing keyring session failed: {}", String::from_utf8_lossy(&o.stderr).trim()));
                }
            }
            Err(e) => {
                if meta.as_ref().is_some_and(|m| m.store == "keyring") {
                    errs.push(format!("running secret-tool clear: {e}"));
                }
            }
            _ => {}
        }
    }
    if let Err(e) = remove_if_exists(&file_store_path()) {
        errs.push(format!("{e:#}"));
    }
    if let Err(e) = remove_if_exists(&meta_path()) {
        errs.push(format!("{e:#}"));
    }
    if !errs.is_empty() {
        bail!("logout incomplete: {}", errs.join("; "));
    }
    Ok(had)
}

/// The "trust this browser" cookie's expiry: idmsa's DES<hash> cookie (two-factor is skipped while it lasts)
fn trust_expiry(jar: &str) -> u64 {
    jar.lines()
        .filter_map(|l| {
            let l = l.strip_prefix("#HttpOnly_").unwrap_or(l);
            let f: Vec<&str> = l.split('\t').collect();
            (f.len() >= 7 && f[0].contains("apple.com") && f[5].starts_with("DES")).then(|| f[4].parse::<u64>().ok()).flatten()
        })
        .max()
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------------------------
// HTTP through curl, with a private cookie jar

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    /// Apple's own words for an error (idmsa's serviceErrors / validationErrors, the download service's userString)
    fn apple_message(&self) -> String {
        let v = self.json();
        for k in ["serviceErrors", "validationErrors"] {
            if let Some(e) = v.get(k).and_then(|e| e.as_array()).and_then(|a| a.first()) {
                let m = e.get("message").and_then(|m| m.as_str()).unwrap_or("");
                let c = e.get("code").and_then(|m| m.as_str()).unwrap_or("");
                if !m.is_empty() {
                    return if c.is_empty() { m.to_string() } else { format!("{m} ({c})") };
                }
            }
        }
        v.get("userString").and_then(|m| m.as_str()).map(String::from).unwrap_or_default()
    }
    fn apple_code(&self) -> String {
        let v = self.json();
        v.get("serviceErrors").and_then(|e| e.as_array()).and_then(|a| a.first()).and_then(|e| e.get("code")).and_then(|c| c.as_str()).unwrap_or("").to_string()
    }
}

/// An exclusively created `0o700` temp directory with 128 bits of OS randomness, removed on drop.
struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    fn new(parent: &Path, prefix: &str) -> Result<Self> {
        use rand_core::RngCore;
        use std::os::unix::fs::DirBuilderExt;
        std::fs::create_dir_all(parent)?;
        for _ in 0..16 {
            let mut rnd = [0u8; 16];
            rand_core::OsRng.fill_bytes(&mut rnd);
            let dir = parent.join(format!("{prefix}-{}", hex(&rnd)));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
            }
        }
        bail!("could not create exclusive temp dir in {}", parent.display())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A private directory for the cookie jar and curl's scratch files: in the runtime dir (memory, user-only), removed on drop
struct Http {
    dir: PrivateTempDir,
}

fn build_curl_headers(headers: &[(&str, &str)]) -> Result<String> {
    let mut hs = format!("User-Agent: {UA}\n");
    for (k, v) in headers {
        anyhow::ensure!(
            !k.contains(['\r', '\n', '\0']) && !v.contains(['\r', '\n', '\0']),
            "invalid control character in HTTP header {k:?}"
        );
        hs.push_str(&format!("{k}: {v}\n"));
    }
    Ok(hs)
}

impl Http {
    fn new(cookies: &str) -> Result<Http> {
        let base = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| config_dir().join("run"));
        let dir = PrivateTempDir::new(&base, "x86sim-account")?;
        let h = Http { dir };
        write_private(&h.jar(), cookies.as_bytes())?;
        Ok(h)
    }
    fn jar(&self) -> PathBuf {
        self.dir.path().join("cookies")
    }
    fn cookies(&self) -> String {
        std::fs::read_to_string(self.jar()).unwrap_or_default()
    }
    /// A GET that follows redirects (a web page)
    fn req_follow(&self, url: &str) -> Result<Resp> {
        self.req_opts("GET", url, &[("Accept", "text/html")], None, true)
    }
    fn req(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Result<Resp> {
        self.req_opts(method, url, headers, body, false)
    }
    fn req_opts(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, follow: bool) -> Result<Resp> {
        let hfile = self.dir.path().join("req-headers");
        let hs = build_curl_headers(headers)?;
        write_private(&hfile, hs.as_bytes())?;
        let (dout, bout) = (self.dir.path().join("resp-headers"), self.dir.path().join("resp-body"));
        let _ = std::fs::remove_file(&dout);
        let _ = std::fs::remove_file(&bout);
        let mut c = Command::new("curl");
        c.args(["-sS", "--compressed", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30", "--max-time", "90", "-X", method, "-H"])
            .arg(format!("@{}", hfile.display()))
            .arg("-b")
            .arg(self.jar())
            .arg("-c")
            .arg(self.jar())
            .arg("-D")
            .arg(&dout)
            .arg("-o")
            .arg(&bout);
        if body.is_some() {
            c.args(["--data-binary", "@-"]);
        }
        if follow {
            c.args(["-L", "--max-redirs", "8"]);
        }
        c.arg(url).stdin(if body.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut ch = crate::proc_guard::spawn_guarded(&mut c).context("running curl")?;
        if let (Some(b), Some(mut i)) = (body, ch.stdin.take()) {
            i.write_all(b)?;
        }
        let o = ch.wait_with_output()?;
        let _ = std::fs::remove_file(&hfile);
        if !o.status.success() {
            bail!("{} {}: {}", method, url.split('?').next().unwrap_or(url), String::from_utf8_lossy(&o.stderr).trim());
        }
        let raw = std::fs::read_to_string(&dout).unwrap_or_default();
        // the last header block (after any 100 Continue)
        let block = raw.split("\r\n\r\n").filter(|b| b.starts_with("HTTP/")).last().unwrap_or("");
        let mut lines = block.lines();
        let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
        let headers = lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))).collect();
        let body = std::fs::read(&bout).unwrap_or_default();
        let _ = std::fs::remove_file(&dout);
        let _ = std::fs::remove_file(&bout);
        Ok(Resp { status, headers, body })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// SRP-6a (Apple's variant: x = H(salt | H(":" | PBKDF2(H(password)))), M1 over the unpadded A and B)

const N_HEX: &str = "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73";

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn pad(b: &[u8], n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n.saturating_sub(b.len())];
    v.extend_from_slice(b);
    v
}

fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

struct Srp {
    n: BigUint,
    g: BigUint,
    a: BigUint,
    pub_a: BigUint,
}

impl Srp {
    fn new() -> Result<Srp> {
        let n = BigUint::parse_bytes(N_HEX.as_bytes(), 16).unwrap();
        let g = BigUint::from(2u32);
        let a = BigUint::from_bytes_be(&random_bytes(32)?);
        let pub_a = g.modpow(&a, &n);
        Ok(Srp { n, g, a, pub_a })
    }
    fn a_bytes(&self) -> Vec<u8> {
        self.pub_a.to_bytes_be()
    }
    /// M1 and the expected M2 for the server's challenge
    fn proof(&self, user: &str, password: &str, salt: &[u8], iterations: u32, fo: bool, raw_b: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        anyhow::ensure!((1..=1_000_000).contains(&iterations), "Apple's sign-in sent an out-of-range PBKDF2 iteration count ({iterations})");
        let (n, g) = (&self.n, &self.g);
        let len = n.to_bytes_be().len();
        let b = BigUint::from_bytes_be(raw_b);
        anyhow::ensure!(&b % n != BigUint::from(0u32), "Apple's sign-in sent an invalid SRP value");
        let hp = sha256(&[password.as_bytes()]);
        let input: Vec<u8> = if fo { hex(&hp).into_bytes() } else { hp.to_vec() };
        let mut key = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(&input, salt, iterations, &mut key);
        let x = BigUint::from_bytes_be(&sha256(&[salt, &sha256(&[b":", &key])]));
        let a_bytes = self.a_bytes();
        let u = BigUint::from_bytes_be(&sha256(&[&pad(&a_bytes, len), &pad(raw_b, len)]));
        anyhow::ensure!(u != BigUint::from(0u32), "Apple's sign-in produced a zero SRP scrambling parameter");
        let k = BigUint::from_bytes_be(&sha256(&[&n.to_bytes_be(), &pad(&g.to_bytes_be(), len)]));
        let kgx = (&k * g.modpow(&x, n)) % n;
        let base = ((&b + n) - kgx) % n;
        let s = base.modpow(&(&self.a + &u * &x), n);
        let kk = sha256(&[&s.to_bytes_be()]);
        let hn = sha256(&[&n.to_bytes_be()]);
        let hg = sha256(&[&pad(&g.to_bytes_be(), len)]);
        let xor: Vec<u8> = hn.iter().zip(hg.iter()).map(|(a, b)| a ^ b).collect();
        let hi = sha256(&[user.as_bytes()]);
        let m1 = sha256(&[&xor, &hi, salt, &a_bytes, raw_b, &kk]).to_vec();
        let m2 = sha256(&[&a_bytes, &m1, &kk]).to_vec();
        Ok((m1, m2))
    }
}

/// A DER certificate as PEM (64-column base64)
pub fn pem(der: &[u8]) -> String {
    let b64 = B64.encode(der);
    let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}


/// Apple's hashcash for the sign-in: "1:bits:date:challenge::counter" whose SHA-1 starts with `bits` zero bits.
/// Rejects unreasonable difficulty (> 28 bits) so a malformed header cannot hang CPU indefinitely.
fn hashcash(bits: u32, challenge: &str) -> Result<String> {
    anyhow::ensure!(bits <= 28, "Apple sent an excessive hashcash difficulty ({bits} bits)");
    let date = {
        let t = now() as i64;
        let (d, s) = (t.div_euclid(86400), t.rem_euclid(86400));
        let (y, m, dd) = civil(d);
        format!("{:04}{:02}{:02}{:02}{:02}{:02}", y, m, dd, s / 3600, s / 60 % 60, s % 60)
    };
    for counter in 0u64.. {
        let s = format!("1:{bits}:{date}:{challenge}::{counter}");
        let d = sha1_smol::Sha1::from(s.as_bytes()).digest().bytes();
        let zero = d.iter().map(|b| b.leading_zeros()).scan(true, |go, z| {
            if !*go {
                return None;
            }
            *go = z == 8;
            Some(z)
        });
        if zero.sum::<u32>() >= bits {
            return Ok(s);
        }
    }
    unreachable!()
}

/// days since 1970-01-01 -> (year, month, day) (Howard Hinnant's civil_from_days)
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn date(t: u64) -> String {
    let (y, m, d) = civil(t as i64 / 86400);
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------------------------------------------------------
// the sign-in

/// A trusted phone number (two-factor by SMS)
#[derive(Clone, Debug, Serialize)]
pub struct Phone {
    pub id: u64,
    pub number: String,
}

/// What a two-factor prompt is about
#[derive(Clone, Debug, Serialize)]
pub struct CodePrompt {
    /// "device" (pushed to the account's trusted devices), "sms" (texted to `sms_to`) or "xtool" (xtool's own sign-in)
    pub sent: String,
    pub sms_to: String,
    pub length: usize,
    /// the trusted numbers an SMS can go to instead
    pub phones: Vec<Phone>,
    /// the last code was wrong
    pub retry: bool,
}

pub enum CodeAnswer {
    Code(String),
    /// send an SMS to this trusted number instead
    Sms(u64),
}

/// The person at the keyboard: progress lines, the two-factor code and a choice (xtool's team)
pub trait Ask {
    fn say(&mut self, line: &str);
    fn code(&mut self, p: &CodePrompt) -> Result<CodeAnswer>;
    fn choose(&mut self, title: &str, options: &[String]) -> Result<usize>;
}

fn auth_headers<'a>(key: &'a str, sess: &'a (String, String)) -> Vec<(&'a str, &'a str)> {
    let mut h = vec![("Content-Type", "application/json"), ("Accept", "application/json, text/javascript"), ("X-Requested-With", "XMLHttpRequest"), ("X-Apple-Widget-Key", key)];
    if !sess.0.is_empty() {
        h.push(("X-Apple-ID-Session-Id", sess.0.as_str()));
        h.push(("scnt", sess.1.as_str()));
    }
    h
}

/// Signs in with the Apple ID and password (two-factor through `ask`), keeps the session and returns its status.
/// `password` is wiped before this returns. With `xtool`, xtool's own sign-in (signing) runs with the same password.
/// `remember`: Some(true) keeps the password in the keyring for renewal, Some(false) forgets a kept one, None leaves
/// renewal as it was.
pub fn login(apple_id: &str, password: &mut String, xtool: bool, remember: Option<bool>, ask: &mut dyn Ask) -> Result<Status> {
    let pw_guard = WipeGuard(password);
    let mut r = login_inner(apple_id.trim(), pw_guard.0, xtool, true, ask);
    if r.is_ok() {
        // a sign-in by hand: background renewal may try again
        if let Some(mut m) = load_meta().filter(|m| m.renew_paused) {
            m.renew_paused = false;
            let _ = write_private(&meta_path(), &serde_json::to_vec_pretty(&m).unwrap_or_default());
        }
        match remember {
            Some(true) => {
                let kept = save_password(apple_id.trim(), pw_guard.0).and_then(|_| set_meta_renew(true));
                match kept {
                    Ok(()) => {
                        ask.say("Password kept in the Secret Service keyring: the sign-in renews on its own");
                        r = status(false);
                    }
                    Err(e) => ask.say(&format!("Signed in, but renewal is off: {e:#}")),
                }
            }
            Some(false) => {
                let _ = forget_password();
                let _ = set_meta_renew(false);
            }
            None => {}
        }
    }
    r
}

/// Never keeps the password around: its bytes zeroed (volatile: not optimized away), then cleared
fn wipe(password: &mut String) {
    unsafe {
        for b in password.as_mut_vec().iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    password.clear();
}

/// `interactive`: a person answers (a two-factor code can be asked for); else Apple asking for one ends it (NEEDS_CODE)
/// before anything that makes Apple send a code
fn login_inner(apple_id: &str, password: &str, xtool: bool, interactive: bool, ask: &mut dyn Ask) -> Result<Status> {
    anyhow::ensure!(!apple_id.is_empty(), "no Apple ID given");
    anyhow::ensure!(!password.is_empty(), "no password given");
    // the old session: its cookies and Apple's trust token (with which a trusted computer skips two-factor)
    let prev = load_session().filter(|s| s.apple_id.eq_ignore_ascii_case(apple_id));
    let old = prev.as_ref().map(|s| s.cookies.clone()).unwrap_or_default();
    let old_trust = prev.as_ref().map(|s| s.trust_token.clone()).unwrap_or_default();
    let trust_tokens: Vec<&str> = if old_trust.is_empty() { vec![] } else { vec![old_trust.as_str()] };
    let http = Http::new(&old)?;
    ask.say("Contacting Apple…");
    let key = widget_key()?;
    let none = (String::new(), String::new());
    let hc = http.req("GET", &format!("{IDMSA}/signin?widgetKey={key}"), &[("Accept", "text/html")], None)?;
    let hashcash = match (hc.header("X-Apple-HC-Bits").and_then(|b| b.parse::<u32>().ok()), hc.header("X-Apple-HC-Challenge")) {
        (Some(bits), Some(ch)) => Some(hashcash(bits, ch)?),
        _ => None,
    };
    let srp = Srp::new()?;
    let init = http.req(
        "POST",
        &format!("{IDMSA}/signin/init"),
        &auth_headers(&key, &none),
        Some(serde_json::to_vec(&json!({"a": B64.encode(srp.a_bytes()), "accountName": apple_id, "protocols": ["s2k", "s2k_fo"]}))?.as_slice()),
    )?;
    if init.status != 200 {
        bail!("{}", sign_in_error(&init, apple_id, "init"));
    }
    let v = init.json();
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from).with_context(|| format!("Apple's sign-in answer had no {k}"));
    let salt = B64.decode(field("salt")?)?;
    let b = B64.decode(field("b")?)?;
    let c = field("c")?;
    let proto = field("protocol")?;
    let iterations = v.get("iteration").and_then(|x| x.as_u64()).context("Apple's sign-in answer had no iteration count")? as u32;
    anyhow::ensure!(proto == "s2k" || proto == "s2k_fo", "Apple asked for sign-in protocol {proto:?}, which x86Sim doesn't speak");
    let (m1, m2) = srp.proof(apple_id, password, &salt, iterations, proto == "s2k_fo", &b)?;
    let mut hs = auth_headers(&key, &none);
    if let Some(h) = &hashcash {
        hs.push(("X-Apple-HC", h.as_str()));
    }
    let done = http.req(
        "POST",
        &format!("{IDMSA}/signin/complete?isRememberMeEnabled=true"),
        &hs,
        Some(serde_json::to_vec(&json!({"accountName": apple_id, "rememberMe": true, "m1": B64.encode(&m1), "c": c, "m2": B64.encode(&m2), "trustTokens": trust_tokens}))?.as_slice()),
    )?;
    let mut trust = old_trust;
    match done.status {
        200 => ask.say("Signed in (this computer is still trusted: no code needed)"),
        // two-factor: only with a person to type the code (asking Apple for the options makes it send one)
        409 if !interactive => bail!("{NEEDS_CODE}"),
        409 => {
            let sess = (done.header("X-Apple-ID-Session-Id").unwrap_or("").to_string(), done.header("scnt").unwrap_or("").to_string());
            anyhow::ensure!(!sess.0.is_empty(), "Apple asked for two-factor authentication but sent no session");
            let t = two_factor(&http, &key, &sess, ask)?;
            if !t.is_empty() {
                trust = t;
            }
        }
        412 => bail!(
            "Apple wants something acknowledged on this account first (new terms, a privacy notice or a security upgrade): sign in once at https://appleid.apple.com or https://developer.apple.com/account in a browser, then try again"
        ),
        _ => bail!("{}", sign_in_error(&done, apple_id, "complete")),
    }
    // who it is (App Store Connect's session; a plain Apple ID without a developer account still gets one)
    // (the person's and team's names are not kept: nothing here needs them and they aren't ours to show)
    let _ = http.req("GET", &format!("{OLYMPUS}/session"), &[("Accept", "application/json")], None)?;
    let s = Session { apple_id: apple_id.to_string(), cookies: http.cookies(), signed_in: now(), name: String::new(), provider: String::new(), trust_token: trust };
    drop(http);
    let m = save(&s)?;
    ask.say(&format!("Session kept in the {}", if m.store == "keyring" { "Secret Service keyring" } else { "0600 file ~/.config/x86sim/apple-account.session (no keyring found)" }));
    // the signing sign-in (xtool) comes with it; its failure (xtool missing, anisette down) leaves the Apple Account
    // signed in, and status says why signing is off
    if xtool {
        if let Err(e) = signing_login(apple_id, password, ask) {
            ask.say(&format!("signing (xtool) not signed in: {e:#}"));
        }
    }
    status_inner(true, false)
}

/// Signs xtool in with the Apple ID unless it already is (its token lasts about a year; a new sign-in replaces it)
fn signing_login(apple_id: &str, password: &str, ask: &mut dyn Ask) -> Result<()> {
    match xtool_status() {
        Some((id, team, exp)) if id.eq_ignore_ascii_case(apple_id) => {
            ask.say(&format!("xtool is already signed in as {id} (team {team}, until {exp}): kept"));
            Ok(())
        }
        _ => xtool_login(apple_id, password, ask),
    }
}

/// Only the signing sign-in (xtool), with the password asked once: for when the account is signed in but xtool isn't
pub fn login_signing(apple_id: &str, password: &mut String, ask: &mut dyn Ask) -> Result<()> {
    let pw_guard = WipeGuard(password);
    xtool_login(apple_id.trim(), pw_guard.0, ask)
}

/// The sign-in widget key of developer.apple.com's own sign-in page (the page /account redirects to carries it). Fetched
/// without the old session's cookies: with a session that still works, /account is the account page, which has no key
/// (App Store Connect's olympus app/config, the old source of the key, answers 404 now)
fn widget_key() -> Result<String> {
    let page = Http::new("")?.req_follow("https://developer.apple.com/account")?;
    let text = String::from_utf8_lossy(&page.body);
    let key = text.find("widgetKey").map(|i| &text[i + 9..]).and_then(|r| {
        let r = r.trim_start_matches(['"', '\\', ':', '=', ' ', '\'']);
        let k: String = r.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        (k.len() >= 32).then_some(k)
    });
    key.with_context(|| format!("couldn't find Apple's sign-in key (developer.apple.com/account HTTP {})", page.status))
}

/// `step`: which of Apple's sign-in requests answered (init: the SRP start, complete: the proof)
fn sign_in_error(r: &Resp, apple_id: &str, step: &str) -> String {
    let mut msg = r.apple_message();
    if msg.is_empty() {
        // an answer without Apple's error fields: its first line, so the failure can be told apart
        let body = String::from_utf8_lossy(&r.body);
        let flat: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect();
        eprintln!("apple account: sign-in {step}: HTTP {}: {flat}", r.status);
        // a web page (Apple's 503 and other front-end errors): its title, not its markup
        let page_title = body.find("<title>").and_then(|i| body[i + 7..].split("</title>").next()).map(|t| t.trim().to_string());
        msg = match page_title {
            Some(t) if !t.is_empty() => format!("{step}: {t}"),
            _ if flat.is_empty() => format!("{step}, empty answer"),
            _ if flat.starts_with('<') => format!("{step}, a web page"),
            _ => format!("{step}: {flat}"),
        };
    }
    if r.status == 503 || r.status == 429 {
        return format!(
            "Apple is turning sign-ins away for now (HTTP {}, often a limit on sign-ins from this address after several tries): wait a while (up to about an hour), then sign in again",
            r.status
        );
    }
    let code = r.apple_code();
    match (r.status, code.as_str()) {
        (401, _) | (_, "-20101") => format!("wrong Apple ID or password for {apple_id}{}", if msg.is_empty() { String::new() } else { format!(" (Apple: {msg})") }),
        (403, _) | (_, "-20209") | (_, "-20283") => {
            format!("Apple refused the sign-in: this Apple ID looks locked or disabled{}. Unlock it at https://iforgot.apple.com", if msg.is_empty() { String::new() } else { format!(" ({msg})") })
        }
        (s, _) => format!("Apple's sign-in failed (HTTP {s}){}", if msg.is_empty() { String::new() } else { format!(": {msg}") }),
    }
}

/// Two-factor: the code, then "trust this computer"; returns Apple's trust token (X-Apple-TwoSV-Trust-Token, "" if none)
fn two_factor(http: &Http, key: &str, sess: &(String, String), ask: &mut dyn Ask) -> Result<String> {
    let opts = http.req("GET", IDMSA, &auth_headers(key, sess), None)?;
    let v = opts.json();
    if v.pointer("/securityCode/securityCodeLocked").and_then(|x| x.as_bool()) == Some(true) || v.pointer("/securityCode/tooManyCodesSent").and_then(|x| x.as_bool()) == Some(true) {
        bail!("Apple has locked two-factor codes for now (too many codes sent or tried): wait a while and sign in again");
    }
    let phones: Vec<Phone> = v
        .get("trustedPhoneNumbers")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| Some(Phone { id: p.get("id")?.as_u64()?, number: p.get("numberWithDialCode").or(p.get("obfuscatedNumber")).and_then(|n| n.as_str()).unwrap_or("?").to_string() }))
                .collect()
        })
        .unwrap_or_default();
    let length = v.pointer("/securityCode/length").and_then(|x| x.as_u64()).unwrap_or(6) as usize;
    let no_devices = v.get("noTrustedDevices").and_then(|x| x.as_bool()).unwrap_or(false);
    let mut prompt = CodePrompt { sent: "device".into(), sms_to: String::new(), length, phones: phones.clone(), retry: false };
    // no trusted device: Apple texts the only number (or the one picked)
    let send_sms = |id: u64, prompt: &mut CodePrompt| -> Result<()> {
        let r = http.req("PUT", &format!("{IDMSA}/verify/phone"), &auth_headers(key, sess), Some(serde_json::to_vec(&json!({"phoneNumber": {"id": id}, "mode": "sms"}))?.as_slice()))?;
        if r.status >= 300 {
            bail!("Apple couldn't send the SMS (HTTP {}): {}", r.status, r.apple_message());
        }
        prompt.sent = "sms".into();
        prompt.sms_to = phones.iter().find(|p| p.id == id).map(|p| p.number.clone()).unwrap_or_default();
        Ok(())
    };
    if no_devices {
        let id = match phones.len() {
            0 => bail!("this Apple ID has two-factor authentication but no trusted device or phone number Apple can send a code to"),
            1 => phones[0].id,
            _ => phones[ask.choose("Send the code by SMS to", &phones.iter().map(|p| p.number.clone()).collect::<Vec<_>>())?.min(phones.len() - 1)].id,
        };
        send_sms(id, &mut prompt)?;
    }
    let mut tries = 0;
    loop {
        match ask.code(&prompt)? {
            CodeAnswer::Sms(id) => {
                send_sms(id, &mut prompt)?;
                prompt.retry = false;
                continue;
            }
            CodeAnswer::Code(code) => {
                let code = code.trim().to_string();
                let r = if prompt.sent == "sms" {
                    let id = phones.iter().find(|p| p.number == prompt.sms_to).map(|p| p.id).unwrap_or(1);
                    http.req(
                        "POST",
                        &format!("{IDMSA}/verify/phone/securitycode"),
                        &auth_headers(key, sess),
                        Some(serde_json::to_vec(&json!({"securityCode": {"code": code}, "phoneNumber": {"id": id}, "mode": "sms"}))?.as_slice()),
                    )?
                } else {
                    http.req("POST", &format!("{IDMSA}/verify/trusteddevice/securitycode"), &auth_headers(key, sess), Some(serde_json::to_vec(&json!({"securityCode": {"code": code}}))?.as_slice()))?
                };
                if r.status < 300 {
                    break;
                }
                tries += 1;
                if r.status == 400 && tries < 3 {
                    prompt.retry = true;
                    continue;
                }
                bail!("Apple didn't take the code (HTTP {}){}", r.status, if r.apple_message().is_empty() { String::new() } else { format!(": {}", r.apple_message()) });
            }
        }
    }
    // trust this computer: the next sign-ins skip two-factor for a while (Apple's DES cookie)
    let t = http.req("GET", &format!("{IDMSA}/2sv/trust"), &auth_headers(key, sess), None)?;
    if t.status >= 300 {
        bail!("Apple took the code but didn't finish the sign-in (HTTP {}): {}", t.status, t.apple_message());
    }
    let token = t.header("X-Apple-TwoSV-Trust-Token").unwrap_or("").to_string();
    ask.say(if token.is_empty() { "Two-factor authentication done" } else { "Two-factor authentication done · this computer is trusted" });
    Ok(token)
}

/// A code prompt that waits on a channel (the launcher's sign-in form answers it); gives up after CODE_TIMEOUT
pub fn wait_code(rx: &std::sync::mpsc::Receiver<CodeAnswer>) -> Result<CodeAnswer> {
    rx.recv_timeout(CODE_TIMEOUT).map_err(|_| anyhow!("no two-factor code within {} minutes: sign in again", CODE_TIMEOUT.as_secs() / 60))
}

// ---------------------------------------------------------------------------------------------------------------
// signing: xtool's own sign-in, driven once with the same password

fn xtool_bin() -> Option<PathBuf> {
    crate::dev::which("xtool").or_else(|| Some(home().join(".local/bin/xtool")).filter(|p| p.exists()))
}

/// xtool's sign-in state (`xtool auth status`): (Apple ID, team, token expiry) when signed in
pub fn xtool_status() -> Option<(String, String, String)> {
    let mut c = crate::dev::command(xtool_bin()?);
    c.args(["auth", "status"]).stdin(Stdio::null()).stderr(Stdio::null());
    let o = c.output().ok()?;
    let t = String::from_utf8_lossy(&o.stdout);
    if !t.contains("Logged in") {
        return None;
    }
    // its dates carry a narrow no-break space ("1:07\u{202f}AM"), which the launcher's font has no glyph for
    let get = |k: &str| t.lines().find_map(|l| l.trim().trim_start_matches("- ").strip_prefix(k).map(|v| v.trim().replace(['\u{202f}', '\u{a0}'], " "))).unwrap_or_default();
    Some((get("Apple ID:"), get("Team ID:"), get("Token expiry:")))
}

/// Runs `xtool auth login --mode password`, typing the password and the code / team choice it asks for into its stdin
fn xtool_login(apple_id: &str, password: &str, ask: &mut dyn Ask) -> Result<()> {
    let xt = xtool_bin().context("xtool is not installed (x86sim dev setup toolchain): signing not set up")?;
    ask.say("Signing in xtool (device builds and installs) with the same Apple ID…");
    let mut c = crate::dev::command(xt);
    c.args(["auth", "login", "--mode", "password", "--username", apple_id]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ch = crate::proc_guard::ChildGuard::new(crate::proc_guard::spawn_guarded(&mut c).context("running xtool auth login")?);
    let mut stdin = ch.child_mut().context("xtool child missing")?.stdin.take().unwrap();
    stdin.write_all(password.as_bytes())?;
    stdin.write_all(b"\n")?;
    // stdout and stderr in one stream, read by a thread; prompts end without a newline
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (stdout, stderr) = {
        let child = ch.child_mut().context("xtool child missing")?;
        (child.stdout.take().unwrap(), child.stderr.take().unwrap())
    };
    for mut r in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = r.read(&mut b) {
                if n == 0 || tx.send(b[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let mut buf = String::new();
    let mut teams: Vec<String> = vec![];
    let mut code_retry = false;
    let deadline = Instant::now() + Duration::from_secs(900);
    loop {
        let chunk = match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(c) => Some(c),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(_) => break,
        };
        if Instant::now() > deadline {
            bail!("xtool's sign-in took too long");
        }
        let Some(chunk) = chunk else { continue };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        // whole lines: progress (the heads-up text and team list included)
        while let Some(i) = buf.find('\n') {
            let line: String = buf.drain(..=i).collect();
            let l = line.trim();
            if !l.is_empty() && !l.starts_with("Password") {
                ask.say(&format!("xtool: {l}"));
            }
            // "[N] Team name (TEAMID)" lines of a team choice
            if let Some(rest) = l.strip_prefix('[').and_then(|r| r.split_once(']')) {
                teams.push(rest.1.trim().to_string());
            }
        }
        let tail = buf.trim_end();
        if tail.ends_with("Code:") {
            buf.clear();
            let p = CodePrompt { sent: "xtool".into(), sms_to: String::new(), length: 6, phones: vec![], retry: code_retry };
            code_retry = true;
            let code = match ask.code(&p)? {
                CodeAnswer::Code(c) => c,
                CodeAnswer::Sms(_) => bail!("xtool's sign-in takes the code from your trusted device only"),
            };
            stdin.write_all(code.trim().as_bytes())?;
            stdin.write_all(b"\n")?;
        } else if tail.starts_with("Choice (") && tail.ends_with(':') {
            buf.clear();
            let i = ask.choose("Development team for signing", &teams)?;
            stdin.write_all(format!("{i}\n").as_bytes())?;
            teams.clear();
        }
    }
    drop(stdin);
    let st = ch.wait()?;
    if !st.success() {
        bail!("xtool's sign-in failed (exit {}): device builds still need `x86sim dev auth`", st.code().unwrap_or(-1));
    }
    ask.say("xtool signed in: device builds and installs use this Apple ID");
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// status

/// `x86sim account status --json`: the Apple Account sign-in
#[derive(Serialize, Clone, Default, Debug, schemars::JsonSchema)]
pub struct Status {
    pub schema: crate::json::Schema<1>,
    pub signed_in: bool,
    pub apple_id: String,
    pub name: String,
    /// "keyring" / "file"
    pub store: String,
    pub signed_in_on: String,
    /// the session still works with Apple (checked live when asked)
    pub session_ok: Option<bool>,
    /// Apple ended the sign-in (listDownloads' resultCode 1100): signing in again is the only way back, the password
    /// is never kept (with the password only while two-factor is still skipped: `trusted_until`)
    pub expired: bool,
    /// developer downloads: "ok", or why not
    pub downloads: String,
    /// signing (xtool): "ok: Apple ID, team T, until D", or why not
    pub signing: String,
    /// two-factor is skipped until (YYYY-MM-DD), "" when unknown
    pub trusted_until: String,
    /// what to do when (renewal)
    pub renew: String,
    /// renewal is on (the password is in the keyring)
    pub renews: bool,
    /// a keyring is there to keep the password in
    pub keyring: bool,
    /// why the last renewal didn't work ("" when it did or none ran)
    pub renew_error: String,
}

/// The account's state; `live` asks Apple whether the session still works and what it can download
pub fn status(live: bool) -> Result<Status> {
    status_inner(live, true)
}

fn status_inner(live: bool, allow_renew: bool) -> Result<Status> {
    let mut st = Status::default();
    let xs = xtool_status();
    st.signing = match &xs {
        Some((id, team, exp)) => format!("ok: xtool signed in as {id}, team {team}, token until {exp}"),
        None => "xtool not signed in (x86sim account login --signing-only)".into(),
    };
    let Some(m) = load_meta() else {
        st.keyring = keyring_available();
        st.renew = "not signed in: x86sim account login".into();
        st.downloads = "needs a sign-in".into();
        return Ok(st);
    };
    st.signed_in = true;
    st.apple_id = m.apple_id.clone();
    st.store = m.store.clone();
    st.signed_in_on = date(m.signed_in);
    if m.trusted_until > 0 {
        st.trusted_until = date(m.trusted_until);
    }
    if let Some((id, _, _)) = &xs {
        if !id.eq_ignore_ascii_case(&m.apple_id) {
            st.signing = format!("{} (a different Apple ID than this account's)", st.signing);
        }
    }
    if live {
        let s = load_session().context("the session is gone from the keyring: sign in again")?;
        let http = Http::new(&s.cookies)?;
        // developer.apple.com's download list: what the session is for (App Store Connect's own session, which only
        // gives the name at sign-in, ends within the hour)
        let d = list_downloads(&http);
        st.expired = matches!(d, Ok(Listing::Expired));
        st.downloads = match &d {
            Ok(Listing::Ok(_)) => "ok".into(),
            Ok(Listing::Expired) => expired_text(m.trusted_until),
            Ok(Listing::Refused(c, msg)) => agreement_hint(*c, msg),
            Ok(Listing::Unexpected(code)) => format!("unexpected answer from developer.apple.com (HTTP {code})"),
            Err(e) => format!("{e:#}"),
        };
        // renewal: sign in again with the kept password (bounded strictly to a single attempt)
        if allow_renew && st.expired && m.renew && !RENEWING.with(|r| r.get()) {
            drop(http);
            match renew() {
                Ok(()) => return status_inner(true, false),
                Err(e) => st.renew_error = format!("{e:#}"),
            }
            return Ok(finish(st, &m));
        }
        let ok = !st.expired;
        st.session_ok = Some(ok);
        // keep refreshed cookies
        let jar = http.cookies();
        drop(http);
        if ok && jar != s.cookies {
            let _ = save(&Session { cookies: jar, ..s });
        }
    } else {
        st.downloads = "not checked (x86sim account status checks it)".into();
    }
    Ok(finish(st, &m))
}

/// The status's renewal facts and line
fn finish(mut st: Status, m: &Meta) -> Status {
    st.renews = m.renew;
    st.keyring = keyring_available();
    if st.expired {
        st.session_ok = Some(false);
    }
    st.renew = match (st.session_ok, m.trusted_until) {
        _ if m.renew && !st.renew_error.is_empty() => format!("renewal failed: {}", st.renew_error),
        (_, t) if m.renew && t > now() => format!("renews on its own (no code until {})", date(t)),
        _ if m.renew => "renews on its own once signed in with a two-factor code again".into(),
        (Some(false), t) if t > now() => format!("sign-in expired: sign in again (password only, no code until {})", date(t)),
        (Some(false), _) => "sign-in expired: sign in again (password and a two-factor code)".into(),
        (_, t) if t > now() => format!("Apple ends web sessions after a while (often a day or so): signing in again then needs the password only, no code until {}", date(t)),
        _ => "Apple ends web sessions after a while (often a day or so): sign in again then".into(),
    };
    st
}

/// developer.apple.com's answer to listDownloads
#[derive(Debug)]
enum Listing {
    /// resultCode 0: the list (its JSON)
    Ok(Value),
    /// the sign-in is over: resultCode 1100 ("Your session has expired. Please log in.", HTTP 200), or HTTP 401/403
    Expired,
    /// another resultCode (Apple's message): the developer agreement not accepted yet and the like
    Refused(i64, String),
    /// no resultCode: the HTTP status
    Unexpected(u16),
}

/// Apple's resultCode for an ended developer.apple.com session
const RESULT_SESSION_EXPIRED: i64 = 1100;

fn classify(r: &Resp) -> Listing {
    if r.status == 401 || r.status == 403 {
        return Listing::Expired;
    }
    let v = r.json();
    match v.get("resultCode").and_then(|x| x.as_i64()) {
        Some(0) => Listing::Ok(v),
        Some(RESULT_SESSION_EXPIRED) => Listing::Expired,
        // the same, should Apple renumber it: its own words
        Some(_) if r.apple_message().to_lowercase().contains("session has expired") => Listing::Expired,
        Some(c) => Listing::Refused(c, r.apple_message()),
        None => Listing::Unexpected(r.status),
    }
}

fn post_list(http: &Http) -> Result<Listing> {
    let r = http.req("POST", LIST_DOWNLOADS, &[("Accept", "application/json"), ("Content-Type", "application/json")], Some(b"{}"))?;
    Ok(classify(&r))
}

/// listDownloads, renewing developer.apple.com's own session once when it lapsed: its account page hands out a new
/// one while the Apple sign-in (idmsa's myacinfo) still holds. When that has ended too (the page is the sign-in form)
/// nothing renews it without the password, which is never kept: Expired.
fn list_downloads(http: &Http) -> Result<Listing> {
    let first = post_list(http)?;
    if !matches!(first, Listing::Expired) {
        return Ok(first);
    }
    let page = http.req_follow("https://developer.apple.com/account/")?;
    if page.status != 200 || String::from_utf8_lossy(&page.body).contains("widgetKey") {
        return Ok(Listing::Expired);
    }
    post_list(http)
}

/// The sign-in has ended (Apple does after a while): what a status line or an error says
fn expired_text(trusted_until: u64) -> String {
    if trusted_until > now() {
        format!("{SIGN_IN_EXPIRED}: sign in again (password only, no code until {})", date(trusted_until))
    } else {
        format!("{SIGN_IN_EXPIRED}: sign in again (password and a two-factor code)")
    }
}

/// How an expired sign-in starts, in status lines and errors (the launcher's Develop page looks for it)
pub const SIGN_IN_EXPIRED: &str = "Apple Account sign-in expired";

/// The error for an expired sign-in: `x86sim account login`, or Settings > Apple Account in the launcher
#[derive(Debug)]
pub struct SessionExpired(pub String);

impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (x86sim account login, or Settings > Apple Account in the launcher)", self.0)
    }
}

impl std::error::Error for SessionExpired {}

fn session_expired() -> anyhow::Error {
    anyhow::Error::new(SessionExpired(expired_text(load_meta().map(|m| m.trusted_until).unwrap_or(0))))
}

fn agreement_hint(code: i64, msg: &str) -> String {
    format!(
        "developer.apple.com refused the download list ({code}{}): accept the Apple Developer Agreement once at https://developer.apple.com/account (any Apple ID, free), then try again",
        if msg.is_empty() { String::new() } else { format!(": {msg}") }
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Xcode downloads

#[derive(Clone, Debug, Serialize)]
pub struct Release {
    pub name: String,
    pub version: String,
    /// /Developer_Tools/Xcode_27.2/Xcode_27.2.xip
    pub path: String,
    pub size: u64,
    pub prerelease: bool,
}

fn version_key(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// The Xcode major the dev toolchain's Swift matches (dev.rs: 6.4 = Xcode 27, 6.3 = Xcode 26)
pub fn pinned_xcode_major() -> u32 {
    match crate::dev::SWIFT_VERSION.get(..3) {
        Some("6.3") => 26,
        _ => 27,
    }
}

fn session_http() -> Result<(Session, Http)> {
    let s = load_session().context("not signed in to an Apple Account: x86sim account login")?;
    let h = Http::new(&s.cookies)?;
    Ok((s, h))
}

fn list_with(http: &Http) -> Result<Vec<Release>> {
    let v = match list_downloads(http)? {
        Listing::Ok(v) => v,
        Listing::Expired => return Err(session_expired()),
        Listing::Refused(c, msg) => bail!("{}", agreement_hint(c, &msg)),
        Listing::Unexpected(code) => bail!("unexpected answer from developer.apple.com (HTTP {code})"),
    };
    let mut out = vec![];
    for d in v.get("downloads").and_then(|x| x.as_array()).into_iter().flatten() {
        let name = d.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let Some(rest) = name.strip_prefix("Xcode ") else { continue };
        let version = rest.split_whitespace().next().unwrap_or("").to_string();
        if !version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let lower = name.to_lowercase();
        let prerelease = lower.contains("beta") || lower.contains("release candidate") || lower.contains(" rc");
        // the .xip (one per release; the first if there are several)
        let file = d.get("files").and_then(|x| x.as_array()).into_iter().flatten().find(|f| f.get("remotePath").and_then(|x| x.as_str()).is_some_and(|p| p.ends_with(".xip")));
        if let Some(f) = file {
            if !out.iter().any(|r: &Release| r.name == name) {
                let path = f.get("remotePath").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let size = f.get("fileSize").and_then(|x| x.as_u64()).unwrap_or(0);
                out.push(Release { name: name.to_string(), version, path, size, prerelease });
            }
        }
    }
    out.sort_by(|a, b| version_key(&b.version).cmp(&version_key(&a.version)).then(a.prerelease.cmp(&b.prerelease)));
    Ok(out)
}

/// The session and what it can download; an ended session is renewed first when renewal is on
fn listed() -> Result<(Session, Http, Result<Vec<Release>>)> {
    let (s, http) = session_http()?;
    let r = list_with(&http);
    if r.as_ref().err().is_some_and(|e| e.is::<SessionExpired>()) && renews() {
        drop(http);
        renew()?;
        let (s, http) = session_http()?;
        let r = list_with(&http);
        return Ok((s, http, r));
    }
    Ok((s, http, r))
}

/// The Xcode releases the account can download, newest first
pub fn list_xcodes() -> Result<Vec<Release>> {
    let (s, http, r) = listed()?;
    keep_cookies(s, &http, r.is_ok());
    r
}

/// Keeps the cookies a request renewed (developer.apple.com's own session) when it worked
fn keep_cookies(s: Session, http: &Http, ok: bool) {
    let jar = http.cookies();
    if ok && jar != s.cookies {
        let _ = save(&Session { cookies: jar, ..s });
    }
}

/// The release a VERSION (or the pinned major's newest final release) means
pub fn pick_release(all: &[Release], version: Option<&str>) -> Result<Release> {
    if let Some(v) = version.map(str::trim).filter(|v| !v.is_empty()) {
        let v = v.trim_start_matches("Xcode").trim().trim_start_matches('_');
        let want = v.to_lowercase().replace('_', " ");
        if let Some(r) = all.iter().find(|r| r.name.to_lowercase() == format!("xcode {want}")) {
            return Ok(r.clone());
        }
        if let Some(r) = all.iter().find(|r| r.version == v && !r.prerelease) {
            return Ok(r.clone());
        }
        // a major or major.minor: its newest final release
        if let Some(r) = all.iter().find(|r| !r.prerelease && (r.version.starts_with(&format!("{v}.")) || r.version == v)) {
            return Ok(r.clone());
        }
        bail!("no Xcode {v} in the downloads this Apple Account sees (x86sim account download-xcode --list)");
    }
    let major = pinned_xcode_major();
    all.iter()
        .find(|r| !r.prerelease && version_key(&r.version).first() == Some(&major))
        .or_else(|| all.iter().find(|r| !r.prerelease))
        .cloned()
        .context("no Xcode release in the downloads this Apple Account sees")
}

fn gb(b: u64) -> String {
    format!("{:.2} GB", b as f64 / 1e9)
}

/// Validates Apple's download `remotePath` before concatenating onto `DOWNLOAD_HOST`/`DOWNLOAD_AUTH`
/// or joining the filename onto `dir`. Blocks userinfo host-override (`@evil.com`), protocol-relative
/// (`//evil.com`), query/fragment smuggling, and `..` path traversal. Returns the safe `.xip` filename.
fn validate_download_rel_path(raw: &str) -> Result<String> {
    anyhow::ensure!(
        raw.starts_with('/') && !raw.starts_with("//"),
        "unsafe Xcode download path (must start with single '/'): {raw:?}"
    );
    anyhow::ensure!(
        !raw.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'?' | b'#' | b'\\' | b'%')),
        "unsafe characters in Xcode download path: {raw:?}"
    );
    let segments: Vec<&str> = raw[1..].split('/').collect();
    anyhow::ensure!(
        !segments.is_empty() && segments.iter().all(|s| !s.is_empty() && *s != "." && *s != ".."),
        "unsafe segment in Xcode download path: {raw:?}"
    );
    let file = *segments.last().unwrap();
    anyhow::ensure!(
        !file.starts_with('.') && file.ends_with(".xip"),
        "unsafe Xcode download filename: {file:?}"
    );
    let mut comps = Path::new(file).components();
    anyhow::ensure!(
        matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none(),
        "Xcode download filename is not a single normal component: {file:?}"
    );
    Ok(file.to_string())
}

/// Downloads the release into DIR (resuming a .part left there), checks it and returns the .xip's path
pub fn download_xcode(version: Option<&str>, dir: &Path, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    say("== xcode: sign-in");
    let (s, http, all) = listed()?;
    let all = all?;
    keep_cookies(s, &http, true);
    let rel = pick_release(&all, version)?;
    let file = validate_download_rel_path(&rel.path)?;
    std::fs::create_dir_all(dir)?;
    let out = dir.join(&file);
    say(&format!("{} ({}) from {DOWNLOAD_HOST}{}", rel.name, gb(rel.size), rel.path));
    if out.exists() && (rel.size == 0 || std::fs::metadata(&out)?.len() == rel.size) {
        say(&format!("{} is already there: checking it", out.display()));
    } else {
        let free = Some((crate::host::disk(dir).free_gb * 1e9) as u64).filter(|f| *f > 0);
        let part = out.with_extension("xip.part");
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if let Some(f) = free {
            anyhow::ensure!(f + have > rel.size + (1 << 30), "{} free in {}, the download needs {}", gb(f), dir.display(), gb(rel.size - have.min(rel.size)));
        }
        // the download cookie (ADCDownloadAuth) for this file
        let a = http.req("GET", &format!("{DOWNLOAD_AUTH}{}", rel.path), &[], None)?;
        if download_auth_expired(&a) {
            return Err(session_expired());
        }
        if a.status >= 400 {
            bail!("developer.apple.com refused the download (HTTP {}): accept the Apple Developer Agreement once at https://developer.apple.com/account, then try again", a.status);
        }
        say("== xcode: download");
        if have > 0 {
            say(&format!("resuming at {}", gb(have)));
        }
        let mut c = Command::new("curl");
        c.args(["-sS", "--fail", "-L", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30", "--speed-limit", "10240", "--speed-time", "60", "--keepalive-time", "30", "--retry", "5", "--retry-delay", "5", "-C", "-", "-H"])
            .arg(format!("User-Agent: {UA}"))
            .arg("-b")
            .arg(http.jar())
            .arg("-o")
            .arg(&part)
            .arg(format!("{DOWNLOAD_HOST}{}", rel.path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut ch = crate::proc_guard::ChildGuard::new(crate::proc_guard::spawn_guarded(&mut c).context("running curl")?);
        // Drain curl stderr concurrently so verbose retries never fill the 64 KiB pipe buffer and deadlock curl.
        let stderr_reader = ch.child_mut().and_then(|child| child.stderr.take()).map(|mut er| {
            std::thread::spawn(move || {
                let mut e = String::new();
                let _ = er.read_to_string(&mut e);
                e
            })
        });
        let t0 = Instant::now();
        let mut last = (Instant::now(), have);
        loop {
            if let Some(st) = ch.child_mut().context("curl child missing")?.try_wait()? {
                let _ = ch.take();
                let e = stderr_reader.and_then(|t| t.join().ok()).unwrap_or_default();
                if !st.success() {
                    bail!("the download stopped ({}): run it again to resume from {}", e.trim(), part.display());
                }
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
            let n = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            let rate = (n.saturating_sub(last.1)) as f64 / last.0.elapsed().as_secs_f64().max(0.1);
            last = (Instant::now(), n);
            let pct = if rel.size > 0 { n as f64 * 100.0 / rel.size as f64 } else { 0.0 };
            say(&format!("download: {pct:.1}% {} of {} {:.1} MB/s ({} s)", gb(n), gb(rel.size), rate / 1e6, t0.elapsed().as_secs()));
        }
        let n = std::fs::metadata(&part)?.len();
        anyhow::ensure!(rel.size == 0 || n == rel.size, "the download has {} of {}: run it again to resume", gb(n), gb(rel.size));
        std::fs::rename(&part, &out)?;
    }
    drop(http);
    say("== xcode: verify");
    verify_xip(&out, say)?;
    say(&format!("{} verified: signed by Apple", out.display()));
    Ok(out)
}

/// download.action without a live sign-in: 401/403, or a redirect to the sign-in (idmsa / the account page) instead
/// of the file, or no ADCDownloadAuth cookie set
fn download_auth_expired(a: &Resp) -> bool {
    let loc = a.header("Location").unwrap_or("").to_lowercase();
    a.status == 401 || a.status == 403 || ((300..400).contains(&a.status) && (loc.contains("idmsa.apple.com") || loc.contains("/signin") || loc.contains("/login")))
}

// ---------------------------------------------------------------------------------------------------------------
// .xip checks: a xar archive whose table of contents is hashed and signed by Apple

const MAX_XIP_TOC_COMPRESSED: u64 = 64 << 20;
const MAX_XIP_TOC_UNCOMPRESSED: u64 = 64 << 20;
const MAX_XIP_SIG_BYTES: u64 = 16 << 20;
const MAX_XIP_CHECKSUM_BYTES: u64 = 128;

struct XipFileEntry {
    name: String,
    offset: u64,
    length: u64,
    checksum_style: String,
    checksum_hex: String,
}

struct XipToc {
    checksum_off: u64,
    checksum_size: u64,
    checksum_style: Option<String>,
    sig_off: u64,
    sig_size: u64,
    certs_der: Vec<Vec<u8>>,
    files: Vec<XipFileEntry>,
}

fn decompress_xip_toc(tocz: &[u8]) -> Result<String> {
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(tocz)
        .take(MAX_XIP_TOC_UNCOMPRESSED + 1)
        .read_to_end(&mut raw)
        .context("the .xip's table of contents doesn't decompress")?;
    anyhow::ensure!(
        (raw.len() as u64) <= MAX_XIP_TOC_UNCOMPRESSED,
        "the .xip's table of contents exceeds the {MAX_XIP_TOC_UNCOMPRESSED}-byte decompression limit"
    );
    String::from_utf8(raw).context("the .xip's table of contents is not valid UTF-8")
}

fn el_u64(el: &crate::dev::xmltree::El, child: &str) -> Result<u64> {
    el.find(child)
        .and_then(|c| c.text.as_deref())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .with_context(|| format!("missing or invalid <{child}> in .xip TOC"))
}

fn parse_xip_toc(xml: &str) -> Result<XipToc> {
    let doc = crate::dev::xmltree::parse(xml.as_bytes())
        .map_err(|e| anyhow!("invalid .xip table of contents XML: {e:?}"))?;
    anyhow::ensure!(doc.tag == "xar", "invalid .xip TOC root element: {}", doc.tag);
    let toc_el = doc.find("toc").context("no <toc> in the .xip's table of contents")?;

    let ck = toc_el.find("checksum").context("no checksum in the .xip's table of contents")?;
    let checksum_off = el_u64(ck, "offset")?;
    let checksum_size = el_u64(ck, "size")?;
    let checksum_style = ck.get("style").map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());

    let sig = toc_el.find("signature").context("the .xip isn't signed")?;
    let sig_off = el_u64(sig, "offset")?;
    let sig_size = el_u64(sig, "size")?;
    let mut certs_der = Vec::new();
    for cert_el in sig.iter_tag("X509Certificate") {
        let b64: String = cert_el.text.as_deref().unwrap_or("").split_whitespace().collect();
        anyhow::ensure!(!b64.is_empty(), "empty <X509Certificate> in .xip signature");
        certs_der.push(B64.decode(b64).context("invalid base64 in <X509Certificate>")?);
    }

    let mut files = Vec::new();
    let mut has_content = false;
    for file_el in toc_el.findall("file") {
        let name = file_el
            .find("name")
            .and_then(|n| n.text.as_deref())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let Some(data_el) = file_el.find("data") else { continue };
        let ack_el = data_el
            .find("archived-checksum")
            .with_context(|| format!("missing <archived-checksum> for .xip entry {name:?}"))?;
        let checksum_style = ack_el
            .get("style")
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        anyhow::ensure!(
            matches!(checksum_style.as_str(), "sha1" | "sha256" | "sha512"),
            "unsupported or missing <archived-checksum style={checksum_style:?}> for .xip entry {name:?}"
        );
        let checksum_hex = ack_el.text.as_deref().unwrap_or("").trim().to_string();
        anyhow::ensure!(
            !checksum_hex.is_empty() && checksum_hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid <archived-checksum> value for .xip entry {name:?}"
        );
        let offset = el_u64(data_el, "offset")?;
        let length = el_u64(data_el, "length")?;
        if name == "Content" {
            has_content = true;
        }
        files.push(XipFileEntry { name, offset, length, checksum_style, checksum_hex });
    }
    anyhow::ensure!(has_content, "the .xip table of contents has no verified Content entry");

    Ok(XipToc { checksum_off, checksum_size, checksum_style, sig_off, sig_size, certs_der, files })
}

/// Verifies the .xip leaf certificate carries an Apple software-signing Subject and EKU so a non-signing
/// Apple leaf (e.g., TLS server cert) chaining to Apple Root CA cannot sign a forged .xip.
fn check_apple_xip_leaf(der: &[u8]) -> Result<()> {
    use x509_cert::der::oid::db::{rfc4519, rfc5280};
    use x509_cert::der::Decode;
    use x509_cert::ext::pkix::ExtendedKeyUsage;
    use x509_cert::Certificate;

    let cert = Certificate::from_der(der).context("the .xip's leaf certificate is not valid X.509 DER")?;
    let mut cns: Vec<String> = Vec::new();
    let mut orgs: Vec<String> = Vec::new();
    for attr in cert.tbs_certificate.subject.0.iter().flat_map(|rdn| rdn.0.iter()) {
        if attr.oid == rfc4519::CN {
            cns.push(String::from_utf8_lossy(attr.value.value()).into_owned());
        } else if attr.oid.to_string() == "2.5.4.10" {
            orgs.push(String::from_utf8_lossy(attr.value.value()).into_owned());
        }
    }
    let valid_org = orgs.len() == 1 && orgs[0] == "Apple Inc.";
    let valid_cn = cns.len() == 1
        && (cns[0] == "Software Update"
            || cns[0].starts_with("Apple Software Update")
            || cns[0].starts_with("Developer ID Installer"));
    anyhow::ensure!(
        valid_org && valid_cn,
        "the .xip's leaf certificate subject (CN={cns:?}, O={orgs:?}) is not an Apple software signing identity"
    );
    let eku_ext = cert
        .tbs_certificate
        .extensions
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .find(|e| e.extn_id == rfc5280::ID_CE_EXT_KEY_USAGE)
        .context("the .xip's leaf certificate has no Extended Key Usage extension")?;
    let eku = ExtendedKeyUsage::from_der(eku_ext.extn_value.as_bytes())
        .context("invalid Extended Key Usage extension on the .xip's leaf certificate")?;
    let has_signing_eku = eku.0.iter().any(|oid| {
        *oid == rfc5280::ID_KP_CODE_SIGNING || oid.to_string().starts_with("1.2.840.113635.100.4.")
    });
    anyhow::ensure!(
        has_signing_eku,
        "the .xip's leaf certificate lacks Code Signing / Apple software signing EKU"
    );
    Ok(())
}

/// Checks a downloaded Xcode .xip: xar header, the TOC checksum, Apple's signature over it (certificate chain up to the
/// pinned Apple Root CA, with openssl + Apple leaf EKU/CN checks) and the archived checksum of its Content. Fails with what is wrong.
pub fn verify_xip(p: &Path, say: &mut dyn FnMut(&str)) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(p).with_context(|| format!("opening {}", p.display()))?;
    let mut h = [0u8; 28];
    f.read_exact(&mut h)?;
    anyhow::ensure!(&h[..4] == b"xar!", "{}: not a .xip (no xar header)", p.display());
    let hsize = u16::from_be_bytes([h[4], h[5]]) as u64;
    anyhow::ensure!(hsize >= 28, "{}: invalid xar header size ({hsize})", p.display());
    let toc_c = u64::from_be_bytes(h[8..16].try_into().unwrap());
    anyhow::ensure!(toc_c > 0 && toc_c <= MAX_XIP_TOC_COMPRESSED, "{}: xar TOC compressed size ({toc_c}) out of bounds", p.display());
    let alg = u32::from_be_bytes(h[24..28].try_into().unwrap());
    let heap = hsize.checked_add(toc_c).context("xar header/TOC size overflow")?;
    f.seek(SeekFrom::Start(hsize))?;
    let mut tocz = vec![0u8; toc_c as usize];
    f.read_exact(&mut tocz)?;
    let toc_xml = decompress_xip_toc(&tocz)?;
    let toc = parse_xip_toc(&toc_xml)?;

    let read_heap = |f: &mut std::fs::File, off: u64, len: u64, max_len: u64| -> Result<Vec<u8>> {
        anyhow::ensure!(len <= max_len, "xar heap item ({len} bytes) exceeds limit ({max_len})");
        let pos = heap.checked_add(off).context("xar heap offset overflow")?;
        pos.checked_add(len).context("xar heap range overflow")?;
        f.seek(SeekFrom::Start(pos))?;
        let mut b = vec![0u8; len as usize];
        f.read_exact(&mut b)?;
        Ok(b)
    };
    // 1. the TOC's checksum (XAR: 1=SHA1, 3=SHA256, 4=SHA512; reject NONE=0, MD5=2, unknown)
    let stored = read_heap(&mut f, toc.checksum_off, toc.checksum_size, MAX_XIP_CHECKSUM_BYTES)?;
    let (digest, md) = match alg {
        1 => (sha1_smol::Sha1::from(&tocz).digest().bytes().to_vec(), "sha1"),
        3 => (sha256(&[&tocz]).to_vec(), "sha256"),
        4 => {
            let mut hh = sha2::Sha512::new();
            hh.update(&tocz);
            (hh.finalize().to_vec(), "sha512")
        }
        _ => bail!("{}: unsupported or insecure xar TOC checksum algorithm ({alg})", p.display()),
    };
    if let Some(style) = &toc.checksum_style {
        anyhow::ensure!(
            style == md,
            "{}: xar header checksum algorithm ({md}) disagrees with TOC style ({style})",
            p.display()
        );
    }
    anyhow::ensure!(stored == digest, "{}: the table of contents doesn't match its checksum (damaged download)", p.display());
    say("table of contents: checksum ok");
    // 2. Apple's signature over that checksum
    let sig_bytes = read_heap(&mut f, toc.sig_off, toc.sig_size, MAX_XIP_SIG_BYTES)?;
    let certs = &toc.certs_der;
    anyhow::ensure!(certs.len() >= 2, "the .xip's signature carries no certificate chain");
    let root = certs.iter().position(|c| hex(&sha256(&[c])) == APPLE_ROOT_CA_SHA256).context("the .xip's signature doesn't chain to Apple Root CA: not Apple's file")?;
    anyhow::ensure!(root != 0, "the .xip's leaf certificate cannot be the root CA itself");
    check_apple_xip_leaf(&certs[0])?;

    let tmp = PrivateTempDir::new(&std::env::temp_dir(), "x86sim-xip")?;
    std::fs::write(tmp.path().join("leaf.pem"), pem(&certs[0]))?;
    std::fs::write(tmp.path().join("root.pem"), pem(&certs[root]))?;
    std::fs::write(tmp.path().join("chain.pem"), certs.iter().enumerate().filter(|(i, _)| *i != 0 && *i != root).map(|(_, c)| pem(c)).collect::<String>())?;
    std::fs::write(tmp.path().join("digest"), &digest)?;
    std::fs::write(tmp.path().join("sig"), &sig_bytes)?;
    let run = |args: &[&str]| -> Result<String> {
        let o = Command::new("openssl")
            .args(args)
            .current_dir(tmp.path())
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .stdin(Stdio::null())
            .output()
            .context("running openssl (needed to check Apple's signature)")?;
        if !o.status.success() {
            bail!("{}", String::from_utf8_lossy(&o.stdout).trim().to_string() + String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    // Isolate from the system trust store (-no-CApath -no-CAstore + scrubbed SSL_CERT_FILE/DIR) so ONLY the
    // pinned Apple Root CA in root.pem is trusted; old Xcode certs may have expired so -no_check_time is kept.
    run(&["verify", "-no_check_time", "-no-CApath", "-no-CAstore", "-CAfile", "root.pem", "-untrusted", "chain.pem", "leaf.pem"])
        .context("the .xip's certificate chain doesn't check out")?;
    run(&["x509", "-in", "leaf.pem", "-pubkey", "-noout", "-out", "leaf.pub"])?;
    run(&["pkeyutl", "-verify", "-pubin", "-inkey", "leaf.pub", "-in", "digest", "-sigfile", "sig", "-pkeyopt", &format!("digest:{md}")])
        .context("Apple's signature over the .xip doesn't match")?;
    let subj = run(&["x509", "-in", "leaf.pem", "-noout", "-subject"])?;
    say(&format!("signature: ok ({})", subj.trim()));
    drop(tmp);

    // 3. every member's archived checksum (including mandatory Content)
    let mut buf = vec![0u8; 4 << 20];
    for entry in &toc.files {
        let pos = heap.checked_add(entry.offset).context("xar member offset overflow")?;
        pos.checked_add(entry.length).context("xar member range overflow")?;
        say(&format!("checking {} ({})…", entry.name, gb(entry.length)));
        f.seek(SeekFrom::Start(pos))?;
        let mut left = entry.length;
        let mut s1 = sha1_smol::Sha1::new();
        let mut s2 = Sha256::new();
        let mut s5 = sha2::Sha512::new();
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n])?;
            match entry.checksum_style.as_str() {
                "sha256" => s2.update(&buf[..n]),
                "sha512" => s5.update(&buf[..n]),
                _ => s1.update(&buf[..n]),
            }
            left -= n as u64;
        }
        let got = match entry.checksum_style.as_str() {
            "sha256" => hex(&s2.finalize_reset()),
            "sha512" => hex(&s5.finalize_reset()),
            _ => s1.digest().to_string(),
        };
        anyhow::ensure!(
            got.eq_ignore_ascii_case(&entry.checksum_hex),
            "{}: {} doesn't match its checksum (damaged download: delete it and download again)",
            p.display(),
            entry.name
        );
        say(&format!("{}: checksum ok", entry.name));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// after the download: the SDK and the device types

/// Where downloads go unless told: XDG's download directory (xdg-user-dir DOWNLOAD), else ~/Downloads
pub fn default_download_dir() -> PathBuf {
    if let Ok(o) = Command::new("xdg-user-dir").arg("DOWNLOAD").output() {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if o.status.success() && !s.is_empty() && s != home().to_string_lossy() {
            return PathBuf::from(s);
        }
    }
    home().join("Downloads")
}

/// Reads the device types in the .xip into OUT (devicetypes.rs) and compares them with x86Sim's committed
/// cli/lib/devicetype*.json. Returns the names of files that differ (empty: the same). With `update`, writes cli/lib.
pub fn check_devicetypes(xip: &Path, out: &Path, update: bool, say: &mut dyn FnMut(&str)) -> Result<Vec<String>> {
    let root = crate::aot::repo_root();
    let lib = root.join("cli/lib");
    let _ = std::fs::remove_dir_all(out);
    for l in crate::devicetypes::extract(xip, out, &lib, crate::devicetypes::RUNTIME, true, say)?.lines() {
        say(l);
    }
    let mut diff = vec![];
    let mut names: Vec<String> = std::fs::read_dir(out)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("devicetype") && n.ends_with(".json")).collect();
    for e in std::fs::read_dir(&lib)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with("devicetype") && n.ends_with(".json") && !names.contains(&n) {
            names.push(n);
        }
    }
    names.sort();
    for n in &names {
        if std::fs::read(out.join(n)).ok() != std::fs::read(lib.join(n)).ok() {
            diff.push(n.clone());
        }
    }
    if update {
        for n in &diff {
            match std::fs::read(out.join(n)) {
                Ok(b) => std::fs::write(lib.join(n), b)?,
                Err(_) => say(&format!("{n}: only in cli/lib (left as is)")),
            }
        }
    }
    Ok(diff)
}

/// What "Download Xcode" does after the sign-in: options (the launcher's Develop page, `x86sim account download-xcode`)
#[derive(Clone, Debug, Default)]
pub struct GetXcode {
    /// "27.2", "27", "Xcode 27.3 beta 2"; None: the dev toolchain's Xcode (its newest final release)
    pub version: Option<String>,
    /// where the .xip goes (default: the download directory)
    pub dir: Option<PathBuf>,
    /// build the dev toolchain's SDK from it (x86sim dev setup sdk --xip)
    pub setup_sdk: bool,
    /// compare the device types in it with x86Sim's (devicetypes.rs)
    pub devicetypes: bool,
    /// ... and write the new ones into cli/lib (a checkout)
    pub update_devicetypes: bool,
    /// delete the .xip at the end (else kept)
    pub delete_xip: bool,
}

/// Download, check, then the SDK and the device types; the .xip kept or deleted as asked. Returns the .xip's path.
pub fn get_xcode(o: &GetXcode, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let dir = o.dir.clone().unwrap_or_else(default_download_dir);
    let xip = download_xcode(o.version.as_deref(), &dir, say)?;
    let mut failed = vec![];
    if o.setup_sdk {
        say("== xcode: sdk (x86sim dev setup sdk --xip)");
        let rc = crate::dev::run_installer(None, Some(&xip), false, say)?;
        if rc != 0 {
            failed.push(format!("the SDK build failed (exit {rc}); retry: x86sim dev setup sdk --xip {}", xip.display()));
        } else {
            let mut s = crate::dev::load_settings();
            s.xip = xip.to_string_lossy().into_owned();
            let _ = crate::dev::save_settings(&s);
        }
    }
    // Apple's simulator parts and the 3D device models (when the SDK step didn't take them already)
    if !o.setup_sdk {
        say("== xcode: Apple's simulator parts");
        if let Err(e) = crate::applesim::extract(&xip, &[], say) {
            failed.push(format!("Apple's simulator parts: {e:#}; retry: x86sim ctl xip applesim {}", xip.display()));
        }
        say("== xcode: 3D device models");
        if let Err(e) = crate::devicemodel::extract(&xip, say) {
            say(&format!("device models: {e:#} (the 3D phone keeps its own model)"));
        }
    }
    if o.devicetypes {
        say("== xcode: device types");
        let out = crate::dev::work_dir().join("devicetypes");
        match check_devicetypes(&xip, &out, o.update_devicetypes, say) {
            Ok(d) if d.is_empty() => say("device types: the same as x86Sim's cli/lib/devicetype*.json"),
            Ok(d) => say(&format!(
                "device types: {} file(s) differ from x86Sim's ({}){}",
                d.len(),
                d.join(", "),
                if o.update_devicetypes { ": cli/lib updated".to_string() } else { format!("; the new ones are in {}", out.display()) }
            )),
            Err(e) => failed.push(format!("device types: {e:#}")),
        }
    }
    if o.delete_xip && failed.is_empty() {
        std::fs::remove_file(&xip)?;
        say(&format!("deleted {} (as asked)", xip.display()));
    } else {
        say(&format!("kept {}", xip.display()));
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("; "));
    }
    say("== xcode: done");
    Ok(xip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, body: &str, headers: &[(&str, &str)]) -> Resp {
        Resp { status, headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: body.as_bytes().to_vec() }
    }

    /// listDownloads.action once the sign-in has ended: HTTP 200, resultCode 1100 and this userString, as Apple
    /// answered on 2026-11-26 (the fields x86Sim reads)
    const EXPIRED: &str = r#"{"resultCode":1100,"userString":"Your session has expired. Please log in."}"#;

    #[test]
    fn expired_session_is_not_the_agreement() {
        assert!(matches!(classify(&resp(200, EXPIRED, &[])), Listing::Expired));
        assert!(matches!(classify(&resp(401, "", &[])), Listing::Expired));
        assert!(matches!(classify(&resp(403, "{}", &[])), Listing::Expired));
        // renumbered, same words
        assert!(matches!(classify(&resp(200, &EXPIRED.replace("1100", "1199"), &[])), Listing::Expired));
    }

    #[test]
    fn other_answers() {
        assert!(matches!(classify(&resp(200, r#"{"resultCode":0,"downloads":[]}"#, &[])), Listing::Ok(_)));
        match classify(&resp(200, r#"{"resultCode":2170,"userString":"Accept the agreement."}"#, &[])) {
            Listing::Refused(c, m) => {
                assert_eq!(c, 2170);
                assert_eq!(m, "Accept the agreement.");
            }
            l => panic!("{l:?}"),
        }
        assert!(matches!(classify(&resp(502, "<html>", &[])), Listing::Unexpected(502)));
    }

    #[test]
    fn download_auth_without_a_sign_in() {
        assert!(download_auth_expired(&resp(302, "", &[("Location", "https://idmsa.apple.com/IDMSWebAuth/signin?appIdKey=x")])));
        assert!(download_auth_expired(&resp(403, "", &[])));
        assert!(!download_auth_expired(&resp(302, "", &[("Location", "https://download.developer.apple.com/Developer_Tools/Xcode_27.2/Xcode_27.2.xip")])));
        assert!(!download_auth_expired(&resp(200, "", &[])));
    }

    #[test]
    fn expired_text_says_what_to_do() {
        let t = expired_text(now() + 86400 * 10);
        assert!(t.starts_with(SIGN_IN_EXPIRED) && t.contains("password only"));
        assert!(expired_text(0).contains("two-factor code"));
        assert!(!format!("{}", SessionExpired(expired_text(0))).contains("agreement"));
    }

    #[test]
    fn download_xcode_path_blocks_userinfo_host_override_and_traversal() {
        assert_eq!(
            validate_download_rel_path("/Developer_Tools/Xcode_27.2/Xcode_27.2.xip").unwrap(),
            "Xcode_27.2.xip"
        );
        for bad in [
            "@evil.com/Xcode.xip",
            "//evil.com/Xcode.xip",
            "Developer_Tools/Xcode.xip",
            "/Developer_Tools/../../Xcode.xip",
            "/Developer_Tools/..",
            "/Developer_Tools/Xcode.xip?a=b",
            "/Developer_Tools/Xcode.xip#frag",
            "/Developer_Tools/user@evil/Xcode.xip",
            "/Developer_Tools/%2e%2e/Xcode.xip",
            "/Developer_Tools/%2f/Xcode.xip",
            "/Developer_Tools/%40evil.com/Xcode.xip",
            "/Developer_Tools/Xcode%00.xip",
            "/Developer_Tools/.hidden.xip",
            "/Developer_Tools/Xcode.dmg",
        ] {
            assert!(validate_download_rel_path(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn xip_toc_requires_content_checksum_and_bounds_zlib_decompression() {
        // 1. Missing <archived-checksum> on Content must fail closed (never Ok).
        let no_ck = r#"<?xml version="1.0"?><xar><toc>
            <checksum style="sha256"><offset>0</offset><size>32</size></checksum>
            <signature style="RSA"><offset>32</offset><size>64</size><KeyInfo><X509Data><X509Certificate>AAAA</X509Certificate></X509Data></KeyInfo></signature>
            <file id="1"><name>Content</name><data><offset>96</offset><length>10</length></data></file>
        </toc></xar>"#;
        assert!(parse_xip_toc(no_ck).is_err(), "Content without archived-checksum must fail");

        // 2. Missing Content entry completely must fail closed.
        let no_content = r#"<?xml version="1.0"?><xar><toc>
            <checksum style="sha256"><offset>0</offset><size>32</size></checksum>
            <signature style="RSA"><offset>32</offset><size>64</size><KeyInfo><X509Data><X509Certificate>AAAA</X509Certificate></X509Data></KeyInfo></signature>
            <file id="1"><name>Metadata</name><data><offset>96</offset><length>10</length><archived-checksum style="sha256">deadbeef</archived-checksum></data></file>
        </toc></xar>"#;
        assert!(parse_xip_toc(no_content).is_err(), "TOC without Content must fail");

        // 3. Valid TOC with Content archived-checksum parses cleanly.
        let valid = r#"<?xml version="1.0"?><xar><toc>
            <checksum style="sha256"><offset>0</offset><size>32</size></checksum>
            <signature style="RSA"><offset>32</offset><size>64</size><KeyInfo><X509Data><X509Certificate>AAAA</X509Certificate></X509Data></KeyInfo></signature>
            <file id="1"><name>Content</name><data><offset>96</offset><length>10</length><archived-checksum style="sha256">deadbeef</archived-checksum></data></file>
        </toc></xar>"#;
        let parsed = parse_xip_toc(valid).unwrap();
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].name, "Content");
        assert_eq!(parsed.files[0].checksum_style, "sha256");

        // 4. Zip-bomb TOC (compressed zeros expanding past MAX_XIP_TOC_UNCOMPRESSED) is refused.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        let zeros = vec![b' '; 1 << 20];
        for _ in 0..65 {
            enc.write_all(&zeros).unwrap();
        }
        let bomb = enc.finish().unwrap();
        assert!(decompress_xip_toc(&bomb).is_err(), "decompression bomb must be rejected");
    }

    #[test]
    fn xip_leaf_enforces_apple_subject_and_signing_eku_and_private_tempdir() {
        use std::os::unix::fs::PermissionsExt;
        use std::str::FromStr;
        use x509_cert::der::asn1::{BitString, OctetString, UtcTime};
        use x509_cert::der::oid::db::{rfc5280, rfc5912};
        use x509_cert::der::{Any, Decode, Encode};
        use x509_cert::ext::pkix::ExtendedKeyUsage;
        use x509_cert::ext::Extension;
        use x509_cert::name::Name;
        use x509_cert::serial_number::SerialNumber;
        use x509_cert::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
        use x509_cert::time::{Time, Validity};
        use x509_cert::{Certificate, TbsCertificate, Version};

        let (key, _) = crate::dev::ship::crypto::new_key().unwrap();
        let make_cert = |subj: &str, ekus: Option<Vec<x509_cert::der::oid::ObjectIdentifier>>| -> Vec<u8> {
            use rsa::pkcs8::EncodePublicKey;
            let spki = SubjectPublicKeyInfoOwned::from_der(key.to_public_key().to_public_key_der().unwrap().as_bytes()).unwrap();
            let now_t = SystemTime::now();
            let exts = ekus.map(|oids| {
                vec![Extension {
                    extn_id: rfc5280::ID_CE_EXT_KEY_USAGE,
                    critical: false,
                    extn_value: OctetString::new(ExtendedKeyUsage(oids).to_der().unwrap()).unwrap(),
                }]
            });
            let alg = AlgorithmIdentifierOwned { oid: rfc5912::SHA_256_WITH_RSA_ENCRYPTION, parameters: Some(Any::null()) };
            let name = Name::from_str(subj).unwrap();
            let tbs = TbsCertificate {
                version: Version::V3,
                serial_number: SerialNumber::new(&[1]).unwrap(),
                signature: alg.clone(),
                issuer: name.clone(),
                validity: Validity {
                    not_before: Time::UtcTime(UtcTime::from_system_time(now_t).unwrap()),
                    not_after: Time::UtcTime(UtcTime::from_system_time(now_t + Duration::from_secs(3600)).unwrap()),
                },
                subject: name,
                subject_public_key_info: spki,
                issuer_unique_id: None,
                subject_unique_id: None,
                extensions: exts,
            };
            Certificate { tbs_certificate: tbs, signature_algorithm: alg, signature: BitString::from_bytes(&[0u8; 32]).unwrap() }
                .to_der()
                .unwrap()
        };

        // Non-Apple subject rejected even with code signing EKU.
        assert!(check_apple_xip_leaf(&make_cert("CN=Software Update,O=Evil Corp", Some(vec![rfc5280::ID_KP_CODE_SIGNING]))).is_err());
        // Apple TLS server cert (wrong EKU: id-kp-serverAuth 1.3.6.1.5.5.7.3.1) rejected.
        let server_auth = x509_cert::der::oid::ObjectIdentifier::from_str("1.3.6.1.5.5.7.3.1").unwrap();
        assert!(check_apple_xip_leaf(&make_cert("CN=Software Update,O=Apple Inc.", Some(vec![server_auth]))).is_err());
        // Apple cert without EKU rejected.
        assert!(check_apple_xip_leaf(&make_cert("CN=Software Update,O=Apple Inc.", None)).is_err());
        // Apple Software Update with Code Signing EKU accepted.
        check_apple_xip_leaf(&make_cert("CN=Software Update,O=Apple Inc.", Some(vec![rfc5280::ID_KP_CODE_SIGNING]))).unwrap();

        // PrivateTempDir uses mode 0700, random 32-hex suffix, and cleans up on Drop.
        let t = PrivateTempDir::new(&std::env::temp_dir(), "x86sim-xip-test").unwrap();
        let p = t.path().to_path_buf();
        assert_eq!(std::fs::symlink_metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
        drop(t);
        assert!(!p.exists());
    }

    #[test]
    fn srp_hashcash_headers_and_remove_if_exists_hardened() {
        // Hashcash rejects excessive difficulty (> 28 bits) and computes easy challenges cleanly.
        assert!(hashcash(29, "challenge").is_err());
        assert!(hashcash(4, "test").unwrap().starts_with("1:4:"));

        // SRP rejects out-of-range PBKDF2 iteration counts (0 or > 1_000_000).
        let srp = Srp::new().unwrap();
        assert!(srp.proof("u", "p", b"salt", 0, false, &[1u8; 32]).is_err());
        assert!(srp.proof("u", "p", b"salt", 2_000_000, false, &[1u8; 32]).is_err());

        // Curl headers reject CRLF/NUL injection.
        assert!(build_curl_headers(&[("X-Ok", "value")]).is_ok());
        assert!(build_curl_headers(&[("X-Bad", "a\r\nEvil: 1")]).is_err());
        assert!(build_curl_headers(&[("X-Bad\n", "a")]).is_err());

        // remove_if_exists succeeds on missing file without swallowing real errors.
        let missing = std::env::temp_dir().join(format!("x86sim-acc-missing-{}", std::process::id()));
        assert!(remove_if_exists(&missing).is_ok());
    }
}
