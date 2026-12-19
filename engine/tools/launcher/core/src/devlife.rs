//! A device's life, for the tools that act on a whole device folder (erase, clone, saved, simenv, simctl): is it
//! running, is anything booting or stopping it, the lifecycle lock, and what a copy of a device needs.
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

/// The path with symlinks resolved as far as it exists, the rest kept (lexically normalized)
pub fn realpath(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let norm = abs.components().fold(PathBuf::from("/"), |mut n, c| {
        match c {
            Component::ParentDir => drop(n.pop()),
            Component::Normal(x) => n.push(x),
            _ => {}
        }
        n
    });
    let resolved = |a: &Path| {
        let (real, rest) = (std::fs::canonicalize(a).ok()?, norm.strip_prefix(a).ok()?);
        Some(if rest.as_os_str().is_empty() { real } else { real.join(rest) })
    };
    norm.ancestors().find_map(resolved).unwrap_or(norm)
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The device's launchd_sim is alive (as the launcher's Monitor finds it)
pub fn running(dev: &Path) -> bool {
    launchd_pid(dev).is_some()
}

/// What the command line of the launchd_sim of the device folder `dir` (as written, or resolved) holds: its bootstrap
/// plist in the Darling view
pub(crate) fn launchd_marker(dir: impl std::fmt::Display) -> String {
    format!("/Volumes/SystemRoot{dir}/data/var/run/launchd_bootstrap.plist")
}

/// The home marker is a hint. A cloned device can have its template's pid,
/// a restarted device its last boot's, and the kernel can reuse a pid.
/// Check the same comm and bootstrap path as in the full scan every time.
pub(crate) fn launchd_pid(dev: &Path) -> Option<u32> {
    let real = realpath(dev);
    let marks = [real.as_path(), dev].map(|d| launchd_marker(d.display()));
    let matches = |pid: &u32| {
        read(format!("/proc/{pid}/comm")).is_some_and(|c| c.trim() == "launchd_sim")
            && read(format!("/proc/{pid}/cmdline")).is_some_and(|cl| marks.iter().any(|m| cl.contains(m.as_str())))
    };
    let hint = crate::boot::proc::pidfile(&crate::instance::home_marker(dev));
    resolve_launchd(hint, matches, || crate::boot::proc::Proc::all().map(|p| p.0))
}

fn resolve_launchd<I: Iterator<Item = u32>>(hint: Option<u32>, matches: impl Fn(&u32) -> bool, all: impl FnOnce() -> I) -> Option<u32> {
    hint.filter(&matches).or_else(|| all().find(matches))
}

fn ppid_of(pid: i64) -> Option<i64> {
    let s = read(format!("/proc/{pid}/stat"))?;
    s.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Pids of anything booting, running or stopping the device: a process whose environment names it in A64_DEVICE
/// (relative: against its cwd; a boot always has it, crate::boot), or -1 for its launchd_sim. This process and its
/// ancestors never count, nor does a GPU helper (mtlvk): one phone's boot starts it, every phone on that GPU shares it
/// and it outlives that phone (#293).
pub fn boot_processes(dev: &Path) -> Vec<i64> {
    let real = realpath(dev);
    let mut mine = std::collections::HashSet::new();
    let mut q = std::process::id() as i64;
    while q > 1 && mine.insert(q) {
        let Some(p) = ppid_of(q) else { break };
        q = p;
    }
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i64>().ok()) else { continue };
            if mine.contains(&pid) || read(format!("/proc/{pid}/comm")).is_some_and(|c| c.trim() == "mtlvk") {
                continue;
            }
            let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
            let Some(mut v) = env.split(|b| *b == 0).find_map(|e| e.strip_prefix(b"A64_DEVICE=")).map(|v| String::from_utf8_lossy(v).into_owned()) else { continue };
            if !v.starts_with('/') {
                match std::fs::read_link(format!("/proc/{pid}/cwd")) {
                    Ok(cwd) => v = cwd.join(v).display().to_string(),
                    Err(_) => continue,
                }
            }
            if realpath(Path::new(&v)) == real {
                out.push(pid);
            }
        }
    }
    if running(dev) {
        out.push(-1);
    }
    out
}

/// The exclusive flock on <device>/.lifecycle.lock that erase / clone / save hold while they work: the boot refuses to
/// start a device whose lock is held. Let go when dropped.
pub struct Lifecycle {
    _f: std::fs::File,
}

impl Lifecycle {
    /// Takes the lock for `what` (erase, clone, save); Err when another holds it or the device is running, starting or
    /// stopping
    pub fn take(dev: &Path, what: &str) -> anyhow::Result<Lifecycle> {
        let f = std::fs::OpenOptions::new().append(true).create(true).open(dev.join(".lifecycle.lock")).map_err(|e| anyhow::anyhow!("x86sim {what}: {e}"))?;
        // SAFETY: a valid open descriptor
        anyhow::ensure!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0, "x86sim {what}: the device is being erased or cloned already");
        anyhow::ensure!(boot_processes(dev).is_empty(), "x86sim {what}: stop the device first: it is running, starting or stopping (as simctl: Unable to {what} in current state: Booted)");
        Ok(Lifecycle { _f: f })
    }
}

/// The configured device: $X86SIM_DEVICE (x86sim sets it to the device named), else config.sh's
pub fn configured_device() -> PathBuf {
    crate::config::get("X86SIM_DEVICE").map_or_else(|| crate::aot::repo_root().join("var/device-a64"), PathBuf::from)
}

/// A copied device's folder name from its name (device-a64-<slug>; create, clone, saved): lower case letters and digits, "-"
/// between, 24 at most. Empty when the name has no letter or digit.
pub fn slug(name: &str) -> String {
    let s: String = slug_full(name).chars().take(24).collect();
    s.trim_matches('-').to_string()
}

/// [`slug`] before it is cut to 24
pub fn slug_full(name: &str) -> String {
    let mut s = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    s.trim_matches('-').to_string()
}

/// What must not travel with a copy of a device (clone, saved): logs, run state and tmp emptied; sockets, the frame
/// buffer and locks removed. Err: the folder that could not be made again.
pub fn clean_copy(d: &Path) -> Result<(), (PathBuf, std::io::Error)> {
    for x in ["data/var/log", "data/var/run", "data/tmp"] {
        let p = d.join(x);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).map_err(|e| (p, e))?;
    }
    for x in ["data/simhid.sock", "data/framebuffer.bgra", "launcher.json.lock", ".lifecycle.lock"] {
        let _ = std::fs::remove_file(d.join(x));
    }
    Ok(())
}

/// The device's runtimes/ folder name (its `runtime` file)
pub fn runtime_dir(dev: &Path) -> String {
    std::fs::read_to_string(dev.join("runtime")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "ios-27.2-24B8117-arm64".into())
}

/// sim.env, capabilities and LaunchDaemons made anew for a device (crate::mksimdevice, as device create runs it;
/// erase, clone, saved restore), on its own runtime
pub fn regenerate(dev: &Path, root: &Path) -> anyhow::Result<()> {
    let env = crate::mksimdevice::Env::process()
        .set("X86SIM_ARCH", "arm64")
        .set("X86SIM_DEVICE", dev)
        .set("X86SIM_RUNTIME", root.join("runtimes").join(runtime_dir(dev)).join("RuntimeRoot"))
        .set("X86SIM_JOBLOG", "1")
        .unset("X86SIM_STATE");
    crate::mksimdevice::make(dev, &[], &env).map(drop)
}

/// Processes whose command line names the phone's data dir: not shells, interpreters or
/// tools whose command line merely mentions the path (a script running `grep ... <dev>/data/...` is not the phone)
pub fn data_procs(dev: &Path) -> usize {
    let key = format!("{}/data/", dev.canonicalize().unwrap_or_else(|_| dev.to_path_buf()).display());
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        .filter(|e| {
            !matches!(
                std::fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim(),
                "bash" | "sh" | "dash" | "zsh" | "fish" | "python3" | "python" | "grep" | "find" | "cp" | "rm" | "x86sim" | "x86sim-mcp" | "x86sim-ctl" | "timeout" | "sleep" | "tail"
            )
        })
        .filter(|e| std::fs::read(e.path().join("cmdline")).is_ok_and(|c| c.windows(key.len()).any(|w| w == key.as_bytes())))
        .count()
}

/// Runs `cmd` with stdin closed and its output captured, for up to `limit`. Err: it did not start; Ok(None): still
/// running at the limit, killed (by its pid).
pub fn run_within(cmd: &mut std::process::Command, limit: std::time::Duration) -> std::io::Result<Option<std::process::Output>> {
    use std::process::Stdio;
    let mut c = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (o, e) = (crate::cancel::drain(c.stdout.take()), crate::cancel::drain(c.stderr.take()));
    let t0 = std::time::Instant::now();
    loop {
        if let Some(status) = c.try_wait()? {
            return Ok(Some(std::process::Output { status, stdout: o.join().unwrap_or_default(), stderr: e.join().unwrap_or_default() }));
        }
        if t0.elapsed() >= limit {
            let _ = c.kill();
            let _ = c.wait();
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// [`run_within`], None also when it did not start
pub fn output_within(cmd: &mut std::process::Command, limit: std::time::Duration) -> Option<std::process::Output> {
    run_within(cmd, limit).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realpath_of_missing_paths() {
        assert_eq!(realpath(Path::new("/v/device-a64-phone")), PathBuf::from("/v/device-a64-phone"));
        assert_eq!(realpath(Path::new("/tmp/")), std::fs::canonicalize("/tmp").unwrap(), "no trailing slash");
        assert_eq!(realpath(Path::new("/tmp/../tmp/./nope/x")), std::fs::canonicalize("/tmp").unwrap().join("nope/x"));
        assert_eq!(realpath(Path::new("/no-such-dir-x86sim/../tmp/x")), std::fs::canonicalize("/tmp").unwrap().join("x"));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My Phone 2"), "my-phone-2");
        assert_eq!(slug("  --\u{dc}n\u{ef}code!! "), "n-code");
        assert_eq!(slug("!!!"), "");
        assert_eq!(slug("a very long device name that goes on"), "a-very-long-device-name");
    }

    #[test]
    fn clean_copy_empties_run_state() {
        let d = std::env::temp_dir().join(format!("x86sim-devlife-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data/var/log")).unwrap();
        std::fs::write(d.join("data/var/log/a.log"), "x").unwrap();
        std::fs::write(d.join(".lifecycle.lock"), "").unwrap();
        std::fs::write(d.join("name"), "keep\n").unwrap();
        clean_copy(&d).unwrap();
        assert!(d.join("data/var/log").is_dir() && !d.join("data/var/log/a.log").exists());
        assert!(d.join("data/var/run").is_dir() && d.join("data/tmp").is_dir());
        assert!(!d.join(".lifecycle.lock").exists() && d.join("name").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
