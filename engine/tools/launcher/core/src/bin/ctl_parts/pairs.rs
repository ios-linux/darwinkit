//! x86sim ctl pairs: a watch paired with an iPhone (core pairs.rs), as simctl's pair / unpair / pair_activate / list
//! pairs. The pair is recorded here; the devices pair when they boot.
use anyhow::Result;
use clap::Parser;
use x86sim_core::pairs;

#[derive(Parser)]
enum Cmd {
    /// Pair them (a device's name, folder, path or UDID); prints the new pair's UUID. It becomes the phone's active one.
    Pair {
        watch: String,
        phone: String,
    },
    Unpair {
        pair: String,
    },
    /// Make it the phone's active pair (its other pairs inactive)
    #[command(name = "pair_activate")]
    PairActivate {
        pair: String,
    },
    /// Boot and stop the pair's two devices together (default on)
    #[command(name = "pair_set")]
    PairSet {
        pair: String,
        #[arg(long, value_parser = ["on", "off"])]
        together: String,
    },
    List {
        #[arg(long, short)]
        json: bool,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    run(super::parse("x86sim", a)).map_err(|e| x86sim_core::exit::fail(2, format!("x86sim: {e:#}")))?;
    Ok(0)
}

fn run(c: Cmd) -> Result<()> {
    match c {
        Cmd::Pair { watch, phone } => println!("{}", pairs::pair(&pairs::find_device(&watch)?, &pairs::find_device(&phone)?)?),
        Cmd::Unpair { pair } => pairs::unpair(&pair)?,
        Cmd::PairActivate { pair } => pairs::activate(&pair)?,
        Cmd::PairSet { pair, together } => pairs::set_together(&pair, together == "on")?,
        Cmd::List { json: true } => x86sim_core::json::print(&pairs::Pairs::now())?,
        Cmd::List { json: false } => {
            println!("== Device Pairs ==");
            for i in pairs::info() {
                println!("{} ({}, {})", i.pair, if i.active { "active" } else { "inactive" }, if i.connected { "connected" } else { "disconnected" });
                println!("    Watch: {} ({})\n    Phone: {} ({})", i.watch.name, i.watch.udid, i.phone.name, i.phone.udid);
            }
        }
    }
    Ok(())
}
