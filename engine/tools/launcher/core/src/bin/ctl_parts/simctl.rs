//! x86sim ctl simctl: simctl's developer commands for the configured device (core simctl.rs)
use super::{catch, stopped};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use x86sim_core::simctl::{self as sc, Dev};

/// K=V
fn kv(s: &str) -> Result<(String, String), String> {
    s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).ok_or_else(|| format!("{s}: not K=V"))
}

#[derive(Parser)]
enum Cmd {
    /// One host/openurl request and its answer (JSON), for host/ideagent
    #[command(name = "_request", hide = true)]
    Request {
        cmd: String,
        #[arg(default_value = "{}")]
        kw: String,
        #[arg(long, default_value_t = 60.0)]
        timeout: f64,
    },
    /// An .app, .ipa, .xcarchive, .zip, .tar(.gz) or http(s) URL (a device build is made a simulator app first)
    Install {
        app: String,
    },
    Uninstall {
        bundle: String,
    },
    /// A program run in the device: its output and exit status (SIMCTL_CHILD_* variables passed on)
    Spawn {
        #[arg(long, value_parser = kv)]
        env: Vec<(String, String)>,
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
        /// UID reported to the spawned process (default 501 for user binaries; pass 0 for root)
        #[arg(long)]
        uid: Option<u32>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, value_name = "PROGRAM [ARGS]")]
        cmd: Vec<String>,
    },
    /// Opens an app (SIMCTL_CHILD_NAME=value here: NAME=value in its environment)
    Launch {
        /// stream the app's stdout / stderr here until Ctrl-C, --console-secs or the app's exit
        #[arg(long, overrides_with = "console_pty")]
        console: bool,
        /// as --console, through a pseudo-terminal (the app's stdout / stderr are a tty)
        #[arg(long, overrides_with = "console")]
        console_pty: bool,
        #[arg(long)]
        console_secs: Option<f64>,
        #[arg(long)]
        stdout: Option<String>,
        #[arg(long)]
        stderr: Option<String>,
        #[arg(short = 'w', long)]
        wait_for_debugger: bool,
        #[arg(long)]
        terminate_running_process: bool,
        /// the app's os_log to <data>/var/log/oslog.<executable>.<pid>.log (x86sim log stream)
        #[arg(long)]
        oslog: bool,
        #[arg(long, value_parser = kv)]
        env: Vec<(String, String)>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, value_name = "BUNDLE_ID [ARGS]")]
        cmd: Vec<String>,
    },
    Terminate {
        bundle: String,
    },
    #[command(name = "get_app_container")]
    GetAppContainer {
        bundle: String,
        /// app, data, groups or a group id
        #[arg(default_value = "app")]
        kind: String,
    },
    Listapps {
        #[arg(long)]
        json: bool,
    },
    /// A simulated remote notification: [BUNDLE_ID] PAYLOAD.json (- for stdin; no bundle id: the payload's
    /// "Simulator Target Bundle")
    Push {
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
    },
    Pidof {
        bundle: String,
    },
    /// set <lat>,<lon> | clear | list | run <scenario> | start|run [--speed=] [--distance=|--interval=] <lat>,<lon>...
    Location {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// grant|revoke|reset <service> [<bundle id>]
    Privacy {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Images and videos into the Photos library
    Addmedia {
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Add a contact to the Contacts store
    Addcontact {
        given: String,
        #[arg(long)]
        family: Option<String>,
        #[arg(long)]
        phone: Option<String>,
        #[arg(long)]
        email: Option<String>,
    },
    /// stream: the os_log of the device's processes as it comes (--app: relaunched with its os_log to a file)
    Log {
        #[arg(value_parser = ["stream"])]
        stream: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        process: Option<String>,
        #[arg(long = "match")]
        matching: Option<String>,
    },
    Io {
        #[command(subcommand)]
        cmd: IoCmd,
    },
    /// The app's information, as simctl appinfo prints it
    Appinfo {
        bundle: String,
    },
    /// The app's data container replaced by an .xcappdata package's AppData
    #[command(name = "install_app_data")]
    InstallAppData {
        path: String,
    },
    #[command(name = "icloud_sync")]
    IcloudSync,
}

#[derive(Subcommand)]
enum IoCmd {
    Screenshot {
        #[arg(default_value = "screenshot.png")]
        out: String,
    },
    /// Until Ctrl-C, SIGTERM or --secs
    #[command(name = "recordVideo")]
    RecordVideo {
        #[arg(long, default_value = "h264", value_parser = ["h264", "hevc"])]
        codec: String,
        #[arg(long)]
        secs: Option<f64>,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        out: PathBuf,
    },
}

/// A line on stdout, flushed; a reader that went away (`| head`) ends us quietly
fn out(s: &str) {
    out_bytes(format!("{s}\n").as_bytes());
}

fn out_bytes(b: &[u8]) {
    let mut o = std::io::stdout().lock();
    if o.write_all(b).and_then(|_| o.flush()).is_err() {
        std::process::exit(1);
    }
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let dev = Dev::configured();
    let mut env = Map::new();
    match super::parse("x86sim", a) {
        Cmd::Request { cmd, kw, timeout } => out(&sc::request(&dev, &cmd, serde_json::from_str(&kw)?, timeout.ceil().max(1.0) as u64)?.to_string()),
        Cmd::Install { app } => {
            if !app.starts_with("http://") && !app.starts_with("https://") && !Path::new(&app).exists() {
                return Err(x86sim_core::exit::fail(2, format!("x86sim install: {app}: no such file")));
            }
            let i = x86sim_core::apps::install_at(&dev.dir, app.trim_end_matches('/'))?;
            i.converted.iter().flat_map(|p| &p.notes).for_each(|n| eprintln!("devapp: {n}"));
            out(&i.answer)
        }
        Cmd::Uninstall { bundle } => out(&x86sim_core::apps::uninstall_at(&dev.dir, &bundle)?),
        Cmd::Spawn { env: e, timeout, uid, cmd } => {
            env.extend(e.into_iter().map(|(k, v)| (k, json!(v))));
            sc::simctl_child_env(&mut env);
            if let Some(u) = uid {
                env.insert("X86SIM_SPAWN_UID".into(), json!(u.to_string()));
            }
            let st = sc::spawn(&dev, &cmd[0], &cmd[1..], &env, timeout, &mut |b| out_bytes(b), &mut |l| eprintln!("{l}"))?;
            return Ok(sc::spawn_exit(st));
        }
        Cmd::Launch { console, console_pty, console_secs, stdout, stderr, wait_for_debugger, terminate_running_process, oslog, env: e, cmd } => {
            let mut l = sc::Launch { bundle: cmd[0].clone(), args: cmd[1..].to_vec(), stdout, stderr, wait_for_debugger, terminate: terminate_running_process, ..Default::default() };
            l.env.extend(e.into_iter().map(|(k, v)| (k, json!(v))));
            sc::simctl_child_env(&mut l.env);
            if oslog {
                l.env.extend(sc::oslog_env(&dev));
            }
            launch(&dev, l, console, console_pty, console_secs)?;
        }
        Cmd::Terminate { bundle } => sc::terminate(&dev, &bundle)?,
        Cmd::GetAppContainer { bundle, kind } => sc::container(&dev, &bundle, &kind)?.iter().for_each(|l| out(l)),
        Cmd::Listapps { json: true } => out(&serde_json::to_string_pretty(&sc::Apps { phone: x86sim_core::instance::load(&dev.dir).name, apps: sc::listapps(&dev)?, ..Default::default() })?),
        Cmd::Listapps { json: false } => out_bytes(sc::listapps_text(&sc::listapps(&dev)?).as_bytes()),
        Cmd::Push { args } => {
            let (bid, src) = if args.len() == 2 { (Some(args[0].as_str()), &args[1]) } else { (None, &args[0]) };
            let mut text = vec![];
            if src == "-" { std::io::stdin().read_to_end(&mut text).map(|_| ()) } else { std::fs::read(src).map(|b| text = b) }.with_context(|| format!("x86sim push: {src}"))?;
            let payload: Value = serde_json::from_slice(&text).with_context(|| format!("x86sim push: {src}: not JSON"))?;
            out(&sc::push(&dev, bid, &payload)?);
        }
        Cmd::Pidof { bundle } => out(&sc::pidof(&dev, &bundle, 0.0)?.with_context(|| format!("x86sim pidof: {bundle} is not running"))?.to_string()),
        Cmd::Location { args } => {
            if let Some(t) = sc::location_cmd(&dev, &args, &mut std::io::stdin())? {
                out(&t);
            }
        }
        Cmd::Privacy { args } => sc::privacy_cmd(&dev, &args)?,
        Cmd::Addmedia { files } => out(&format!("x86sim addmedia: added {}", sc::addmedia(&dev, &files)?)),
        Cmd::Addcontact { given, family, phone, email } => {
            let id = sc::addcontact(&dev, &given, family.as_deref(), phone.as_deref(), email.as_deref())?;
            out(&format!("x86sim addcontact: added {id}"));
        }
        Cmd::Log { app, mut process, matching, .. } => {
            if let Some(bid) = app {
                if process.is_none() {
                    process = sc::app_info(&dev, &bid)?["CFBundleExecutable"].as_str().map(String::from);
                }
                let r = sc::relaunch_with_oslog(&dev, &bid)?;
                eprintln!("x86sim: {bid} relaunched with os_log to a file (pid {})", r["pid"]);
            }
            catch(&[libc::SIGINT]);
            sc::log_stream(&dev, process.as_deref(), matching.as_deref(), &mut |l| out(l), &stopped);
        }
        Cmd::Io { cmd: IoCmd::Screenshot { out: o } } => {
            sc::screenshot(&sc::device_ring(&dev), Path::new(&o))?;
            out(&o);
        }
        Cmd::Io { cmd: IoCmd::RecordVideo { codec, secs, fps, out } } => {
            catch(&[libc::SIGINT, libc::SIGTERM]);
            sc::record(&sc::device_ring(&dev), &out, &sc::Record { codec, secs, fps }, &stopped, &mut |l| eprintln!("{l}"))?;
        }
        Cmd::Appinfo { bundle } => out(&sc::appinfo(&dev, &bundle)?),
        Cmd::InstallAppData { path } => sc::install_app_data(&dev, &path)?,
        Cmd::IcloudSync => sc::icloud_sync(&dev)?,
    }
    Ok(0)
}

/// Validates a bundle identifier before using it in `--console` paths: strict `[A-Za-z0-9._-]+`, no `..`,
/// no leading `.` or `-`, no path separators, NULs, or control characters.
fn validate_bundle_id(bundle: &str) -> Result<()> {
    anyhow::ensure!(
        !bundle.is_empty()
            && !bundle.starts_with(['.', '-'])
            && !bundle.contains("..")
            && bundle.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
        "x86sim launch: invalid bundle identifier {bundle:?}"
    );
    Ok(())
}

/// simctl launch, then its --console / --console-pty streaming
fn launch(dev: &Dev, mut l: sc::Launch, console: bool, pty: bool, secs: Option<f64>) -> Result<()> {
    validate_bundle_id(&l.bundle)?;
    if pty {
        // the app's stdout and stderr: a Linux pty's slave, opened by path through the container's view of the root
        let (mut m, mut s) = (-1, -1);
        // SAFETY: plain libc calls on the descriptors openpty gives
        let name = unsafe {
            anyhow::ensure!(libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) == 0, "x86sim launch: openpty: {}", std::io::Error::last_os_error());
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(s, &mut t);
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(s, libc::TCSAFLUSH, &t);
            std::ffi::CStr::from_ptr(libc::ttyname(s)).to_string_lossy().into_owned()
        };
        let p = format!("{}{name}", sc::DVIEW);
        (l.stdout, l.stderr) = (Some(p.clone()), Some(p));
        let pid = announce(&l, sc::launch(dev, &l)?);
        // SAFETY: the app holds its own slave now
        unsafe { libc::close(s) };
        follow(dev, pid, secs, || relay_pty(m));
        return Ok(());
    }
    let mut files = vec![];
    if console {
        // FrontBoard takes file paths (as the Bridge's __StandardOutPath): the app writes files in the device's tmp,
        // which we follow
        let tmp = dev.data().join("tmp");
        let d = tmp.join("x86sim-console");
        for dir in [&tmp, &d] {
            if let Ok(m) = std::fs::symlink_metadata(dir) {
                anyhow::ensure!(m.file_type().is_dir() && !m.file_type().is_symlink(), "x86sim launch: refusing to follow symlink at {}", dir.display());
            }
        }
        std::fs::create_dir_all(&d)?;
        for (s, to_out) in [("stdout", true), ("stderr", false)] {
            let p = x86sim_core::safepath::join(&d, format!("{}.{s}", l.bundle))?;
            x86sim_core::safepath::create_file(&p).with_context(|| format!("x86sim launch: {}", p.display()))?;
            let rel = Some(format!("tmp/x86sim-console/{}.{s}", l.bundle));
            if to_out {
                l.stdout = rel
            } else {
                l.stderr = rel
            }
            files.push((p, to_out, 0u64));
        }
    }
    let pid = announce(&l, sc::launch(dev, &l)?);
    if console {
        follow(dev, pid, secs, || copy_new(&mut files));
    }
    Ok(())
}

fn announce(l: &sc::Launch, pid: i64) -> i64 {
    out(&format!("{}: {pid}", l.bundle));
    if l.wait_for_debugger {
        eprintln!("x86sim: {} waits for a debugger (pid {pid}); see README: Debugging", l.bundle);
    }
    pid
}

/// Runs `step` (it copies what came; false: the stream ended) until Ctrl-C, `secs` (0: no limit) or the app's exit
/// (checked every 2 s; then 0.5 s more for the rest)
fn follow(dev: &Dev, pid: i64, secs: Option<f64>, mut step: impl FnMut() -> bool) {
    catch(&[libc::SIGINT]);
    let mut until = secs.filter(|s| *s != 0.0).map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
    let mut checked = Instant::now();
    while !stopped() && until.is_none_or(|u| Instant::now() < u) && step() {
        if pid > 0 && checked.elapsed() > Duration::from_secs(2) {
            checked = Instant::now();
            if !sc::app_running_in(dev, pid) {
                until = Some(until.map_or(Instant::now(), |u| u.min(Instant::now())) + Duration::from_millis(500));
            }
        }
    }
}

/// What the app wrote to the pty since the last call (waits up to 0.5 s); false once no process has the slave open
fn relay_pty(master: i32) -> bool {
    let mut pfd = libc::pollfd { fd: master, events: libc::POLLIN, revents: 0 };
    let mut buf = [0u8; 65536];
    // SAFETY: plain libc calls on our descriptor and buffer
    unsafe {
        if libc::poll(&mut pfd, 1, 500) <= 0 {
            return true;
        }
        let r = libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        if r > 0 {
            out_bytes(&buf[..r as usize]);
        }
        r > 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
    }
}

/// tail -F of the console files to our stdout / stderr, a round every 0.2 s
fn copy_new(files: &mut [(PathBuf, bool, u64)]) -> bool {
    for (p, to_out, pos) in files.iter_mut() {
        let mut b = vec![];
        if let Ok(mut f) = std::fs::File::open(&*p) {
            use std::io::{Seek, SeekFrom};
            let _ = f.seek(SeekFrom::Start(*pos)).and_then(|_| f.read_to_end(&mut b));
        }
        *pos += b.len() as u64;
        if *to_out {
            out_bytes(&b);
        } else {
            let _ = std::io::stderr().write_all(&b);
        }
    }
    std::thread::sleep(Duration::from_millis(200));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_console_bundle_id_rejects_traversal_and_control_chars() {
        assert!(validate_bundle_id("com.example.App").is_ok());
        assert!(validate_bundle_id("com.apple.MobileSMS").is_ok());
        assert!(validate_bundle_id("org.my-app_1.Test").is_ok());
        assert!(validate_bundle_id("../../../etc/passwd").is_err());
        assert!(validate_bundle_id("com.example..evil").is_err());
        assert!(validate_bundle_id("com.example/App").is_err());
        assert!(validate_bundle_id("com.example\\App").is_err());
        assert!(validate_bundle_id("-rf").is_err());
        assert!(validate_bundle_id(".hidden").is_err());
        assert!(validate_bundle_id("com.example.App\n").is_err());
        assert!(validate_bundle_id("com.example.App\0").is_err());
        assert!(validate_bundle_id("").is_err());
    }
}
