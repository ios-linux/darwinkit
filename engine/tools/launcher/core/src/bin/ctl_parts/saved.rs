//! x86sim ctl saved: saved device states (core saved.rs). A saved state is a device folder taken while the device is
//! off (a reflink copy: no space until one of them changes, on btrfs / XFS); one saved after the device reached its
//! home screen boots its copies without the first boot's work.
use super::{catch, signal};
use anyhow::Result;
use clap::Parser;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use x86sim_core::{devlife, saved};

#[derive(Parser)]
enum Cmd {
    /// Keep PHONE's state (it must be off) under NAME
    Save {
        phone: String,
        name: String,
        #[arg(long)]
        replace: bool,
    },
    /// The saved states (--sizes: with their sizes)
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        sizes: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(alias = "rm")]
    Delete { name: String },
    /// A new device NEWPHONE made from it (--replace: an existing NEWPHONE, off, is deleted first)
    Restore {
        name: String,
        newphone: String,
        #[arg(long)]
        replace: bool,
    },
    /// x86sim test on a fresh device made from NAME, stopped and deleted afterwards (--keep-device keeps it); exit =
    /// the tests' exit
    Test {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let code = match super::parse("x86sim saved", a) {
        Cmd::Save { phone, name, replace } => saved::save(&phone, &name, replace).map(|l| println!("{l}")),
        Cmd::List { sizes, json } => {
            let es = saved::entries(json || sizes);
            match json {
                true => x86sim_core::json::print(&saved::Saved { saved: es, ..Default::default() })?,
                false => print!("{}", saved::list_text(&es)),
            }
            Ok(())
        }
        Cmd::Delete { name } => saved::delete(&name).map(|l| println!("{l}")),
        Cmd::Restore { name, newphone, replace } => saved::restore(&name, &newphone, replace).map(|(d, log)| {
            println!("{}", d.display());
            eprintln!("{log}");
        }),
        Cmd::Test { name, args } => return test(&name, args),
    };
    code.map(|_| 0).map_err(|e| x86sim_core::exit::fail(x86sim_core::exit::code(&e), format!("x86sim saved: {e:#}")))
}

/// Waits for `c` up to `limit`, or until a signal: the exit status, None at the limit or a signal (`c` killed, unless
/// `pass_signal`: the tests' own run takes the interrupt itself, a SIGTERM passed on as SIGINT)
fn wait(mut c: Child, limit: Option<Duration>, pass_signal: bool) -> Option<i32> {
    let t0 = Instant::now();
    loop {
        if let Ok(Some(st)) = c.try_wait() {
            return Some(st.code().unwrap_or(1));
        }
        let sig = signal();
        if sig != 0 && pass_signal {
            if sig == libc::SIGTERM {
                // SAFETY: our own child's pid
                unsafe { libc::kill(c.id() as i32, libc::SIGINT) };
            }
            return None;
        }
        if sig != 0 || limit.is_some_and(|l| t0.elapsed() >= l) {
            let _ = c.kill();
            let _ = c.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// x86sim test on a fresh device made from a saved state; the device goes when the run ends
fn test(name: &str, args: Vec<String>) -> Result<i32> {
    let keep = args.iter().any(|x| x == "--keep-device");
    let rest: Vec<String> = args.into_iter().filter(|x| x != "--keep-device").collect();
    let new = format!("{}-run-{}", saved::slug(name)?.chars().take(14).collect::<String>(), std::process::id());
    let (dst, _) = saved::restore(name, &new, false)?;
    eprintln!("x86sim test: on {new}, made from saved {name}");
    // from here an interrupt still stops and deletes the device
    catch(&[libc::SIGINT, libc::SIGTERM]);
    let x = saved::x86sim();
    let step = |args: &[&std::ffi::OsStr], limit: u64, what: String| -> Result<bool> {
        match wait(Command::new(&x).args(args).spawn()?, Some(Duration::from_secs(limit)), false) {
            Some(0) => Ok(true),
            Some(_) => anyhow::bail!("{what}"),
            None if signal() != 0 => Ok(false),
            None => anyhow::bail!("x86sim {} did not answer in {limit} s", args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ")),
        }
    };
    let d = dst.as_os_str();
    let run = || -> Result<i32> {
        if !step(&["start".as_ref(), d, "--wait".as_ref(), "300".as_ref()], 600, format!("{new} did not start (host limits? x86sim limits check)"))?
            || !step(&["--phone".as_ref(), d, "wait".as_ref(), "home".as_ref(), "300".as_ref()], 360, format!("{new} did not reach its home screen in 300 s"))?
        {
            return Ok(130);
        }
        Ok(wait(x86sim_core::aot::tool("ctl").arg("test").args(&rest).env("X86SIM_DEVICE", d).spawn()?, None, true).unwrap_or(130))
    };
    let r = run().unwrap_or_else(|e| {
        eprintln!("x86sim saved: {e:#}");
        1
    });
    let _ = devlife::output_within(Command::new(&x).arg("stop").arg(&dst), Duration::from_secs(180));
    if keep {
        eprintln!("x86sim test: kept {new} (x86sim device delete {new})");
    } else {
        let _ = devlife::output_within(Command::new(&x).args(["device", "delete"]).arg(&dst).arg("--stop"), Duration::from_secs(300));
    }
    Ok(r)
}
