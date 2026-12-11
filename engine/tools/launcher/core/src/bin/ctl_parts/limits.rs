//! x86sim ctl limits: host resource limits for booting devices (core limits.rs, docs/LIMITS.md)
use anyhow::Result;
use clap::Parser;
use x86sim_core::limits::{self as lim, EXIT_LIMIT};
use x86sim_core::queue::{self, Who};

#[derive(Parser)]
enum Cmd {
    /// May DEVICE boot now? Claims a slot for it (owned by PID, default the parent). Exit 3 at a limit. While it
    /// waits it is in the queue, as X86SIM_GROUP / X86SIM_PRIORITY say.
    Gate {
        device: String,
        #[arg(long)]
        owner: Option<i64>,
        /// the claim also ends S seconds after it was made
        #[arg(long, default_value_t = 0.0)]
        ttl: f64,
        /// try again every 2 s for up to S seconds first
        #[arg(long, default_value_t = 0.0)]
        wait: f64,
        #[arg(long)]
        json: bool,
    },
    /// As gate, but claims nothing
    Check {
        device: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Drops DEVICE's claim (a boot that gave up before its container started)
    Release {
        device: String,
        #[arg(long)]
        owner: Option<i64>,
    },
    /// The limits and what is in use
    Status {
        #[arg(long)]
        json: bool,
    },
    /// `export K=V` lines for DEVICE's own caps that the environment does not set (what a boot applies)
    DeviceEnv { device: String },
    /// Host-wide settings in ~/.config/x86sim/limits.env (an empty VALUE removes one)
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        pairs: Vec<String>,
    },
    /// DEVICE's holder does not need it for now: a waiter may have its room (it stays up until one does)
    Park { device: String },
    /// DEVICE is its holder's again, with a new lease
    Unpark { device: String },
    /// DEVICE is never given to a waiter (off: as any other held device again)
    Keep {
        device: String,
        #[arg(value_parser = ["on", "off"], default_value = "on")]
        state: String,
    },
    /// The waiter TICKET (x86sim limits) goes first
    Front { ticket: String },
    /// The waiter TICKET gives up
    Cancel { ticket: String },
    /// A device's own caps: mem_max cpu_quota cpu_weight io_max io_iops (empty: the host-wide default)
    Device {
        device: String,
        #[arg(value_name = "FIELD=VALUE")]
        pairs: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    match super::parse("x86sim limits", a) {
        Cmd::Set { pairs } => println!("x86sim limits: {}", lim::set_config(&super::kv_pairs(&pairs)?)?.display()),
        Cmd::Device { device, pairs, json } => {
            let ch = super::kv_pairs(&pairs)?;
            let d = lim::device_of(&device);
            let out = lim::device_settings(&d, &ch)?;
            if json {
                let phone = x86sim_core::instance::load(&d).name;
                x86sim_core::json::print(&lim::DeviceLimits { phone, limits: out.into_iter().collect(), ..Default::default() })?;
            } else {
                for (k, v) in &out {
                    println!("{k:<10} {}", if v.is_empty() { "(host default)" } else { v });
                }
                if !ch.is_empty() {
                    println!("applies at the device's next start");
                }
            }
        }
        Cmd::Gate { device, owner, ttl, wait, json } => {
            let dev = lim::device_of(&device).display().to_string();
            // SAFETY: plain libc call
            let owner = owner.unwrap_or_else(|| unsafe { libc::getppid() } as i64);
            let say = |m: &str| eprintln!("{m}");
            return verdict(&dev, lim::gate_wait(std::slice::from_ref(&dev), owner, ttl, wait, &Who::me("cli"), if json { None } else { Some(&say) })?, json);
        }
        Cmd::Check { device, json } => {
            let dev: Vec<String> = device.map(|d| lim::device_of(&d).display().to_string()).into_iter().collect();
            let g = lim::try_gate(&lim::Ask { devices: &dev, owner: 0, ttl: 0.0, claim: false, who: &Who::me("cli"), ticket: None })?;
            return verdict(dev.first().map_or("", String::as_str), g.why, json);
        }
        Cmd::Park { device } => said(&device, queue::park(&lim::device_of(&device), None, true)?),
        Cmd::Unpark { device } => said(&device, queue::park(&lim::device_of(&device), None, false)?),
        Cmd::Keep { device, state } => said(&device, queue::keep(&lim::device_of(&device), state == "on")?),
        Cmd::Front { ticket } => queue::steer(&ticket, true)?,
        Cmd::Cancel { ticket } => queue::steer(&ticket, false)?,
        Cmd::Release { device, owner } => lim::release(&lim::device_of(&device).display().to_string(), owner)?,
        Cmd::DeviceEnv { device } => lim::device_vars(&lim::device_of(&device)).iter().for_each(|(k, v)| println!("export {k}={v}")),
        Cmd::Status { json: true } => x86sim_core::json::print(&lim::status_now()?)?,
        Cmd::Status { json: false } => print!("{}", lim::status_now()?),
    }
    Ok(0)
}

fn said(device: &str, h: queue::Hold) {
    println!("{device}: {} ({})", h.state(lim::now()), h.who.holder);
}

fn verdict(dev: &str, why: Vec<String>, json: bool) -> Result<i32> {
    let code = if why.is_empty() { 0 } else { EXIT_LIMIT };
    if json {
        x86sim_core::json::print(&lim::Verdict { ok: why.is_empty(), reasons: why, ..Default::default() })?;
    } else if !why.is_empty() {
        let name = std::path::Path::new(dev).file_name().map_or("a device".into(), |f| f.to_string_lossy());
        eprintln!("x86sim: not booting {name}: {}", why.join("; "));
    }
    Ok(code)
}
