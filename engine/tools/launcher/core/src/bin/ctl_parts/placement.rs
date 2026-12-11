//! x86sim ctl placeapp / mkplacement: the placement table by hand (core placement.rs; installs do it themselves)
use anyhow::Result;
use std::path::PathBuf;
use x86sim_core::placement::{self, Job};

/// Slots for the apps installed in DIR's phones (DIR/placement.txt)
#[derive(clap::Parser)]
struct PlaceApp {
    /// drop the rows of files on no phone (APP: an extra data dir); exit 3: nothing pruned
    #[arg(long)]
    prune: bool,
    #[arg(long)]
    jc: Option<PathBuf>,
    dir: PathBuf,
    apps: Vec<PathBuf>,
}

pub fn placeapp(a: Vec<String>) -> Result<i32> {
    let a: PlaceApp = super::parse("x86sim ctl placeapp", a);
    let job = if a.prune { Job::Prune(a.apps.first().map(PathBuf::as_path)) } else { Job::Install(&a.apps) };
    let changed = placement::place_apps(&a.dir, a.jc.as_deref().unwrap_or(&a.dir), job, &mut |l| println!("{l}"))?;
    Ok(if a.prune && !changed { 3 } else { 0 })
}

/// The shipped table from what running phones map (PLACEMENT_RUNTIME: only that RuntimeRoot's files) and LIST's keys
#[derive(clap::Parser)]
struct MkPlacement {
    out: PathBuf,
    list: Option<PathBuf>,
}

pub fn mkplacement(a: Vec<String>) -> Result<i32> {
    let a: MkPlacement = super::parse("x86sim ctl mkplacement", a);
    let runtime = std::env::var_os("PLACEMENT_RUNTIME").map(PathBuf::from);
    let (n, used, warn) = placement::build(&a.out, a.list.as_deref(), runtime.as_deref())?;
    warn.iter().for_each(|w| eprintln!("{w}"));
    println!("mkplacement: {n} files, {} MB of {} MB", used >> 20, (placement::HI - placement::LO) >> 20);
    Ok(0)
}
