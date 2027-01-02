//! Files across the HTTP bridge: download links for what a tool wrote here, upload URLs for what a tool reads.
use super::*;
use crate::share::server::{pct_decode_path, pct_encode, Deadline};
use crate::share::{now_s, random_token};

pub(super) const UPLOAD_TOOL: &str = "file_upload_url";

/// Tools that write a file at `path` (required on stdio) and its extension: over HTTP the path is ours to pick
pub(super) const OUT_TOOLS: [(&str, &str); 2] = [("sim_screenshot", "png"), ("sim_record_video", "mp4")];

/// A tools/call of an OUT_TOOLS tool without a path gets one in this session's isolated output dir
/// (sim_record_video: when it records, not for stop / status)
pub(super) fn default_paths(sess: &Session, m: &Value) -> Value {
    let name = m["params"]["name"].as_str().unwrap_or("");
    let Some((_, ext)) = OUT_TOOLS.iter().find(|(n, _)| *n == name).filter(|_| m["method"] == "tools/call") else { return m.clone() };
    let a = &m["params"]["arguments"];
    let records = name != "sim_record_video" || matches!(a["action"].as_str(), None | Some("start"));
    if !records || a["path"].as_str().is_some_and(|p| !p.is_empty()) {
        return m.clone();
    }
    let phone: String = a["phone"].as_str().unwrap_or("device").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
    let path = scope::session_out_dir(&sess.id).join(format!("{phone}-{}-{}.{ext}", now_s(), &random_token()[..6]));
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut m = m.clone();
    if !m["params"]["arguments"].is_object() {
        m["params"]["arguments"] = json!({});
    }
    m["params"]["arguments"]["path"] = json!(path);
    m
}

pub(super) fn upload_tool() -> Value {
    json!({"name": UPLOAD_TOOL, "description": "Send a file from your machine to the x86Sim machine (this server is remote): answers a one-time upload URL and the path the file will have there. Upload with `curl -T <file> '<url>'` (PUT; POST with the file as the body works too; up to 8 GB), then pass the path to the tool that takes a file (app_install, sim_addmedia, sim_documents, xctest_run, ...). The URL works for 1 hour. Files the other tools write there (videos, screenshots, profiles, diagnostics, test results) come with download links in their answers.",
           "inputSchema": {"type": "object", "properties": {"name": {"type": "string", "description": "the file's name, with its extension (e.g. MyApp.ipa, clip.mp4)"}}, "required": ["name"]}})
}

/// Validates a `Host` header value against shell/header injection; falls back to `local` on any unexpected character.
fn sanitize_host(host: &str, fallback: std::net::SocketAddr) -> String {
    let valid = !host.is_empty()
        && host.len() <= 255
        && !host.chars().any(|c| c.is_control() || c.is_whitespace())
        && if let Some(after_open) = host.strip_prefix('[') {
            after_open.split_once(']').is_some_and(|(inner, tail)| {
                !inner.is_empty()
                    && inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
                    && (tail.is_empty() || tail.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()))
            })
        } else {
            let (h, p_ok) = match host.split_once(':') {
                Some((h, p)) => (h, !p.contains(':') && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()),
                None => (host, true),
            };
            p_ok && !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        };
    if valid { host.to_string() } else { fallback.to_string() }
}

/// POSIX single-quoting so user-controlled file names or URLs can never break out of a rendered `curl` command.
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn validate_upload_name(raw: &str) -> Option<String> {
    let name = raw.rsplit('/').next().unwrap_or("");
    if name.is_empty()
        || name.len() > 255
        || name.starts_with('.')
        || name.contains(['\0', '\\'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(name.to_string())
}

/// The address the agent reached us at (a tunnel's https host, or the listen address), sanitized against injection
pub(super) fn public_base(req: &Req) -> String {
    let host = req
        .headers
        .get("host")
        .map(|h| sanitize_host(h, req.local))
        .unwrap_or_else(|| req.local.to_string());
    let https = req.headers.get("x-forwarded-proto").is_some_and(|p| p.eq_ignore_ascii_case("https"))
        || ["cf-ray", "tailscale-user-login", "tailscale-funnel-request"].iter().any(|h| req.headers.contains_key(*h))
        || super::super::server::host_is_ts_net(&host);
    format!("{}://{host}", if https { "https" } else { "http" })
}

pub(super) fn upload_url(sess: &Session, base: &str, a: &Value) -> Value {
    let Some(name) = a["name"].as_str().and_then(validate_upload_name) else {
        return json!({"content": [{"type": "text", "text": "name: the file's name with its extension (no folders or control characters)"}], "isError": true});
    };
    let path = scope::session_upload_dir(&sess.id).join(&random_token()[..12]).join(&name);
    let cap = random_token();
    sess.files.lock().unwrap().insert(cap.clone(), FileEntry { path: path.clone(), expires: Instant::now() + FILE_TTL, upload: true });
    let url = format!("{base}/mcp/upload/{cap}/{}", pct_encode(&name));
    let curl = format!("curl -fsS -T {} {}", shell_single_quote(&name), shell_single_quote(&url));
    let v = json!({"url": url, "path": path, "curl": curl, "expires_s": FILE_TTL.as_secs()});
    json!({"content": [{"type": "text", "text": format!("Upload with:\n  curl -fsS -T <your file> {}\nThen use this path on the x86Sim machine:\n  {}", shell_single_quote(&url), path.display())}], "structuredContent": v})
}

/// Absolute paths named in a tool's answer: its structured answer's strings, and path-like words of its text
fn paths_in(result: &Value) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s.starts_with('/') && !s.contains('\n') => out.push(s.clone()),
            Value::String(s) if s.starts_with("file:///") => out.push(pct_decode_path(&s[7..])),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => o.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    walk(&result["structuredContent"], &mut out);
    for c in result["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "text") {
        let t = c["text"].as_str().unwrap_or("");
        // a JSON answer's text is its structured answer again; else words that start with /
        match serde_json::from_str::<Value>(t) {
            Ok(v) if v.is_object() || v.is_array() => walk(&v, &mut out),
            _ => {
                for w in t.split(|c: char| c.is_whitespace() || "\"'<>|,;()[]{}`".contains(c)) {
                    let w = w.trim_end_matches(['.', ':']);
                    if w.len() > 1 && w.starts_with('/') {
                        out.push(w.to_string());
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

/// What may be downloaded: a file, or a bundle folder; canonicalized FIRST so traversal (`/tmp/../proc/...`)
/// and symlinks to `/proc`, `/sys`, `/dev`, `/run` are always refused.
fn offerable(p: &std::path::Path) -> Option<(bool, u64)> {
    let canon = std::fs::canonicalize(p).ok()?;
    if ["/proc", "/sys", "/dev", "/run"].iter().any(|r| canon.starts_with(r)) {
        return None;
    }
    let m = std::fs::metadata(&canon).ok()?;
    if m.is_file() {
        return Some((false, m.len()));
    }
    let n = canon.file_name()?.to_string_lossy().to_string();
    (m.is_dir() && BUNDLES.iter().any(|b| n.ends_with(b))).then_some((true, 0))
}

/// The answer gains a download link for each file it names (text, and `downloads` in its structured answer)
pub(super) fn offer_files(sess: &Session, base: &str, result: &mut Value) {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let mut links = vec![];
    for p in paths_in(result) {
        if links.len() >= MAX_LINKS {
            break;
        }
        let path = std::path::PathBuf::from(&p);
        let Some((dir, size)) = offerable(&path) else { continue };
        if !sess.scope.may_download(&path) {
            continue;
        }
        let mut name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if dir {
            name.push_str(".tar.gz");
        }
        let cap = random_token();
        sess.files.lock().unwrap().insert(cap.clone(), FileEntry { path: path.clone(), expires: Instant::now() + FILE_TTL, upload: false });
        let url = format!("{base}/mcp/files/{cap}/{}", pct_encode(&name));
        links.push(json!({"path": p, "url": url, "size": if dir { Value::Null } else { json!(size) }, "folder": dir}));
    }
    if links.is_empty() {
        return;
    }
    let mut t = String::from("Files on the x86Sim machine, to download (curl -fsSLO <url>; links work for 1 hour; a folder comes as .tar.gz):");
    for l in &links {
        t.push_str(&format!("\n  {}\n    {}", l["path"].as_str().unwrap_or(""), l["url"].as_str().unwrap_or("")));
    }
    if let Some(c) = result["content"].as_array_mut() {
        c.push(json!({"type": "text", "text": t}));
    }
    if let Some(o) = result["structuredContent"].as_object_mut() {
        o.insert("downloads".into(), Value::Array(links));
    }
}

fn mime(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "json" => "application/json",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "txt" | "log" | "ips" | "crash" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The session and entry behind a capability (a session whose token still works; the entry not expired)
pub(super) fn find(srv: &Arc<Server>, cap: &str, upload: bool) -> Option<(Arc<Session>, std::path::PathBuf)> {
    let m = srv.mcp.map.lock().unwrap();
    for x in m.values() {
        let mut f = x.files.lock().unwrap();
        f.retain(|_, e| e.expires > Instant::now());
        if let Some(e) = f.get(cap).filter(|e| e.upload == upload) {
            if srv.still_valid(&x.grant) {
                return Some((x.clone(), e.path.clone()));
            }
        }
    }
    None
}

/// GET /mcp/files/<cap>/<name>, PUT or POST /mcp/upload/<cap>/<name>
pub(super) fn files(srv: &Arc<Server>, mut s: TcpStream, req: Req) {
    let seg: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let (kind, cap) = match seg.as_slice() {
        ["mcp", k @ ("files" | "upload"), cap, ..] => (*k, cap.to_string()),
        _ => return reply(&mut s, 404, &[], Some(&json!({"error": "not found"}))),
    };
    let not_found = |s: &mut TcpStream| reply(s, 404, &[], Some(&json!({"error": "no such file link (expired, used, or its session ended)"})));
    match (kind, req.method.as_str()) {
        ("files", "GET" | "HEAD") => {
            let Some((sess, path)) = find(srv, &cap, false) else { return not_found(&mut s) };
            let Ok(canon) = std::fs::canonicalize(&path) else { return not_found(&mut s) };
            if !sess.scope.may_download(&canon) {
                return not_found(&mut s);
            }
            let Some((dir, size)) = offerable(&canon) else { return not_found(&mut s) };
            let name = canon.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            let _ = s.set_write_timeout(Some(Duration::from_secs(60)));
            let head = req.method == "HEAD";
            let disp = |n: &str| format!("attachment; filename=\"{}\"", n.replace(['"', '\\', '\r', '\n'], "_"));
            if !dir {
                let Ok(mut f) = std::fs::File::open(&canon) else { return not_found(&mut s) };
                let h = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {size}\r\nContent-Disposition: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
                    mime(&name),
                    disp(&name)
                );
                if s.write_all(h.as_bytes()).is_ok() && !head {
                    let _ = std::io::copy(&mut f, &mut s);
                }
                return;
            }
            // a bundle folder: tar's gzip stream as it comes (no length: the connection's end ends it)
            let tgz = format!("{name}.tar.gz");
            let h = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Disposition: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
                disp(&tgz)
            );
            if s.write_all(h.as_bytes()).is_err() || head {
                return;
            }
            let parent = canon.parent().unwrap_or(std::path::Path::new("/"));
            let Ok(mut tar) = Command::new("tar").arg("-C").arg(parent).arg("-czf").arg("-").arg("--").arg(&name).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
                return;
            };
            let ok = tar.stdout.take().map(|mut o| std::io::copy(&mut o, &mut s).is_ok()).unwrap_or(false);
            if !ok {
                // the client went away: our own tar child, by its pid
                let _ = tar.kill();
            }
            let _ = tar.wait();
        }
        ("upload", "PUT" | "POST") => {
            let Some((sess, path)) = find(srv, &cap, true) else { return not_found(&mut s) };
            // once: the link is spent before the body is read
            sess.files.lock().unwrap().remove(&cap);
            let len = if req.big > 0 { req.big } else { req.body.len() };
            if !req.headers.contains_key("content-length") {
                return reply(&mut s, 400, &[], Some(&json!({"error": "Content-Length needed (curl -T sends it)"})));
            }
            let r = (|| -> std::io::Result<u64> {
                if let Some(d) = path.parent() {
                    std::fs::create_dir_all(d)?;
                }
                let mut f = std::fs::File::create(&path)?;
                f.write_all(&req.body)?;
                let mut left = len.saturating_sub(req.body.len());
                let end = Instant::now() + Duration::from_secs(30 * 60);
                let mut buf = vec![0u8; 1 << 20];
                while left > 0 {
                    let n = std::io::Read::read(&mut Deadline { s: &s, end }, &mut buf[..left.min(1 << 20)])?;
                    if n == 0 {
                        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the upload ended early"));
                    }
                    f.write_all(&buf[..n])?;
                    left -= n;
                }
                Ok(len as u64)
            })();
            match r {
                Ok(n) => {
                    tracing::info!("MCP upload {} ({n} bytes)", path.display());
                    reply(&mut s, 200, &[], Some(&json!({"path": path, "size": n})))
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    reply(&mut s, 400, &[], Some(&json!({"error": format!("upload: {e}")})))
                }
            }
        }
        _ => reply(&mut s, 405, &[("Allow", if kind == "files" { "GET, HEAD" } else { "PUT, POST" }.into())], None),
    }
}

/// Uploads and outputs older than `age` removed (the reaper, hourly)
pub(super) fn clean_old(age: Duration) {
    for d in [crate::aot::scratch().join("mcp-upload"), crate::aot::scratch().join("mcp-out")] {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|el| el > age);
            if old {
                let p = e.path();
                let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_answers() {
        let r = json!({"content": [{"type": "text", "text": "saved to /tmp/a b/x.png\nrecording: /home/u/v.mp4, 3 s."}], "structuredContent": {"path": "/s/one.mp4", "n": [{"p": "/s/two"}], "u": "file:///s/three%20x"}});
        let mut p = paths_in(&r);
        p.sort();
        assert_eq!(p, ["/home/u/v.mp4", "/s/one.mp4", "/s/three x", "/s/two", "/tmp/a"]);
        assert!(offerable(std::path::Path::new("/proc/self/status")).is_none());
        assert!(offerable(std::path::Path::new("/usr")).is_none());
        let d = std::env::temp_dir().join(format!("x86sim-t-{}.xcresult", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(offerable(&d), Some((true, 0)));
        let _ = std::fs::remove_dir(&d);
    }

    #[test]
    fn offerable_canonicalizes_before_prefix_check_and_curl_is_quoted() {
        // Traversal into /proc must be rejected after canonicalize()
        assert!(offerable(std::path::Path::new("/tmp/../proc/self/status")).is_none());
        let sym = std::env::temp_dir().join(format!("x86sim-proc-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&sym);
        std::os::unix::fs::symlink("/proc/self/status", &sym).unwrap();
        assert!(offerable(&sym).is_none());
        let _ = std::fs::remove_file(&sym);

        // Host header sanitization neutralizes shell / header injection
        let fallback: std::net::SocketAddr = "127.0.0.1:7380".parse().unwrap();
        assert_eq!(sanitize_host("box.tail.ts.net", fallback), "box.tail.ts.net");
        assert_eq!(sanitize_host("[::1]:7380", fallback), "[::1]:7380");
        assert_eq!(sanitize_host("evil.com';id;'", fallback), "127.0.0.1:7380");
        assert_eq!(sanitize_host("evil.com\r\nX-Bad: 1", fallback), "127.0.0.1:7380");
        assert_eq!(sanitize_host("evil.com $(id)", fallback), "127.0.0.1:7380");

        // Upload name rejects control chars / newlines / backslashes and single-quotes shell metacharacters
        assert!(validate_upload_name("a.ipa\nid").is_none());
        assert!(validate_upload_name("a.ipa\r\n").is_none());
        assert!(validate_upload_name("a.ipa\0").is_none());
        assert!(validate_upload_name("..").is_none());
        assert_eq!(shell_single_quote("a'$(id).ipa"), "'a'\\''$(id).ipa'");
    }
}
