//! A phone's guest processes (`x86sim ps`, MCP `sim_processes`): every process below the phone's launchd_sim with
//! its name (the Mach-O's file name; the program arm64host loads for a translated one), its launchd job label (from
//! launchd's "spawned" lines: com.apple.SpringBoard, UIKitApplication:<bundle id>[...]), the pid inside the phone
//! (Darling's pid namespace, as app_state and launchd answer) and the Linux pid, RSS and PSS, CPU % over a short
//! window, state and uptime. app_state falls back to this for a bundle id that is no installed app (SpringBoard, a
//! daemon's launchd label).
use crate::appstate::{launchd_log, linux_path, ns_pid, phone_pids, read, scan};
use crate::instance::Instance;
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct GuestProc {
    /// the Mach-O's file name (SpringBoard, backboardd, an app's executable)
    pub name: String,
    /// the program's path as the guest sees it
    pub path: String,
    /// launchd's job label, when launchd started it (com.apple.SpringBoard, UIKitApplication:com.x.app[0x..][rb-legacy])
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// an app's bundle id (from a UIKitApplication label)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// the pid inside the phone
    pub pid: u32,
    /// the Linux pid
    pub host_pid: u32,
    /// the parent's pid inside the phone (none for launchd_sim)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ppid: Option<u32>,
    /// Linux's process state letter: R running, S sleeping, D disk wait, T stopped (suspended), Z zombie
    pub state: String,
    pub rss_mb: f64,
    /// proportional set size: shared pages split between the processes mapping them (what the phone really costs)
    pub pss_mb: f64,
    pub cpu_pct: f64,
    pub threads: u32,
    pub uptime_ms: u64,
}

/// `x86sim ps --json`, MCP sim_processes: a phone's guest processes
#[derive(Debug, Clone, Serialize, Default, schemars::JsonSchema)]
pub struct Procs {
    pub schema: crate::json::Schema<1>,
    pub phone: String,
    pub processes: Vec<GuestProc>,
    /// how many matched (MCP `limit` lists the first ones)
    pub total: usize,
}

/// launchd's job label by pid inside the phone, from its "spawned" lines (the newest wins: pids are reused)
fn labels(log: &str) -> HashMap<u32, String> {
    let mut m = HashMap::new();
    for l in log.lines().filter(|l| l.contains("spawned")) {
        let Some(i) = l.find(" (") else { continue };
        let Some(j) = l[i..].find(") <") else { continue };
        let job = &l[i + 2..i + j];
        let Some((dl, pid)) = job.rsplit_once(" [") else { continue };
        let Ok(pid) = pid.trim_end_matches(']').parse::<u32>() else { continue };
        // domain/label: user/1000/com.apple.x, system/com.apple.y, gui/501/...; UIKitApplication labels have no '/'
        let label = match dl.find("UIKitApplication:") {
            Some(k) => &dl[k..],
            None => dl.rsplit('/').next().unwrap_or(dl),
        };
        m.insert(pid, label.to_string());
    }
    m
}

pub(crate) fn status_kb(status: &str, key: &str) -> f64 {
    status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok()).unwrap_or(0.0)
}

pub(crate) fn mb(kb: f64) -> f64 {
    (kb / 1024.0 * 10.0).round() / 10.0
}

/// The program a process runs: argv[0], or for the translator's loader (arm64host) the Mach-O it loads
fn program(host_pid: u32) -> String {
    let cl = read(&format!("/proc/{host_pid}/cmdline"));
    let mut a = cl.split('\0');
    let a0 = a.next().unwrap_or("");
    if a0.ends_with("/arm64host") {
        if let Some(x) = a.next().filter(|x| !x.is_empty()) {
            return x.to_string();
        }
    }
    a0.to_string()
}

/// Whether a process matches a filter: a pid (inside the phone or Linux), or a case-insensitive part of its name,
/// label, bundle id or path
pub fn matches(p: &GuestProc, filter: &str) -> bool {
    if let Ok(n) = filter.parse::<u32>() {
        return p.pid == n || p.host_pid == n;
    }
    let f = filter.to_lowercase();
    [Some(&p.name), p.label.as_ref(), p.bundle_id.as_ref(), Some(&p.path)].into_iter().flatten().any(|s| s.to_lowercase().contains(&f))
}

/// The phone's processes, `filter`ed (see matches), sorted by `sort` (pid, name, cpu, rss, pss; the default pid)
pub fn list(inst: &Instance, filter: Option<&str>, sort: Option<&str>) -> Result<Vec<GuestProc>> {
    let order = sort.unwrap_or("pid");
    anyhow::ensure!(matches!(order, "pid" | "name" | "cpu" | "rss" | "pss" | "mem"), "sort is pid, name, cpu, rss or pss, not {order}");
    let procs = scan();
    let pids = phone_pids(inst, &procs);
    if pids.is_empty() {
        bail!("{} is not running (no launchd_sim of it)", inst.name);
    }
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let btime: f64 = read("/proc/stat").lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse().ok()).unwrap_or(0.0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let jobs = labels(&launchd_log(inst));
    let guest: HashMap<u32, u32> = pids.iter().map(|&p| (p, ns_pid(p))).collect();
    let mut out: Vec<GuestProc> = pids
        .iter()
        .filter_map(|&hp| {
            let r = procs.get(&hp)?;
            let pid = guest[&hp];
            let path = program(hp);
            let path = if path.is_empty() { r.comm.clone() } else { linux_path(&path).replace("/Volumes/SystemRoot", "") };
            let label = jobs.get(&pid).cloned();
            let bundle_id = label.as_deref().and_then(|l| l.strip_prefix("UIKitApplication:")).map(|b| b.split('[').next().unwrap_or(b).to_string());
            let status = read(&format!("/proc/{hp}/status"));
            Some(GuestProc {
                name: path.rsplit('/').next().unwrap_or(&path).to_string(),
                path,
                label,
                bundle_id,
                pid,
                host_pid: hp,
                ppid: guest.get(&r.ppid).copied(),
                state: r.state.to_string(),
                rss_mb: mb(status_kb(&status, "VmRSS:")),
                pss_mb: 0.0,
                cpu_pct: 0.0,
                threads: status_kb(&status, "Threads:") as u32,
                uptime_ms: ((now - (r.start as f64 / hz + btime)).max(0.0) * 1000.0) as u64,
            })
        })
        .collect();
    if let Some(f) = filter.filter(|f| !f.is_empty()) {
        out.retain(|p| matches(p, f));
    }
    // CPU over a short window, and PSS (smaps_rollup: a walk of the process's mappings) only for what is shown
    let t0: HashMap<u32, u64> = out.iter().filter_map(|p| procs.get(&p.host_pid).map(|r| (p.host_pid, r.ticks))).collect();
    let window = Duration::from_millis(300);
    std::thread::sleep(window);
    let procs2 = scan();
    for p in &mut out {
        let t1 = procs2.get(&p.host_pid).map(|r| r.ticks).unwrap_or(0);
        p.cpu_pct = ((t1.saturating_sub(t0.get(&p.host_pid).copied().unwrap_or(0))) as f64 / hz / window.as_secs_f64() * 100.0).round();
        p.pss_mb = mb(status_kb(&read(&format!("/proc/{}/smaps_rollup", p.host_pid)), "Pss:"));
    }
    match order {
        "name" => out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.pid.cmp(&b.pid))),
        "cpu" => out.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then(a.pid.cmp(&b.pid))),
        "rss" => out.sort_by(|a, b| b.rss_mb.total_cmp(&a.rss_mb)),
        "pss" | "mem" => out.sort_by(|a, b| b.pss_mb.total_cmp(&a.pss_mb)),
        _ => out.sort_by_key(|p| p.pid),
    }
    Ok(out)
}

/// The table: one line per process, and a total
pub fn text(v: &[GuestProc]) -> String {
    let mut s = format!("{:>6} {:>8} {:>6} {:>8} {:>8} {:>5} {:>4} {:>7}  {}\n", "PID", "HOSTPID", "PPID", "RSS MB", "PSS MB", "CPU%", "ST", "UP s", "NAME (LABEL)");
    for p in v {
        let label = p.bundle_id.as_ref().or(p.label.as_ref()).map(|l| format!(" ({l})")).unwrap_or_default();
        s += &format!(
            "{:>6} {:>8} {:>6} {:>8.1} {:>8.1} {:>5.0} {:>4} {:>7}  {}{}\n",
            p.pid,
            p.host_pid,
            p.ppid.map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
            p.rss_mb,
            p.pss_mb,
            p.cpu_pct,
            p.state,
            p.uptime_ms / 1000,
            p.name,
            label
        );
    }
    let (rss, pss, cpu): (f64, f64, f64) = v.iter().fold((0.0, 0.0, 0.0), |a, p| (a.0 + p.rss_mb, a.1 + p.pss_mb, a.2 + p.cpu_pct));
    s += &format!("{} process(es), PSS {:.0} MB (RSS {:.0} MB), CPU {:.0}%", v.len(), pss, rss, cpu);
    s
}

/// `x86sim ps [FILTER] [--sort pid|name|cpu|rss|pss] [--json]`
pub fn cli(inst: &Instance, mut args: Vec<String>) -> Result<()> {
    let json = args.iter().position(|a| a == "--json").map(|i| args.remove(i)).is_some();
    let sort = args.iter().position(|a| a == "--sort").map(|i| {
        args.remove(i);
        if i < args.len() {
            args.remove(i)
        } else {
            String::new()
        }
    });
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let v = list(inst, args.first().map(String::as_str), sort.as_deref())?;
    if json {
        crate::json::print(&Procs { phone: inst.name.clone(), total: v.len(), processes: v, ..Default::default() })?;
    } else {
        println!("{}", text(&v));
    }
    Ok(())
}

pub const USAGE: &str = "  ps [FILTER] [--sort pid|name|cpu|rss|pss] [--json]
                                       the phone's processes: pid inside the phone, Linux pid, parent, RSS / PSS
                                       MB, CPU %, state, uptime, name (launchd label or bundle id); FILTER: a pid
                                       or part of a name, label, bundle id or path";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_labels() {
        let log = "2026-11-28 23:49:59.630264 (user/1000/com.apple.SpringBoard [70]) <Notice>: xpcproxy_sim spawned with pid 70\n\
2026-11-28 23:49:59.630296 (user/1000/com.apple.SpringBoard [70]) <Notice>: internal event: SPAWNED, code = 0\n\
2026-11-28 23:50:01.0 (system/com.apple.notifyd [108]) <Notice>: Successfully spawned notifyd[108] because ipc\n\
2026-11-28 23:51:01.0 (user/1000/UIKitApplication:com.x.app[2957][rb-legacy] [1853]) <Notice>: Successfully spawned app[1853]\n\
2026-11-28 23:52:01.0 (user/1000/com.apple.old [1853]) <Notice>: exited due to SIGKILL\n";
        let m = labels(log);
        assert_eq!(m[&70], "com.apple.SpringBoard");
        assert_eq!(m[&108], "com.apple.notifyd");
        assert_eq!(m[&1853], "UIKitApplication:com.x.app[2957][rb-legacy]");
        let p = GuestProc {
            name: "SpringBoard".into(),
            path: "/System/Library/CoreServices/SpringBoard.app/SpringBoard".into(),
            label: Some("com.apple.SpringBoard".into()),
            pid: 70,
            host_pid: 2175498,
            ..Default::default()
        };
        assert!(matches(&p, "springboard"));
        assert!(matches(&p, "70"));
        assert!(matches(&p, "2175498"));
        assert!(!matches(&p, "71"));
        assert!(!matches(&p, "backboardd"));
    }
}
