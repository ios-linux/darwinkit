//! x86sim compare: a device's screen (or a PNG) against a baseline PNG (core compare.rs), as the MCP tool
//! screen_compare. Exit 0 pass, 1 fail (changed pixels over the threshold, or different sizes), 2 an error.
use crate::x86sim_parts::args::{flag_all, need as take};
use anyhow::{Context, Result};
use std::path::PathBuf;
use x86sim_core::{compare, instance};

fn parse(mut a: Vec<String>) -> Result<(compare::Opts, bool)> {
    let json = flag_all(&mut a, "--json");
    let record_missing = flag_all(&mut a, "--record-missing");
    let mut o = compare::Opts { record_missing, ..Default::default() };
    if let Some(v) = take(&mut a, "--tolerance")? {
        o.tolerance = v.parse().with_context(|| format!("--tolerance {v}: 0 .. 255 per color channel"))?;
    }
    if let Some(v) = take(&mut a, "--threshold")? {
        o.threshold = compare::Threshold::parse(&v)?;
    }
    o.image = take(&mut a, "--image")?.map(PathBuf::from);
    o.diff = take(&mut a, "--diff")?.map(PathBuf::from);
    while let Some(v) = take(&mut a, "--mask")? {
        o.masks.push(compare::parse_rect(&v)?);
    }
    while let Some(v) = take(&mut a, "--mask-element")? {
        o.mask_elements.push(v);
    }
    anyhow::ensure!(a.len() == 1 && !a[0].starts_with('-'), "usage: x86sim compare [PHONE] BASELINE.png [options] (x86sim compare --help)");
    o.baseline = PathBuf::from(a.remove(0));
    Ok((o, json))
}

pub fn run(pick: impl Fn() -> Result<instance::Instance>, args: Vec<String>) -> Result<()> {
    if args.iter().any(|a| a == "--help" || a == "-h") || args.is_empty() {
        println!("usage: x86sim compare [PHONE] BASELINE.png [--image SHOT.png] [--tolerance N] [--threshold 0.1%|PIXELS]\n                      [--mask X,Y,W,H]... [--mask-element TARGET]... [--diff DIFF.png] [--record-missing] [--json]\n  the device's screen (upright, full size) or --image against BASELINE.png: a pixel is changed when R, G or B\n  differs by more than --tolerance (default {}); pass when the changed pixels are at most --threshold (default 0.1%\n  of the pixels compared). --mask: a rectangle in the baseline's pixels; --mask-element: an element of the\n  device's screen now (@ref, id:..., its text, e.g. a timestamp label). --diff: the baseline in grey, changes\n  red, masks blue. --record-missing: no baseline yet: save this screen as it and pass.\n  Exit 0 pass, 1 fail, 2 error.", compare::DEFAULT_TOLERANCE);
        return Ok(());
    }
    let (o, json) = match parse(args) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("x86sim compare: {e:#}");
            std::process::exit(2);
        }
    };
    // a device only when the screen or element masks need one
    let inst = if o.image.is_none() || !o.mask_elements.is_empty() { Some(pick()) } else { None };
    let r = match inst {
        Some(Err(e)) => Err(e),
        Some(Ok(i)) => compare::compare(Some(&i), &o),
        None => compare::compare(None, &o),
    };
    match r {
        Ok(r) => {
            if json {
                x86sim_core::json::print(&r)?;
            } else {
                println!("{}", r.text());
            }
            if !r.pass {
                std::process::exit(1);
            }
            Ok(())
        }
        Err(e) => {
            eprintln!("x86sim compare: {e:#}");
            std::process::exit(2);
        }
    }
}
