//! x86sim ctl prefetch: the boot's page-cache warmup (core services/prefetch.rs; the boot)
use anyhow::Result;
use clap::Parser;
use x86sim_core::services::prefetch;

#[derive(Parser)]
enum Cmd {
    /// The resident pages of FILEs into HOTFILE
    Record {
        hotfile: String,
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// As record, every STEP s for SECS s, ordered by first use
    RecordSeq {
        hotfile: String,
        secs: f64,
        step: f64,
        #[arg(required = true)]
        files: Vec<String>,
    },
    /// Reads HOTFILEs' ranges in order (blocking)
    Read {
        #[arg(required = true)]
        hotfiles: Vec<String>,
    },
    /// Asks the kernel for HOTFILEs' ranges (readahead)
    Apply {
        #[arg(required = true)]
        hotfiles: Vec<String>,
    },
}

pub fn main(a: Vec<String>) -> Result<i32> {
    match super::parse("x86sim ctl prefetch", a) {
        Cmd::Record { hotfile, files } => prefetch::record(&hotfile, &files)?,
        Cmd::RecordSeq { hotfile, secs, step, files } => prefetch::record_seq(&hotfile, secs, step, &files)?,
        Cmd::Read { hotfiles } => hotfiles.iter().filter_map(|h| prefetch::read_ordered(h)).for_each(|n| println!("prefetch: read {} MB", n >> 20)),
        Cmd::Apply { hotfiles } => hotfiles.iter().filter_map(|h| prefetch::apply(h)).for_each(|n| println!("prefetch: requested {} MB", n >> 20)),
    }
    Ok(0)
}
