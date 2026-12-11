//! x86sim ctl device: arm64 devices of the phone models (core devices.rs; `x86sim device`)
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use x86sim_core::{devices, instance, sim};

#[derive(Parser)]
enum Cmd {
    /// The models (cli/lib/devicetypes-a64.json)
    Models,
    /// var/device-a64* with model, screen and OS (--json: every device's state, as MCP phones_list)
    List {
        #[arg(long)]
        json: bool,
    },
    /// The runtimes in runtimes/
    Runtimes,
    /// A new var/device-a64-<name>; prints its dir (the base phone's copy report goes to stderr)
    Create {
        #[arg(long)]
        model: String,
        /// the runtime: version, build or runtimes/ dir
        #[arg(long, alias = "os")]
        ios: Option<String>,
        name: Option<String>,
    },
    /// Delete a device: its folder, state and run folders, prefix, overlay work folder and frame ring (exit 3: something
    /// was left)
    Delete {
        name: Option<String>,
        /// stop it first when it runs
        #[arg(long)]
        stop: bool,
        /// remove what an older Darling left root-owned through pkexec
        #[arg(long)]
        privileged: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove the runtimes' LaunchAngels folders of devices that are gone (each device's boot makes one; only those of
    /// no device and no running phone go)
    Prune {
        /// list them, remove nothing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// The folder of a device named by its name, folder, path or UDID (exit 2: no such device)
    Path { name: String },
    /// Exit 1 with the reason when DEVICE's runtime refuses its model
    Check { device: PathBuf },
    /// DEVICE's data copied from BASE (default var/device-a64): its paths rewritten to DEVICE's; exit 1 when files
    /// still have BASE's
    Repath {
        device: PathBuf,
        base: Option<PathBuf>,
        /// even when DEVICE looks booted
        #[arg(long)]
        force: bool,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a = if a.is_empty() { vec!["list".into()] } else { a };
    match super::parse("x86sim device", a) {
        Cmd::Models => {
            for m in devices::models()? {
                let scale = m.scale.parse::<f64>().unwrap_or(0.0);
                let plat = if m.platform == "ios" { String::new() } else { format!("  {}", sim::platform_name(&m.platform)) };
                println!("{:34} {:12} {}x{} @{scale}x{plat}", m.name, m.model, m.w, m.h);
            }
        }
        Cmd::List { json: true } => x86sim_core::json::print(&instance::Phones::now())?,
        Cmd::List { json: false } => print!("{}", devices::list_text()),
        Cmd::Runtimes => print!("{}", devices::runtimes_text()),
        Cmd::Create { model, ios, name } => {
            let dev = devices::create(&model, ios.as_deref(), name.as_deref(), &mut std::io::stderr()).map_err(|e| e.context("device create"))?;
            println!("{}", dev.display());
        }
        Cmd::Delete { name, stop, privileged, json } => {
            let name = name.ok_or_else(|| anyhow::anyhow!("device delete NAME [--stop] [--privileged]"))?;
            let inst = instance::find(&name).ok_or_else(|| anyhow::anyhow!("no device {name:?} (x86sim device list)"))?;
            let d = x86sim_core::devdelete::delete(&inst, stop, privileged)?;
            if json {
                x86sim_core::json::print(&d)?;
            } else {
                print!("{}", d.text());
            }
            return Ok(if d.left.is_empty() { 0 } else { 3 });
        }
        Cmd::Prune { dry_run, json } => {
            let v = x86sim_core::devdelete::prune_angels(dry_run)?;
            if json {
                x86sim_core::json::print(&x86sim_core::devdelete::Pruned { dry_run, removed: v, ..Default::default() })?;
            } else {
                for a in &v {
                    println!("{}", a.path.display());
                }
                println!("{} {} LaunchAngels folder(s) of deleted devices", if dry_run { "would remove" } else { "removed" }, v.len());
            }
        }
        Cmd::Path { name } => println!("{}", instance::pick(&name).ok_or_else(|| x86sim_core::exit::fail(2, format!("no device {name} (x86sim device list)")))?.dir.display()),
        Cmd::Check { device } => {
            if let Some(why) = sim::device_unavailable(&device) {
                anyhow::bail!("{} is unavailable: {why}", device.file_name().unwrap_or_default().to_string_lossy());
            }
        }
        Cmd::Repath { device, base, force } => {
            let base = base.unwrap_or_else(|| x86sim_core::aot::repo_root().join("var/device-a64"));
            let still = x86sim_core::repath::repath(&device, &base, force, &mut std::io::stdout())?;
            return Ok(i32::from(!still.is_empty()));
        }
    }
    Ok(0)
}
