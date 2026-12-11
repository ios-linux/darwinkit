//! x86sim ctl jetsam: the phone's jetsam stand-in (core services/jetsam.rs; the boot starts it)
use anyhow::Result;
use clap::Parser;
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
    simulate: Option<std::path::PathBuf>,
    /// openurl's last answer for this device, parsed (JSON)
    #[arg(long)]
    front: bool,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl jetsam", a);
    match (a.simulate, a.front) {
        (Some(f), _) => jetsam::simulate(&f)?,
        (None, true) => println!("{}", jetsam::front_json()?),
        _ => jetsam::run(a.once, a.v, a.status)?,
    }
    Ok(0)
}
