//! /proc reads for the boot: processes by exact checks (comm, argv, environment), never by pattern, and a detached spawn
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Proc(pub u32);

impl Proc {
    pub fn all() -> impl Iterator<Item = Proc> {
        std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok().map(Proc))
    }

    fn file(&self, f: &str) -> Vec<u8> {
        std::fs::read(format!("/proc/{}/{f}", self.0)).unwrap_or_default()
    }

    pub fn comm(&self) -> String {
        String::from_utf8_lossy(&self.file("comm")).trim_end().to_string()
    }

    pub fn argv(&self) -> Vec<String> {
        split0(&self.file("cmdline"))
    }

    /// The environment it was started with (unreadable for a setuid process: empty)
    pub fn env(&self) -> Vec<String> {
        split0(&self.file("environ"))
    }

    pub fn var(&self, k: &str) -> Option<String> {
        let k = format!("{k}=");
        self.env().into_iter().find_map(|kv| kv.strip_prefix(&k).map(str::to_string))
    }

    pub fn alive(&self) -> bool {
        Path::new(&format!("/proc/{}", self.0)).exists() && !self.zombie()
    }

    pub fn zombie(&self) -> bool {
        String::from_utf8_lossy(&self.file("status")).lines().any(|l| l.starts_with("State:") && l.contains('Z'))
    }

    pub fn ppid(&self) -> u32 {
        let s = String::from_utf8_lossy(&self.file("stat")).into_owned();
        s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0)
    }

    /// Its cgroup (v2) path under /sys/fs/cgroup
    pub fn cgroup(&self) -> Option<String> {
        String::from_utf8_lossy(&self.file("cgroup")).lines().find_map(|l| l.strip_prefix("0::").map(str::to_string))
    }

    pub fn status(&self, key: &str) -> Option<String> {
        String::from_utf8_lossy(&self.file("status")).lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':').map(|v| v.trim().to_string()))
    }

    pub fn mountinfo(&self) -> String {
        String::from_utf8_lossy(&self.file("mountinfo")).into_owned()
    }
}

fn split0(b: &[u8]) -> Vec<String> {
    b.split(|c| *c == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

/// The process (comm `comm`) is alive, not a zombie, and still that program
pub fn is(pid: u32, comm: &str) -> bool {
    let p = Proc(pid);
    p.comm() == comm && !p.zombie()
}

pub fn pidfile(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn kill(pid: u32, sig: i32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: plain libc call on positive pid
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}

/// Signals an entire process group (`-pgid`) for `setsid`-spawned services so child helpers
/// (`pw-cat`, `parec`, `ssh`) are never orphaned. Strictly guards `pgid > 1 && pgid <= i32::MAX`
/// so `kill(-1, ...)` can never be issued.
pub fn kill_group(pgid: u32, sig: i32) {
    if pgid <= 1 || pgid > i32::MAX as u32 {
        return;
    }
    // SAFETY: pgid is strictly in 2..=i32::MAX, so -(pgid as pid_t) targets only that process group.
    unsafe { libc::kill(-(pgid as libc::pid_t), sig) };
}

/// Ends the process of `pidfile` if it still runs `comm`; the pidfile goes either way
pub fn end_pidfile(pidfile: &Path, comm: &str) {
    if let Some(p) = self::pidfile(pidfile).filter(|p| is(*p, comm)) {
        kill(p, libc::SIGTERM);
    }
    let _ = std::fs::remove_file(pidfile);
}

/// Same file: text, else both resolved (a socket already gone compares by its directory)
pub fn same_path(a: &Path, b: &Path) -> bool {
    a == b || {
        let canon = |p: &Path| std::fs::canonicalize(p).ok().or_else(|| Some(std::fs::canonicalize(p.parent()?).ok()?.join(p.file_name()?)));
        matches!((canon(a), canon(b)), (Some(x), Some(y)) if x == y)
    }
}

pub fn realpath(p: &Path) -> PathBuf {
    crate::devlife::realpath(p)
}

/// Starts `cmd` so that it is not this process's child (no zombie, and a stop that ends this process's children
/// spares it): fork twice, the grandchild runs `cmd`, `setsid` makes it a session of its own, `oom` gives it (and
/// what it starts) the highest OOM score. Returns its pid.
pub fn spawn_detached(cmd: &mut Command, setsid: bool, oom: bool) -> std::io::Result<u32> {
    let mut fds = [0; 2];
    // SAFETY: plain libc calls; the closure runs in the forked child and only makes async-signal-safe calls
    unsafe {
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let w = fds[1];
        cmd.pre_exec(move || {
            if oom {
                let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY);
                if fd >= 0 {
                    libc::write(fd, b"1000".as_ptr().cast(), 4);
                    libc::close(fd);
                }
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => {
                    if setsid {
                        libc::setsid();
                    }
                    // Signal our PID only AFTER setsid() moves the grandchild into its own
                    // session, so a short-lived parent exiting immediately (e.g. WSL2 PTY
                    // teardown) cannot deliver SIGHUP before detachment completes.
                    let gpid = libc::getpid();
                    let _ = libc::write(w, (&gpid as *const i32).cast(), 4);
                    libc::close(w);
                    Ok(())
                }
                _pid => libc::_exit(0),
            }
        });
    }
    let r = cmd.spawn();
    // SAFETY: our copy of the write end
    unsafe { libc::close(fds[1]) };
    let mut pid = 0i32;
    let got = r.map(|mut c| {
        let _ = c.wait();
        let mut buf = [0u8; 4];
        let mut off = 0usize;
        while off < 4 {
            // SAFETY: reads remaining bytes of 4-byte PID from pipe, retrying on EINTR
            let n = unsafe { libc::read(fds[0], buf[off..].as_mut_ptr().cast(), 4 - off) };
            if n > 0 {
                off += n as usize;
            } else if n == 0 {
                break;
            } else if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            } else {
                break;
            }
        }
        if off == 4 {
            pid = i32::from_ne_bytes(buf);
        }
        off as isize
    });
    // SAFETY: our read end
    unsafe { libc::close(fds[0]) };
    match got? {
        4 => Ok(pid as u32),
        _ => Err(std::io::Error::other("detached spawn: no pid")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn spawn_detached_completes_setsid_before_returning() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("5").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let gpid = spawn_detached(&mut cmd, true, false).expect("spawn_detached failed");
        // Immediately on return, the grandchild must already be in its own session (sid == gpid).
        // SAFETY: plain libc getsid query on a PID we just spawned.
        let gsid = unsafe { libc::getsid(gpid as libc::pid_t) };
        let my_sid = unsafe { libc::getsid(0) };
        // Clean up the sleep child before asserting so failures never leak a process.
        // SAFETY: killing our own spawned sleep process.
        unsafe { libc::kill(gpid as libc::pid_t, libc::SIGKILL) };
        assert_eq!(gsid, gpid as libc::pid_t, "grandchild must already lead its own session");
        assert_ne!(gsid, my_sid, "grandchild session must be detached from parent session");
    }
}
