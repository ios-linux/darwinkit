//! `x86sim debug`: LLDB on an app (or any process) in a phone.
//!
//! Guest code is arm64 translated by libarm64jit, so the debug stub is in libarm64jit (linux/arm64jit/gdbstub.cpp). It
//! listens on <debug dir>/x86sim-dbg-<UDID>-<pid>.sock when asked (X86SIM_A64_DEBUG at launch, or at run time a request
//! file <debug dir>/x86sim-dbg-req-<UDID>-<pid> and SIGUSR1) and speaks the GDB remote protocol as debugserver does.
//! lldb connects with `process connect --plugin gdb-remote unix-connect://<socket>`.
//!
//! The MCP server's session (--start / --cmd / --stop) is a background process that drives lldb-dap (the Debug
//! Adapter Protocol: JSON over stdio) and answers one command per connection on a host-only 0700 socket under
//! `rundir::run_dir()/x86sim-lldb/`.
use crate::macho;
use crate::profile::linux_pid;
use crate::simctl::{self as sc, Dev};
use crate::swiftlldb::{self, SwiftLldb};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const SYSTEM_LLDB: &str = "/usr/bin/lldb";
const MAX_DAP_FRAME: usize = 16 * 1024 * 1024;
const MAX_DAP_HEADERS: usize = 64;
const MAX_DAP_HEADER_LINE: u64 = 4096;
const MAX_SESSION_LINE: u64 = 64 * 1024;

// ---- the process and its stub ---------------------------------------------------------------------------------------

/// Where the phone's processes put their debug sockets (issue #55): sim.env's X86SIM_A64_DEBUG_DIR, else the run dir
pub fn debug_dir(dev: &Dev) -> PathBuf {
    dev.sim_env("X86SIM_A64_DEBUG_DIR").map(|d| PathBuf::from(d.trim())).unwrap_or_else(|| crate::rundir::run_dir().to_path_buf())
}

pub fn udid(dev: &Dev) -> Result<String> {
    dev.sim_env("SIMULATOR_UDID").map(|u| u.trim().to_string()).ok_or_else(|| anyhow!("no device ({})", dev.dir.join("sim.env").display()))
}

fn argv0(hp: i32) -> Option<String> {
    let b = std::fs::read(format!("/proc/{hp}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(b.split(|c| *c == 0).next()?).into_owned())
}

/// The process ended before its stub was up (--wait looks for the app again)
struct Gone;

/// The process's stub socket: a running process is asked to start it (request file + SIGUSR1, again every 2 s). With
/// `exe`, first waits until the process runs it: a process found by bundle id can still be the launch helper.
fn ensure_stub(dir: &Path, udid: &str, gpid: i32, exe: Option<&Path>) -> Result<Result<PathBuf, Gone>> {
    let pre = format!("x86sim-dbg-{udid}-");
    // sockets of processes that were killed (an exit removes its own)
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(p) = n.strip_prefix(&pre).and_then(|r| r.strip_suffix(".sock")).and_then(|p| p.parse().ok()) {
            if linux_pid(p, udid).is_none() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let sock = dir.join(format!("{pre}{gpid}.sock"));
    let Some(hp) = linux_pid(gpid, udid) else {
        let _ = std::fs::remove_file(&sock);
        return if exe.is_some() { Ok(Err(Gone)) } else { Err(anyhow!("no process {gpid} in this device")) };
    };
    let end = Instant::now() + Duration::from_secs(15);
    if let Some(exe) = exe {
        let is_exe = || argv0(hp).is_some_and(|a| Path::new(&a).file_name() == exe.file_name());
        while !is_exe() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            if linux_pid(gpid, udid).is_none() {
                return Ok(Err(Gone));
            }
        }
        if !is_exe() {
            let _ = std::fs::remove_file(&sock);
        }
    }
    // never probed with connect(): the stub takes every connection as a debugger and stops the process
    let mut asked: Option<Instant> = None;
    while Instant::now() < end {
        if sock.exists() {
            return Ok(Ok(sock));
        }
        if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            asked = Some(Instant::now());
            let _ = std::fs::File::create(dir.join(format!("x86sim-dbg-req-{udid}-{gpid}")));
            // with the translator's value: taken even when the guest handles SIGUSR1 (host.cpp on_usr1)
            let val = libc::sigval { sival_ptr: crate::profile::TOOL_SIGVAL as *mut libc::c_void };
            if unsafe { libc::sigqueue(hp, libc::SIGUSR1, val) } != 0 && unsafe { libc::kill(hp, libc::SIGUSR1) } != 0 {
                return Err(anyhow!("no process {gpid} in this device"));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(anyhow!("process {gpid} did not start its debug stub (an older translator: use --launch)"))
}

/// ios / tvos / watchos / xros, from the executable's LC_BUILD_VERSION
fn macho_platform(exe: &Path) -> &'static str {
    let plat = std::fs::read(exe).ok().and_then(|b| {
        let (o, n) = macho::arm64_slice(&b)?;
        macho::Header::parse(&b[o..o + n])?.platform
    });
    match plat {
        Some(8) => "tvos",
        Some(9) => "watchos",
        Some(12) => "xros",
        _ => "ios",
    }
}

/// Rejects control characters, path separators, quotes, and LLDB command metacharacters in `CFBundleExecutable`.
fn validate_executable_name(name: &str) -> Result<&str> {
    anyhow::ensure!(!name.is_empty() && name != "." && name != "..", "invalid CFBundleExecutable {name:?}");
    anyhow::ensure!(
        !name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | '"' | '\'' | ';' | '`' | '$')),
        "unsafe character in CFBundleExecutable {name:?}"
    );
    Ok(name)
}

/// Validates a host path before embedding it into an LLDB attach command string.
fn validate_lldb_path<'a>(label: &str, p: &'a Path, allow_spaces: bool) -> Result<&'a str> {
    let s = p.to_str().ok_or_else(|| anyhow!("non-UTF-8 {label} path"))?;
    anyhow::ensure!(!s.is_empty(), "empty {label} path");
    anyhow::ensure!(
        !s.chars().any(|c| {
            c.is_control()
                || matches!(c, '"' | '\'' | '\\' | ';' | '`' | '$')
                || (!allow_spaces && c.is_whitespace())
        }),
        "unsafe character in {label} path {s:?}"
    );
    Ok(s)
}

/// Builds the LLDB attachCommands list after validating every interpolated path against command injection.
fn build_setup_commands(plat: &str, sdk: Option<&Path>, exe: Option<&Path>, syms: Option<&Path>, sock: &Path) -> Result<Vec<String>> {
    anyhow::ensure!(matches!(plat, "ios" | "tvos" | "watchos" | "xros"), "unsupported platform {plat:?}");
    let mut setup = vec!["settings set target.load-script-from-symbol-file false".to_string(), "platform select remote-ios".into()];
    if let Some(sdk) = sdk {
        let s = validate_lldb_path("SDK", sdk, true)?;
        setup.push(format!("settings set -g target.sdk-path \"{s}\""));
    }
    if let Some(e) = exe {
        let es = validate_lldb_path("executable", e, true)?;
        setup.push(format!("target create --arch arm64-apple-{plat}-simulator \"{es}\""));
        if let Some(sym) = syms {
            let ss = validate_lldb_path("symbols", sym, true)?;
            setup.push(format!("target symbols add \"{ss}\""));
        }
    }
    let socks = validate_lldb_path("debug socket", sock, false)?;
    setup.push(format!("process connect --plugin gdb-remote unix-connect://{socks}"));
    Ok(setup)
}

/// (Darwin pid, executable's Linux path) of a bundle id or pid; launches stopped or waits as asked
fn resolve(dev: &Dev, udid: &str, target: &str, launch: bool, wait: bool) -> Result<(i32, Option<PathBuf>)> {
    if let Ok(gpid) = target.parse::<i32>() {
        let exe = linux_pid(gpid, udid).and_then(argv0).map(|a| PathBuf::from(crate::appstate::linux_path(&a)));
        return Ok((gpid, exe));
    }
    let app = sc::app_info(dev, target)?;
    let exe_name = validate_executable_name(app["CFBundleExecutable"].as_str().unwrap_or_default())?;
    let exe = Path::new(&crate::appstate::linux_path(app["Path"].as_str().unwrap_or_default())).join(exe_name);
    if launch {
        // the stub parks the main thread before dyld_sim runs (X86SIM_A64_DEBUG=wait) until the debugger continues
        let mut l = sc::Launch { bundle: target.into(), terminate: true, ..Default::default() };
        l.env.insert("X86SIM_A64_DEBUG".into(), json!("wait"));
        let pid = sc::launch(dev, &l).with_context(|| format!("launch of {target} failed"))?;
        return Ok((pid as i32, Some(exe)));
    }
    match sc::pidof(dev, target, if wait { 3600.0 } else { 0.0 })? {
        Some(p) => Ok((p as i32, Some(exe))),
        None => Err(anyhow!("{target} is not running (x86sim launch {target}, or --launch / --wait)")),
    }
}

/// The DWARF file of a .dSYM (given, or <App>.app.dSYM next to the bundle), or the file given
fn find_symbols(exe: Option<&Path>, given: Option<&str>) -> Option<PathBuf> {
    let dwarf = |d: &Path| std::fs::read_dir(d.join("Contents/Resources/DWARF")).ok()?.flatten().next().map(|e| e.path());
    if let Some(g) = given {
        let g = Path::new(g);
        return Some(if g.is_dir() { dwarf(g).unwrap_or(g.into()) } else { g.into() });
    }
    let exe = exe?;
    let app = exe.parent()?;
    [app, exe].iter().find_map(|p| dwarf(&PathBuf::from(format!("{}.dSYM", p.display()))))
}

/// The simulator SDK the debug info names (DW_AT_LLVM_sysroot, the Swift AST's -sdk), if it is still there
fn recorded_sdk(files: &[&Path]) -> Option<PathBuf> {
    for f in files {
        let Ok(file) = std::fs::File::open(f) else { continue };
        let Ok(map) = (unsafe { memmap2::Mmap::map(&file) }) else { continue };
        let data = &map[..map.len().min(256 << 20)];
        let mut at = 0;
        while let Some(i) = data[at..].windows(9).position(|w| w == b"Simulator").map(|i| at + i) {
            at = i + 9;
            let rest = &data[at..];
            let digits = rest.iter().take_while(|c| c.is_ascii_digit() || **c == b'.').count();
            // `.sdk` after the version and a path end after it ("Simulator.sdk/", "Simulator27.2.sdk\0")
            let Some(k) = (0..=digits).rev().find(|&k| rest[k..].starts_with(b".sdk") && matches!(rest.get(k + 4), Some(b'/' | 0 | b'"'))) else { continue };
            let start = data[..i].iter().rposition(|c| matches!(c, 0 | b'\n' | b'"')).map_or(0, |s| s + 1);
            let Some(slash) = data[start..i].iter().position(|c| *c == b'/') else { continue };
            let sdk = PathBuf::from(String::from_utf8_lossy(&data[start + slash..at + k + 4]).into_owned());
            if sdk.join("SDKSettings.json").is_file() {
                return Some(sdk);
            }
        }
    }
    None
}

// ---- which lldb ---------------------------------------------------------------------------------------------------

/// The lldb to run, its lldb-dap (the session), and the Swift lldb's setup when it is that one
pub struct Lldb {
    pub lldb: PathBuf,
    pub dap: Option<PathBuf>,
    pub swift: Option<SwiftLldb>,
}

impl Lldb {
    /// The Swift toolchain's lldb (set up on first use) unless X86SIM_LLDB names one or X86SIM_SWIFT_LLDB=0; else
    /// /usr/bin/lldb. Notes go to stderr (stdout is JSON in the session modes).
    pub fn choose() -> Result<Lldb> {
        let sibling = |p: &Path| Some(p.with_file_name("lldb-dap")).filter(|d| d.is_file());
        if let Some(p) = std::env::var_os("X86SIM_LLDB").filter(|p| !p.is_empty()).map(PathBuf::from) {
            if !p.exists() {
                return Err(anyhow!("X86SIM_LLDB={} not found", p.display()));
            }
            return Ok(Lldb { dap: sibling(&p), lldb: p, swift: None });
        }
        if std::env::var("X86SIM_SWIFT_LLDB").as_deref() != Ok("0") {
            let mut say = |m: &str| eprintln!("x86sim debug: {m}");
            let info = swiftlldb::load().or_else(|| {
                (!swiftlldb::toolchains().is_empty()).then(|| say("setting up the Swift toolchain's lldb (once; x86sim dev setup lldb does the same)"))?;
                swiftlldb::ensure(&mut say)
            });
            if let Some(i) = info {
                return Ok(Lldb { lldb: i.lldb.clone(), dap: i.lldb_dap.clone(), swift: Some(i) });
            }
            say(&format!("no Swift lldb ({}): using {SYSTEM_LLDB}, which shows Swift values only as raw memory", swiftlldb::status().1));
        }
        let lldb = PathBuf::from(SYSTEM_LLDB);
        if !lldb.exists() {
            return Err(anyhow!("{SYSTEM_LLDB} not found (pacman -S lldb, x86sim dev setup swift, or X86SIM_LLDB=/path/to/lldb)"));
        }
        Ok(Lldb { dap: sibling(&lldb), lldb, swift: None })
    }

    pub fn command(&self, prog: &Path) -> Command {
        let mut c = Command::new(prog);
        SwiftLldb::apply_env(self.swift.as_ref(), &mut c);
        c
    }
}

/// What `x86sim debug` attaches to
pub struct Request<'a> {
    pub target: &'a str,
    pub launch: bool,
    pub wait: bool,
    pub symbols: Option<&'a str>,
}

/// An attached-to-be process: lldb's setup commands for it
pub struct Attach {
    pub gpid: i32,
    pub exe: Option<PathBuf>,
    pub sock: PathBuf,
    pub setup: Vec<String>,
}

/// Finds (or launches) the process, gets its stub up and makes lldb's setup commands
pub fn prepare(dev: &Dev, r: &Request, ll: &Lldb) -> Result<Attach> {
    let u = udid(dev)?;
    let dir = debug_dir(dev);
    let (mut gpid, mut exe) = resolve(dev, &u, r.target, r.launch, r.wait)?;
    // --wait: the first process found can be one that never becomes the app (a replaced launch): look again
    let mut sock = None;
    for _ in 0..20 {
        match ensure_stub(&dir, &u, gpid, exe.as_deref().filter(|_| r.wait))? {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(Gone) => (gpid, exe) = resolve(dev, &u, r.target, false, true)?,
        }
    }
    let sock = sock.ok_or_else(|| anyhow!("{} kept ending before its debug stub was up", r.target))?;
    let exe = exe.filter(|e| e.exists());
    let syms = find_symbols(exe.as_deref(), r.symbols);
    let plat = exe.as_deref().map_or("ios", macho_platform);
    let sdk = if ll.swift.as_ref().is_some_and(|s| s.resource_dir.is_some()) {
        // po / expression compile against the SDK the app was built with: another copy would define every shim twice.
        // Global (-g): lldb-dap selects a target of its own first, and new targets copy the global value
        let files: Vec<&Path> = syms.iter().chain(exe.iter()).map(|p| p.as_path()).collect();
        recorded_sdk(&files)
            .filter(|p| validate_lldb_path("SDK", p, true).is_ok())
            .or_else(|| swiftlldb::sim_sdk(plat))
    } else {
        None
    };
    let setup = build_setup_commands(plat, sdk.as_deref(), exe.as_deref(), syms.as_deref(), &sock)?;
    Ok(Attach { gpid, exe, sock, setup })
}

// ---- the session (lldb-dap) ----------------------------------------------------------------------------------------

fn session_dir() -> PathBuf {
    crate::rundir::run_dir().join("x86sim-lldb")
}

fn ensure_private_dir(d: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(d) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            if let Some(p) = d.parent() {
                let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p);
            }
            if let Err(e2) = std::fs::DirBuilder::new().mode(0o700).create(d) {
                if e2.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(e2).with_context(|| d.display().to_string());
                }
            }
        }
    }
    let m = std::fs::symlink_metadata(d).with_context(|| d.display().to_string())?;
    let uid = unsafe { libc::geteuid() };
    anyhow::ensure!(m.file_type().is_dir() && !m.file_type().is_symlink() && m.uid() == uid, "unsafe runtime dir {}", d.display());
    if m.mode() & 0o077 != 0 {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).with_context(|| d.display().to_string())?;
    }
    Ok(())
}

fn session_key(dev: &Dev) -> String {
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;
    let canon = std::fs::canonicalize(&dev.dir).unwrap_or_else(|_| dev.dir.clone());
    let h = sha2::Sha256::digest(canon.as_os_str().as_bytes());
    crate::hex(&h[..8])
}

pub fn session_sock(dev: &Dev) -> PathBuf {
    session_dir().join(format!("{}.sock", session_key(dev)))
}

fn pidfile(dev: &Dev) -> PathBuf {
    session_dir().join(format!("{}.pid", session_key(dev)))
}

fn logfile(dev: &Dev) -> PathBuf {
    session_dir().join(format!("{}.log", session_key(dev)))
}

fn peer_cred(c: &UnixStream) -> Option<libc::ucred> {
    use std::os::unix::io::AsRawFd;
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
    (r == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred)
}

fn same_host_ns(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    for ns in ["pid", "mnt", "user"] {
        let Ok(mine) = std::fs::read_link(format!("/proc/self/ns/{ns}")) else {
            return false;
        };
        let Ok(theirs) = std::fs::read_link(format!("/proc/{pid}/ns/{ns}")) else {
            return false;
        };
        if mine != theirs {
            return false;
        }
    }
    true
}

/// Verifies the connecting Unix peer has our effective UID and lives in the host namespaces (not a Darling guest).
fn peer_allowed(c: &UnixStream) -> bool {
    let Some(cred) = peer_cred(c) else { return false };
    cred.uid == unsafe { libc::geteuid() } && same_host_ns(cred.pid)
}

fn bind_session_socket(path: &Path) -> Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let _ = std::fs::remove_file(path);
    let ls = UnixListener::bind(path).with_context(|| path.display().to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).with_context(|| path.display().to_string())?;
    Ok(ls)
}

fn read_session_line(r: impl Read) -> Result<String> {
    let mut line = String::new();
    let mut br = BufReader::new(r.take(MAX_SESSION_LINE + 1));
    br.read_line(&mut line).context("reading debug session command")?;
    anyhow::ensure!(line.len() as u64 <= MAX_SESSION_LINE, "debug session command exceeds {MAX_SESSION_LINE} bytes");
    Ok(line)
}

pub fn session_alive(dev: &Dev) -> bool {
    let pid = std::fs::read_to_string(pidfile(dev)).ok().and_then(|s| s.trim().parse::<i32>().ok());
    pid.is_some_and(|p| unsafe { libc::kill(p, 0) } == 0) && session_sock(dev).exists()
}

fn open_private_file(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        std::fs::remove_file(path).with_context(|| path.display().to_string())?;
    }
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| path.display().to_string())?;
    anyhow::ensure!(f.metadata()?.is_file(), "unsafe non-regular file {}", path.display());
    f.set_permissions(std::fs::Permissions::from_mode(0o600)).with_context(|| path.display().to_string())?;
    Ok(f)
}

/// Starts the background session (`x86sim ctl debug --serve-session`): its first answer (setup, state, threads)
pub fn start(dev: &Dev, a: &Attach, ll: &Lldb, extra: &[String]) -> Result<Value> {
    if session_alive(dev) {
        return Err(anyhow!("a debug session is already running on this device (x86sim debug --stop)"));
    }
    let dap = ll.dap.as_ref().ok_or_else(|| anyhow!("no lldb-dap next to {} (the session needs it)", ll.lldb.display()))?;
    ensure_private_dir(&session_dir())?;
    let log = logfile(dev);
    let logf = open_private_file(&log)?;
    let cfg = json!({"dap": dap, "setup": a.setup, "extra": extra, "device": dev.dir});
    let mut c = ll.command(&crate::aot::bin());
    c.args(["ctl", "debug", "--serve-session", &cfg.to_string()]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(logf);
    // its own session: it outlives this command (and an MCP call's process group)
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut c, || (libc::setsid() >= 0).then_some(()).ok_or_else(std::io::Error::last_os_error)) };
    let mut child = c.spawn().context("starting the session")?;
    let pf = pidfile(dev);
    if let Ok(mut f) = open_private_file(&pf) {
        let _ = f.write_all(child.id().to_string().as_bytes());
    }
    let mut line = String::new();
    let _ = BufReader::new(child.stdout.take().unwrap()).read_line(&mut line);
    let mut v: Value = serde_json::from_str(line.trim()).map_err(|_| anyhow!("the lldb session ended at once (see {})", log.display()))?;
    let more = json!({"pid": a.gpid, "socket": a.sock, "executable": a.exe, "lldb": dap, "swift": ll.swift.is_some()});
    if let (Some(o), Value::Object(m)) = (v.as_object_mut(), more) {
        o.extend(m);
    }
    Ok(v)
}

/// One request to the session: its answer line
pub fn ask(dev: &Dev, req: &Value, timeout: f64) -> Result<String> {
    let mut s = UnixStream::connect(session_sock(dev)).map_err(|_| anyhow!("no debug session on this device (x86sim debug --start BUNDLEID)"))?;
    let safe_t = if timeout.is_finite() && timeout >= 0.0 { timeout.min(86_400.0) } else { 30.0 };
    let _ = s.set_read_timeout(Some(Duration::from_secs_f64(safe_t + 30.0)));
    writeln!(s, "{req}").context("the session")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).context("the session")?;
    Ok(line.trim_end().to_string())
}

/// Returns true for LLDB commands that can resume or step the inferior process
/// (and therefore may emit asynchronous `continued`/`stopped` DAP events).
fn may_resume_target(cmd: &str) -> bool {
    let mut parts = cmd.split_whitespace();
    let Some(first) = parts.next() else { return false };
    let f = first.to_ascii_lowercase();
    match f.as_str() {
        "c" | "cont" | "continue" | "n" | "next" | "ni" | "nexti" | "s" | "step" | "si" | "stepi"
        | "fin" | "finish" | "r" | "run" | "kill" | "detach" | "jump" | "j" | "until" | "u" => true,
        "process" | "pro" => matches!(
            parts.next().map(|s| s.to_ascii_lowercase()).as_deref(),
            Some("continue" | "c" | "launch" | "attach" | "detach" | "kill" | "signal")
        ),
        "thread" | "th" => matches!(
            parts.next().map(|s| s.to_ascii_lowercase()).as_deref(),
            Some("continue" | "c" | "step-in" | "step-out" | "step-over" | "step-inst" | "step-inst-over" | "until" | "return")
        ),
        // Read-only inspection, breakpoint, symbol, frame, and settings commands never resume execution.
        "bt" | "backtrace" | "frame" | "fr" | "up" | "down" | "register" | "reg" | "memory" | "mem"
        | "x" | "breakpoint" | "br" | "b" | "watchpoint" | "wa" | "image" | "im" | "target" | "ta"
        | "settings" | "set" | "disassemble" | "di" | "dis" | "source" | "list" | "l" | "help" | "h"
        | "version" | "platform" | "type" | "p" | "po" | "v" | "e" | "expr" | "expression" | "print" => false,
        // Unknown aliases might resume; allow a brief condvar check.
        _ => true,
    }
}

#[derive(Default)]
struct DapState {
    responses: HashMap<i64, Value>,
    /// stopped / running / exited
    state: &'static str,
    stops: u64,
    console: String,
    ended: bool,
}

/// An lldb-dap child: requests out, responses and events in (a reader thread)
struct Dap {
    stdin: ChildStdin,
    child: Child,
    seq: i64,
    sh: Arc<(Mutex<DapState>, Condvar)>,
}

impl Drop for Dap {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None) | Err(_)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Dap {
    fn spawn(prog: &Path) -> std::io::Result<Dap> {
        // repl-mode command: every evaluate is an lldb command
        let mut cmd = Command::new(prog);
        cmd.args(["--repl-mode", "command"]).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = crate::proc_guard::spawn_guarded(&mut cmd)?;
        let sh = Arc::new((Mutex::new(DapState { state: "none", ..Default::default() }), Condvar::new()));
        let (out, sh2) = (child.stdout.take().unwrap(), sh.clone());
        std::thread::spawn(move || {
            let mut r = BufReader::new(out);
            while let Some(m) = read_frame(&mut r) {
                let (lock, cv) = &*sh2;
                let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                match (m["type"].as_str(), m["event"].as_str()) {
                    (Some("response"), _) => {
                        s.responses.insert(m["request_seq"].as_i64().unwrap_or(-1), m);
                    }
                    (_, Some("stopped")) => {
                        s.state = "stopped";
                        s.stops += 1;
                    }
                    (_, Some("continued")) => s.state = "running",
                    (_, Some("exited")) => s.state = "exited",
                    (_, Some("output")) if m["body"]["category"] == "console" => s.console.push_str(m["body"]["output"].as_str().unwrap_or_default()),
                    _ => {}
                }
                cv.notify_all();
            }
            sh2.0.lock().unwrap_or_else(|e| e.into_inner()).ended = true;
            sh2.1.notify_all();
        });
        Ok(Dap { stdin: child.stdin.take().unwrap(), child, seq: 0, sh })
    }

    fn send(&mut self, command: &str, args: Value) -> i64 {
        self.seq += 1;
        let b = json!({"seq": self.seq, "type": "request", "command": command, "arguments": args}).to_string();
        let _ = write!(self.stdin, "Content-Length: {}\r\n\r\n{b}", b.len());
        let _ = self.stdin.flush();
        self.seq
    }

    /// Waits until `f` gives a value or `timeout` passes (10 ms wakeup slices for responsive readiness polling)
    fn wait<T>(&self, timeout: Duration, mut f: impl FnMut(&mut DapState) -> Option<T>) -> Option<T> {
        let (lock, cv) = &*self.sh;
        let end = Instant::now() + timeout;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = f(&mut s) {
                return Some(v);
            }
            let left = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
            if s.ended {
                return None;
            }
            s = cv.wait_timeout(s, left.min(Duration::from_millis(10))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// A request's response; Err with its message when it failed or none came
    fn request(&mut self, command: &str, args: Value, timeout: Duration) -> Result<Value, String> {
        let seq = self.send(command, args);
        let r = self.wait(timeout, |s| s.responses.remove(&seq)).ok_or_else(|| format!("lldb-dap gave no answer to {command}"))?;
        if r["success"] == true {
            return Ok(r);
        }
        Err(r["body"]["error"]["format"].as_str().or(r["message"].as_str()).unwrap_or("failed").to_string())
    }

    /// One lldb command's output
    fn eval(&mut self, cmd: &str, timeout: Duration) -> Result<String, String> {
        let r = self.request("evaluate", json!({"expression": cmd, "context": "repl"}), timeout)?;
        Ok(r["body"]["result"].as_str().unwrap_or_default().to_string())
    }

    fn snapshot(&self) -> (&'static str, u64) {
        let s = self.sh.0.lock().unwrap_or_else(|e| e.into_inner());
        (s.state, s.stops)
    }

    /// Runs a command; a resume waits up to `timeout` for the next stop. A new stop adds the thread list.
    fn run(&mut self, cmd: &str, timeout: f64) -> Value {
        let (before, stops) = self.snapshot();
        let mut out = match self.eval(cmd, Duration::from_secs(60)) {
            Ok(o) => o,
            Err(e) => return json!({"ok": false, "error": e}),
        };
        let safe_t = if timeout.is_finite() && timeout >= 0.0 { timeout.min(86_400.0) } else { 30.0 };
        if may_resume_target(cmd) {
            // A resume command may emit its `continued`/`stopped` DAP event right after the evaluate
            // response. Poll/wait via condvar in 10 ms slices (up to 150 ms) instead of sleeping 500 ms
            // unconditionally on every non-resuming inspection command.
            let _ = self.wait(Duration::from_millis(150), |s| (s.state == "running" || s.stops != stops || s.state == "exited").then_some(()));
        }
        if self.snapshot().0 == "running" {
            let _ = self.wait(Duration::from_secs_f64(safe_t), |s| (s.state != "running").then_some(()));
        }
        let ok = !has_error(&out);
        let (state, now) = self.snapshot();
        if state == "stopped" && (before != "stopped" || now != stops) {
            out += &self.eval("thread list", Duration::from_secs(60)).unwrap_or_default();
        }
        json!({"ok": ok, "output": out, "state": state})
    }
}

/// One DAP message (Content-Length framed JSON), bounded against memory DoS
fn read_frame(r: &mut impl BufRead) -> Option<Value> {
    let mut len = None;
    let mut saw_end = false;
    for _ in 0..MAX_DAP_HEADERS {
        let mut h = String::new();
        let n = (&mut *r).take(MAX_DAP_HEADER_LINE + 1).read_line(&mut h).ok()?;
        if n == 0 || h.len() as u64 > MAX_DAP_HEADER_LINE {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            saw_end = true;
            break;
        }
        if let Some((_, v)) = h.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
            len = v.trim().parse::<usize>().ok();
        }
    }
    if !saw_end {
        return None;
    }
    let len = len.filter(|&l| l <= MAX_DAP_FRAME)?;
    let mut b = vec![0; len];
    r.read_exact(&mut b).ok()?;
    serde_json::from_slice(&b).ok()
}

/// lldb printed an error (lldb-dap answers every command as a success)
fn has_error(out: &str) -> bool {
    out.lines().any(|l| l.starts_with("error:"))
}

/// The attach commands' outputs, from lldb-dap's console echo ("(lldb) <command>" then its output)
fn split_setup(console: &str, cmds: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let body = console.split_once("Running attachCommands:\n").map_or("", |(_, b)| b);
    for l in body.lines().map(|l| l.trim_end_matches('\r')) {
        match cmds.get(out.len()) {
            Some(c) if l == format!("(lldb) {c}") => out.push((c.clone(), String::new())),
            _ => {
                if let Some(last) = out.last_mut() {
                    last.1 += l;
                    last.1.push('\n');
                }
            }
        }
    }
    out
}

/// The session process (`x86sim ctl debug --serve-session CONFIG`): attaches through lldb-dap, prints its first
/// answer on stdout, then serves the session socket until --stop
pub fn serve(cfg: &Value) -> Result<()> {
    let dev = Dev::new(cfg["device"].as_str().unwrap_or_default());
    let strs = |k: &str| -> Vec<String> { cfg[k].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect() };
    let (setup, extra) = (strs("setup"), strs("extra"));
    let mut dap = Dap::spawn(Path::new(cfg["dap"].as_str().unwrap_or_default())).context("lldb-dap")?;
    let first = (|| -> std::result::Result<Value, String> {
        let init = json!({"adapterID": "x86sim", "clientID": "x86sim", "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path"});
        dap.request("initialize", init, Duration::from_secs(30))?;
        let attach = dap.send("attach", json!({"attachCommands": setup, "stopOnEntry": true}));
        dap.request("configurationDone", json!({}), Duration::from_secs(120))?;
        let r = dap.wait(Duration::from_secs(120), |s| s.responses.remove(&attach)).ok_or("lldb-dap gave no answer to attach")?;
        let console = std::mem::take(&mut dap.sh.0.lock().unwrap().console);
        let n = setup.len();
        let mut items: Vec<Value> = split_setup(&console, &setup)
            .into_iter()
            .enumerate()
            .map(|(i, (c, o))| {
                let st = if i + 1 == n && r["success"] == true { "stopped" } else { "none" };
                json!({"command": c, "ok": !has_error(&o), "output": o, "state": st})
            })
            .collect();
        if r["success"] != true {
            return Err(r["body"]["error"]["format"].as_str().unwrap_or("attach failed").to_string());
        }
        for c in &extra {
            let mut res = dap.run(c, 60.0);
            res["command"] = json!(c);
            items.push(res);
        }
        let threads = dap.eval("thread list", Duration::from_secs(60))?;
        let state = dap.snapshot().0;
        Ok(json!({"setup": items, "ok": state == "stopped", "state": state, "threads": threads}))
    })();
    let first = first.map_err(|e| {
        println!("{}", json!({"ok": false, "error": e}));
        let _ = std::fs::remove_file(pidfile(&dev));
        anyhow!(e)
    })?;
    println!("{first}");
    // the starter reads one line: stdout goes nowhere from here on
    if let Ok(null) = std::fs::File::open("/dev/null") {
        unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), 1) };
    }
    let path = session_sock(&dev);
    let ls = bind_session_socket(&path)?;
    for c in ls.incoming().flatten() {
        if !peer_allowed(&c) {
            let _ = writeln!(&c, "{}", json!({"ok": false, "error": "unauthorized peer"}));
            continue;
        }
        let Ok(line) = read_session_line(&c) else {
            let _ = writeln!(&c, "{}", json!({"ok": false, "error": "command too large"}));
            continue;
        };
        let req: Value = serde_json::from_str(&line).unwrap_or_else(|_| json!({}));
        let cmd = req["cmd"].as_str().unwrap_or_default();
        let (ans, stop) = match cmd {
            "__stop__" => {
                let _ = dap.request("disconnect", json!({"terminateDebuggee": false}), Duration::from_secs(10));
                (json!({"ok": true, "state": "detached"}), true)
            }
            // lldb repeats the last command on an empty line
            c if c.trim().is_empty() => (json!({"ok": false, "error": "no command"}), false),
            c => (dap.run(c, req["timeout"].as_f64().unwrap_or(30.0)), dap.sh.0.lock().unwrap().ended),
        };
        let _ = writeln!(&c, "{ans}");
        if stop {
            break;
        }
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(pidfile(&dev));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_split_from_console() {
        let cmds = vec!["platform select remote-ios".to_string(), "process connect x".to_string()];
        let console = "To get started\nRunning attachCommands:\n(lldb) platform select remote-ios\n  Platform: remote-ios\n(lldb) process connect x\nProcess 7 stopped\r\n";
        let s = split_setup(console, &cmds);
        assert_eq!(s, vec![(cmds[0].clone(), "  Platform: remote-ios\n".into()), (cmds[1].clone(), "Process 7 stopped\n".into())]);
    }

    #[test]
    fn frames() {
        let mut r = std::io::Cursor::new(b"Content-Length: 10\r\n\r\n{\"seq\": 1}Content-Length: 2\r\n\r\n{}".to_vec());
        assert_eq!(read_frame(&mut r), Some(json!({"seq": 1})));
        assert_eq!(read_frame(&mut r), Some(json!({})));
        assert_eq!(read_frame(&mut r), None);
    }

    #[test]
    fn sdk_in_debug_info() {
        let d = std::env::temp_dir().join(format!("dbg-sdk-{}", std::process::id()));
        let sdk = d.join("sdks/iPhoneSimulator27.2.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(sdk.join("SDKSettings.json"), "{}").unwrap();
        let f = d.join("dwarf");
        std::fs::write(&f, format!("junk\0Simulator\0-sdk\0{}\0more", sdk.display())).unwrap();
        assert_eq!(recorded_sdk(&[&f]), Some(sdk));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn session_socket_lives_in_host_rundir_with_strict_perms_and_peercred() {
        use std::os::unix::fs::PermissionsExt;
        let dev = Dev::new(std::env::temp_dir().join(format!("dbg-dev-{}", std::process::id())));
        let sock = session_sock(&dev);
        assert!(!sock.starts_with(dev.data().join("tmp")), "socket must not live in guest-writable data/tmp: {}", sock.display());
        assert!(sock.starts_with(crate::rundir::run_dir()), "socket must live under host run_dir: {}", sock.display());
        assert!(!pidfile(&dev).starts_with(dev.data().join("tmp")));
        assert!(!logfile(&dev).starts_with(dev.data().join("tmp")));

        let tmp_dir = std::env::temp_dir().join(format!("dbg-socktest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let test_sock = tmp_dir.join("lldb.sock");
        let _ls = bind_session_socket(&test_sock).unwrap();
        assert_eq!(std::fs::symlink_metadata(&tmp_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::symlink_metadata(&test_sock).unwrap().permissions().mode() & 0o777, 0o600);
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(peer_allowed(&a));

        // open_private_file unlinks a pre-existing symlink without touching its target and creates a 0600 regular file
        let victim = tmp_dir.join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let log_link = tmp_dir.join("session.log");
        std::os::unix::fs::symlink(&victim, &log_link).unwrap();
        let mut f = open_private_file(&log_link).unwrap();
        f.write_all(b"logdata").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let lm = std::fs::symlink_metadata(&log_link).unwrap();
        assert!(!lm.file_type().is_symlink());
        assert_eq!(lm.permissions().mode() & 0o777, 0o600);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn attach_commands_reject_lldb_injection_payloads() {
        let sock = Path::new("/run/user/1000/x86sim-dbg-u-1.sock");
        assert!(validate_executable_name("MyApp").is_ok());
        assert!(validate_executable_name("MyApp\"\nscript __import__('os').system('id')").is_err());
        assert!(validate_executable_name("MyApp\"; platform shell id").is_err());
        assert!(validate_executable_name("MyApp`id`").is_err());
        assert!(validate_executable_name("../escape").is_err());
        assert!(validate_executable_name("dir/exe").is_err());
        assert!(validate_executable_name("a\\b").is_err());

        // Safe paths succeed
        let cmds = build_setup_commands(
            "ios",
            Some(Path::new("/opt/sdks/iPhoneSimulator27.2.sdk")),
            Some(Path::new("/var/apps/My App.app/MyApp")),
            Some(Path::new("/var/apps/MyApp.app.dSYM/Contents/Resources/DWARF/MyApp")),
            sock,
        )
        .unwrap();
        assert_eq!(cmds.len(), 6);

        // Injection via executable path, symbols path, SDK path, or socket path fails closed
        assert!(build_setup_commands("ios", None, Some(Path::new("/tmp/App\"\nplatform shell id")), None, sock).is_err());
        assert!(build_setup_commands("ios", None, Some(Path::new("/tmp/App")), Some(Path::new("/tmp/sym\"; script import os")), sock).is_err());
        assert!(build_setup_commands("ios", None, Some(Path::new("/tmp/App")), Some(Path::new("/tmp/sym`id`")), sock).is_err());
        assert!(build_setup_commands("ios", Some(Path::new("/tmp/sdk\\evil")), None, None, sock).is_err());
        assert!(build_setup_commands("ios", None, None, None, Path::new("/tmp/s k.sock")).is_err());
    }

    #[test]
    fn oversized_dap_frame_and_session_line_are_rejected() {
        let huge = format!("Content-Length: {}\r\n\r\n{{}}", MAX_DAP_FRAME + 1);
        let mut cur = std::io::Cursor::new(huge.into_bytes());
        assert_eq!(read_frame(&mut cur), None);

        let too_long = "a".repeat(MAX_SESSION_LINE as usize + 16) + "\n";
        assert!(read_session_line(std::io::Cursor::new(too_long.into_bytes())).is_err());
    }

    #[test]
    fn may_resume_target_distinguishes_inspection_from_resume_commands() {
        assert!(!may_resume_target("bt"));
        assert!(!may_resume_target("thread backtrace"));
        assert!(!may_resume_target("frame variable x"));
        assert!(!may_resume_target("po self"));
        assert!(!may_resume_target("breakpoint set -n main"));
        assert!(!may_resume_target("register read"));
        assert!(may_resume_target("c"));
        assert!(may_resume_target("continue"));
        assert!(may_resume_target("n"));
        assert!(may_resume_target("step"));
        assert!(may_resume_target("finish"));
        assert!(may_resume_target("process continue"));
        assert!(may_resume_target("thread step-over"));
    }
}
