//! x86sim ctl applesim: Apple's simulator parts from the user's Xcode.xip (core applesim.rs)
use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
enum Cmd {
    /// Why the parts a phone of PLATFORM (ios, tvos, watchos, xros; default every part) needs are missing: printed,
    /// exit 1; nothing and exit 0 when they are there (the boot: no input without SimulatorHID)
    Problem { platform: Option<String> },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let Cmd::Problem { platform } = super::parse("x86sim ctl applesim", a);
    Ok(match x86sim_core::applesim::problem(platform.as_deref()) {
        Some(p) => {
            println!("{p}");
            1
        }
        None => 0,
    })
}
