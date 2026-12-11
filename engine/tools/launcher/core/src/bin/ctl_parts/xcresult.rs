//! x86sim ctl xcresult: a run's results.json written as an Xcode .xcresult (core xctest::bundle), as x86sim test
//! writes it with --result-bundle; several results.json (one per device): one bundle with an action per device
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use x86sim_core::xctest::{bundle, model::Summary};

#[derive(Parser)]
struct Args {
    /// results.json of each run, then the bundle to write
    #[arg(required = true, num_args = 2..)]
    files: Vec<PathBuf>,
    /// where the run's products and .xctestrun are (the project and scheme names come from its ContainerInfo)
    #[arg(long)]
    products: Option<PathBuf>,
}

pub fn main(a: Vec<String>) -> Result<i32> {
    let a: Args = super::parse("x86sim ctl xcresult", a);
    let (out, ins) = a.files.split_last().expect("two files");
    let ss = ins.iter().map(|p| Ok(serde_json::from_slice::<Summary>(&std::fs::read(p)?)?)).collect::<Result<Vec<_>>>()?;
    if ss.len() > 1 {
        bundle::write_many(&ss, out, a.products.as_deref())?;
    } else {
        bundle::write(&ss[0], out, a.products.as_deref())?;
    }
    println!("{}", out.display());
    Ok(0)
}
