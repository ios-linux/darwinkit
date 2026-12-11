//! x86sim ctl mksimdevice: makes or refreshes a device for launchd_sim (core mksimdevice.rs; the boot runs it at
//! every boot). Prints "DEVICE UDID".
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use x86sim_core::mksimdevice::{make, Env};

#[derive(Parser)]
struct Args {
    device: PathBuf,
    /// a runtime job's label, or label=program[|arg|...|mach:<service>|env:K=V|load]
    jobs: Vec<String>,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl mksimdevice", a);
    let udid = make(&a.device, &a.jobs, &Env::process())?;
    println!("{} {udid}", x86sim_core::devlife::realpath(&a.device).display());
    Ok(0)
}
