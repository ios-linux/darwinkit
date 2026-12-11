//! x86sim ctl fmrelay SOCKET USER@MAC: the FoundationModels relay to a Mac (core services/fmrelay.rs;
//! the boot starts it with X86SIM_FM_RELAY). Relays until SIGTERM.
use anyhow::Result;
use std::path::PathBuf;

#[derive(clap::Parser)]
struct Args {
    socket: PathBuf,
    /// USER@MAC
    mac: String,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl fmrelay", a);
    x86sim_core::services::fmrelay::run(a.socket, a.mac, x86sim_core::aot::repo_root().join("host/mmhost"))?;
    Ok(0)
}
