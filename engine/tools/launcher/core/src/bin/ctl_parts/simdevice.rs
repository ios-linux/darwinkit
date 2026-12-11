//! x86sim ctl simdevice: simctl's device-level commands (core simdevice.rs, diagnose.rs); getenv and upgrade act on
//! the configured device (cli/x86sim picks it)
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use std::time::Duration;
use x86sim_core::exit::fail;
use x86sim_core::{diagnose, simdevice as sd};

#[derive(Parser)]
enum Cmd {
    /// A variable of the device's environment
    Getenv { name: String },
    /// Moves the device (off) to a newer runtime of its platform
    Upgrade { runtime: String },
    /// [DEVICE] enable|disable: verbose logging of a booted device (all booted ones without DEVICE), from its next boot
    Logverbose {
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
    },
    /// The device set's notifications as they come
    Monitor,
    /// Logs, crash reports, settings and state of x86Sim and the devices in one archive
    Diagnose {
        /// accepted (Apple's: no Finder window)
        #[arg(short = 'b')]
        _b: bool,
        /// no time limit
        #[arg(short = 'X')]
        no_limit: bool,
        /// seconds to wait for the log collection
        #[arg(long, default_value_t = 300.0)]
        timeout: f64,
        #[arg(long)]
        output: Option<PathBuf>,
        /// leave the files uncompressed
        #[arg(long)]
        no_archive: bool,
        /// every device's logs, not only booted devices'
        #[arg(short = 'l', long)]
        all_logs: bool,
        /// the devices' data directories too (apps' data: may hold private information)
        #[arg(long, alias = "data-container")]
        data_containers: bool,
        /// only this device (UDID or name; again for more)
        #[arg(long = "udid")]
        udids: Vec<String>,
    },
    /// Apple's internal root installer: -n prints its arguments
    Darwinup {
        #[arg(short = 'f')]
        f: bool,
        #[arg(short = 'n')]
        n: bool,
        #[arg(short = 's')]
        s: bool,
        #[arg(short = 'v')]
        v: bool,
        platform: String,
        #[arg(value_parser = ["install", "list", "uninstall"])]
        command: String,
        archives: Vec<String>,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let dev = || x86sim_core::devlife::configured_device();
    match super::parse("x86sim", a) {
        Cmd::Getenv { name } => match sd::getenv(&dev(), &name) {
            Some(v) => println!("{v}"),
            // Apple's: on stderr, exit 0
            None => eprintln!("'{name}' not found"),
        },
        Cmd::Upgrade { runtime } => sd::upgrade(&dev(), &runtime)?,
        Cmd::Logverbose { args } => {
            let (d, on) = match args.last().map(String::as_str) {
                Some("enable") => (args.get(1).and(args.first()), true),
                Some("disable") => (args.get(1).and(args.first()), false),
                _ => return Err(fail(2, "x86sim logverbose [DEVICE] enable|disable")),
            };
            for d in sd::logverbose_targets(d.map(String::as_str))? {
                sd::logverbose(&d, on, &mut |w| eprintln!("{w}"))?;
            }
            println!("Successfully {} verbose logging", if on { "enabled" } else { "disabled" });
        }
        Cmd::Monitor => {
            super::catch(&[libc::SIGINT]);
            sd::monitor(Duration::from_secs(1), &mut |v| println!("{}", x86sim_core::simctl::nsdesc(&v)), &super::stopped);
        }
        Cmd::Diagnose { _b, no_limit, timeout, output, no_archive, all_logs, data_containers, udids } => {
            let o = diagnose::Opts { timeout: (!no_limit).then_some(timeout), output: output.map(std::path::absolute).transpose()?, archive: !no_archive, all_logs, data_containers, udids };
            println!("{}", diagnose::NOTICE);
            if unsafe { libc::isatty(0) } == 1 {
                println!("Press ENTER to continue");
                if std::io::stdin().read_line(&mut String::new()).map_or(true, |n| n == 0) {
                    return Ok(1);
                }
            }
            let p = diagnose::run(&o, &mut |l| println!("{l}"))?;
            println!("Successfully wrote {} '{}'", if o.archive { "simctl diagnose archive to" } else { "files to" }, p.display());
        }
        Cmd::Darwinup { f, n, s, v, platform, command, archives } => println!("{}", sd::darwinup(sd::Darwinup { force: f, dry_run: n, sdk: s, verbose: v }, &platform, &command, &archives)?),
    }
    Ok(0)
}
