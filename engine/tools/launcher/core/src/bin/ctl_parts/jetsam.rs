//! x86sim ctl jetsam: the phone's jetsam stand-in (core services/jetsam.rs + Wave S PSI core jetsam.rs)
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use std::time::Duration;
use x86sim_core::jetsam as psi_jetsam;
use x86sim_core::services::jetsam;

#[derive(Parser)]
struct Args {
    /// one sweep, then exit
    #[arg(long)]
    once: bool,
    /// a count line each sweep
    #[arg(short)]
    v: bool,
    /// what would be reclaimed and when (samples CPU for 12 s)
    #[arg(long)]
    status: bool,
    /// replay a recorded scenario (services::jetsam::Simulated; the tests)
    #[arg(long, value_name = "SCENARIO.json")]
    simulate: Option<PathBuf>,
    /// openurl's last answer for this device, parsed (JSON)
    #[arg(long)]
    front: bool,
    /// print Wave S cgroups v2 PSI / freeze / fallback capability status as JSON
    #[arg(long)]
    psi_status: bool,
    /// run event-driven cgroups v2 PSI (EPOLLPRI + pidfd_open + bg/cgroup.freeze) wait cycle with polling fallback
    #[arg(long)]
    psi: bool,
    /// optional cgroup v2 scope directory for --psi / --psi-status
    #[arg(long, value_name = "DIR")]
    cgroup: Option<PathBuf>,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl jetsam", a);
    if a.psi_status {
        let st = psi_jetsam::probe_status(a.cgroup.as_deref(), &psi_jetsam::PressureThresholds::default());
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(0);
    }
    if a.psi {
        let mode = psi_jetsam::detect_mode(a.cgroup.as_deref());
        let trigger = psi_jetsam::PsiTrigger::default();
        let wait_for = if a.once { Duration::from_millis(250) } else { Duration::from_secs(2) };
        let events = psi_jetsam::wait_next_cycle(mode, a.cgroup.as_deref(), trigger, wait_for)?;
        if a.v || a.once {
            let st = psi_jetsam::probe_status(a.cgroup.as_deref(), &psi_jetsam::PressureThresholds::default());
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "mode": st.mode,
                    "pressure": st.pressure_level,
                    "events": events.len()
                }))?
            );
            if a.once {
                return Ok(0);
            }
        }
        jetsam::run(a.once, a.v, a.status)?;
        return Ok(0);
    }
    match (a.simulate, a.front) {
        (Some(f), _) => jetsam::simulate(&f)?,
        (None, true) => println!("{}", jetsam::front_json()?),
        _ => jetsam::run(a.once, a.v, a.status)?,
    }
    Ok(0)
}
