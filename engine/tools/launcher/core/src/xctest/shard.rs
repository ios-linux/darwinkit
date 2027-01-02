//! One test run spread over several devices (x86sim test --shards N / --shard-on PHONE), x86Sim's own (Xcode spreads a
//! run over clones of one device; this over devices that already run, merged into one result):
//!   1. the tests listed once on the first device; whole classes (Swift Testing: top-level suites and free functions)
//!      or whole targets dealt to the devices, the largest first, evening out the tests per device
//!   2. each device runs its share as its own `x86sim test` at the same time (<out>/shard-<k>/console.log)
//!   3. a share whose device died or hung is an infrastructure failure: with --shard-recover N it runs again on a fresh
//!      device (the pool's next one; a named one restarted), up to N times; else its tests are reported not run
//!   4. --shard-rerun-failed N: failed tests run again; one that then passes is flaky (passed, listed in shards.json)
//!   5. one merged result: <out>/results.json, junit.xml, --json / --junit / --result-bundle, shards.json
//!
//! Exit 0 every test passed, 1 a test failed or a share could not run, 2 nothing ran. The plan, the run loop and the
//! merge take their runner and devices as arguments (tested with fakes).
use super::args::{strip_args, Args};
use super::device_name as name_of;
use super::model::*;
use super::report::Console;
use crate::exit::fail;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SHARD_OPTS: [&str; 8] = [
    "--shards",
    "--shard-on",
    "--shard-by",
    "--shard-recover",
    "--shard-rerun-failed",
    "--shard-timeout",
    "--shard-pool",
    "--duration-history",
];
const SHARD_FLAGS: [&str; 1] = ["--shard-work-stealing"];
/// a single run's own outputs and device choices: set per share (or merged)
const DROP_WITH_VALUE: [&str; 11] = [
    "--out",
    "--json",
    "--junit",
    "--result-bundle",
    "--result-stream",
    "--also-on",
    "--max-concurrent-destinations",
    "--xcodebuild",
    "--enumeration-format",
    "--enumeration-style",
    "--enumeration-output",
];
const DROP: [&str; 4] = ["--serial-destinations", "--enumerate-tests", "--quiet", "--verbose"];

/// What is dealt to devices: a class (Target/Class), a free function, or a whole target
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub key: String,
    pub tests: Vec<String>,
}

/// Enumerated identifiers (Target/Class/test(), Target/Suite/Inner/test(), Target/f()) as units, in first-seen order
pub fn units_of(ids: &[String], by_target: bool) -> Vec<Unit> {
    let mut units: indexmap::IndexMap<String, Unit> = indexmap::IndexMap::new();
    for i in ids {
        let p: Vec<&str> = i.split('/').collect();
        let key = if by_target || p.len() < 3 { p[0].to_string() } else { p[..2].join("/") };
        let key = if p.len() == 2 && !by_target { i.clone() } else { key }; // (a free function: a unit of its own)
        units.entry(key.clone()).or_insert(Unit { key, tests: vec![] }).tests.push(i.clone());
    }
    units.into_values().collect()
}

/// Units over n shares, the largest first onto the share with the fewest tests; empty shares dropped
pub fn plan(units: &[Unit], n: usize) -> Vec<Vec<Unit>> {
    let mut shares: Vec<Vec<Unit>> = vec![vec![]; n.max(1)];
    let mut load = vec![0usize; shares.len()];
    let mut sorted: Vec<&Unit> = units.iter().collect();
    sorted.sort_by_key(|u| std::cmp::Reverse(u.tests.len()));
    for u in sorted {
        let k = (0..shares.len()).min_by_key(|j| (load[*j], *j)).unwrap();
        shares[k].push(u.clone());
        load[k] += u.tests.len();
    }
    shares.into_iter().filter(|s| !s.is_empty()).collect()
}

/// Historical test/unit durations used to drive duration-weighted LPT scheduling and work-stealing.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DurationHistory {
    /// Observed duration in seconds keyed by unit key (`Target/Class`, `Target`) or test id.
    #[serde(default)]
    pub durations_s: std::collections::HashMap<String, f64>,
    /// Fallback duration (seconds) per test when no historical observation exists.
    #[serde(default = "default_per_test_s")]
    pub default_per_test_s: f64,
}

fn default_per_test_s() -> f64 {
    1.0
}

impl Default for DurationHistory {
    fn default() -> Self {
        Self {
            durations_s: std::collections::HashMap::new(),
            default_per_test_s: default_per_test_s(),
        }
    }
}

impl DurationHistory {
    pub fn with_default(default_per_test_s: f64) -> Self {
        Self {
            durations_s: std::collections::HashMap::new(),
            default_per_test_s: default_per_test_s.max(0.01),
        }
    }

    /// Builds a [`DurationHistory`] from an existing `results.json` [`Summary`].
    pub fn from_summary(sum: &Summary) -> Self {
        let mut durations_s: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        for t in &sum.targets {
            let mut target_total = 0.0f64;
            for test in &t.tests {
                let d = test.duration.unwrap_or(0.0).max(0.001);
                let full_id = format!("{}/{}", t.name, test.identifier);
                let cls_key = format!("{}/{}", t.name, test.short_class());
                durations_s.insert(full_id, d);
                *durations_s.entry(cls_key).or_insert(0.0) += d;
                target_total += d;
            }
            if target_total > 0.0 {
                *durations_s.entry(t.name.clone()).or_insert(0.0) += target_total;
            } else if t.duration > 0.0 {
                durations_s.insert(t.name.clone(), t.duration);
            }
        }
        Self { durations_s, default_per_test_s: default_per_test_s() }
    }

    /// Loads duration history from a `results.json` Summary, a `shards.json` report
    /// (`unit_durations_s`), a `{ "durations_s": ... }` document, or a flat `{ "key": seconds }` map.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        if let Ok(sum) = serde_json::from_slice::<Summary>(&raw) {
            if !sum.targets.is_empty() {
                return Ok(Self::from_summary(&sum));
            }
        }
        let v: Value = serde_json::from_slice(&raw)?;
        if let Some(obj) = v.get("unit_durations_s").or_else(|| v.get("durations_s")).and_then(Value::as_object) {
            let mut h = Self::default();
            if let Some(d) = v.get("default_per_test_s").and_then(Value::as_f64) {
                h.default_per_test_s = d.max(0.01);
            }
            for (k, val) in obj {
                if let Some(secs) = val.as_f64().filter(|x| x.is_finite() && *x > 0.0) {
                    h.durations_s.insert(k.clone(), secs);
                }
            }
            return Ok(h);
        }
        if let Some(obj) = v.as_object() {
            let mut h = Self::default();
            for (k, val) in obj {
                if let Some(secs) = val.as_f64().filter(|x| x.is_finite() && *x > 0.0) {
                    h.durations_s.insert(k.clone(), secs);
                }
            }
            return Ok(h);
        }
        anyhow::bail!("duration history at {} must be a JSON object or results.json", path.display());
    }

    /// Estimates wall-clock runtime (seconds) for a [`Unit`].
    pub fn estimate_unit(&self, u: &Unit) -> f64 {
        let mut known_sum = 0.0f64;
        let mut known_count = 0usize;
        for id in &u.tests {
            let norm = id.trim_end_matches("()");
            if let Some(&d) = self.durations_s.get(id).or_else(|| self.durations_s.get(norm)) {
                known_sum += d.max(0.001);
                known_count += 1;
            }
        }
        if known_count > 0 {
            let missing = u.tests.len().saturating_sub(known_count) as f64;
            return (known_sum + missing * self.default_per_test_s).max(0.001);
        }
        if let Some(&d) = self.durations_s.get(&u.key) {
            return d.max(0.001);
        }
        (u.tests.len().max(1) as f64 * self.default_per_test_s).max(0.001)
    }
}

/// Duration-weighted Longest Processing Time first (LPT) shard planner: assigns heaviest units first
/// to the shard with the lowest estimated total duration (seconds), dropping empty shards.
pub fn plan_weighted(units: &[Unit], n: usize, history: &DurationHistory) -> Vec<Vec<Unit>> {
    let mut shares: Vec<Vec<Unit>> = vec![vec![]; n.max(1)];
    let mut load = vec![0.0f64; shares.len()];
    let mut sorted: Vec<(&Unit, f64)> = units.iter().map(|u| (u, history.estimate_unit(u))).collect();
    sorted.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.0.tests.len().cmp(&a.0.tests.len()))
            .then_with(|| a.0.key.cmp(&b.0.key))
    });
    for (u, weight) in sorted {
        let k = (0..shares.len())
            .min_by(|a, b| load[*a].total_cmp(&load[*b]).then_with(|| a.cmp(b)))
            .unwrap();
        shares[k].push(u.clone());
        load[k] += weight;
    }
    shares.into_iter().filter(|s| !s.is_empty()).collect()
}

/// Thread-safe LPT work-stealing queue: workers dynamically pull the heaviest remaining unit as soon
/// as they become idle, eliminating slow-device tail stragglers.
pub struct WorkStealingQueue {
    items: std::sync::Mutex<std::collections::VecDeque<(usize, Unit, f64)>>,
}

impl WorkStealingQueue {
    /// Creates a queue sorted by descending estimated duration (LPT order).
    pub fn new(units: &[Unit], history: &DurationHistory) -> Self {
        let mut weighted: Vec<(usize, Unit, f64)> = units
            .iter()
            .enumerate()
            .map(|(i, u)| (i + 1, u.clone(), history.estimate_unit(u)))
            .collect();
        weighted.sort_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| b.1.tests.len().cmp(&a.1.tests.len()))
                .then_with(|| a.1.key.cmp(&b.1.key))
        });
        Self { items: std::sync::Mutex::new(weighted.into()) }
    }

    pub fn pop_next(&self) -> Option<(usize, Unit, f64)> {
        self.items.lock().unwrap().pop_front()
    }

    pub fn requeue(&self, item: (usize, Unit, f64)) {
        self.items.lock().unwrap().push_front(item);
    }

    pub fn remaining(&self) -> usize {
        self.items.lock().unwrap().len()
    }
}

/// Runs `units` dynamically across `devs` using duration-weighted work stealing. Each worker pulls
/// the next heaviest unit as soon as its previous unit completes; infrastructure failures trigger
/// device replacement and up to `recover` retries per unit.
#[allow(clippy::too_many_arguments)]
pub fn drive_work_stealing(
    runner: &Runner,
    devices: &mut (dyn Devices + Send),
    recover: usize,
    units: &[Unit],
    history: &DurationHistory,
    args_of: &(dyn Fn(&[Unit]) -> Vec<String> + Sync),
    devs: Vec<PathBuf>,
    say: &(dyn Fn(&str) + Sync),
) -> (Vec<Ran>, Vec<Attempt>) {
    let queue = WorkStealingQueue::new(units, history);
    let devices = std::sync::Mutex::new(devices);
    let attempts = std::sync::Mutex::new(vec![]);
    let retry_counts: std::sync::Mutex<std::collections::HashMap<usize, usize>> = std::sync::Mutex::new(Default::default());
    let results: std::sync::Mutex<Vec<Ran>> = std::sync::Mutex::new(vec![]);

    std::thread::scope(|s| {
        let hs: Vec<_> = devs
            .into_iter()
            .map(|initial_dev| {
                let (queue, devices, attempts, retry_counts, results) = (&queue, &devices, &attempts, &retry_counts, &results);
                s.spawn(move || {
                    let mut dev = initial_dev;
                    while let Some((unit_id, unit, est_s)) = queue.pop_next() {
                        let attempt = {
                            let mut map = retry_counts.lock().unwrap();
                            let entry = map.entry(unit_id).or_insert(0);
                            *entry += 1;
                            *entry
                        };
                        let args = args_of(std::slice::from_ref(&unit));
                        let t0 = Instant::now();
                        let (sum, status) = runner(unit_id, attempt, &dev, &args);
                        let infra = match status {
                            "timeout" => Some("hung: ran past the share's time limit".to_string()),
                            "device-stopped" => Some("the device stopped during the share".into()),
                            _ if !devices.lock().unwrap().alive(&dev) => Some("the device stopped during the share".into()),
                            _ if sum.is_none() => Some(format!("no result from the share ({status})")),
                            _ => None,
                        };
                        attempts.lock().unwrap().push(Attempt {
                            share: unit_id,
                            attempt,
                            device: dev.display().to_string(),
                            status: status.into(),
                            infra: infra.clone(),
                            tests: unit.tests.len(),
                            duration: super::round(t0.elapsed().as_secs_f64(), 1),
                            counts: sum.as_ref().map(|s| s.counts.clone()),
                        });
                        if let Some(why) = infra {
                            if attempt > recover {
                                say(&format!(
                                    "work-steal unit {unit_id} ({}) on {}: {why}; not run again (--shard-recover {recover})",
                                    unit.key,
                                    name_of(&dev)
                                ));
                                results.lock().unwrap().push((unit_id, None, dev.clone(), Some(why)));
                                continue;
                            }
                            let replacement = devices.lock().unwrap().replace(&dev);
                            let Some(new_dev) = replacement else {
                                say(&format!(
                                    "work-steal unit {unit_id} ({}) on {}: {why}; no replacement device",
                                    unit.key,
                                    name_of(&dev)
                                ));
                                results.lock().unwrap().push((unit_id, None, dev.clone(), Some(why)));
                                break;
                            };
                            say(&format!(
                                "work-steal unit {unit_id} ({}) on {}: {why}; requeuing onto {} (retry {attempt} of {recover})",
                                unit.key,
                                name_of(&dev),
                                name_of(&new_dev)
                            ));
                            dev = new_dev;
                            queue.requeue((unit_id, unit, est_s));
                        } else {
                            results.lock().unwrap().push((unit_id, sum, dev.clone(), None));
                        }
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    });

    // If all workers exited early (e.g. `replacement == None` on every device), drain any
    // remaining unpopped units from `WorkStealingQueue` into `results` so callers record them
    // cleanly in `not_run` rather than silently dropping them (LOW-5).
    while let Some((unit_id, unit, _)) = queue.pop_next() {
        say(&format!(
            "work-steal unit {unit_id} ({}): not run (no healthy shard devices remaining)",
            unit.key
        ));
        results.lock().unwrap().push((
            unit_id,
            None,
            PathBuf::from("unassigned"),
            Some("no healthy shard devices remaining".into()),
        ));
    }

    let mut out = results.into_inner().unwrap();
    out.sort_by_key(|r| r.0);
    (out, attempts.into_inner().unwrap())
}

/// An enumerated identifier as an --only-testing value (XCTest's tests without Swift's "()")
pub fn selector(id: &str) -> String {
    let mut p: Vec<String> = id.split('/').map(String::from).collect();
    if p.len() == 3 && p[2].ends_with("()") && p[2].starts_with("test") && p[2][..p[2].len() - 2].chars().all(|c| c.is_alphanumeric() || c == '_') {
        let n = p[2].len() - 2;
        p[2].truncate(n);
    }
    p.join("/")
}

fn share_args(share: &[Unit], exact: bool) -> Vec<String> {
    share.iter().flat_map(|u| if exact { u.tests.iter().map(|x| selector(x)).collect::<Vec<_>>() } else { vec![u.key.clone()] }).flat_map(|x| ["--only-testing".to_string(), x]).collect()
}

fn recount(m: &mut Summary) {
    m.counts = Counts::of(m.tests());
    m.result = if !m.targets.is_empty() && m.targets.iter().all(|t| t.result == "passed") { "passed" } else { "failed" }.into();
}

/// Several shares' summaries as one run's: targets of the same name (and configuration) one, their tests in share
/// order; counts again; passed when every target passed
pub fn merge(sums: &[Summary]) -> Option<Summary> {
    let mut m = sums.first()?.clone();
    let mut targets: Vec<Target> = vec![];
    for s in sums {
        for t in &s.targets {
            match targets.iter_mut().find(|c| c.name == t.name && c.configuration == t.configuration) {
                None => {
                    let mut c = t.clone();
                    c.logs = t.log.iter().cloned().collect();
                    targets.push(c);
                }
                Some(c) => {
                    c.tests.extend(t.tests.iter().cloned());
                    c.logs.extend(t.log.iter().cloned());
                    c.duration = c.duration.max(t.duration); // (the shares ran at once)
                    if t.started.is_some_and(|x| c.started.is_none_or(|y| x < y)) {
                        c.started = t.started;
                    }
                    if t.result != "passed" {
                        c.result = "failed".into();
                    }
                    if c.error.is_none() {
                        c.error = t.error.clone();
                    }
                }
            }
        }
    }
    for c in &mut targets {
        if c.error.is_none() && !c.tests.is_empty() && c.tests.iter().all(|x| x.result != "failed") {
            c.result = "passed".into();
        }
    }
    m.targets = targets;
    recount(&mut m);
    m.started_unix = sums.iter().map(|s| s.started_unix).fold(f64::INFINITY, f64::min);
    m.duration = super::round(sums.iter().map(|s| s.started_unix + s.duration).fold(f64::NEG_INFINITY, f64::max) - m.started_unix, 3);
    Some(m)
}

fn failed_ids(m: &Summary) -> Vec<String> {
    m.targets.iter().flat_map(|t| t.tests.iter().filter(|x| x.result == "failed").map(move |x| format!("{}/{}", t.name, x.identifier))).collect()
}

/// A rerun's summary into the merged one: a failed test that passed now is flaky. The flaky tests' ids.
pub fn apply_reruns(m: &mut Summary, rerun: &Summary) -> Vec<String> {
    let passed: std::collections::HashSet<String> = rerun.targets.iter().flat_map(|t| t.tests.iter().filter(|x| x.result == "passed").map(move |x| format!("{}/{}", t.name, x.identifier))).collect();
    let mut flaky = vec![];
    for t in &mut m.targets {
        for x in &mut t.tests {
            let i = format!("{}/{}", t.name, x.identifier);
            if x.result == "failed" && passed.contains(&i) {
                x.flaky_failures = std::mem::take(&mut x.failures);
                x.result = "passed".into();
                x.flaky = true;
                flaky.push(i);
            }
        }
        if !t.tests.is_empty() && t.tests.iter().all(|x| x.result != "failed") && t.error.is_none() {
            t.result = "passed".into();
        }
    }
    recount(m);
    flaky
}

/// The devices the shares run on
pub trait Devices: Sync {
    fn take(&mut self) -> Option<PathBuf>;
    /// a fresh device for one that died (None: none)
    fn replace(&mut self, dev: &Path) -> Option<PathBuf>;
    fn alive(&self, dev: &Path) -> bool;
    fn release(&mut self, dev: &Path);
}

/// The device's launchd_sim is alive
fn device_running(dev: &Path) -> bool {
    crate::devlife::running(&crate::devlife::realpath(dev))
}

/// --shard-on: the devices named; a dead one restarted (x86sim stop / start) to run its share again
struct Named {
    devs: Vec<PathBuf>,
}

impl Devices for Named {
    fn take(&mut self) -> Option<PathBuf> {
        (!self.devs.is_empty()).then(|| self.devs.remove(0))
    }

    fn replace(&mut self, dev: &Path) -> Option<PathBuf> {
        let _ = crate::sim::stop(dev);
        if let Err(e) = crate::sim::start_wait(dev, 600) {
            println!("x86sim start {}: {e:#}", name_of(dev));
            return None;
        }
        // its home screen within 300 s of the start, then a few seconds more for the services it starts
        match crate::pool::wait_home(&crate::instance::load(dev).id, 300) {
            Ok(()) => {
                std::thread::sleep(Duration::from_secs(5));
                Some(dev.into())
            }
            Err(e) => {
                println!("{}: no home screen 300 s after its start ({e:#})", name_of(dev));
                None
            }
        }
    }

    fn alive(&self, dev: &Path) -> bool {
        device_running(dev)
    }

    fn release(&mut self, _: &Path) {}
}

/// --shards N: devices leased from the pool for this process; a dead one given back (reset by a fresh boot)
struct Pool {
    pool: String,
    held: Vec<String>,
}

impl Devices for Pool {
    fn take(&mut self) -> Option<PathBuf> {
        let o = crate::pool::TakeOpts { holder: "x86sim test --shards".into(), holder_pid: Some(std::process::id()), ttl_s: 0, reset: String::new(), wait_s: 600, ..Default::default() };
        let name = match crate::pool::take(&self.pool, &o) {
            Ok(t) => t.phone,
            Err(e) => {
                println!("x86sim pool take: {e:#}");
                return None;
            }
        };
        let dev = super::device_path(&name)?;
        self.held.push(name);
        Some(dev)
    }

    fn replace(&mut self, dev: &Path) -> Option<PathBuf> {
        self.give(dev, Some("restart"));
        self.take()
    }

    fn alive(&self, dev: &Path) -> bool {
        device_running(dev)
    }

    fn release(&mut self, dev: &Path) {
        self.give(dev, None);
    }
}

impl Pool {
    fn give(&mut self, dev: &Path, reset: Option<&str>) {
        let n = name_of(dev);
        if let Some(k) = self.held.iter().position(|h| *h == n) {
            self.held.remove(k);
            let _ = crate::pool::release(&self.pool, &n, reset);
        }
    }
}

/// A share's run: its summary or none, and how it went (ok / timeout / device-stopped / no-result)
pub type Runner<'a> = dyn Fn(usize, usize, &Path, &[String]) -> (Option<Summary>, &'static str) + Sync + 'a;

/// A share's end: (share, summary, device, why it could not run)
pub type Ran = (usize, Option<Summary>, PathBuf, Option<String>);

#[derive(Clone, Debug, serde::Serialize)]
pub struct Attempt {
    pub share: usize,
    pub attempt: usize,
    pub device: String,
    pub status: String,
    pub infra: Option<String>,
    pub tests: usize,
    pub duration: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<Counts>,
}

/// The shares run at once, one per device; an infrastructure failure (the device died, hung, no result) runs the share
/// again on a fresh device, up to recover times. [(share, summary, device, why it could not run)], the attempts.
pub fn drive(
    runner: &Runner,
    devices: &mut (dyn Devices + Send),
    recover: usize,
    shares: &[Vec<Unit>],
    args_of: &(dyn Fn(&[Unit]) -> Vec<String> + Sync),
    devs: Vec<PathBuf>,
    say: &(dyn Fn(&str) + Sync),
) -> (Vec<Ran>, Vec<Attempt>) {
    let devices = std::sync::Mutex::new(devices);
    let attempts = std::sync::Mutex::new(vec![]);
    let out = std::thread::scope(|s| {
        let hs: Vec<_> = shares
            .iter()
            .zip(devs)
            .enumerate()
            .map(|(i, (share, dev))| {
                let (devices, attempts) = (&devices, &attempts);
                s.spawn(move || {
                    let k = i + 1;
                    let args = args_of(share);
                    let mut dev = dev;
                    for attempt in 1.. {
                        let t0 = Instant::now();
                        let (sum, status) = runner(k, attempt, &dev, &args);
                        let infra = match status {
                            "timeout" => Some("hung: ran past the share's time limit".to_string()),
                            "device-stopped" => Some("the device stopped during the share".into()),
                            _ if !devices.lock().unwrap().alive(&dev) => Some("the device stopped during the share".into()),
                            _ if sum.is_none() => Some(format!("no result from the share ({status})")),
                            _ => None,
                        };
                        attempts.lock().unwrap().push(Attempt {
                            share: k,
                            attempt,
                            device: dev.display().to_string(),
                            status: status.into(),
                            infra: infra.clone(),
                            tests: share.iter().map(|u| u.tests.len()).sum(),
                            duration: super::round(t0.elapsed().as_secs_f64(), 1),
                            counts: sum.as_ref().map(|s| s.counts.clone()),
                        });
                        let Some(why) = infra else { return (k, sum, dev, None) };
                        if attempt > recover {
                            say(&format!("shard {k} on {}: {why}; not run again (--shard-recover {recover})", name_of(&dev)));
                            return (k, None, dev, Some(why));
                        }
                        let new = devices.lock().unwrap().replace(&dev);
                        let Some(new) = new else {
                            say(&format!("shard {k} on {}: {why}; no device to run it again on", name_of(&dev)));
                            return (k, None, dev, Some(why));
                        };
                        say(&format!("shard {k} on {}: {why}; running it again on {} (infrastructure retry {attempt} of {recover})", name_of(&dev), name_of(&new)));
                        dev = new;
                    }
                    unreachable!()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    (out, attempts.into_inner().unwrap())
}

/// A share as `x86sim test` in its own process (its own process group, ended when it runs past the limit or its
/// device has been gone for 10 s: a test process on a stopped device never ends by itself)
fn child(base: &[String], out: &Path, timeout: f64, k: usize, attempt: usize, dev: &Path, args: &[String]) -> (Option<Summary>, &'static str) {
    let d = out.join(format!("shard-{k}{}", if attempt > 1 { format!("-retry{}", attempt - 1) } else { String::new() }));
    let _ = std::fs::create_dir_all(&d);
    let js = d.join("summary.json");
    let Ok(log) = std::fs::File::create(d.join("console.log")) else { return (None, "no-result") };
    use std::os::unix::process::CommandExt;
    let mut cmd = crate::aot::tool("ctl");
    cmd.arg("test")
        .args(base)
        .args(args)
        .arg("--out")
        .arg(&d)
        .arg("--json")
        .arg(&js)
        .env("X86SIM_DEVICE", dev)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0);
    let Ok(mut p) = cmd.spawn() else { return (None, "no-result") };
    let end = Instant::now() + Duration::from_secs_f64(timeout);
    let mut gone: Option<Instant> = None;
    let mut status = "ok";
    loop {
        if p.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
        let now = Instant::now();
        if now > end {
            status = "timeout";
        } else if !device_running(dev) {
            if now - *gone.get_or_insert(now) > Duration::from_secs(10) {
                status = "device-stopped";
            }
        } else {
            gone = None;
        }
        if status != "ok" {
            // (its own group: the share's processes, nothing else)
            unsafe { libc::kill(-(p.id() as i32), libc::SIGTERM) };
            let t = Instant::now() + Duration::from_secs(20);
            while p.try_wait().ok().flatten().is_none() && Instant::now() < t {
                std::thread::sleep(Duration::from_millis(200));
            }
            unsafe { libc::kill(-(p.id() as i32), libc::SIGKILL) };
            let _ = p.wait();
            break;
        }
    }
    match std::fs::read(&js).ok().and_then(|b| serde_json::from_slice::<Summary>(&b).ok()) {
        Some(s) => (Some(s), status),
        None => (None, if status == "ok" { "no-result" } else { status }),
    }
}

/// The run's enabled tests (Target/Class/test() identifiers), listed on dev
fn enumerate_tests(base: &[String], dev: &Path, work: &Path) -> Result<Vec<String>> {
    let out = work.join("enumeration.json");
    let mut cmd = crate::aot::tool("ctl");
    cmd.arg("test")
        .args(base)
        .args(["--enumerate-tests", "--enumeration-format", "json", "--enumeration-style", "flat", "--enumeration-output"])
        .arg(&out)
        .arg("--out")
        .arg(work.join("enumerate"))
        .env("X86SIM_DEVICE", dev);
    let o = crate::devlife::output_within(&mut cmd, Duration::from_secs(1800));
    let v: Value = std::fs::read(&out).ok().and_then(|b| serde_json::from_slice(&b).ok()).ok_or_else(|| {
        let e = o.map(|o| String::from_utf8_lossy(if o.stderr.is_empty() { &o.stdout } else { &o.stderr }).into_owned()).unwrap_or_default();
        fail(2, format!("x86sim test: listing the tests failed:\n{}", &e[e.len().saturating_sub(2000)..]))
    })?;
    Ok(v["values"][0]["enabledTests"].as_array().into_iter().flatten().filter_map(|x| x["identifier"].as_str().map(String::from)).collect())
}

/// --spm: the package built here once and copies of its bundles run by the shares (--test-bundle): shares building in
/// the same .build at once would replace each other's bundles under their running tests
fn spm_prebuilt(spm: &str, a: &Args, base: &[String], dev: &Path, out: &Path) -> Result<Vec<String>> {
    let (plat, _) = super::device_platform(dev);
    let b =
        super::targets::spm_targets(spm, super::platform(&plat), a.platform.as_deref(), a.coverage, &mut std::io::stderr())?.map_err(|_| fail(1, "x86sim test: swift build --build-tests failed"))?;
    let dst = out.join(".spm-bundles");
    let _ = std::fs::remove_dir_all(&dst);
    std::fs::create_dir_all(&dst)?;
    let mut args = strip_args(base, &["--spm"], &[]);
    for t in &b.targets {
        let src = t.s("TestBundlePath").unwrap_or_default();
        let c = dst.join(super::file_name(src.trim_end_matches('/')));
        anyhow::ensure!(std::process::Command::new("cp").args(["-a", "--reflink=auto", &src]).arg(&c).status()?.success(), "cp {src} failed");
        args.extend(["--test-bundle".into(), c.display().to_string()]);
    }
    Ok(args)
}

pub fn main(a: &Args, con: &Console) -> Result<i32> {
    let ta_argv = strip_args(&a.argv, &SHARD_OPTS, &SHARD_FLAGS);
    if a.enumerate_tests || !a.also_on.is_empty() || a.build_only {
        return Err(fail(2, "x86sim test: --shards / --shard-on run tests: not with --enumerate-tests, --also-on or --build-only"));
    }
    let mut base = strip_args(&ta_argv, &DROP_WITH_VALUE, &DROP);
    let out = std::path::absolute(a.out.clone().map(PathBuf::from).unwrap_or_else(|| super::scratch(&format!("shards-{}", super::strftime(super::now(), "%Y%m%d-%H%M%S", false)))))?;
    std::fs::create_dir_all(&out)?;
    let quiet = a.quiet || a.json.as_deref() == Some("-");
    let lines = std::sync::Mutex::new(vec![]);
    let say = |s: &str| {
        lines.lock().unwrap().push(s.to_string());
        if !quiet {
            con.out(s);
        }
    };
    let (mut provider, n): (Box<dyn Devices + Send>, usize) = if !a.shard_on.is_empty() {
        let mut devs = vec![];
        for n in &a.shard_on {
            let d = super::device_path(n).ok_or_else(|| fail(2, format!("x86sim test: no device {n}")))?;
            anyhow::ensure!(device_running(&d), fail(2, format!("x86sim test: {n} is not running (x86sim start {n})")));
            devs.push(d);
        }
        let n = devs.len();
        (Box::new(Named { devs }), n)
    } else if let Some(n) = a.shards {
        (Box::new(Pool { pool: a.shard_pool.clone(), held: vec![] }), n)
    } else {
        return Err(fail(2, "x86sim test: --shards N or --shard-on PHONE"));
    };
    let mut taken: Vec<PathBuf> = vec![];
    let r = (|| -> Result<i32> {
        let first = provider.take().ok_or_else(|| fail(2, "x86sim test: no device to run on"))?;
        taken.push(first.clone());
        let work = out.join(format!(".plan-{}", crate::simctl::rand_hex(8)));
        std::fs::create_dir_all(&work)?;
        if let Some(spm) = &a.spm {
            say(&format!("Building {spm}"));
            base = spm_prebuilt(spm, a, &base, &first, &out)?;
        }
        say(&format!("Listing the tests on {}", name_of(&first)));
        let ids = if a.discover_macho {
            super::targets::discover_args_tests(a)?
        } else {
            enumerate_tests(&strip_args(&base, &["--capture-on-failure"], &[]), &first, &work)?
        };
        if ids.is_empty() {
            say("No tests to run");
            return Ok(2);
        }
        let history = match &a.duration_history {
            Some(p) => DurationHistory::load(Path::new(p))
                .map_err(|e| fail(2, format!("x86sim test: --duration-history {p}: {e:#}")))?,
            None => DurationHistory::default(),
        };
        let units = units_of(&ids, a.shard_by == "target");
        let want_workers = n.min(units.len()).max(1);
        while taken.len() < want_workers {
            match provider.take() {
                Some(d) => taken.push(d),
                None => break,
            }
        }
        let exact = !a.only_testing.is_empty();
        // (the run's own --only-testing: each share's tests replace it; --skip-testing stays)
        let mut base_run: Vec<String> = strip_args(&base, &["--only-testing"], &[]).into_iter().filter(|x| !x.starts_with("-only-testing:")).collect();
        base_run.push("--quiet".into());
        let timeout = a.shard_timeout.unwrap_or(a.timeout + 300.0);
        let runner = |k: usize, attempt: usize, dev: &Path, args: &[String]| child(&base_run, &out, timeout, k, attempt, dev, args);
        let t0 = Instant::now();
        let (shares, results, attempts, mode_label) = if a.shard_work_stealing {
            let ws_shares: Vec<Vec<Unit>> = units.iter().cloned().map(|u| vec![u]).collect();
            say(&format!(
                "work-stealing {} {} across {} devices",
                units.len(),
                if a.shard_by == "target" { "targets" } else { "classes" },
                taken.len()
            ));
            let (res, at) = drive_work_stealing(
                &runner,
                &mut *provider,
                a.shard_recover,
                &units,
                &history,
                &|s| share_args(s, exact),
                taken.clone(),
                &say,
            );
            (ws_shares, res, at, "work-stealing")
        } else {
            let shares = if a.duration_history.is_some() {
                plan_weighted(&units, taken.len(), &history)
            } else {
                plan(&units, taken.len())
            };
            for (i, s) in shares.iter().enumerate() {
                say(&format!(
                    "shard {} on {}: {} tests in {} {}",
                    i + 1,
                    name_of(&taken[i]),
                    s.iter().map(|u| u.tests.len()).sum::<usize>(),
                    s.len(),
                    if a.shard_by == "target" { "targets" } else { "classes" }
                ));
            }
            let (res, at) = drive(&runner, &mut *provider, a.shard_recover, &shares, &|s| share_args(s, exact), taken[..shares.len()].to_vec(), &say);
            (shares, res, at, if a.duration_history.is_some() { "weighted-lpt" } else { "static" })
        };
        for (k, s, dev, _) in &results {
            if let Some(s) = s {
                say(&format!("shard {k} on {}: {} passed, {} failed, {} skipped", name_of(dev), s.counts.passed, s.counts.failed, s.counts.skipped));
            }
        }
        let mut merged = merge(&results.iter().filter_map(|r| r.1.clone()).collect::<Vec<_>>());
        let not_run: Vec<Value> = results
            .iter()
            .filter(|r| r.1.is_none())
            .map(|(k, _, dev, why)| json!({"share": k, "device": name_of(dev), "why": why, "tests": shares[k - 1].iter().flat_map(|u| u.tests.clone()).collect::<Vec<_>>()}))
            .collect();
        let (mut flaky, mut reruns) = (vec![], vec![]);
        if let Some(m) = merged.as_mut() {
            for r in 0..a.shard_rerun_failed {
                let failed = failed_ids(m);
                if failed.is_empty() {
                    break;
                }
                let Some(dev) = taken.iter().find(|d| device_running(d)).cloned() else {
                    say("no running device to run the failed tests again on");
                    break;
                };
                say(&format!("running {} failed test{} again on {} ({} of {})", failed.len(), if failed.len() == 1 { "" } else { "s" }, name_of(&dev), r + 1, a.shard_rerun_failed));
                let sel: Vec<String> = failed.iter().flat_map(|i| ["--only-testing".to_string(), selector(i)]).collect();
                let (s, status) = runner(shares.len() + 1 + r, 1, &dev, &sel);
                reruns.push(json!({"device": name_of(&dev), "tests": failed, "status": status, "counts": s.as_ref().map(|s| &s.counts)}));
                if let Some(s) = s {
                    flaky.extend(apply_reruns(m, &s));
                }
            }
        }
        let infra: Vec<&Attempt> = attempts.iter().filter(|x| x.infra.is_some()).collect();
        let observed_durations = merged.as_ref().map(|m| DurationHistory::from_summary(m).durations_s).unwrap_or_default();
        let mut report = json!({"schema": 2, "mode": mode_label, "out": out, "shards": shares.iter().enumerate().map(|(i, s)| json!({"share": i + 1, "units": s.iter().map(|u| &u.key).collect::<Vec<_>>(), "tests": s.iter().map(|u| u.tests.len()).sum::<usize>()})).collect::<Vec<_>>(),
            "attempts": attempts, "infra_retries": infra, "not_run": not_run, "reruns": reruns, "flaky": flaky, "unit_durations_s": observed_durations, "duration": super::round(t0.elapsed().as_secs_f64(), 1)});
        if let Some(m) = merged.as_mut() {
            let active_devs = taken.len().min(shares.len());
            m.out = out.display().to_string();
            m.shards = Some(json!({"mode": mode_label, "devices": taken[..active_devs].iter().map(|d| name_of(d)).collect::<Vec<_>>(), "report": "shards.json"}));
            std::fs::write(out.join("results.json"), serde_json::to_string_pretty(m)?)?;
            let x = super::report::junit(m);
            std::fs::write(out.join("junit.xml"), &x)?;
            if let Some(j) = &a.junit {
                std::fs::write(j, &x)?;
            }
            if let Some(rb) = &a.result_bundle {
                let products = a.xctestrun.as_deref().and_then(|x| super::targets::load_xctestrun(Path::new(x), a.products.as_deref().map(Path::new)).ok()).map(|x| x.0);
                match super::bundle::write(m, Path::new(rb), products.as_deref()) {
                    Ok(_) => report["result_bundle"] = std::path::absolute(rb)?.display().to_string().into(),
                    Err(e) => say(&format!("result bundle not written: {e:#}")),
                }
            }
        }
        std::fs::write(out.join("shards.json"), serde_json::to_string_pretty(&report)?)?;
        if let Some(j) = &a.json {
            let mut v = merged.as_ref().map(|m| serde_json::to_value(m).unwrap_or_default()).unwrap_or(json!({}));
            v["shard_report"] = report.clone();
            if j == "-" {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                std::fs::write(j, serde_json::to_string_pretty(&v)?)?;
            }
        }
        if let Some(d) = a.capture_on_failure.as_ref().filter(|d| Path::new(d).is_dir()) {
            let _ = crate::capture::index(Path::new(d));
        }
        if let Some(m) = merged.as_ref().filter(|_| a.json.as_deref() != Some("-")) {
            super::report::report(m, con, None);
        }
        for x in &infra {
            say(&format!("infrastructure retry: shard {} attempt {} on {}: {}", x.share, x.attempt, name_of(Path::new(&x.device)), x.infra.as_deref().unwrap_or("")));
        }
        for x in &not_run {
            say(&format!(
                "shard {} could not run on {}: {} ({} tests not run)",
                x["share"],
                x["device"].as_str().unwrap_or(""),
                x["why"].as_str().unwrap_or(""),
                x["tests"].as_array().map_or(0, Vec::len)
            ));
        }
        for i in &flaky {
            say(&format!("flaky: {i} (failed, then passed)"));
        }
        say(&format!("shards: {}", out.join("shards.json").display()));
        Ok(match &merged {
            Some(m) if m.counts.total != 0 => {
                if !not_run.is_empty() || m.result != "passed" {
                    1
                } else {
                    0
                }
            }
            _ => 2,
        })
    })();
    for d in &taken {
        provider.release(d);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plan_and_selectors() {
        let u = units_of(&ids(&["T/A/testA()", "T/A/testB()", "T/A/testC()", "T/B/testD()", "T/free()", "U/S/x()"]), false);
        assert_eq!(u.iter().map(|x| (x.key.as_str(), x.tests.len())).collect::<Vec<_>>(), vec![("T/A", 3), ("T/B", 1), ("T/free()", 1), ("U/S", 1)]);
        let p = plan(&u, 2);
        assert_eq!(p.iter().map(|s| s.iter().map(|u| u.key.as_str()).collect::<Vec<_>>()).collect::<Vec<_>>(), vec![vec!["T/A"], vec!["T/B", "T/free()", "U/S"]]);
        assert_eq!(units_of(&ids(&["T/A/a()", "U/B/b()"]), true).len(), 2);
        assert_eq!(plan(&u, 9).len(), 4);
        assert_eq!(selector("T/A/testA()"), "T/A/testA");
        assert_eq!(selector("T/S/check()"), "T/S/check()");
        assert_eq!(share_args(&p[0], false), ids(&["--only-testing", "T/A"]));
    }

    fn sum(target: &str, results: &[(&str, &str)]) -> Summary {
        let tests: Vec<Test> =
            results.iter().map(|(n, r)| Test { result: r.to_string(), failures: if *r == "failed" { vec![Issue::new(None, None, "no")] } else { vec![] }, ..Test::new("M.C", n) }).collect();
        let ok = tests.iter().all(|t| t.result != "failed");
        Summary {
            started_unix: 10.0,
            duration: 5.0,
            targets: vec![Target { name: target.into(), result: if ok { "passed" } else { "failed" }.into(), tests, log: Some(format!("/l/{target}")), ..Default::default() }],
            ..Default::default()
        }
    }

    /// the merge of shares, then a rerun making a failed test flaky
    #[test]
    fn merge_and_reruns() {
        let mut m = merge(&[sum("T", &[("a", "passed"), ("b", "failed")]), sum("T", &[("c", "passed")])]).unwrap();
        assert_eq!((m.targets.len(), m.targets[0].tests.len(), m.result.as_str(), m.counts.failed, m.targets[0].logs.len()), (1, 3, "failed", 1, 2));
        assert_eq!(failed_ids(&m), ids(&["T/C/b"]));
        let flaky = apply_reruns(&mut m, &sum("T", &[("b", "passed")]));
        assert_eq!((flaky, m.result.as_str(), m.targets[0].tests[1].flaky_failures.len()), (ids(&["T/C/b"]), "passed", 1));
    }

    struct Fake {
        dead: std::collections::HashSet<PathBuf>,
        spare: Vec<PathBuf>,
    }

    impl Devices for Fake {
        fn take(&mut self) -> Option<PathBuf> {
            self.spare.pop()
        }
        fn replace(&mut self, _: &Path) -> Option<PathBuf> {
            self.spare.pop()
        }
        fn alive(&self, d: &Path) -> bool {
            !self.dead.contains(d)
        }
        fn release(&mut self, _: &Path) {}
    }

    /// infrastructure retries: a dead device's share runs again on a fresh one; without --shard-recover it is not run
    #[test]
    fn infrastructure_retries() {
        let shares = plan(&units_of(&ids(&["T/A/a()", "T/B/b()"]), false), 2);
        let runner = |_: usize, _: usize, d: &Path, _: &[String]| if d == Path::new("/dead") { (None, "device-stopped") } else { (Some(sum("T", &[("a", "passed")])), "ok") };
        let say = |_: &str| {};
        let mut f = Fake { dead: [PathBuf::from("/dead")].into(), spare: vec!["/fresh".into()] };
        let (r, at) = drive(&runner, &mut f, 1, &shares, &|s| share_args(s, false), vec!["/ok".into(), "/dead".into()], &say);
        assert!(r.iter().all(|x| x.1.is_some()));
        assert_eq!(at.iter().filter(|x| x.infra.is_some()).count(), 1);
        let mut f = Fake { dead: [PathBuf::from("/dead")].into(), spare: vec![] };
        let (r, _) = drive(&runner, &mut f, 0, &shares, &|s| share_args(s, false), vec!["/ok".into(), "/dead".into()], &say);
        assert_eq!(r[1].3.as_deref(), Some("the device stopped during the share"));
    }

    #[test]
    fn duration_weighted_lpt_balances_heavy_class_against_light_classes() {
        let units = units_of(
            &ids(&[
                "T/SlowUI/test1()",
                "T/FastA/test1()",
                "T/FastA/test2()",
                "T/FastB/test1()",
                "T/FastB/test2()",
                "T/FastC/test1()",
                "T/FastC/test2()",
            ]),
            false,
        );
        let mut hist = DurationHistory::with_default(1.0);
        hist.durations_s.insert("T/SlowUI".into(), 30.0);
        hist.durations_s.insert("T/FastA".into(), 8.0);
        hist.durations_s.insert("T/FastB".into(), 9.0);
        hist.durations_s.insert("T/FastC".into(), 10.0);

        let shares = plan_weighted(&units, 2, &hist);
        assert_eq!(shares.len(), 2);
        // SlowUI (30s) gets its own shard; FastA+FastB+FastC (27s) pack onto the second shard.
        assert_eq!(shares[0].iter().map(|u| u.key.as_str()).collect::<Vec<_>>(), vec!["T/SlowUI"]);
        assert_eq!(shares[1].len(), 3);
    }

    #[test]
    fn duration_history_loads_from_summary_and_flat_map() {
        let dir = std::env::temp_dir().join(format!("xct-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut s = sum("T", &[("a", "passed"), ("b", "passed")]);
        s.targets[0].tests[0].duration = Some(4.5);
        s.targets[0].tests[1].duration = Some(2.5);
        let p_sum = dir.join("results.json");
        std::fs::write(&p_sum, serde_json::to_string(&s).unwrap()).unwrap();
        let h1 = DurationHistory::load(&p_sum).unwrap();
        assert!((h1.durations_s["T/C"] - 7.0).abs() < 1e-6);

        let p_flat = dir.join("flat.json");
        std::fs::write(&p_flat, r#"{"T/Slow": 42.0}"#).unwrap();
        let h2 = DurationHistory::load(&p_flat).unwrap();
        assert!((h2.durations_s["T/Slow"] - 42.0).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_stealing_fast_worker_steals_from_slow_worker() {
        let units = units_of(
            &ids(&[
                "T/U1/test1()",
                "T/U2/test2()",
                "T/U3/test3()",
                "T/U4/test4()",
                "T/U5/test5()",
                "T/U6/test6()",
            ]),
            false,
        );
        let mut hist = DurationHistory::with_default(1.0);
        hist.durations_s.insert("T/U1".into(), 20.0);
        let counts_by_dev: std::sync::Mutex<std::collections::HashMap<PathBuf, usize>> = Default::default();
        let runner = |_: usize, _: usize, d: &Path, args: &[String]| {
            if d == Path::new("/slow") {
                std::thread::sleep(Duration::from_millis(60));
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
            *counts_by_dev.lock().unwrap().entry(d.to_path_buf()).or_insert(0) += 1;
            let name = args.last().cloned().unwrap_or_else(|| "x".into());
            (Some(sum("T", &[(&name, "passed")])), "ok")
        };
        let say = |_: &str| {};
        let mut f = Fake { dead: Default::default(), spare: vec![] };
        let (ran, attempts) = drive_work_stealing(
            &runner,
            &mut f,
            0,
            &units,
            &hist,
            &|s| share_args(s, false),
            vec!["/slow".into(), "/fast".into()],
            &say,
        );
        assert_eq!(ran.len(), 6);
        assert!(ran.iter().all(|r| r.1.is_some()));
        assert_eq!(attempts.len(), 6);
        let map = counts_by_dev.into_inner().unwrap();
        assert!(
            map.get(Path::new("/fast")).copied().unwrap_or(0) > map.get(Path::new("/slow")).copied().unwrap_or(0),
            "expected fast worker to steal more units than slow worker: {map:?}"
        );
    }

    #[test]
    fn work_stealing_recovers_dead_device_and_retries_unit() {
        let units = units_of(&ids(&["T/A/testA()", "T/B/testB()"]), false);
        let hist = DurationHistory::default();
        let runner = |_: usize, _: usize, d: &Path, args: &[String]| {
            if d == Path::new("/dead") {
                (None, "device-stopped")
            } else {
                let name = args.last().cloned().unwrap_or_else(|| "x".into());
                (Some(sum("T", &[(&name, "passed")])), "ok")
            }
        };
        let say = |_: &str| {};
        let mut f = Fake { dead: [PathBuf::from("/dead")].into(), spare: vec!["/fresh".into()] };
        let (ran, attempts) = drive_work_stealing(
            &runner,
            &mut f,
            1,
            &units,
            &hist,
            &|s| share_args(s, false),
            vec!["/ok".into(), "/dead".into()],
            &say,
        );
        assert_eq!(ran.len(), 2);
        assert!(ran.iter().all(|r| r.1.is_some()));
        assert!(attempts.iter().any(|a| a.infra.is_some()));
    }

    #[test]
    fn work_stealing_drains_remaining_units_into_not_run_when_all_devices_die() {
        let units = units_of(&ids(&["T/A/testA()", "T/B/testB()", "T/C/testC()"]), false);
        let hist = DurationHistory::default();
        let runner = |_: usize, _: usize, _: &Path, _: &[String]| (None, "device-stopped");
        let say = |_: &str| {};
        let mut f = Fake { dead: [PathBuf::from("/dead")].into(), spare: vec![] };
        let (ran, _) = drive_work_stealing(
            &runner,
            &mut f,
            1,
            &units,
            &hist,
            &|s| share_args(s, false),
            vec!["/dead".into()],
            &say,
        );
        // Unit 1 failed with no replacement; units 2 and 3 must be drained into `ran` as not_run (`None`).
        assert_eq!(ran.len(), 3);
        assert!(ran.iter().all(|r| r.1.is_none() && r.3.is_some()));
    }
}
