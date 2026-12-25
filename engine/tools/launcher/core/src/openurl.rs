//! host/openurl, the com.x86sim.openurl job in a device (what CoreSimulatorBridge does in a Mac's simulator): it takes
//! one line at a time from the queue file <data>/tmp/x86sim-openurl, a URL to open ("app <bundle id>": an app), or a
//! request "req <id> <json>" whose answer is the line "result <id> <json>" in <data>/var/log/x86sim-openurl.log.
//! Clients stage their line in a file of their own and rename it in under <queue>.lock once the queue is empty: the
//! helper takes the file whole and removes it (two clients at once otherwise lost a request).
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn queue(data: &Path) -> PathBuf {
    data.join("tmp/x86sim-openurl")
}

pub fn log(data: &Path) -> PathBuf {
    data.join("var/log/x86sim-openurl.log")
}

/// Summarizes the currently queued command verb (e.g. `req:ui`, `install`, `app`) without exposing payload contents.
pub(crate) fn queue_summary(data: &Path) -> Option<String> {
    let q = queue(data);
    let age = std::fs::metadata(&q)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| format!("{:.1}s", d.as_secs_f64()))
        .unwrap_or_else(|| "?".to_string());
    let text = std::fs::read_to_string(&q).ok()?;
    let line = text.lines().next().unwrap_or("").trim();
    let verb = if let Some(rest) = line.strip_prefix("req ") {
        let cmd = rest
            .split_once(' ')
            .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
            .and_then(|v| v["cmd"].as_str().map(String::from))
            .unwrap_or_else(|| "?".to_string());
        format!("req:{cmd}")
    } else {
        let first = line.split_whitespace().next().unwrap_or("empty");
        if first.contains("://") {
            "openurl".to_string()
        } else {
            first.to_string()
        }
    };
    Some(format!("{verb} age={age}"))
}

/// Puts `line` (no newline) in the device's queue: waits up to `wait` for an earlier one to be taken.
fn put_within(data: &Path, staging_tag: &str, line: &str, wait: Duration) -> std::io::Result<()> {
    let q = queue(data);
    let staging = PathBuf::from(format!("{}.new.{staging_tag}", q.display()));
    std::fs::write(&staging, format!("{line}\n"))?;
    let _lock = match crate::devlife::flock_exclusive(&PathBuf::from(format!("{}.lock", q.display()))) {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(&staging);
            return Err(e);
        }
    };
    let deadline = Instant::now() + wait;
    let mut drained = false;
    loop {
        if !q.exists() {
            drained = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let r = if drained {
        std::fs::rename(&staging, &q)
    } else {
        let detail = queue_summary(data).map(|s| format!(" ({s})")).unwrap_or_default();
        let _ = std::fs::remove_file(&staging);
        let wait_str = if wait.as_secs() >= 1 && wait.subsec_millis() == 0 {
            format!("{}s", wait.as_secs())
        } else {
            format!("{:.1}s", wait.as_secs_f64())
        };
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("openurl queue remained busy for {wait_str}{detail}"),
        ))
    };
    if r.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    r
}

/// Removes `<data>/tmp/x86sim-openurl` under the queue lock only if it still holds our unconsumed request prefix,
/// preventing a timed-out caller from stranding its orphaned queue entry and blocking subsequent retries (issue #89).
pub(crate) fn remove_if_owned(data: &Path, expected_prefix: &str) {
    let q = queue(data);
    let Ok(_lock) = crate::devlife::flock_exclusive(&PathBuf::from(format!("{}.lock", q.display()))) else {
        return;
    };
    if let Ok(contents) = std::fs::read_to_string(&q) {
        if contents.starts_with(expected_prefix) {
            let _ = std::fs::remove_file(&q);
        }
    }
}

/// Opens a URL as `simctl openurl` does ("app <bundle id>": an app, also one the home screen doesn't show)
pub fn enqueue(data: &Path, line: &str) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    put_within(data, &format!("{}.{seq}", std::process::id()), line, Duration::from_secs(15))
}

/// One request (`cmd` plus the fields of `kw`, an object) and its answer; None when none came in `timeout`.
/// Most answers come within tens of ms: polled fast first, backing off to 0.1 s.
pub fn request(data: &Path, cmd: &str, kw: &Value, timeout: Duration) -> std::io::Result<Option<Value>> {
    let mut req = kw.as_object().cloned().unwrap_or_default();
    req.insert("cmd".into(), Value::String(cmd.into()));
    let rid = crate::share::random_token()[..12].to_string();
    let log = log(data);
    let mut start = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let prefix = format!("req {rid} ");
    let t0 = Instant::now();
    // Cap queue wait to half the caller's deadline (at most 15 s) so total request time stays bounded by `timeout`
    // and at least half the budget remains for the daemon reply once enqueued.
    let wait_queue = (timeout / 2).min(Duration::from_secs(15)).max(Duration::from_millis(50));
    put_within(data, &format!("{}.{rid}", std::process::id()), &format!("{prefix}{}", Value::Object(req)), wait_queue)?;
    let key = format!("result {rid} ");
    let end = t0 + timeout;
    let mut d = 0.002f64;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_secs_f64(d));
        d = (d * 1.5).min(0.1);
        let Ok(mut f) = std::fs::File::open(&log) else { continue };
        if f.metadata().is_ok_and(|m| m.len() < start) {
            start = 0;
        }
        let _ = f.seek(SeekFrom::Start(start));
        let mut b = Vec::new();
        let _ = f.read_to_end(&mut b);
        let s = String::from_utf8_lossy(&b);
        if let Some(l) = s.lines().find(|l| l.starts_with(&key)) {
            // read while the helper was still writing the line: read it again
            if let Ok(v) = serde_json::from_str::<Value>(&l[key.len()..]) {
                return Ok(Some(v));
            }
        } else if let Some(last_nl) = b.iter().rposition(|&c| c == b'\n') {
            // Advance past complete non-matching lines so long polls don't re-read stale log output.
            start += (last_nl + 1) as u64;
        }
    }
    remove_if_owned(data, &prefix);
    Ok(None)
}

/// The environment of an app whose os_log goes to <data>/var/log/oslog.<executable>.<pid>.log: libsimshim's os_log
/// formatter (host/simshim/diag/oslogdiag.m) turns on for X86SIM_OSLOG, without logd or diagnosticd
pub fn oslog_env(data: &Path) -> serde_json::Map<String, Value> {
    let dir = format!("{}{}", crate::rundir::DARLING_VIEW, data.join("var/log").display());
    [("X86SIM_OSLOG".to_string(), Value::from("all")), ("X86SIM_OSLOG_DIR".to_string(), Value::from(dir))].into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        // a stand-in helper: takes the queued request, answers it in the log
        let t = std::env::temp_dir().join(format!("x86sim-openurl-{}", std::process::id()));
        std::fs::create_dir_all(t.join("tmp")).unwrap();
        std::fs::create_dir_all(t.join("var/log")).unwrap();
        std::fs::write(log(&t), "result old {}\n").unwrap();
        let data = t.clone();
        let helper = std::thread::spawn(move || {
            let q = queue(&data);
            for _ in 0..200 {
                if let Ok(l) = std::fs::read_to_string(&q) {
                    std::fs::remove_file(&q).unwrap();
                    let mut it = l.trim_end().splitn(3, ' ');
                    assert_eq!(it.next(), Some("req"));
                    let rid = it.next().unwrap().to_string();
                    let v: Value = serde_json::from_str(it.next().unwrap()).unwrap();
                    use std::io::Write;
                    let mut f = std::fs::OpenOptions::new().append(true).open(log(&data)).unwrap();
                    writeln!(f, "result {rid} {}", serde_json::json!({"ok": true, "echo": v})).unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let r = request(&t, "ui", &serde_json::json!({"what": "appearance"}), Duration::from_secs(5)).unwrap().unwrap();
        helper.join().unwrap();
        assert_eq!(r["echo"], serde_json::json!({"cmd": "ui", "what": "appearance"}));
        // nobody answers: None in time
        assert!(request(&t, "ui", &serde_json::json!({}), Duration::from_millis(300)).unwrap().is_none());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn concurrent_enqueue_serializes_without_dropping_lines() {
        let t = std::env::temp_dir().join(format!("x86sim-openurl-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("tmp")).unwrap();
        let data = t.clone();
        let drainer = std::thread::spawn(move || {
            let q = queue(&data);
            let mut seen = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.len() < 4 && Instant::now() < deadline {
                if let Ok(s) = std::fs::read_to_string(&q) {
                    let _ = std::fs::remove_file(&q);
                    seen.push(s.trim().to_string());
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            seen
        });
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let d = t.clone();
                std::thread::spawn(move || enqueue(&d, &format!("app com.example.a{i}")).unwrap())
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let mut seen = drainer.join().unwrap();
        seen.sort();
        assert_eq!(
            seen,
            vec!["app com.example.a0", "app com.example.a1", "app com.example.a2", "app com.example.a3"]
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn request_cleans_up_unconsumed_queue_file_on_timeout() {
        let t = std::env::temp_dir().join(format!("x86sim-openurl-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("tmp")).unwrap();
        std::fs::create_dir_all(t.join("var/log")).unwrap();
        assert!(request(&t, "ui", &serde_json::json!({"what": "content_size", "value": "large"}), Duration::from_millis(80)).unwrap().is_none());
        assert!(!queue(&t).exists(), "timed-out unconsumed request must be removed from queue");
        // Next enqueue must succeed immediately without hitting queue busy.
        enqueue(&t, "app com.example.next").unwrap();
        assert_eq!(std::fs::read_to_string(queue(&t)).unwrap().trim(), "app com.example.next");
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn remove_if_owned_preserves_other_callers_queue_entry() {
        let t = std::env::temp_dir().join(format!("x86sim-openurl-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("tmp")).unwrap();
        std::fs::write(queue(&t), "req other123456 {\"cmd\":\"launch\"}\n").unwrap();
        remove_if_owned(&t, "req mine12345678 ");
        assert!(queue(&t).exists(), "remove_if_owned must not delete another caller's request");
        remove_if_owned(&t, "req other123456 ");
        assert!(!queue(&t).exists(), "remove_if_owned must delete matching owner request");
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn put_within_timeout_reports_queue_verb_without_leaking_payload() {
        let t = std::env::temp_dir().join(format!("x86sim-openurl-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("tmp")).unwrap();
        std::fs::write(queue(&t), "req abcdef012345 {\"cmd\":\"pasteboard\",\"string\":\"top-secret-token\"}\n").unwrap();
        let err = put_within(&t, "t1", "req 999999999999 {\"cmd\":\"ui\"}", Duration::from_millis(30)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("openurl queue remained busy"), "{msg}");
        assert!(msg.contains("req:pasteboard"), "{msg}");
        assert!(!msg.contains("top-secret-token"), "must not leak payload into error: {msg}");
        // Bare URL entries must also be redacted so credentials/query tokens never leak.
        std::fs::write(queue(&t), "https://user:secret@example.com/callback?token=xyz\n").unwrap();
        let err2 = put_within(&t, "t2", "req 888888888888 {\"cmd\":\"ui\"}", Duration::from_millis(30)).unwrap_err();
        let msg2 = err2.to_string();
        assert!(msg2.contains("openurl"), "{msg2}");
        assert!(!msg2.contains("secret") && !msg2.contains("xyz"), "must not leak URL into error: {msg2}");
        let _ = std::fs::remove_dir_all(&t);
    }
}
