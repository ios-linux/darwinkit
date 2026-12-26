//! Who the owner is when they come through a tunnel that signs people in, so they need no token:
//! - Tailscale: tailscale serve tells who the request is from (server.rs tailnet_owner): the machine's own login.
//! - Cloudflare Access in front of a named cloudflared tunnel (`--cf-access-team TEAM --cf-access-aud AUD
//!   --cf-access-email ME@...`): Access signs each request it lets through with a JWT (Cf-Access-Jwt-Assertion,
//!   RS256). It counts when its signature checks against the team's published keys, it is for this application (aud),
//!   from the team (iss), not expired, and its email is one of the owner's. A request that didn't pass Access has no
//!   valid token, whatever headers it carries.
use super::server::Req;
use super::Options;
use rsa::{BigUint, Pkcs1v15Sign, RsaPublicKey};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Cloudflare Access settings (serve's --cf-access-* options)
#[derive(Clone, Debug, Default)]
pub struct CfAccess {
    /// the team's name (TEAM.cloudflareaccess.com) or its whole domain
    pub team: String,
    /// the Access application's audience tag
    pub aud: String,
    /// the owner's emails
    pub emails: Vec<String>,
}

impl CfAccess {
    fn domain(&self) -> String {
        let t = self.team.trim_start_matches("https://").trim_end_matches('/');
        if t.contains('.') {
            t.to_string()
        } else {
            format!("{t}.cloudflareaccess.com")
        }
    }
}

/// A signing key and its id
type Key = (String, RsaPublicKey);

/// The team's signing keys, fetched at most once an hour
static KEYS: Mutex<Option<(Instant, String, Vec<Key>)>> = Mutex::new(None);

fn keys(domain: &str) -> Vec<Key> {
    let mut k = KEYS.lock().unwrap();
    if let Some((t, d, v)) = k.as_ref() {
        if d == domain && t.elapsed() < Duration::from_secs(3600) {
            return v.clone();
        }
    }
    let url = format!("https://{domain}/cdn-cgi/access/certs");
    let out = std::process::Command::new("curl").args(["-fsS", "--connect-timeout", "10", "--max-time", "10", &url]).stdin(std::process::Stdio::null()).output();
    let v: Value = out.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
    let parsed = parse_jwks(&v);
    if !parsed.is_empty() {
        *k = Some((Instant::now(), domain.to_string(), parsed.clone()));
    }
    parsed
}

fn b64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok()
}

fn parse_jwks(v: &Value) -> Vec<Key> {
    v["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|k| k["kty"] == "RSA")
        .filter_map(|k| {
            let (n, e) = (BigUint::from_bytes_be(&b64(k["n"].as_str()?)?), BigUint::from_bytes_be(&b64(k["e"].as_str()?)?));
            Some((k["kid"].as_str()?.to_string(), RsaPublicKey::new(n, e).ok()?))
        })
        .collect()
}

/// RS256 (RSASSA-PKCS1-v1_5 with SHA-256) over `msg`, with a key of at least 2048 bits
fn rs256_ok(msg: &[u8], sig: &[u8], key: &RsaPublicKey) -> bool {
    use rsa::traits::PublicKeyParts;
    use sha2::Digest;
    key.size() >= 256 && sig.len() == key.size() && key.verify(Pkcs1v15Sign::new::<sha2::Sha256>(), &sha2::Sha256::digest(msg), sig).is_ok()
}

/// The JWT's claims when its signature, audience, issuer and time check out
pub fn verify(jwt: &str, cfg: &CfAccess, keys: &[Key], now: u64) -> Option<Value> {
    let mut parts = jwt.split('.');
    let (h, p, sg) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header: Value = serde_json::from_slice(&b64(h)?).ok()?;
    if header["alg"] != "RS256" {
        return None;
    }
    let kid = header["kid"].as_str()?;
    let (_, key) = keys.iter().find(|(k, _)| k == kid)?;
    if !rs256_ok(format!("{h}.{p}").as_bytes(), &b64(sg)?, key) {
        return None;
    }
    let c: Value = serde_json::from_slice(&b64(p)?).ok()?;
    let aud_ok = match &c["aud"] {
        Value::String(a) => *a == cfg.aud,
        Value::Array(a) => a.iter().any(|x| x.as_str() == Some(cfg.aud.as_str())),
        _ => false,
    };
    let iss_ok = c["iss"].as_str().is_some_and(|i| i.trim_end_matches('/') == format!("https://{}", cfg.domain()));
    let time_ok = c["exp"].as_u64().is_some_and(|x| x > now) && c["nbf"].as_u64().is_none_or(|x| x <= now + 60);
    (aud_ok && iss_ok && time_ok).then_some(c)
}

/// The request comes from the owner through Cloudflare Access
pub fn cf_access_owner(opts: &Options, req: &Req) -> bool {
    let Some(cfg) = opts.cf_access.as_ref().filter(|c| !c.team.is_empty() && !c.aud.is_empty() && !c.emails.is_empty()) else { return false };
    let Some(jwt) = req.headers.get("cf-access-jwt-assertion") else { return false };
    let Some(c) = verify(jwt, cfg, &keys(&cfg.domain()), super::now_s()) else { return false };
    c["email"].as_str().is_some_and(|m| cfg.emails.iter().any(|o| o.eq_ignore_ascii_case(m)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key and a token signed with it by openssl (skipped where openssl is missing)
    #[test]
    fn rs256_tokens() {
        use base64::Engine;
        let dir = std::env::temp_dir().join(format!("x86sim-jwt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("k.pem");
        let ok = std::process::Command::new("openssl").args(["genrsa", "-out"]).arg(&key).arg("2048").stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success());
        if !ok {
            return;
        }
        let out = std::process::Command::new("openssl").args(["rsa", "-noout", "-modulus", "-in"]).arg(&key).output().unwrap();
        let n_hex = String::from_utf8_lossy(&out.stdout).trim().trim_start_matches("Modulus=").to_string();
        let n = BigUint::parse_bytes(n_hex.as_bytes(), 16).unwrap();
        let e = BigUint::from(65537u32);
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let cfg = CfAccess { team: "team".into(), aud: "AUD1".into(), emails: vec!["me@example.com".into()] };
        let sign = |claims: &str| {
            let si = format!("{}.{}", enc(br#"{"alg":"RS256","kid":"k1"}"#), enc(claims.as_bytes()));
            std::fs::write(dir.join("m"), &si).unwrap();
            let o = std::process::Command::new("openssl").args(["dgst", "-sha256", "-sign"]).arg(&key).arg(dir.join("m")).output().unwrap();
            format!("{si}.{}", enc(&o.stdout))
        };
        let keys = vec![("k1".to_string(), RsaPublicKey::new(n, e).unwrap())];
        let good = sign(r#"{"aud":["AUD1"],"iss":"https://team.cloudflareaccess.com","exp":2000,"email":"me@example.com"}"#);
        assert!(verify(&good, &cfg, &keys, 1000).is_some());
        assert!(verify(&good, &cfg, &keys, 3000).is_none(), "expired");
        let other_aud = sign(r#"{"aud":["AUD2"],"iss":"https://team.cloudflareaccess.com","exp":2000}"#);
        assert!(verify(&other_aud, &cfg, &keys, 1000).is_none());
        // a changed payload with the old signature
        let mut parts: Vec<&str> = good.split('.').collect();
        let forged = enc(br#"{"aud":["AUD1"],"iss":"https://team.cloudflareaccess.com","exp":9999,"email":"me@example.com"}"#);
        parts[1] = &forged;
        assert!(verify(&parts.join("."), &cfg, &keys, 1000).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
