//! The devices this MCP session holds (x86sim_core::queue, docs/LIMITS.md): a call on one renews its lease and takes
//! it back when it was parked; one whose room went to a waiter meanwhile says so, once; and while others wait for a
//! device, a holder's answers say that too.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use x86sim_core::queue::{self, Hold, Who};

/// device folder (real path) -> (lease last renewed, parked)
static MINE: LazyLock<Mutex<HashMap<PathBuf, (Instant, bool)>>> = LazyLock::new(Default::default);

fn me() -> i64 {
    std::process::id() as i64
}

fn real(dir: &Path) -> PathBuf {
    x86sim_core::devlife::realpath(dir)
}

/// This session in the queue, at a call's `priority`
pub fn who(a: &serde_json::Value) -> anyhow::Result<Who> {
    Who::me("mcp").priority(a["priority"].as_str())
}

/// `dir` is this session's from now on (a pool lease, a device it started)
pub fn took(dir: &Path) {
    MINE.lock().unwrap().insert(real(dir), (Instant::now(), false));
}

pub fn gave(dir: &Path) {
    MINE.lock().unwrap().remove(&real(dir));
    let _ = queue::release(dir, Some(me()));
}

/// A device this session started from off is its own (one of a pool, or someone's, stays theirs)
pub fn started(dir: &Path, who: Who) -> anyhow::Result<()> {
    if queue::started(dir, who)? {
        took(dir);
    }
    Ok(())
}

/// Parks a device of this session (false: takes it back)
pub fn park(dir: &Path, on: bool) -> anyhow::Result<Hold> {
    let h = queue::park(dir, Some(me()), on)?;
    MINE.lock().unwrap().insert(real(dir), (Instant::now(), on));
    Ok(h)
}

pub fn holds_any() -> bool {
    !MINE.lock().unwrap().is_empty()
}

/// Before a call on `dir`: a use of a device this session holds renews its lease and takes it back when parked.
/// Err: it was this session's and is not any more.
pub fn used(dir: &Path, name: &str) -> anyhow::Result<()> {
    let dir = real(dir);
    let mut m = MINE.lock().unwrap();
    let Some((last, parked)) = m.get_mut(&dir) else { return Ok(()) };
    if !*parked && last.elapsed() < Duration::from_secs(5) {
        return Ok(());
    }
    if queue::touch(&dir, me())? {
        (*last, *parked) = (Instant::now(), false);
        return Ok(());
    }
    m.remove(&dir);
    let now = queue::get(&dir).map(|h| format!(", now {}'s", h.who.holder)).unwrap_or_default();
    anyhow::bail!("{name} is no longer this session's: it was parked (or its lease ran out) and its room went to one that waited{now}. Take one again: phone_take or sim_start, with wait_s to wait in the queue.")
}

/// For an answer while this session holds devices and others wait for one (at most once a minute)
pub fn hint() -> Option<String> {
    static CHECKED: Mutex<Option<Instant>> = Mutex::new(None);
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let recent = |m: &Mutex<Option<Instant>>, s: u64| m.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(s));
    let held: Vec<String> = MINE.lock().unwrap().iter().filter(|(_, v)| !v.1).map(|(d, _)| d.file_name().unwrap_or_default().to_string_lossy().replace("device-a64-", "")).collect();
    if held.is_empty() || recent(&SAID, 60) || recent(&CHECKED, 10) {
        return None;
    }
    *CHECKED.lock().unwrap() = Some(Instant::now());
    let n = queue::waiting_for_room(me());
    if n == 0 {
        return None;
    }
    *SAID.lock().unwrap() = Some(Instant::now());
    Some(format!(
        "x86sim: {n} waiting for a device, and this session holds {}. phone_park one you will not need for a while (it stays yours, running and as it is, unless its room is needed); phone_release or sim_stop one you are done with.",
        held.join(", ")
    ))
}
