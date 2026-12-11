//! Who holds a device and who waits for one (docs/LIMITS.md, "Holders and the queue").
//!
//! State: <run dir>/x86sim-limits/queue.json, read and written under the limits lock (crate::limits), so it is one
//! queue for every checkout of this user, as the device count is.
//! - A *hold* names a device's holder: an MCP session (its process), the hub (a person), a pool (a free member, a
//!   reset under way). A hold has a lease: each tool call on the device renews it (the hub: while its screen is
//!   watched), and a holder that will not need the device for a while *parks* it. A parked device stays with its
//!   holder, running and as it was left, until someone waits for room: then it is the first to go. A lease that ran
//!   out, or a holder process that is gone, is as good as parked. Nothing else is ever taken from a holder.
//! - A *waiter* is a boot (a device slot under X86SIM_MAX_DEVICES) or a pool take (a free member of that pool) that
//!   found no room. Room goes to waiters in one order at both levels: the group that holds the fewest devices first,
//!   then by priority within the group, then by arrival. A boot that comes later, waiting or not, does not pass them.
//! - Groups and priorities: X86SIM_GROUP names the processes that work together (default: each holder is its own),
//!   X86SIM_PRIORITY or a call's own `priority` ranks them among themselves (background | normal | high). A priority
//!   never moves one group ahead of another, so calling oneself important only matters to one's own team.
use crate::limits::{now, proc_start, state_dir, Lock};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub const PRIORITIES: [&str; 3] = ["background", "normal", "high"];
/// a lease, until the next tool call on the device renews it
pub const DEFAULT_TTL_S: u64 = 1800;
/// a waiter not seen for this long is gone (it looks every 2 s)
const WAITER_STALE_S: f64 = 30.0;

/// Who asks for a device, holds one or waits
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Who {
    /// mcp:<pid>, hub, cli:<pid>, pool:<name>
    pub holder: String,
    /// its process: a hold and a wait end with it (none: a person at the hub, a pool)
    pub pid: Option<i64>,
    /// the start time of `pid` (a reused pid is not the holder)
    pub start: Option<i64>,
    /// those working together (X86SIM_GROUP; default: the holder alone)
    pub group: String,
    /// background | normal | high: the order within a group
    pub priority: String,
}

impl Who {
    /// This process, with the group and priority of its environment
    pub fn me(kind: &str) -> Who {
        let pid = std::process::id() as i64;
        let holder = format!("{kind}:{pid}");
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Who {
            group: env("X86SIM_GROUP").unwrap_or_else(|| holder.clone()),
            priority: env("X86SIM_PRIORITY").filter(|p| PRIORITIES.contains(&p.as_str())).unwrap_or_else(|| "normal".into()),
            holder,
            pid: Some(pid),
            start: proc_start(pid),
        }
    }

    /// A person at the hub: no process, never gone
    pub fn hub() -> Who {
        Who { holder: "hub".into(), group: "hub".into(), priority: "normal".into(), ..Default::default() }
    }

    /// A pool, for its free members and its resets: the last in line
    pub fn pool(name: &str, pid: Option<i64>) -> Who {
        let holder = format!("pool:{name}");
        Who { group: holder.clone(), holder, pid, start: pid.and_then(proc_start), priority: "background".into() }
    }

    /// With a call's own priority (None: as it is)
    pub fn priority(mut self, p: Option<&str>) -> Result<Who> {
        if let Some(p) = p.filter(|p| !p.is_empty()) {
            anyhow::ensure!(PRIORITIES.contains(&p), "priority: one of {}", PRIORITIES.join(", "));
            self.priority = p.to_string();
        }
        Ok(self)
    }

    fn rank(&self) -> usize {
        PRIORITIES.iter().position(|p| *p == self.priority).unwrap_or(1)
    }

    fn alive(&self) -> bool {
        self.pid.is_none_or(|p| self.start.is_some() && proc_start(p) == self.start)
    }

    /// A background ask takes free room only: nothing is stopped for it
    pub fn may_reclaim(&self) -> bool {
        self.rank() > 0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Hold {
    #[serde(flatten)]
    pub who: Who,
    /// held since (unix seconds)
    pub t: f64,
    /// the lease: this long after each use (seconds; 0: no lease)
    pub ttl: f64,
    /// the lease's end (unix seconds; 0: none)
    pub expires: f64,
    /// parked since (unix seconds)
    pub parked: Option<f64>,
    /// never given to a waiter, parked or not (the hub's Keep)
    pub keep: bool,
    /// the pool it is a member of ("": none)
    pub pool: String,
}

impl Hold {
    pub fn new(who: Who, ttl_s: u64) -> Hold {
        let t = now();
        let ttl = if ttl_s == 0 { DEFAULT_TTL_S } else { ttl_s } as f64;
        Hold { who, t, ttl, expires: t + ttl, ..Default::default() }
    }

    /// A pool's free member: parked from the start, nobody's
    pub fn free_member(pool: &str) -> Hold {
        Hold { who: Who::pool(pool, None), t: now(), parked: Some(now()), pool: pool.into(), ..Default::default() }
    }

    fn lapsed(&self, t: f64) -> bool {
        self.parked.is_some() || !self.who.alive() || (self.expires > 0.0 && t > self.expires)
    }

    /// Its room may go to a waiter
    pub fn yields(&self, t: f64) -> bool {
        !self.keep && self.lapsed(t)
    }

    /// It keeps a device slot while the device is off (a restart, a reset, a crash it will start again from)
    pub fn slot(&self, t: f64) -> bool {
        !self.lapsed(t)
    }

    /// kept | parked | held
    pub fn state(&self, t: f64) -> &'static str {
        match (self.keep, self.lapsed(t)) {
            (true, _) => "kept",
            (_, true) => "parked",
            _ => "held",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct Waiter {
    #[serde(flatten)]
    pub who: Who,
    /// the devices it waits to boot, together (real paths; none: any free device of `pool`)
    pub devices: Vec<String>,
    /// the pool it waits in (its state file without ".json"; "": the host's device limit)
    pub pool: String,
    /// waiting since (unix seconds)
    pub t: f64,
    /// last seen (unix seconds)
    pub seen: f64,
    /// moved to the front (the hub, `x86sim limits front`)
    pub front: bool,
    /// told to give up (the hub, `x86sim limits cancel`)
    pub cancelled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    /// by device (real path)
    #[serde(default)]
    pub holds: BTreeMap<String, Hold>,
    /// by ticket
    #[serde(default)]
    pub waiters: BTreeMap<String, Waiter>,
}

impl Queue {
    /// The queue without the waiters that are gone. Under the lock.
    pub(crate) fn read(d: &Path) -> Queue {
        let mut q: Queue = std::fs::read(d.join("queue.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let t = now();
        q.waiters.retain(|_, w| w.who.alive() && t - w.seen <= WAITER_STALE_S);
        // (a deleted device's hold goes; a pool's erase removes the folder of one it keeps the slot of for a moment)
        q.holds.retain(|d, h| h.slot(t) || Path::new(d).exists());
        q
    }

    pub(crate) fn write(&self, d: &Path) -> Result<()> {
        let p = d.join("queue.json");
        let tmp = d.join("queue.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?).and_then(|_| std::fs::rename(&tmp, &p)).with_context(|| p.display().to_string())
    }

    /// The waiters of `pool` ("": the host's device slots) in the order room goes to them, `me` (a waiter that is
    /// not in the queue yet) among them: each next place goes to the group holding the fewest devices (those in
    /// `counted` and those just given in this order), an older group first among equals, then by priority and arrival
    /// within the group. Tickets; `me` is "".
    pub fn order(&self, pool: &str, counted: &[String], me: Option<&Waiter>) -> Vec<String> {
        let mut held: HashMap<&str, usize> = HashMap::new();
        for h in counted.iter().filter_map(|d| self.holds.get(d)) {
            *held.entry(h.who.group.as_str()).or_default() += 1;
        }
        let mut left: Vec<(&str, &Waiter)> = self.waiters.iter().filter(|(_, w)| w.pool == pool).map(|(k, w)| (k.as_str(), w)).chain(me.map(|w| ("", w))).collect();
        let mut out = vec![];
        while !left.is_empty() {
            let oldest = |g: &str| left.iter().filter(|w| w.1.who.group == g).map(|w| w.1.t).fold(f64::MAX, f64::min);
            let key = |w: &(&str, &Waiter)| (!w.1.front, held.get(w.1.who.group.as_str()).copied().unwrap_or(0), oldest(&w.1.who.group), w.1.who.group.clone(), 2 - w.1.who.rank(), w.1.t);
            let i = (0..left.len()).min_by(|a, b| key(&left[*a]).partial_cmp(&key(&left[*b])).unwrap_or(std::cmp::Ordering::Equal)).unwrap_or(0);
            let (k, w) = left.remove(i);
            *held.entry(w.who.group.as_str()).or_default() += w.devices.len().max(1);
            out.push(k.to_string());
        }
        out
    }

    /// Those ahead of `ticket` (a waiter in the queue, or `me` when it is not there yet) in `pool`
    pub fn ahead(&self, pool: &str, counted: &[String], ticket: &str, me: &Waiter) -> Vec<&Waiter> {
        let known = self.waiters.contains_key(ticket);
        let order = self.order(pool, counted, (!known).then_some(me));
        let mine = if known { ticket } else { "" };
        order.iter().take_while(|k| *k != mine).filter_map(|k| self.waiters.get(k)).collect()
    }
}

/// The queue under the limits lock: `f` reads and changes it; it is saved when it changed.
pub fn with<T>(f: impl FnOnce(&mut Queue) -> T) -> Result<T> {
    let d = state_dir();
    let _l = Lock::take(&d)?;
    let mut q = Queue::read(&d);
    let before = serde_json::to_string(&q)?;
    let r = f(&mut q);
    if serde_json::to_string(&q)? != before {
        q.write(&d)?;
    }
    Ok(r)
}

/// A waiter's place in the queue: gone when dropped
pub struct Ticket(pub String);

impl Ticket {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Ticket {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Ticket(format!("{}.{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = with(|q| q.waiters.remove(&self.0));
    }
}

fn key(device: &Path) -> String {
    crate::devlife::realpath(device).display().to_string()
}

/// `device` is held by `hold` from now on
pub fn hold(device: &Path, hold: Hold) -> Result<()> {
    with(|q| q.holds.insert(key(device), hold)).map(|_| ())
}

/// The hold of `device` ends (only `pid`'s when given). Its holder, if it had one.
pub fn release(device: &Path, pid: Option<i64>) -> Result<Option<Hold>> {
    let k = key(device);
    with(|q| if q.holds.get(&k).is_some_and(|h| pid.is_none_or(|p| h.who.pid == Some(p))) { q.holds.remove(&k) } else { None })
}

/// `device` is being stopped: its hold ends, unless this process is its holder (it says so itself: `release`)
pub fn stopped(device: &Path) -> Result<()> {
    let (k, me) = (key(device), std::process::id() as i64);
    with(|q| q.holds.retain(|d, h| *d != k || h.who.pid == Some(me)))
}

/// A device `who` started from off is its own from now on. One of a pool, or one that someone holds, stays theirs:
/// false.
pub fn started(device: &Path, who: Who) -> Result<bool> {
    let k = key(device);
    with(|q| {
        let t = now();
        let free = q.holds.get(&k).is_none_or(|h| h.pool.is_empty() && h.yields(t));
        if free {
            q.holds.insert(k, Hold::new(who, 0));
        }
        free
    })
}

/// The hub's device is being watched: its lease starts again (one its holder parked stays parked)
pub fn watched(device: &Path) -> Result<()> {
    let k = key(device);
    with(|q| {
        if let Some(h) = q.holds.get_mut(&k).filter(|h| h.who.holder == "hub" && h.ttl > 0.0) {
            let t = now();
            if h.expires - t < h.ttl - 30.0 {
                h.expires = t + h.ttl;
            }
        }
    })
}

pub fn get(device: &Path) -> Option<Hold> {
    let k = key(device);
    with(|q| q.holds.get(&k).cloned()).ok().flatten()
}

/// A use of `device` by `pid`: its lease starts again and it is no longer parked. False: it is not `pid`'s (any more).
pub fn touch(device: &Path, pid: i64) -> Result<bool> {
    let k = key(device);
    with(|q| match q.holds.get_mut(&k).filter(|h| h.who.pid == Some(pid) && h.who.alive()) {
        Some(h) => {
            let t = now();
            // a lease is not written again for every call of a burst
            if h.parked.is_some() || h.ttl > 0.0 && h.expires - t < h.ttl - 5.0 {
                h.parked = None;
                h.expires = if h.ttl > 0.0 { t + h.ttl } else { 0.0 };
            }
            true
        }
        None => false,
    })
}

/// Parks `device` (true) or takes it back (false): only `pid`'s hold when given (the owner: anyone's). Err: no hold.
pub fn park(device: &Path, pid: Option<i64>, on: bool) -> Result<Hold> {
    change(device, pid, |h| {
        let t = now();
        h.parked = on.then_some(t);
        if !on && h.ttl > 0.0 {
            h.expires = t + h.ttl;
        }
    })
}

/// Keep: `device` is never given to a waiter (off: as any other again)
pub fn keep(device: &Path, on: bool) -> Result<Hold> {
    change(device, None, |h| h.keep = on)
}

/// A new lease of `ttl_s` for `device` (0: the default)
pub fn renew(device: &Path, ttl_s: u64) -> Result<Hold> {
    change(device, None, |h| {
        h.ttl = if ttl_s == 0 { DEFAULT_TTL_S } else { ttl_s } as f64;
        h.expires = now() + h.ttl;
        h.parked = None;
    })
}

fn change(device: &Path, pid: Option<i64>, f: impl FnOnce(&mut Hold)) -> Result<Hold> {
    let k = key(device);
    let name = device.file_name().unwrap_or_default().to_string_lossy().replace("device-a64-", "");
    with(|q| match q.holds.get_mut(&k) {
        Some(h) if pid.is_none_or(|p| h.who.pid == Some(p)) => {
            f(h);
            Ok(h.clone())
        }
        Some(h) => anyhow::bail!("{name} is held by {}", h.who.holder),
        None => anyhow::bail!("{name} has no holder (a device started from a terminal is never taken for a waiter)"),
    })?
}

/// A waiter moved to the front (`front`), or told to give up
pub fn steer(ticket: &str, front: bool) -> Result<()> {
    with(|q| match q.waiters.get_mut(ticket) {
        Some(w) if front => Ok(w.front = true),
        Some(w) => Ok(w.cancelled = true),
        None => anyhow::bail!("no waiter {ticket} (it got its device, or gave up)"),
    })?
}

/// A take's turn in a pool's queue (`pool`: its state file without ".json"): how many are ahead of `ticket`, which
/// waits there from now on as `who`. None: it was told to give up.
pub fn pool_wait(pool: &str, ticket: &str, who: &Who) -> Result<Option<usize>> {
    with(|q| {
        if q.waiters.get(ticket).is_some_and(|w| w.cancelled) {
            q.waiters.remove(ticket);
            return None;
        }
        let t = now();
        let me = Waiter { who: who.clone(), pool: pool.into(), t, seen: t, ..Default::default() };
        q.waiters.entry(ticket.into()).or_insert_with(|| me.clone()).seen = t;
        let counted: Vec<String> = q.holds.keys().cloned().collect();
        Some(q.ahead(pool, &counted, ticket, &me).len())
    })
}

/// A device someone holds, as `x86sim limits` shows it
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct Held {
    pub phone: String,
    pub holder: String,
    pub group: String,
    pub priority: String,
    /// held | parked (a waiter may have its room) | kept (never given to a waiter)
    pub state: String,
    /// why it is parked: asked (its holder parked it) | lease (its lease ran out) | gone (its holder ended) | pool (a
    /// pool's free member)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub parked_why: String,
    /// the time left on its lease (none: no lease)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pool: String,
    pub running: bool,
    /// the device's folder
    pub path: String,
}

/// One that waits, as `x86sim limits` shows it
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct Waiting {
    /// its ticket (`x86sim limits front|cancel`)
    pub id: String,
    /// its place among those waiting for the same thing (1: next)
    pub place: usize,
    pub holder: String,
    pub group: String,
    pub priority: String,
    /// the devices it waits to boot (none: any free device of `pool`)
    pub phones: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pool: String,
    pub waited_ms: i64,
    pub front: bool,
}

fn short(path: &str) -> String {
    Path::new(path).file_name().unwrap_or_default().to_string_lossy().replace("device-a64-", "")
}

/// The holders and the waiters, for a status (`run`: the running devices, `counted`: those counted)
pub(crate) fn view(q: &Queue, run: &BTreeMap<String, u32>, counted: &[String]) -> (Vec<Held>, Vec<Waiting>) {
    let t = now();
    let held = q
        .holds
        .iter()
        .filter(|(d, h)| run.contains_key(*d) || h.slot(t))
        .map(|(d, h)| Held {
            phone: short(d),
            holder: h.who.holder.clone(),
            group: h.who.group.clone(),
            priority: h.who.priority.clone(),
            state: h.state(t).into(),
            parked_why: match () {
                _ if !h.lapsed(t) => "",
                _ if h.who.holder.starts_with("pool:") && h.who.pid.is_none() => "pool",
                _ if !h.who.alive() => "gone",
                _ if h.parked.is_some() => "asked",
                _ => "lease",
            }
            .into(),
            expires_in_ms: (h.expires > 0.0 && h.parked.is_none()).then(|| ((h.expires - t) * 1000.0) as i64),
            pool: h.pool.clone(),
            running: run.contains_key(d),
            path: d.clone(),
        })
        .collect();
    let mut pools: Vec<&str> = q.waiters.values().map(|w| w.pool.as_str()).collect();
    pools.sort();
    pools.dedup();
    let mut waiting = vec![];
    for p in pools {
        for (i, k) in q.order(p, counted, None).iter().enumerate() {
            let w = &q.waiters[k];
            waiting.push(Waiting {
                id: k.clone(),
                place: i + 1,
                holder: w.who.holder.clone(),
                group: w.who.group.clone(),
                priority: w.who.priority.clone(),
                phones: w.devices.iter().map(|d| short(d)).collect(),
                pool: short(&w.pool),
                waited_ms: ((t - w.t) * 1000.0) as i64,
                front: w.front,
            });
        }
    }
    (held, waiting)
}

/// How many wait now (for a holder's hint), without those of `pid` itself
pub fn waiting_for_room(pid: i64) -> usize {
    with(|q| q.waiters.values().filter(|w| w.who.pid != Some(pid) && !w.cancelled).count()).unwrap_or(0)
}

/// The devices `pid` holds (real path, parked)
pub fn held_by(pid: i64) -> Vec<(String, bool)> {
    let t = now();
    with(|q| q.holds.iter().filter(|(_, h)| h.who.pid == Some(pid)).map(|(d, h)| (d.clone(), h.lapsed(t))).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(holder: &str, group: &str, priority: &str) -> Who {
        Who { holder: holder.into(), group: group.into(), priority: priority.into(), ..Default::default() }
    }

    fn waiter(q: &mut Queue, ticket: &str, group: &str, priority: &str, t: f64) {
        q.waiters.insert(ticket.into(), Waiter { who: who(ticket, group, priority), devices: vec![format!("/d/{ticket}")], t, seen: t, ..Default::default() });
    }

    #[test]
    fn the_group_with_fewer_devices_goes_first() {
        let mut q = Queue::default();
        q.holds.insert("/d/a1".into(), Hold { who: who("a", "a", "normal"), ..Default::default() });
        waiter(&mut q, "a2", "a", "high", 1.0);
        waiter(&mut q, "b1", "b", "background", 2.0);
        waiter(&mut q, "b2", "b", "normal", 3.0);
        // b holds nothing: its first place comes before a's, whatever a calls itself; then both hold one
        assert_eq!(q.order("", &["/d/a1".into()], None), ["b2", "a2", "b1"]);
        // without a's device counted, the older group starts and the places alternate
        assert_eq!(q.order("", &[], None), ["a2", "b2", "b1"]);
    }

    #[test]
    fn priority_orders_a_group_only() {
        let mut q = Queue::default();
        waiter(&mut q, "a1", "a", "background", 1.0);
        waiter(&mut q, "b1", "b", "high", 2.0);
        waiter(&mut q, "a2", "a", "high", 3.0);
        waiter(&mut q, "a3", "a", "normal", 4.0);
        // b's high does not pass a (older, equal share); within a: high, normal, background
        assert_eq!(q.order("", &[], None), ["a2", "b1", "a3", "a1"]);
        q.waiters.get_mut("a1").unwrap().front = true;
        assert_eq!(q.order("", &[], None)[0], "a1");
    }

    #[test]
    fn ahead_of_one_not_yet_waiting() {
        let mut q = Queue::default();
        waiter(&mut q, "a1", "a", "normal", 1.0);
        let me = Waiter { who: who("c", "c", "high"), t: 9.0, ..Default::default() };
        assert_eq!(q.ahead("", &[], "none", &me).len(), 1);
        assert_eq!(q.ahead("", &[], "a1", &me).len(), 0);
        // another pool's waiters are another queue
        assert_eq!(q.ahead("/p/pool", &[], "none", &me).len(), 0);
    }

    #[test]
    fn hold_states() {
        let t = now();
        let mut h = Hold::new(who("x", "x", "normal"), 60);
        assert!(h.slot(t) && !h.yields(t) && h.state(t) == "held");
        h.parked = Some(t);
        assert!(!h.slot(t) && h.yields(t) && h.state(t) == "parked");
        h.keep = true;
        assert!(!h.yields(t) && h.state(t) == "kept");
        let mut h = Hold::new(who("x", "x", "normal"), 60);
        assert!(h.yields(t + 61.0), "a lease that ran out parks it");
        // a holder process that is gone
        h.who.pid = Some(i32::MAX as i64);
        h.who.start = Some(1);
        assert!(h.yields(t));
        assert!(Hold::free_member("pool").yields(t));
    }
}
