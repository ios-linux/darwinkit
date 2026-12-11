//! A phone at its home screen that still can't be used: its input never came up, or its backboardd is gone.
//!
//! Input: host/indigohid (the job Apple's SimulatorHID starts when it registers at IndigoHIDRegistrationPort) listens
//! on <device>/data/simhid.sock and answers `ping` with "pong hid=1" once SimulatorHID's port is there
//! (docs/protocols/SIMHID.md). A socket that refuses connections, never answers, or answers hid=0 long after the home
//! screen means every touch fails: the boot watch restarts such a phone once, and phones_list / the pool say so.
//!
//! backboardd: Apple's launchd_sim starts it again at once when it dies, and SpringBoard with it (Apple's iOS 27.2
//! simulator, SIGKILL and SIGABRT, 2026-12-02); a phone past its home screen without one is stuck.
use crate::instance::{Instance, Proc};
use serde::Serialize;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputState {
    /// the socket answers and SimulatorHID has registered: touches, keys and buttons arrive
    Ready,
    /// the socket answers, SimulatorHID has not registered yet (backboardd starting, or gone)
    NoHid,
    /// no socket file, nothing listening on it, or no answer: why
    Down(String),
    /// this phone has no input by design (Apple's SimulatorHID not installed, X86SIM_HID=0): why
    None(String),
}

impl InputState {
    pub fn ready(&self) -> bool {
        matches!(self, InputState::Ready)
    }
    /// a sentence for status lines
    pub fn describe(&self) -> String {
        match self {
            InputState::Ready => "ready".into(),
            InputState::NoHid => "socket up, Apple's SimulatorHID not registered (touches are dropped)".into(),
            InputState::Down(why) => format!("down: {why}"),
            InputState::None(why) => format!("none: {why}"),
        }
    }
}

/// Probes the input socket at `sock` (a symlink to a short path is followed) within `timeout`.
pub fn probe_socket(sock: &Path, timeout: Duration) -> InputState {
    if std::fs::symlink_metadata(sock).is_err() {
        return InputState::Down("no input socket yet".into());
    }
    let path = std::fs::canonicalize(sock).unwrap_or_else(|_| sock.to_path_buf());
    let mut s = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return InputState::Down("nothing listens on the input socket".into()),
        Err(e) => return InputState::Down(format!("input socket: {e}")),
    };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    if s.write_all(b"ping\n").is_err() {
        return InputState::Down("the input socket took no command".into());
    }
    let t0 = Instant::now();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64];
    while !buf.contains(&b'\n') && t0.elapsed() < timeout {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let reply = String::from_utf8_lossy(&buf);
    match reply.trim() {
        "pong hid=1" => InputState::Ready,
        "pong hid=0" => InputState::NoHid,
        "" => InputState::Down(format!("the input socket did not answer within {:.0} s", timeout.as_secs_f64())),
        other => InputState::Down(format!("the input socket answered {other:?}")),
    }
}

/// The phone's input. An indigohid from before `ping` (a phone booted by an older install) leaves the probe
/// unanswered; its log then tells whether SimulatorHID registered.
pub fn input(inst: &Instance) -> InputState {
    if std::env::var("X86SIM_HID").is_ok_and(|v| v == "0") {
        return InputState::None("X86SIM_HID=0".into());
    }
    let st = probe_socket(&inst.sock, Duration::from_secs(2));
    if let InputState::Down(why) = &st {
        let log = inst.dir.join("data/var/log/x86sim-indigohid.log");
        // no log at all: a phone booted before the input job (simhid inside backboardd), which answers nothing
        if why.contains("did not answer") && (!log.exists() || log_says_registered(&log)) {
            return InputState::Ready;
        }
        if why.contains("no input socket") {
            if let Some(p) = crate::applesim::problem(None) {
                return InputState::None(p);
            }
        }
    }
    st
}

/// indigohid's log: after its last start, SimulatorHID registered (or its port was kept from the run before)
fn log_says_registered(log: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else { return false };
    let last_start = text.rfind("indigohid: ").unwrap_or(0);
    let tail = &text[last_start..];
    let reg = tail.rfind("SimulatorHID registered").max(tail.rfind("SimulatorHID's port from the last run"));
    // and its port did not go away after (backboardd died and no new one registered: "message dropped")
    reg.is_some_and(|r| !tail[r..].contains("message dropped"))
}

/// Waits up to `max` for the phone's input; returns the last state seen.
pub fn wait_input(inst: &Instance, max: Duration) -> InputState {
    let t0 = Instant::now();
    loop {
        let st = input(inst);
        if st.ready() || matches!(st, InputState::None(_)) || t0.elapsed() >= max {
            return st;
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
}

/// Of a running phone's processes: is backboardd there?
pub fn has_backboardd(procs: &[Proc]) -> bool {
    procs.iter().any(|p| p.comm == "backboardd")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn probe_reads_the_answer() {
        let t = std::env::temp_dir().join(format!("x86sim-health-{}", std::process::id()));
        std::fs::create_dir_all(&t).unwrap();
        let sock = t.join("simhid.sock");
        assert!(matches!(probe_socket(&sock, Duration::from_millis(200)), InputState::Down(w) if w.contains("no input socket")));
        // a server that answers like indigohid
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        for answer in ["pong hid=1\n", "pong hid=0\n", ""] {
            let l2 = l.try_clone().unwrap();
            let h = std::thread::spawn(move || {
                let (mut c, _) = l2.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(c.try_clone().unwrap()).read_line(&mut line).unwrap();
                assert_eq!(line, "ping\n");
                c.write_all(answer.as_bytes()).unwrap();
                std::thread::sleep(Duration::from_millis(400));
            });
            let st = probe_socket(&sock, Duration::from_millis(300));
            match answer {
                "pong hid=1\n" => assert_eq!(st, InputState::Ready),
                "pong hid=0\n" => assert_eq!(st, InputState::NoHid),
                _ => assert!(matches!(st, InputState::Down(ref w) if w.contains("did not answer")), "{st:?}"),
            }
            h.join().unwrap();
        }
        // a socket file nobody listens on (indigohid gone)
        drop(l);
        assert!(matches!(probe_socket(&sock, Duration::from_millis(200)), InputState::Down(w) if w.contains("nothing listens")));
        // an older indigohid's log
        let log = t.join("x86sim-indigohid.log");
        std::fs::write(&log, "1 indigohid: iPhone (iOS)\n2 SimulatorHID registered (port 0x1)\n3 indigohid: iPhone (iOS)\n").unwrap();
        assert!(!log_says_registered(&log));
        std::fs::write(&log, "1 indigohid: iPhone (iOS)\n2 listening\n3 SimulatorHID registered (port 0xc03)\n").unwrap();
        assert!(log_says_registered(&log));
        std::fs::write(&log, "1 indigohid: iPhone (iOS)\n2 SimulatorHID registered (port 0xc03)\n3 send to SimulatorHID: 0x10000003\n4 no SimulatorHID registered: message dropped\n").unwrap();
        assert!(!log_says_registered(&log));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
