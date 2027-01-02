//! x86sim: x86Sim's one program (cli/x86sim links here; `x86sim help`). Its device commands pick the device (--phone,
//! a leading device name, $X86SIM_DEVICE, else the configured one), take cli/lib/config.sh's settings into the
//! environment, and run in this process: the ctl tools, the agent commands (ax), pool, dev, account, devapp, the test
//! engine (core xctest/), the hub (serve). `x86sim ctl|aot|mcp` are the tools that were programs of their own; they
//! run as those did. make and repos.sh are exec'd.
#![recursion_limit = "512"]
#[cfg(unix)]
#[path = "ax_parts/mod.rs"]
mod ax;
#[cfg(unix)]
#[path = "ctl_parts/mod.rs"]
mod ctl;
#[cfg(unix)]
#[path = "mcp_parts/mod.rs"]
mod mcp;
#[cfg(unix)]
mod x86sim_parts;

#[cfg(unix)]
use anyhow::{bail, Context, Result};
#[cfg(unix)]
use clap::Parser;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::Command;
use std::process::ExitCode;
#[cfg(unix)]
use x86sim_core::{aot, config, devlife, exit, instance};
#[cfg(unix)]
use x86sim_parts::{account, aot as aot_cmd, dev, devapp, pool, serve};

#[cfg(unix)]
const HELP: &str = include_str!("x86sim_parts/help.txt");

fn darwinkit_version() -> String {
    x86sim_core::darwinkit_version()
}

fn prog_name() -> &'static str {
    let stem = std::env::args_os()
        .next()
        .and_then(|a| {
            std::path::Path::new(&a)
                .file_stem()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
        })
        .unwrap_or_default();
    if stem.contains("darwinkit") {
        "darwinkit"
    } else {
        "x86sim"
    }
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    if std::env::args_os().nth(1).is_some_and(|a| a == "tool") {
        return x86sim_core::dev::tools::main(std::env::args_os().skip(2).collect());
    }
    if std::env::args_os().nth(1).is_some_and(|a| a == "symbols") {
        return x86sim_core::symbols::main(std::env::args().skip(2).collect());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map(String::as_str).unwrap_or("");
    let prog = prog_name();
    let ver = darwinkit_version();
    match first {
        "" | "help" | "-h" | "--help" => {
            println!("{prog} {ver} (Windows native CLI + SimBackend)");
            println!("Usage: darwinkit <doctor|setup|self-update|uninstall|view|open|symbols> [ARGS]");
            println!("       darwinkit view [DEVICE] [--start] [--scale F] [--bench-secs N]  (native 60 FPS Win32 viewer)");
            println!("       darwinkit symbols <verify|upload-crashlytics> [ARGS]");
            println!("       x86sim tool <NAME> [ARGS]");
            println!("       x86sim sim-backend <status|import|terminate|kernel-probe|bridge> [ARGS]");
            println!("       x86sim [--phone NAME] <device|start|stop|wait|install|launch|spawn|screenshot|snapshot|tap|type|openurl|logs|ps|fidelity|runtime|ctl|dev> [ARGS]");
            ExitCode::from(0)
        }
        "-V" | "--version" | "version" => {
            println!("{prog} {ver}");
            ExitCode::from(0)
        }
        _ => match x86sim_core::sim_backend::dispatch_x86sim(&args) {
            Ok(0) => ExitCode::from(0),
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("{prog}: {e:#}");
                ExitCode::from(1)
            }
        },
    }
}

#[cfg(unix)]
/// x86sim [--phone NAME] COMMAND [ARGS]
#[derive(Parser)]
#[command(name = "x86sim", disable_help_flag = true, disable_version_flag = true, args_override_self = true)]
struct Cli {
    /// the device every command acts on: its name, folder, path or UDID
    #[arg(short, long, value_name = "NAME")]
    phone: Option<String>,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

// simctl-style commands (x86sim ctl simctl) and the device settings (x86sim ctl devctl): a leading <device>
const SIMCTL: &[&str] = &["install", "uninstall", "launch", "terminate", "get_app_container", "listapps", "push", "location", "privacy", "addmedia", "addcontact", "log", "io", "pidof", "spawn"];
const SETTINGS: &[&str] = &["ui", "status_bar", "statusbar", "pbcopy", "pbpaste", "pbsync", "keychain", "locale", "timezone", "fidelity", "erase", "clone"];
// input through the SimulatorHID stand-in, in device pixels (x86sim ctl simtouch)
const SIMTOUCH: &[&str] = &["pinch", "pan2", "edgeswipe", "home", "lock", "crown", "openurl", "app", "dismiss", "raw", "button", "shake", "rotate", "orientation", "biometric", "gamepad", "memwarn", "pointer", "gesture", "appswitcher", "standby", "trackpad"];
// the agent commands, in points (ax)
const AX: &[&str] = &["snapshot", "snap", "find", "long-press", "scroll", "scroll-to", "wait-for", "press", "fill", "drag", "set-value", "expect", "app-state", "audio-state", "audio-interrupt", "remote-command", "ps", "type", "keyboard", "gpu", "translator", "capture", "compare", "documents", "docs", "net", "record"];

#[cfg(unix)]
fn main() -> ExitCode {
    // `x86sim tool NAME`: programs other programs run by name (xcrun runs thousands of times a build): before anything
    if std::env::args_os().nth(1).is_some_and(|a| a == "tool") {
        return x86sim_core::dev::tools::main(std::env::args_os().skip(2).collect());
    }
    if std::env::args_os().nth(1).is_some_and(|a| a == "symbols") {
        return x86sim_core::symbols::main(std::env::args().skip(2).collect());
    }
    // the tools that were programs of their own: their arguments, signals and environment as then
    let tool = std::env::args().nth(1).filter(|t| ["ctl", "aot", "mcp"].contains(&t.as_str()));
    if let Some(t) = tool {
        name_process(&t);
        let a = std::env::args().skip(2).collect();
        return match t.as_str() {
            "ctl" => ctl::main(a),
            "aot" => aot_cmd::main(a),
            _ => mcp::main(),
        };
    }
    // SAFETY: before any thread; `| head` ends quietly
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    // Fast-path read-only help/version before config::apply() touches X86SIM_DATA/X86SIM_SCRATCH (darwinkit#80).
    if std::env::args_os().len() == 2 {
        match std::env::args().nth(1).as_deref() {
            Some("help" | "-h" | "--help") => {
                print!("{HELP}");
                return ExitCode::from(0);
            }
            Some("-V" | "--version" | "version") => {
                println!("{} {}", prog_name(), darwinkit_version());
                return ExitCode::from(0);
            }
            _ => {}
        }
    }
    let ring_given = std::env::var_os("SIMFB_RING_LINUX").is_some();
    config::apply();
    let cli = Cli::parse();
    if let Some(p) = &cli.phone {
        let Some(i) = pick(p) else {
            eprintln!("x86sim: no device {p}");
            return ExitCode::from(2);
        };
        std::env::set_var("X86SIM_PHONE_GIVEN", "1");
        std::env::set_var("SIMHID_SOCKET", i.dir.join("data/simhid.sock"));
        use_device(&i, false);
    }
    let mut a = cli.args;
    if a.is_empty() {
        print!("{HELP}");
        return ExitCode::from(2);
    }
    let c = a.remove(0);
    x86sim_core::log::init(if matches!(c.as_str(), "serve" | "share") { "serve" } else { "x86sim" });
    // a leading <device> (x86sim launch qa com.foo): that device for this command
    let mut picked = false;
    if leading(&c, &a) {
        if let Some(i) = pick(&a[0]) {
            a.remove(0);
            use_device(&i, ring_given);
            picked = true;
        }
    }
    match run(&c, a, picked, ring_given) {
        Ok(Done::Code(n)) => ExitCode::from(n as u8),
        Ok(Done::Exit(e)) => e,
        Err(e) => ExitCode::from(exit::report(Err(e)) as u8),
    }
}

/// The device named on the command line ("booted": the configured one)
#[cfg(unix)]
fn pick(key: &str) -> Option<instance::Instance> {
    if key == "booted" {
        return Some(instance::load(&devlife::configured_device()));
    }
    instance::pick(key)
}

/// The commands that follow act on `i`; its frame ring too unless the caller chose one (io screenshot / recordVideo
/// read another phone's)
#[cfg(unix)]
fn use_device(i: &instance::Instance, keep_ring: bool) {
    std::env::set_var("X86SIM_DEVICE", &i.dir);
    if !keep_ring {
        std::env::set_var("SIMFB_RING_LINUX", &i.ring);
    }
}

/// May the first argument name the device? Not when it is one of the command's own words, and only with the
/// arguments the command needs after it
fn leading(c: &str, a: &[String]) -> bool {
    let Some(f) = a.first().map(String::as_str) else { return false };
    let n = a.len();
    let not = |w: &[&str]| !f.starts_with('-') && !w.contains(&f);
    match c {
        "logs" => n >= 2,
        "keyboard" => !["software", "sw", "hardware", "hw", "status"].contains(&f),
        "gpu" => not(&["list", "ls", "set"]),
        "translator" => not(&["show", "list", "ls", "set", "unset", "rm", "clear"]),
        "capture" => not(&["ring", "index"]),
        "record" => not(&["start", "stop", "status"]),
        "compare" => n >= 2 && not(&[]) && !f.ends_with(".png") && !f.ends_with(".PNG"),
        "documents" | "docs" => not(&["list", "ls", "add", "remove", "rm"]),
        "net" => not(&["capture", "log", "ls", "show", "request", "clear", "mock", "mocks"]),
        "profile" | "debug" => n >= 2 && not(&[]),
        "test" | "xctest" => n >= 2 && not(&["fetch-platform"]) && !f.ends_with(".xctestrun"),
        "start" | "stop" | "restart" => not(&[]),
        "env" => not(&["show", "help"]),
        "simhw" => not(&["status", "cam", "ble", "storekit", "apns", "auth", "motion", "net"]),
        c if SIMCTL.contains(&c) => n >= 2 || c == "listapps",
        c if SETTINGS.contains(&c) => n >= 2 || ["erase", "keychain", "ui", "fidelity", "timezone", "locale", "pbpaste", "pbsync"].contains(&c),
        _ => false,
    }
}

#[cfg(unix)]
enum Done {
    Code(i32),
    Exit(ExitCode),
}

#[cfg(unix)]
fn run(c: &str, a: Vec<String>, picked: bool, ring_given: bool) -> Result<Done> {
    let ctl = |tool: fn(Vec<String>) -> Result<i32>, args: Vec<String>| Ok(Done::Code(exit::report(tool(args))));
    let with = |first: &str, mut rest: Vec<String>| {
        rest.insert(0, first.to_string());
        rest
    };
    let num = |s: &str| is_finite_num(s);
    let capture_options = a.iter().any(|x| x == "--marks" || x.starts_with("--marks=") || x == "--target" || x == "--scale");
    match c {
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(Done::Code(0))
        }
        "-V" | "--version" | "version" => {
            println!("{} {}", prog_name(), darwinkit_version());
            Ok(Done::Code(0))
        }
        "wait" => ctl(ctl::framecheck::main, vec!["wait".into(), a.first().cloned().unwrap_or("home".into()), a.get(1).cloned().unwrap_or("300".into())]),
        "device" => ctl(ctl::device::main, a),
        "runtime" => ctl(ctl::runtime::main, a),
        "logs" => logs(a),
        "screenshot" | "shot" if capture_options => Ok(Done::Exit(ax::main(with("screenshot", a)))),
        "screenshot" | "shot" => screenshot(&a, ring_given),
        "tap" if a.len() >= 2 && num(&a[0]) && num(&a[1]) => ctl(ctl::simtouch::main, with("tap", a)),
        "swipe" if a.len() >= 4 && num(&a[0]) => ctl(ctl::simtouch::main, with("swipe", a)),
        "key" if a.len() == 1 && num(&a[0]) => ctl(ctl::simtouch::main, with("key", a)),
        "tap" | "swipe" | "key" => Ok(Done::Exit(ax::main(with(c, a)))),
        "ax-audit" if a.first().is_some_and(|f| !f.starts_with('-')) => {
            let mut v = vec!["--phone".to_string()];
            v.extend(a.iter().take(1).cloned());
            v.push("audit".into());
            v.extend(a.into_iter().skip(1));
            Ok(Done::Exit(ax::main(v)))
        }
        "ax-audit" | "ax-inspect" | "ax-action" => Ok(Done::Exit(ax::main(with(&c[3..], a)))),
        // open URL: on the device (a scheme:...); else the hub
        "open" if a.first().is_some_and(|u| u.contains(':')) => Ok(Done::Exit(ax::main(with("open", a)))),
        "open" | "gui" | "launcher" => {
            serve::main(with("open", a));
            Ok(Done::Code(0))
        }
        "view" => match x86sim_core::rawview::run_view(&a)? {
            x86sim_core::rawview::ViewOutcome::Done(code) => Ok(Done::Code(code)),
            x86sim_core::rawview::ViewOutcome::FallbackWeb(dev) => {
                let web_args = dev.into_iter().collect();
                serve::main(with("open", web_args));
                Ok(Done::Code(0))
            }
        },
        "raw-stream" => Ok(Done::Code(x86sim_core::rawview::run_raw_stream(&a)?)),
        "serve" | "share" => {
            name_process("serve");
            serve::main(a);
            Ok(Done::Code(0))
        }
        "inspect" => Ok(Done::Code(x86sim_core::share::inspect::cli(&a))),
        "profile" => Ok(Done::Code(x86sim_core::profile::cli(&a))),
        "text" => ctl(ctl::simtouch::main, vec!["text".into(), a.join(" ")]),
        "fps" => ctl(ctl::fpsmeter::main, a),
        c if AX.contains(&c) => Ok(Done::Exit(ax::main(with(c, a)))),
        c if SIMTOUCH.contains(&c) => ctl(ctl::simtouch::main, with(c, a)),
        "check" | "host-check" => {
            let r = x86sim_core::hostcheck::run(!a.iter().any(|x| x == "--no-aot"));
            if a.iter().any(|x| x == "--json") {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", x86sim_core::hostcheck::text(&r));
            }
            Ok(Done::Code(i32::from(!r.ready)))
        }
        "test" | "xctest" => {
            // --from-saved NAME: on a fresh device made from a saved state, deleted afterwards (x86sim saved test)
            if let Some(i) = a.iter().position(|x| x == "--from-saved").filter(|i| i + 1 < a.len()) {
                let mut rest = a;
                let name = rest.remove(i + 1);
                rest.remove(i);
                let mut v = vec!["test".to_string(), name];
                v.extend(rest);
                return ctl(ctl::saved::main, v);
            }
            ctl(ctl::test::main, a)
        }
        "xcresulttool" => ctl(ctl::xcrt::main, a),
        "debug" => ctl(ctl::debug::main, a),
        c if SIMCTL.contains(&c) => ctl(ctl::simctl::main, with(c, a)),
        "limits" => match a.first().map(String::as_str) {
            None | Some("--json") => ctl(ctl::limits::main, with("status", a)),
            Some(_) => ctl(ctl::limits::main, a),
        },
        "start" | "stop" | "restart" => sim(c, &a, picked),
        "pool" => Ok(Done::Exit(pool::main(a))),
        c if SETTINGS.contains(&c) => {
            // erase / clone destroy or copy a whole device: only one named here, never the configured default
            if matches!(c, "erase" | "clone") && !picked {
                bail!(exit::fail(2, format!("x86sim {c}: no device {} (x86sim device list)", a.first().map_or("", String::as_str))));
            }
            ctl(ctl::devctl::main, with(if c == "statusbar" { "status_bar" } else { c }, a))
        }
        "env" => ctl(ctl::simenv::main, a),
        "simhw" => ctl(ctl::simhw::main, a),
        "saved" => ctl(ctl::saved::main, a),
        // simctl's <device> first, always (Apple's "Invalid device: X", exit 148, when it names none)
        "appinfo" | "install_app_data" | "icloud_sync" | "getenv" | "upgrade" => {
            let Some(i) = a.first().and_then(|d| pick(d)) else {
                bail!(exit::fail(148, format!("Invalid device: {}", a.first().map_or("", String::as_str))));
            };
            use_device(&i, ring_given);
            let rest = with(c, a[1..].to_vec());
            if matches!(c, "getenv" | "upgrade") {
                ctl(ctl::simdevice::main, rest)
            } else {
                ctl(ctl::simctl::main, rest)
            }
        }
        "logverbose" | "monitor" | "diagnose" | "darwinup" => ctl(ctl::simdevice::main, with(c, a)),
        "pair" | "unpair" | "pair_activate" | "pair_set" => ctl(ctl::pairs::main, with(c, a)),
        "list" if a.first().is_some_and(|w| w == "pairs") => ctl(ctl::pairs::main, with("list", a[1..].to_vec())),
        "list" => bail!(exit::fail(2, "x86sim list: only \"list pairs\" (devices: x86sim device list)")),
        "build" => exec({
            let mut m = Command::new("make");
            m.arg("-C").arg(aot::repo_root()).args(a);
            m
        }),
        "dev" => Ok(Done::Exit(dev::main(a))),
        "account" => Ok(Done::Exit(account::main(a))),
        "devapp" => Ok(Done::Exit(devapp::main(a))),
        "repos" | "upstream-sync" => {
            let script = aot::repo_root().join("cli/libexec/repos.sh");
            anyhow::ensure!(script.is_file(), "x86sim {c}: only available in a source checkout ({} not found)", script.display());
            exec({
                let mut r = Command::new(script);
                r.args(if c == "upstream-sync" { with(c, a) } else { a });
                r
            })
        }
        _ => {
            eprint!("x86sim: unknown command {c}\n{HELP}");
            Ok(Done::Code(2))
        }
    }
}

/// Replaces this process with `c`
#[cfg(unix)]
fn exec(mut c: Command) -> Result<Done> {
    let e = c.exec();
    Err(e).with_context(|| format!("x86sim: {}", c.get_program().to_string_lossy()))
}

/// Names this process x86sim-TOOL (its comm: what ps shows and what finds a boot's services, a hub or an AOT run)
#[cfg(unix)]
fn name_process(tool: &str) {
    let name = std::ffi::CString::new(format!("x86sim-{tool}")).unwrap_or_default();
    // SAFETY: plain libc call with a NUL-terminated name (the kernel keeps its first 15 bytes)
    unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr()) };
}

/// start [--wait S] [--passkit] / stop / restart [--passkit] the device (core sim.rs; a boot obeys the host limits)
#[cfg(unix)]
fn sim(c: &str, a: &[String], picked: bool) -> Result<Done> {
    let dev = devlife::configured_device();
    let mut wait = 0;
    let mut it = a.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "--wait" if c == "start" => wait = it.next().and_then(|s| s.parse().ok()).context("--wait SECONDS")?,
            "--passkit" if matches!(c, "start" | "restart") => std::env::set_var("X86SIM_ENABLE_PASSKIT", "1"),
            // a leading NAME that is a device was taken already (`leading`)
            x if !x.starts_with('-') && !picked => return Err(exit::fail(2, format!("x86sim {c}: no device {x} (x86sim device list)"))),
            x => bail!("x86sim {c}: unexpected argument {x:?} (x86sim {c} NAME)"),
        }
    }
    match c {
        "start" => println!("booting (pid {})", x86sim_core::sim::start_wait(&dev, wait)?),
        "stop" => {
            x86sim_core::sim::stop(&dev)?;
            println!("stopped");
        }
        _ => println!("restarting (pid {})", x86sim_core::sim::restart(&dev)?),
    }
    Ok(Done::Code(0))
}

/// The device's newest frame as PNG (device pixels, DIV times smaller); prints the file
#[cfg(unix)]
fn screenshot(a: &[String], ring_given: bool) -> Result<Done> {
    let stamp = || x86sim_core::capture::local_time(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())).replace(['-', ':'], "").replace(' ', "-");
    let out = a.first().cloned().unwrap_or_else(|| format!("./x86sim-{}.png", stamp()));
    let div = a.get(1).map_or(Ok(1), |d| d.parse().ok().filter(|n| *n >= 1).with_context(|| format!("screenshot: the divisor must be a whole number from 1: {d}")))?;
    // a two-screen phone open flat shows its inner panel: that one, upright as the hub shows it (unless the caller
    // chose a ring)
    let dev = instance::load(&devlife::configured_device());
    let (src, rot) = match dev.inner.as_ref().filter(|_| !ring_given && dev.inner_active()) {
        Some(d) => (d.ring.clone(), d.rotation),
        None => ("ring".into(), 0),
    };
    let abs_out = std::path::absolute(std::path::Path::new(&out)).unwrap_or_else(|_| std::path::PathBuf::from(&out));
    let via_ctld = !ring_given
        && src == std::path::Path::new("ring")
        && abs_out.is_absolute()
        && x86sim_core::simctld::try_call(
            &dev.dir,
            "screenshot",
            serde_json::json!({"out": abs_out.display().to_string(), "div": div, "rot": rot}),
            std::time::Duration::from_secs(15),
        )
        .ok()
        .flatten()
        .is_some();
    if !via_ctld {
        ctl::fb2png::write(&src, std::path::Path::new(&out), div, rot)?;
    }
    println!("{out}");
    Ok(Done::Code(0))
}

/// logs [LABEL]: the device's job logs, or one followed; logs BUNDLEID: an app's os_log and its last crash
#[cfg(unix)]
fn logs(a: Vec<String>) -> Result<Done> {
    let d = devlife::configured_device().join("data/var/log");
    let Some(first) = a.first() else {
        let mut v: Vec<_> = std::fs::read_dir(&d).with_context(|| format!("x86sim logs: {}", d.display()))?.flatten().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
        v.iter().for_each(|e| println!("{}", e.file_name().to_string_lossy()));
        return Ok(Done::Code(0));
    };
    // --app BUNDLEID: always the app's log (MCP app_logs: never a job log that follows forever); a bundle id that is
    // no job's log: the app's
    if first == "--app" {
        let v = std::iter::once("applog".to_string()).chain(a.into_iter().skip(1)).collect();
        return Ok(Done::Code(exit::report(ctl::devctl::main(v))));
    }
    if !d.join(format!("{first}.log")).exists() && first.contains('.') {
        let v = std::iter::once("applog".to_string()).chain(a).collect();
        return Ok(Done::Code(exit::report(ctl::devctl::main(v))));
    }
    if first.contains('/') || first.starts_with("..") || first.starts_with('-') {
        bail!(exit::fail(2, format!("x86sim logs: {first} is not a job or app name")));
    }
    let lines = std::env::var("LINES").unwrap_or_else(|_| "50".into());
    exec({
        let mut t = Command::new("tail");
        t.args(["-n", &lines, "-F"]).arg(d.join(format!("{first}.log")));
        t
    })
}

#[cfg(any(unix, test))]
fn is_finite_num(s: &str) -> bool {
    !s.is_empty() && s.parse::<f64>().is_ok_and(f64::is_finite)
}

#[cfg(test)]
mod tests {
    use super::{is_finite_num, leading, AX, SIMTOUCH};

    #[test]
    fn leading_device() {
        let l = |c: &str, a: &[&str]| leading(c, &a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(l("launch", &["qa", "com.foo"]) && !l("launch", &["com.foo"]) && l("listapps", &["qa"]));
        assert!(l("gpu", &["qa"]) && !l("gpu", &["list"]) && !l("gpu", &["--json"]));
        assert!(!l("compare", &["base.png", "--json"]) && l("compare", &["qa", "base.png"]));
        assert!(!l("test", &["a.xctestrun", "--json"]) && !l("test", &["--spm"]) && l("test", &["qa", "--spm"]));
        assert!(l("erase", &["qa"]) && !l("pbcopy", &["text"]) && !l("env", &["--dry-run"]) && !l("env", &["show"]));
        assert!(l("record", &["qa", "stop"]) && !l("record", &["start", "a.mp4"]));
        assert!(!l("snapshot", &["qa"]) && !l("logs", &["job"]) && l("logs", &["qa", "job"]));
    }

    #[test]
    fn subcommand_tables_and_num_parser() {
        assert!(SIMTOUCH.contains(&"edgeswipe"));
        assert!(AX.contains(&"docs"));
        assert!(is_finite_num("120"));
        assert!(is_finite_num("-3.5"));
        assert!(!is_finite_num("-"));
        assert!(!is_finite_num(".."));
        assert!(!is_finite_num("NaN"));
        assert!(!is_finite_num("inf"));
    }
}
