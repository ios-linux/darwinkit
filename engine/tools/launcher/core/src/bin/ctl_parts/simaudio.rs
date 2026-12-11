//! x86sim ctl simaudio SOCKET: the phone's audio devices on Linux (core services/simaudio.rs; every boot starts it)
use anyhow::{Context, Result};
use std::path::PathBuf;

#[derive(clap::Parser)]
struct Args {
    socket: PathBuf,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl simaudio", a);
    x86sim_core::services::simaudio::run(&a.socket).with_context(|| a.socket.display().to_string())?;
    Ok(0)
}
