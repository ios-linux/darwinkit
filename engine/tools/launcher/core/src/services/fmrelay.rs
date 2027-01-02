//! FoundationModels relay to a Mac with Apple Intelligence (`x86sim ctl fmrelay SOCKET USER@MAC`, the boot with
//! X86SIM_FM_RELAY). com.x86sim.mmhost (host/mmhost) plays the Mac's com.apple.modelmanager.simulator in the phone and
//! hands each connection's serialized XPC to SOCKET; each is pumped unchanged through ssh to fmrelay-mac
//! (host/mmhost/fmrelay-mac.c), built on the Mac at start into ~/Library/Caches/x86sim-fmrelay/<hash>/ over one shared
//! ssh master. Mac unreachable: connections close at once (and for 30 s after), so mmhost cancels them.
//! X86SIM_FMRELAY_TRACE=1|2: fmrelay-mac logs each frame.
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Rejects SSH option injection (leading `-`), control characters, NUL bytes, and whitespace in the Mac target.
fn validate_mac(mac: &str) -> std::io::Result<()> {
    if mac.is_empty() || mac.starts_with('-') || mac.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid fmrelay ssh target {mac:?}"),
        ));
    }
    Ok(())
}

fn peer_uid_ok(c: &UnixStream) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are valid out-parameters for SO_PEERCRED
    let r = unsafe {
        libc::getsockopt(
            c.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    r == 0 && len as usize == std::mem::size_of::<libc::ucred>() && cred.uid == unsafe { libc::geteuid() }
}

fn ensure_private_socket_dir(d: &Path) -> std::io::Result<()> {
    if let Err(e) = std::fs::symlink_metadata(d) {
        if e.kind() == std::io::ErrorKind::NotFound {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
        } else {
            return Err(e);
        }
    }
    let m = std::fs::symlink_metadata(d)?;
    let uid = unsafe { libc::geteuid() };
    if !m.file_type().is_dir() || m.file_type().is_symlink() || m.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("unsafe socket directory {}", d.display()),
        ));
    }
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn bind_private_socket(sock: &Path) -> std::io::Result<UnixListener> {
    if let Some(d) = sock.parent().filter(|d| !d.as_os_str().is_empty()) {
        ensure_private_socket_dir(d)?;
    }
    let _ = std::fs::remove_file(sock);
    let l = UnixListener::bind(sock)?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

const FILES: [&str; 2] = ["xpcwire.h", "fmrelay-mac.c"];
const RETRY: Duration = Duration::from_secs(30);
static STOP_FD: AtomicI32 = AtomicI32::new(-1);

/// A hash of the Mac end's sources: a changed source builds it again
pub fn tag_of(src: &Path) -> std::io::Result<String> {
    let mut h = Sha256::new();
    for f in FILES {
        h.update(f.as_bytes());
        h.update([0]);
        h.update(std::fs::read(src.join(f))?);
    }
    Ok(crate::hex(&h.finalize()[..8]))
}

#[derive(Default)]
struct State {
    master: Option<Child>,
    remote: Option<String>,
    /// the Mac could not be reached then: connections fail at once for RETRY
    failed: Option<Instant>,
}

struct Relay {
    sock: PathBuf,
    sock_id: Mutex<Option<(u64, u64)>>,
    mac: String,
    src: PathBuf,
    ctl: PathBuf,
    tag: String,
    st: Mutex<State>,
    master_pid: AtomicI32,
}

fn alive(c: &mut Child) -> bool {
    matches!(c.try_wait(), Ok(None))
}

fn quiet(mut c: Command) -> bool {
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

impl Relay {
    fn ssh(&self, args: &[&str]) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "ServerAliveInterval=15", "-o"])
            .arg(format!("ControlPath={}", self.ctl.display()))
            .args(args)
            .arg("--")
            .arg(&self.mac);
        c
    }

    /// The remote command once the ssh master is up and fmrelay-mac built
    fn ready(&self) -> Option<String> {
        let mut st = self.st.lock().unwrap();
        if let (Some(r), Some(m)) = (st.remote.clone(), st.master.as_mut()) {
            if alive(m) {
                return Some(r);
            }
        }
        if st.failed.is_some_and(|f| f.elapsed() < RETRY) {
            return None;
        }
        st.remote = self.connect(&mut st);
        if st.remote.is_none() {
            st.failed = Some(Instant::now());
            tracing::warn!("cannot reach {} or build fmrelay-mac there", self.mac);
        }
        st.remote.clone()
    }

    fn connect(&self, st: &mut State) -> Option<String> {
        if let Some(mut m) = st.master.take() {
            // SIGTERM: ssh removes its control socket
            unsafe { libc::kill(m.id() as i32, libc::SIGTERM) };
            std::thread::spawn(move || m.wait());
        }
        let mut master_cmd = self.ssh(&["-M", "-N", "-o", "ControlPersist=no"]);
        master_cmd.stdin(Stdio::null()).stdout(Stdio::null());
        let master = crate::proc_guard::spawn_guarded(&mut master_cmd).ok()?;
        self.master_pid.store(master.id() as i32, Ordering::SeqCst);
        let m = st.master.insert(master);
        // up to 10 s for the master's socket
        let mut up = false;
        for _ in 0..100 {
            if !alive(m) {
                return None;
            }
            up = quiet(self.ssh(&["-O", "check"]));
            if up {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let d = format!("Library/Caches/x86sim-fmrelay/{}", self.tag);
        let build = format!(
            "set -e; d=\"$HOME/{d}\"; [ -x \"$d/fmrelay-mac\" ] && exit 0; rm -rf \"$HOME/Library/Caches/x86sim-fmrelay\"; \
             mkdir -p \"$d\"; cd \"$d\"; tar xf -; clang -O1 -Wall -o fmrelay-mac.tmp fmrelay-mac.c >&2; mv fmrelay-mac.tmp fmrelay-mac"
        );
        let tar = Command::new("tar").args(["cf", "-", "-C"]).arg(&self.src).args(FILES).stderr(Stdio::null()).output().ok().filter(|o| up && o.status.success())?.stdout;
        let mut build_cmd = self.ssh(&[]);
        build_cmd.arg(&build).stdin(Stdio::piped()).stdout(Stdio::null());
        let mut c = crate::proc_guard::spawn_guarded(&mut build_cmd).ok()?;
        let mut si = c.stdin.take()?;
        let w = std::thread::spawn(move || si.write_all(&tar));
        let ok = c.wait().is_ok_and(|s| s.success());
        let _ = w.join();
        if !ok {
            return None;
        }
        let tr: String = std::env::var("X86SIM_FMRELAY_TRACE").unwrap_or_default().chars().filter(char::is_ascii_digit).collect();
        tracing::info!("relaying to {} (fmrelay-mac {})", self.mac, self.tag);
        Some(format!("X86SIM_FMRELAY_TRACE={tr} exec \"$HOME/{d}/fmrelay-mac\""))
    }

    /// One connection pumped both ways through its own ssh; without the Mac it is just closed (mmhost cancels it)
    fn serve(&self, c: UnixStream) {
        let Some(remote) = self.ready() else { return };
        let mut conn_cmd = self.ssh(&[]);
        conn_cmd.arg(&remote).stdin(Stdio::piped()).stdout(Stdio::piped());
        let Ok(mut p) = crate::proc_guard::spawn_guarded(&mut conn_cmd) else { return };
        let pid = p.id();
        tracing::debug!("connection -> ssh pid {pid}");
        let (mut si, mut so) = (p.stdin.take().unwrap(), p.stdout.take().unwrap());
        let up = c.try_clone().map(|mut r| std::thread::spawn(move || std::io::copy(&mut r, &mut si)));
        let _ = std::io::copy(&mut so, &mut &c);
        let _ = c.shutdown(std::net::Shutdown::Both);
        let _ = up.map(|t| t.join());
        let st = super::wait_timeout(&mut p, Duration::from_secs(5));
        if st.is_none() {
            let _ = p.kill();
            let _ = p.wait();
        }
        tracing::debug!("connection ended (ssh pid {pid}, {})", st.map_or("killed".into(), |s| s.to_string()));
    }

    /// SIGTERM / SIGINT / SIGHUP: the ssh master ends, the socket goes
    fn stop(&self) -> ! {
        // Avoid signaling a reused PID: prefer terminating the live Child handle under st when available.
        let mut stopped = false;
        if let Ok(mut st) = self.st.try_lock() {
            if let Some(mut m) = st.master.take() {
                if alive(&mut m) {
                    quiet(self.ssh(&["-O", "exit"]));
                    unsafe { libc::kill(m.id() as i32, libc::SIGTERM) };
                    let _ = super::wait_timeout(&mut m, Duration::from_secs(2));
                }
                self.master_pid.store(0, Ordering::SeqCst);
                stopped = true;
            }
        }
        if !stopped {
            let pid = self.master_pid.swap(0, Ordering::SeqCst);
            if pid > 0 {
                quiet(self.ssh(&["-O", "exit"]));
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        // Only unlink self.sock if this process bound it and the path still refers to that exact inode.
        if let Some(mine) = *self.sock_id.lock().unwrap() {
            if std::fs::symlink_metadata(&self.sock).ok().map(|m| (m.dev(), m.ino())) == Some(mine) {
                let _ = std::fs::remove_file(&self.sock);
            }
        }
        if let Some(ctl_dir) = self.ctl.parent() {
            let _ = std::fs::remove_dir_all(ctl_dir);
        }
        std::process::exit(0)
    }
}

/// Relays until a stop signal. `src`: host/mmhost (the Mac end's sources).
pub fn run(sock: PathBuf, mac: String, src: PathBuf) -> std::io::Result<()> {
    validate_mac(&mac)?;
    let run_dir = crate::rundir::run_dir();
    ensure_private_socket_dir(run_dir)?;
    let d = run_dir.join(format!("x86sim-fmrelay-{}-{}", std::process::id(), &crate::share::random_token()[..12]));
    std::fs::DirBuilder::new().mode(0o700).create(&d)?;
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _dir_guard = DirCleanup(d.clone());
    let relay = Arc::new(Relay {
        sock: sock.clone(),
        sock_id: Mutex::new(None),
        mac,
        tag: tag_of(&src)?,
        src,
        ctl: d.join("ssh"),
        st: Mutex::default(),
        master_pid: AtomicI32::new(0),
    });
    // a handler writes to a pipe that a thread waits on: a blocked signal mask would pass to the ssh children
    let mut fds = [0i32; 2];
    // SAFETY: room for both ends; the handler only calls write(2)
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0 {
        STOP_FD.store(fds[1], Ordering::SeqCst);
        extern "C" fn on_signal(_: libc::c_int) {
            unsafe { libc::write(STOP_FD.load(Ordering::SeqCst), [1u8].as_ptr().cast(), 1) };
        }
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            unsafe { libc::signal(s, on_signal as *const () as libc::sighandler_t) };
        }
        let relay = relay.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 1];
            loop {
                let n = unsafe { libc::read(fds[0], b.as_mut_ptr().cast(), 1) };
                if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            relay.stop();
        });
    }
    let l = bind_private_socket(&sock)?;
    if let Ok(m) = std::fs::symlink_metadata(&sock) {
        *relay.sock_id.lock().unwrap() = Some((m.dev(), m.ino()));
    }
    tracing::info!("listening on {} for {}", sock.display(), relay.mac);
    // connect and build ahead of the first request
    let r = relay.clone();
    std::thread::spawn(move || r.ready());
    for c in l.incoming().flatten() {
        if !peer_uid_ok(&c) {
            continue;
        }
        let relay = relay.clone();
        std::thread::spawn(move || relay.serve(c));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_target_rejects_option_injection_and_uses_end_of_options() {
        assert!(validate_mac("alice@mac.local").is_ok());
        assert!(validate_mac("192.168.1.5").is_ok());
        assert!(validate_mac("-oProxyCommand=id").is_err());
        assert!(validate_mac("--version").is_err());
        assert!(validate_mac("alice@mac -oProxyCommand=id").is_err());
        assert!(validate_mac("alice@mac\n-oProxyCommand=id").is_err());
        assert!(validate_mac("").is_err());

        let r = Relay {
            sock: PathBuf::from("/tmp/s"),
            sock_id: Mutex::new(None),
            mac: "alice@mac.local".into(),
            src: PathBuf::from("/tmp"),
            ctl: PathBuf::from("/tmp/ctl"),
            tag: "0123".into(),
            st: Mutex::default(),
            master_pid: AtomicI32::new(0),
        };
        let cmd = r.ssh(&["-O", "check"]);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let dash_pos = args.iter().position(|a| a == "--").expect("missing -- option separator");
        assert_eq!(args.get(dash_pos + 1).map(String::as_str), Some("alice@mac.local"));
    }

    #[test]
    fn socket_is_0600_and_checks_peercred() {
        let dir = std::env::temp_dir().join(format!("x86sim-fmrelay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Pre-existing 0755 directory is tightened to 0700 before bind
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = dir.join("fmrelay.sock");
        let _l = bind_private_socket(&sock).unwrap();
        assert_eq!(std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(peer_uid_ok(&a));
        // Symlinked parent directory is rejected
        let link = std::env::temp_dir().join(format!("x86sim-fmrelay-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(bind_private_socket(&link.join("s.sock")).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
