//! x86sim ctl xip: what x86Sim takes from the user's Xcode.xip (an Xcode.app or XcodeSystemResources.pkg too), on
//! Linux. `x86sim account download-xcode` and `x86sim dev setup sdk --xip` run these; here to redo one by hand.
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
enum Cmd {
    /// Xcode's simulator device types as cli/lib/devicetypes-a64.json and devicetype-<model>.json (core devicetypes.rs)
    Devicetypes {
        source: PathBuf,
        /// the iOS runtime whose device types are taken (an installed one in runtimes/)
        #[arg(long, default_value = x86sim_core::devicetypes::RUNTIME)]
        runtime: String,
        /// also the iPhones / iPads the runtime refuses (iPhone Duo), with a note: the committed files have them
        #[arg(long)]
        include_unsupported: bool,
        /// where to write (default: cli/lib)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Apple's simulator parts the phones run (SimulatorHID, CoreSimulatorBridge, ...) into ~/.local/share/x86sim/applesim
    Applesim {
        source: PathBuf,
        /// where to put them (default: X86SIM_APPLESIM, else $XDG_DATA_HOME/x86sim/applesim)
        #[arg(long)]
        out: Option<PathBuf>,
        /// another file of the .xip taken in the same read: PATH (as in Xcode.app)=FILE
        #[arg(long, value_parser = member)]
        member: Vec<(String, PathBuf)>,
    },
    /// Xcode DeviceHub's 3D device models (the iPhone Duo's V68.usdz) into ~/.local/share/x86sim/devicemodels
    Devicemodels {
        source: PathBuf,
        /// where to put them (default: X86SIM_DEVICEMODELS, else $XDG_DATA_HOME/x86sim/devicemodels)
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn member(s: &str) -> Result<(String, PathBuf), String> {
    s.split_once('=').map(|(k, v)| (k.to_string(), PathBuf::from(v))).ok_or_else(|| "PATH=FILE".to_string())
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let mut say = |l: &str| eprintln!("{l}");
    match super::parse("x86sim ctl xip", a) {
        Cmd::Devicetypes { source, runtime, include_unsupported, out } => {
            let lib = x86sim_core::aot::repo_root().join("cli/lib");
            println!("{}", x86sim_core::devicetypes::extract(&source, out.as_ref().unwrap_or(&lib), &lib, &runtime, include_unsupported, &mut say)?);
        }
        Cmd::Applesim { source, out, member } => {
            println!("{}", x86sim_core::applesim::extract_into(&source, &out.unwrap_or_else(x86sim_core::applesim::dir), &member, &mut say)?);
        }
        Cmd::Devicemodels { source, out } => {
            for p in x86sim_core::devicemodel::extract_into(&source, &out.unwrap_or_else(x86sim_core::devicemodel::dir), &mut say)? {
                println!("{}", p.display());
            }
        }
    }
    Ok(0)
}
