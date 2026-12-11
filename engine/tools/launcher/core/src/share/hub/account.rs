//! Settings › Apple Account for the web hub: one Apple ID sign-in for Xcode downloads and the dev toolchain's signing
//! (crate::account, shared with `x86sim account`). The page posts the Apple ID and password once; the password goes
//! straight to the sign-in thread (Apple's SRP proof is made from it) and is wiped there. It is never logged, never
//! written to disk and never sent back. The two-factor code (trusted device, or an SMS) and any choice the sign-in asks
//! for are asked for in the page, which polls the run and posts the answer.
//!
//! Only the user's own local browser, or the owner on their own tailnet, may sign in (hub/mod.rs `account_browser`): a
//! share link, even a control one, Funnel or cloudflared never gets to type an Apple ID into this machine.
use crate::account::{self, CodeAnswer, CodePrompt};
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
enum Waiting {
    #[default]
    Nothing,
    Code(CodePrompt),
    Choice(String, Vec<String>),
}

#[derive(Default)]
struct Run {
    lines: Vec<String>,
    waiting: Waiting,
    /// Some once finished: Ok, or the error
    done: Option<Result<(), String>>,
}

#[derive(Default)]
pub struct Account {
    status: Arc<Mutex<Option<Result<account::Status, String>>>>,
    checking: Arc<Mutex<bool>>,
    run: Option<Arc<Mutex<Run>>>,
    code_tx: Option<Sender<CodeAnswer>>,
    choice_tx: Option<Sender<usize>>,
}

struct WebAsk {
    run: Arc<Mutex<Run>>,
    code_rx: Receiver<CodeAnswer>,
    choice_rx: Receiver<usize>,
}

impl account::Ask for WebAsk {
    fn say(&mut self, line: &str) {
        self.run.lock().unwrap().lines.push(line.to_string());
    }
    fn code(&mut self, p: &CodePrompt) -> anyhow::Result<CodeAnswer> {
        self.run.lock().unwrap().waiting = Waiting::Code(p.clone());
        let r = account::wait_code(&self.code_rx);
        self.run.lock().unwrap().waiting = Waiting::Nothing;
        r
    }
    fn choose(&mut self, title: &str, options: &[String]) -> anyhow::Result<usize> {
        self.run.lock().unwrap().waiting = Waiting::Choice(title.to_string(), options.to_vec());
        let r = self.choice_rx.recv_timeout(account::CODE_TIMEOUT).map_err(|_| anyhow::anyhow!("no choice made: sign in again"));
        self.run.lock().unwrap().waiting = Waiting::Nothing;
        r
    }
}

/// xtool's sign-in as a status line: "ok: xtool signed in as ID, team T, token until D" -> "Team T · Until D"
fn signing_line(s: &str) -> String {
    let Some(rest) = s.strip_prefix("ok: ") else {
        return if s.starts_with("xtool not signed in") { "Not signed in".into() } else { s.split(" (").next().unwrap_or(s).to_string() };
    };
    let mut out = vec![];
    for part in rest.split(" (").next().unwrap_or(rest).split(", ") {
        if let Some(t) = part.strip_prefix("team ") {
            out.push(format!("Team {t}"));
        } else if let Some(d) = part.strip_prefix("token until ") {
            out.push(format!("Until {d}"));
        }
    }
    if rest.contains("a different Apple ID") {
        out.push("Other Apple ID".into());
    }
    out.join(" · ")
}

impl Account {
    /// The status, asking Apple whether the session still works (`live`), on a thread
    pub fn refresh(&self, live: bool) {
        let mut c = self.checking.lock().unwrap();
        if *c {
            return;
        }
        *c = true;
        let (st, chk) = (self.status.clone(), self.checking.clone());
        std::thread::spawn(move || {
            let s = account::status(live).map_err(|e| format!("{e:#}"));
            *st.lock().unwrap() = Some(s);
            *chk.lock().unwrap() = false;
        });
    }

    pub fn view(&mut self) -> Value {
        if self.status.lock().unwrap().is_none() {
            self.refresh(true);
        }
        // a finished, successful sign-in: the status again, the run closes itself
        if let Some(r) = &self.run {
            if matches!(r.lock().unwrap().done, Some(Ok(()))) {
                self.run = None;
                self.code_tx = None;
                self.choice_tx = None;
                self.refresh(false);
            }
        }
        let st = self.status.lock().unwrap().clone();
        let status = match &st {
            None => Value::Null,
            Some(Err(e)) => json!({"error": e}),
            Some(Ok(s)) => {
                let mut v = serde_json::to_value(s).unwrap_or_default();
                v["signing_line"] = json!(signing_line(&s.signing));
                v["signing_ok"] = json!(s.signing.starts_with("ok"));
                v
            }
        };
        let run = self.run.as_ref().map(|r| {
            let g = r.lock().unwrap();
            let waiting = match &g.waiting {
                Waiting::Nothing => Value::Null,
                Waiting::Code(p) => json!({"code": p}),
                Waiting::Choice(t, o) => json!({"choice": {"title": t, "options": o}}),
            };
            json!({"last": g.lines.last(), "waiting": waiting, "done": g.done.as_ref().map(|d| d.is_ok()), "error": g.done.as_ref().and_then(|d| d.as_ref().err())})
        });
        json!({
            "status": status,
            "checking": *self.checking.lock().unwrap(),
            "run": run,
            "apple_id": account::load_meta().map(|m| m.apple_id).unwrap_or_default(),
        })
    }

    /// Starts a sign-in. `password` is taken (wiped here once the thread has its copy moved in).
    pub fn login(&mut self, apple_id: &str, password: &mut String, signing: bool, signing_only: bool, remember: Option<bool>) -> Result<(), String> {
        if self.run.as_ref().is_some_and(|r| r.lock().unwrap().done.is_none()) {
            return Err("a sign-in is already running".into());
        }
        let id = apple_id.trim().to_string();
        if id.is_empty() || password.is_empty() {
            return Err("Apple ID and password".into());
        }
        let run = Arc::new(Mutex::new(Run::default()));
        let (code_tx, code_rx) = channel();
        let (choice_tx, choice_rx) = channel();
        self.code_tx = Some(code_tx);
        self.choice_tx = Some(choice_tx);
        self.run = Some(run.clone());
        let mut pw = std::mem::take(password);
        let mut ask = WebAsk { run: run.clone(), code_rx, choice_rx };
        let st = self.status.clone();
        std::thread::spawn(move || {
            let r = if signing_only { account::login_signing(&id, &mut pw, &mut ask).map(|_| None) } else { account::login(&id, &mut pw, signing, remember, &mut ask).map(Some) };
            wipe(&mut pw);
            let mut g = run.lock().unwrap();
            g.done = Some(match r {
                Ok(s) => {
                    if let Some(s) = s {
                        *st.lock().unwrap() = Some(Ok(s));
                    }
                    Ok(())
                }
                Err(e) => Err(format!("{e:#}")),
            });
        });
        Ok(())
    }

    pub fn code(&self, b: &Value) -> Result<(), String> {
        let tx = self.code_tx.as_ref().ok_or("no sign-in is waiting for a code")?;
        let a = if let Some(c) = b["code"].as_str() {
            CodeAnswer::Code(c.trim().to_string())
        } else if let Some(id) = b["sms"].as_u64() {
            CodeAnswer::Sms(id)
        } else {
            return Err("code or sms".into());
        };
        tx.send(a).map_err(|_| "the sign-in ended".to_string())
    }

    pub fn choose(&self, i: usize) -> Result<(), String> {
        self.choice_tx.as_ref().ok_or("no sign-in is waiting for a choice")?.send(i).map_err(|_| "the sign-in ended".to_string())
    }

    /// Closes a finished (failed) run
    pub fn dismiss(&mut self) {
        if self.run.as_ref().is_some_and(|r| r.lock().unwrap().done.is_some()) {
            self.run = None;
            self.code_tx = None;
            self.choice_tx = None;
        }
    }

    /// Renewal off: the kept password forgotten (on needs a sign-in with `remember`)
    pub fn renew_off(&mut self) -> Result<(), String> {
        account::set_renew(false).map_err(|e| format!("{e:#}"))?;
        self.refresh(false);
        Ok(())
    }

    pub fn logout(&mut self) -> Result<(), String> {
        account::logout().map_err(|e| format!("{e:#}"))?;
        *self.status.lock().unwrap() = None;
        self.refresh(false);
        Ok(())
    }
}

/// Overwrites a secret's bytes before the String is dropped
pub fn wipe(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}
