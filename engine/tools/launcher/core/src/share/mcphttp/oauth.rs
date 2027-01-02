//! OAuth 2.1 for MCP clients that sign in rather than take a token (claude.ai and Claude's apps, ChatGPT, ...), as the
//! MCP authorization spec has it: /mcp answers 401 with the protected resource's metadata (RFC 9728), which names this
//! server as its authorization server (RFC 8414); clients register themselves (RFC 7591, public clients, no secret),
//! send the user to /oauth/authorize with PKCE (S256 only), and trade the code at /oauth/token.
//!
//! Consent is the owner's, in the hub: /oauth/authorize sends the browser to the hub's #/oauth/<request> page, which
//! shows the client and its address and lets the owner pick the scope (mcp: everything, as an agent link; mcp:devices:
//! a devices-only link, optionally one device) and how long it lasts, then approve or deny (POST /oauth/approve, the
//! owner only; a browser that isn't the owner's signs in with the owner token first). The access token is an agent
//! link like any other: listed in the hub's Share as the client's name, revoked there. No refresh tokens: when it
//! expires the client asks again.
//!
//! Registered clients are kept in ~/.config/x86sim/serve-oauth.json (0600; capped at 200 without evicting existing
//! clients); requests waiting for consent and codes live in memory (10 min and 2 min, a code works once).
use super::super::server::{pct_decode, pct_encode, Req, Server};
use super::super::{now_s, random_token, Role};
use super::reply;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};

const MAX_CLIENTS: usize = 200;
const MAX_PENDING_TOTAL: usize = 50;
const MAX_PENDING_PER_CLIENT: usize = 5;
const PENDING_S: u64 = 600;
const CODE_S: u64 = 120;
const DEFAULT_TTL_S: u64 = 7 * 86400;

#[derive(Clone, Serialize, Deserialize)]
struct Client {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    created: u64,
}

#[derive(Clone)]
struct Pending {
    client: Client,
    redirect_uri: String,
    state: Option<String>,
    challenge: String,
    scope: String,
    expires: u64,
}

struct Code {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scope: String,
    phone: Option<String>,
    ttl_s: u64,
    expires: u64,
}

static PENDING: Mutex<Option<HashMap<String, Pending>>> = Mutex::new(None);
static CODES: Mutex<Option<HashMap<String, Code>>> = Mutex::new(None);
static CLIENTS: Mutex<()> = Mutex::new(());

fn clients_path() -> std::path::PathBuf {
    super::super::tokens_path().with_file_name("serve-oauth.json")
}

fn load_clients() -> Vec<Client> {
    if cfg!(test) {
        return TEST_CLIENTS.lock().unwrap().clone();
    }
    std::fs::read(clients_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

static TEST_CLIENTS: Mutex<Vec<Client>> = Mutex::new(vec![]);

fn save_clients(c: &[Client]) -> std::io::Result<()> {
    if cfg!(test) {
        *TEST_CLIENTS.lock().unwrap() = c.to_vec();
        return Ok(());
    }
    let p = clients_path();
    if let Some(d) = p.parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    }
    let data = serde_json::to_string_pretty(c).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    super::super::write_private(&p, data.as_bytes())
}

/// A link revoked in the hub: nothing kept here refers to it (codes not yet traded are dropped)
pub fn forget_tokens(_tokens: &[String]) {
    let now = now_s();
    if let Some(c) = CODES.lock().unwrap().as_mut() {
        c.retain(|_, x| x.expires > now);
    }
}

/// CORS for the endpoints a browser-based client (an MCP inspector) calls: no credentials, anyone
fn cors() -> Vec<(&'static str, String)> {
    vec![
        ("Access-Control-Allow-Origin", "*".into()),
        ("Access-Control-Allow-Headers", "Content-Type, Authorization, MCP-Protocol-Version".into()),
        ("Access-Control-Allow-Methods", "GET, POST, OPTIONS".into()),
    ]
}

fn metadata(base: &str) -> Value {
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["mcp", "mcp:devices"],
        "service_documentation": "https://github.com/ios-linux/darwinkit/blob/main/engine/docs/AGENT-TOOLS.md"
    })
}

/// A redirect URI a client may register: strict `https://` or loopback `http://` (`localhost`, `127.0.0.1`, `[::1]`)
/// with valid optional numeric port; rejects fragments (`#`), control chars (`\r`, `\n`, `\0`, ...), whitespace,
/// backslashes, and `@` userinfo authority confusion (`http://localhost:@evil.example/cb`).
fn redirect_ok(u: &str) -> bool {
    if u.is_empty() || u.len() > 2048 || u.contains(['#', '\\']) || u.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let (is_http, rest) = if let Some(r) = u.strip_prefix("http://") {
        (true, r)
    } else if let Some(r) = u.strip_prefix("https://") {
        (false, r)
    } else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inner, tail)) = after_open.split_once(']') else { return false };
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if !tail.is_empty() {
            let Some(p) = tail.strip_prefix(':') else { return false };
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().ok().filter(|&n| n > 0).is_none() {
                return false;
            }
        }
        &authority[..=inner.len() + 1]
    } else {
        match authority.split_once(':') {
            Some((h, p)) => {
                if p.contains(':') || p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().ok().filter(|&n| n > 0).is_none() {
                    return false;
                }
                h
            }
            None => authority,
        }
    };
    if is_http {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
    } else if host.starts_with('[') {
        true
    } else {
        !host.is_empty()
            && !host.starts_with('.')
            && !host.ends_with('.')
            && !host.contains("..")
            && host.split('.').all(|lbl| !lbl.is_empty() && !lbl.starts_with('-') && !lbl.ends_with('-') && lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    }
}

fn form(body: &[u8]) -> HashMap<String, String> {
    let s = String::from_utf8_lossy(body);
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect()
}

fn add_query(uri: &str, kv: &[(&str, &str)]) -> String {
    let q: Vec<String> = kv.iter().map(|(k, v)| format!("{k}={}", pct_encode(v))).collect();
    format!("{uri}{}{}", if uri.contains('?') { "&" } else { "?" }, q.join("&"))
}

fn s256(verifier: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
}

fn oauth_error(s: &mut TcpStream, code: u16, err: &str, desc: &str) {
    reply(s, code, &cors(), Some(&json!({"error": err, "error_description": desc})))
}

/// The scope a client may ask for: mcp (everything), mcp:devices; anything else is left out (none: mcp:devices, the
/// smaller one, and the owner can widen it)
fn norm_scope(s: &str) -> String {
    if s.split_whitespace().any(|w| w == "mcp") {
        "mcp".into()
    } else {
        "mcp:devices".into()
    }
}

pub fn handle(srv: &Arc<Server>, mut s: TcpStream, req: Req) {
    let base = super::files::public_base(&req);
    if req.method == "OPTIONS" {
        return reply(&mut s, 204, &cors(), None);
    }
    let p = req.path.clone();
    match (req.method.as_str(), p.as_str()) {
        // the protected resource (/mcp) and the authorization server (this one); the path-suffixed forms clients try
        ("GET", p) if p.starts_with("/.well-known/oauth-protected-resource") => reply(
            &mut s,
            200,
            &cors(),
            Some(
                &json!({"resource": format!("{base}/mcp"), "authorization_servers": [base], "scopes_supported": ["mcp", "mcp:devices"], "bearer_methods_supported": ["header"], "resource_name": "x86Sim"}),
            ),
        ),
        ("GET", p) if p.starts_with("/.well-known/oauth-authorization-server") || p.starts_with("/.well-known/openid-configuration") => reply(&mut s, 200, &cors(), Some(&metadata(&base))),
        ("POST", "/oauth/register") => register(&mut s, &req),
        ("GET", "/oauth/authorize") => authorize(&mut s, &req),
        ("POST", "/oauth/token") => token(srv, &mut s, &req),
        // the hub's consent page (owner only, with the hub's X-X86sim header)
        ("GET", p) if p.starts_with("/oauth/request/") => {
            if !srv.grant(&req).is_some_and(|g| g.owner) {
                return reply(&mut s, 403, &[], Some(&json!({"error": "the server's owner only"})));
            }
            let id = p.trim_start_matches("/oauth/request/");
            let now = now_s();
            let pend = PENDING.lock().unwrap().as_ref().and_then(|m| m.get(id).cloned()).filter(|x| x.expires > now);
            match pend {
                Some(x) => reply(
                    &mut s,
                    200,
                    &[],
                    Some(&json!({"client": x.client.client_name, "client_id": x.client.client_id, "redirect": host_of(&x.redirect_uri), "scope": x.scope, "expires": x.expires})),
                ),
                None => reply(&mut s, 404, &[], Some(&json!({"error": "no such request (expired or answered)"}))),
            }
        }
        ("POST", "/oauth/approve") | ("POST", "/oauth/deny") => decide(srv, &mut s, &req, p == "/oauth/approve"),
        _ => reply(&mut s, 404, &[], Some(&json!({"error": "not found"}))),
    }
}

fn host_of(uri: &str) -> String {
    uri.split("://").nth(1).and_then(|r| r.split(['/', '?']).next()).unwrap_or(uri).to_string()
}

fn try_insert_client(all: &mut Vec<Client>, c: Client) -> Result<(), &'static str> {
    if all.len() >= MAX_CLIENTS {
        return Err("too many registered OAuth clients");
    }
    all.push(c);
    Ok(())
}

fn register(s: &mut TcpStream, req: &Req) {
    let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
    let uris: Vec<String> = b["redirect_uris"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(String::from)).collect();
    if uris.is_empty() || uris.len() > 10 || !uris.iter().all(|u| redirect_ok(u)) {
        return oauth_error(s, 400, "invalid_redirect_uri", "redirect_uris: https URLs, or http to localhost");
    }
    if b["token_endpoint_auth_method"].as_str().is_some_and(|m| m != "none") {
        return oauth_error(s, 400, "invalid_client_metadata", "public clients only (token_endpoint_auth_method none)");
    }
    let name: String = b["client_name"].as_str().unwrap_or("MCP client").chars().filter(|c| !c.is_control()).take(80).collect();
    let c = Client { client_id: random_token(), client_name: if name.trim().is_empty() { "MCP client".into() } else { name }, redirect_uris: uris, created: now_s() };
    let _g = CLIENTS.lock().unwrap();
    let mut all = load_clients();
    if let Err(msg) = try_insert_client(&mut all, c.clone()) {
        return oauth_error(s, 429, "too_many_clients", msg);
    }
    if let Err(e) = save_clients(&all) {
        return oauth_error(s, 500, "server_error", &format!("failed to persist client registration: {e}"));
    }
    reply(
        s,
        201,
        &cors(),
        Some(&json!({"client_id": c.client_id, "client_name": c.client_name, "redirect_uris": c.redirect_uris, "token_endpoint_auth_method": "none",
                     "grant_types": ["authorization_code"], "response_types": ["code"], "client_id_issued_at": c.created})),
    )
}

fn authorize(s: &mut TcpStream, req: &Req) {
    let q = &req.query;
    let get = |k: &str| q.get(k).cloned().unwrap_or_default();
    let client = load_clients().into_iter().find(|c| c.client_id == get("client_id"));
    let Some(client) = client else { return oauth_error(s, 400, "invalid_client", "unknown client_id: register first") };
    let redirect = if q.contains_key("redirect_uri") {
        get("redirect_uri")
    } else if client.redirect_uris.len() == 1 {
        client.redirect_uris[0].clone()
    } else {
        String::new()
    };
    // never redirect to an address the client didn't register or that fails strict URI validation
    if !client.redirect_uris.contains(&redirect) || !redirect_ok(&redirect) {
        return oauth_error(s, 400, "invalid_request", "redirect_uri is not a valid registered URI");
    }
    let state = q.get("state").cloned();
    let back_err = |s: &mut TcpStream, e: &str| {
        let mut kv = vec![("error", e)];
        if let Some(st) = q.get("state") {
            kv.push(("state", st.as_str()));
        }
        let to = add_query(client.redirect_uris.iter().find(|u| **u == redirect).map(String::as_str).unwrap_or(""), &kv);
        reply(s, 302, &[("Location", to)], None)
    };
    if get("response_type") != "code" {
        return back_err(s, "unsupported_response_type");
    }
    if get("code_challenge").len() < 43 || get("code_challenge_method") != "S256" {
        return back_err(s, "invalid_request");
    }
    let id = random_token();
    let p = Pending { client: client.clone(), redirect_uri: redirect.clone(), state, challenge: get("code_challenge"), scope: norm_scope(&get("scope")), expires: now_s() + PENDING_S };
    let now = now_s();
    let mut m = PENDING.lock().unwrap();
    let m = m.get_or_insert_with(HashMap::new);
    m.retain(|_, x| x.expires > now);
    let client_pending = m.values().filter(|x| x.client.client_id == client.client_id).count();
    if m.len() >= MAX_PENDING_TOTAL || client_pending >= MAX_PENDING_PER_CLIENT {
        return back_err(s, "temporarily_unavailable");
    }
    m.insert(id.clone(), p);
    // the owner decides in the hub
    reply(s, 302, &[("Location", format!("/#/oauth/{id}"))], None)
}

/// The owner's answer from the hub: a code back to the client, or access_denied
fn decide(srv: &Arc<Server>, s: &mut TcpStream, req: &Req, approve: bool) {
    if !srv.grant(req).is_some_and(|g| g.owner) {
        return reply(s, 403, &[], Some(&json!({"error": "the server's owner only"})));
    }
    if !req.headers.contains_key("x-x86sim") {
        return reply(s, 403, &[], Some(&json!({"error": "missing X-X86sim header"})));
    }
    let b: Value = serde_json::from_slice(&req.body).unwrap_or_default();
    let id = b["id"].as_str().unwrap_or("");
    let Some(p) = PENDING.lock().unwrap().as_mut().and_then(|m| m.remove(id)).filter(|x| x.expires > now_s()) else {
        return reply(s, 404, &[], Some(&json!({"error": "no such request (expired or answered)"})));
    };
    let mut kv: Vec<(&str, String)> = vec![];
    if approve {
        let scope = match b["scope"].as_str() {
            Some("mcp") => "mcp",
            _ => "mcp:devices",
        };
        let phone = match b["phone"].as_str().filter(|p| !p.is_empty() && scope == "mcp:devices") {
            Some(ph) => match crate::instance::find(ph) {
                Some(i) => Some(i.id),
                None => return reply(s, 404, &[], Some(&json!({"error": "no such device"}))),
            },
            None => None,
        };
        let ttl_s = b["ttl_s"].as_u64().filter(|t| *t > 0).unwrap_or(DEFAULT_TTL_S).min(30 * 86400);
        let code = random_token();
        CODES.lock().unwrap().get_or_insert_with(HashMap::new).insert(
            code.clone(),
            Code { client_id: p.client.client_id.clone(), redirect_uri: p.redirect_uri.clone(), challenge: p.challenge.clone(), scope: scope.into(), phone, ttl_s, expires: now_s() + CODE_S },
        );
        kv.push(("code", code));
    } else {
        kv.push(("error", "access_denied".into()));
    }
    if let Some(st) = &p.state {
        kv.push(("state", st.clone()));
    }
    kv.push(("iss", super::files::public_base(req)));
    let refs: Vec<(&str, &str)> = kv.iter().map(|(k, v)| (*k, v.as_str())).collect();
    reply(s, 200, &[], Some(&json!({"redirect": add_query(&p.redirect_uri, &refs)})))
}

fn token(srv: &Arc<Server>, s: &mut TcpStream, req: &Req) {
    let f = form(&req.body);
    let get = |k: &str| f.get(k).cloned().unwrap_or_default();
    if get("grant_type") != "authorization_code" {
        return oauth_error(s, 400, "unsupported_grant_type", "authorization_code only");
    }
    let Some(c) = CODES.lock().unwrap().as_mut().and_then(|m| m.remove(&get("code"))) else {
        return oauth_error(s, 400, "invalid_grant", "unknown, used or expired code");
    };
    // OAuth 2.1: redirect_uri MUST match the original authorization request's redirect_uri exactly (never skipped if omitted).
    if c.expires <= now_s() || c.client_id != get("client_id") || c.redirect_uri != get("redirect_uri") {
        return oauth_error(s, 400, "invalid_grant", "the code is not this client's, redirect_uri mismatch, or expired");
    }
    if s256(&get("code_verifier")) != c.challenge {
        return oauth_error(s, 400, "invalid_grant", "code_verifier does not match");
    }
    let client = load_clients().into_iter().find(|x| x.client_id == c.client_id).map(|x| x.client_name).unwrap_or_else(|| "MCP client".into());
    let pre = if c.scope == "mcp" { super::AGENT_LABEL } else { super::AGENT_DEVICES_LABEL };
    let r = match srv.try_mint(Role::Control, c.phone, Some(c.ttl_s), &format!("{pre}oauth {client}")) {
        Ok(r) => r,
        Err(e) => return oauth_error(s, 500, "server_error", &format!("failed to persist access token: {e}")),
    };
    let mut h = cors();
    h.push(("Pragma", "no-cache".into()));
    reply(s, 200, &h, Some(&json!({"access_token": r.token, "token_type": "Bearer", "expires_in": c.ttl_s, "scope": c.scope})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_and_pkce() {
        assert!(redirect_ok("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_ok("http://localhost:33418/callback"));
        assert!(redirect_ok("http://127.0.0.1/cb"));
        assert!(redirect_ok("http://[::1]:8080/cb"));
        assert!(!redirect_ok("http://evil.example/cb"));
        assert!(!redirect_ok("https://x/cb#frag"));
        assert!(!redirect_ok("javascript:alert(1)"));
        // SEC-12 exploit regressions: CRLF response splitting, userinfo loopback bypass, bad ports, backslashes
        assert!(!redirect_ok("https://example.com/\r\nSet-Cookie: a=b\r\n\r\n<script>"));
        assert!(!redirect_ok("https://example.com/\nX-Injected: 1"));
        assert!(!redirect_ok("https://example.com/\0cb"));
        assert!(!redirect_ok("http://localhost:@evil.example/cb"));
        assert!(!redirect_ok("http://localhost@evil.example/cb"));
        assert!(!redirect_ok("https://trusted.example@evil.example/cb"));
        assert!(!redirect_ok("http://localhost:notaport/cb"));
        assert!(!redirect_ok("http://localhost:0/cb"));
        assert!(!redirect_ok("http://localhost.evil.example/cb"));
        assert!(!redirect_ok("http://localhost\\@evil.example/cb"));
        assert!(!redirect_ok("https://"));
        assert!(!redirect_ok("https://example.com/cb with space"));
        // RFC 7636 appendix B
        assert_eq!(s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(norm_scope("mcp:devices"), "mcp:devices");
        assert_eq!(norm_scope("openid mcp"), "mcp");
        assert_eq!(norm_scope(""), "mcp:devices");
        assert_eq!(add_query("https://a/cb?x=1", &[("code", "a b")]), "https://a/cb?x=1&code=a%20b");
    }

    #[test]
    fn register_cap_rejects_without_evicting_existing_clients() {
        let mut clients = Vec::new();
        for i in 0..MAX_CLIENTS {
            try_insert_client(
                &mut clients,
                Client {
                    client_id: format!("cid-{i}"),
                    client_name: format!("client-{i}"),
                    redirect_uris: vec!["https://example.com/cb".into()],
                    created: i as u64,
                },
            )
            .unwrap();
        }
        assert_eq!(clients.len(), MAX_CLIENTS);
        let err = try_insert_client(
            &mut clients,
            Client {
                client_id: "cid-overflow".into(),
                client_name: "overflow".into(),
                redirect_uris: vec!["https://example.com/cb".into()],
                created: 999,
            },
        )
        .unwrap_err();
        assert!(err.contains("too many"));
        assert_eq!(clients.len(), MAX_CLIENTS);
        assert_eq!(clients[0].client_id, "cid-0");
        assert!(clients.iter().all(|c| c.client_id != "cid-overflow"));
    }
}
