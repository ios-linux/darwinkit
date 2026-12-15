mod bom;
mod dmg;
mod hfsplus;
mod libtool;
mod lipo;
mod mode;
mod unicode_hfs;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};

fn run_dmg_cmd(args: &[String]) -> Result<()> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        println!("Usage: darwinkit-pkgtools dmg --src <App.app> --out <App.dmg> [--volume-name NAME] [--no-wrap-top-dir] [--no-applications-symlink]");
        return Ok(());
    }
    let mut src: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut volume_name: Option<String> = None;
    let mut raw_hfs_out: Option<PathBuf> = None;
    let mut wrap_top_dir = true;
    let mut add_apps_symlink = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--src" => {
                i += 1;
                src = Some(PathBuf::from(args.get(i).context("--src requires a path")?));
            }
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(args.get(i).context("--out requires a path")?));
            }
            "--volume-name" => {
                i += 1;
                volume_name = Some(args.get(i).context("--volume-name requires a string")?.clone());
            }
            "--raw-hfs-out" => {
                i += 1;
                raw_hfs_out = Some(PathBuf::from(
                    args.get(i).context("--raw-hfs-out requires a path")?,
                ));
            }
            "--no-wrap-top-dir" => wrap_top_dir = false,
            "--no-applications-symlink" => add_apps_symlink = false,
            other => bail!("dmg: unknown argument {other}"),
        }
        i += 1;
    }

    let src = src.context("dmg: --src is required")?;
    let out = out.context("dmg: --out is required")?;
    let vol = volume_name.unwrap_or_else(|| {
        src.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Application")
            .chars()
            .take(27)
            .collect()
    });
    dmg::create_udif_dmg(
        &src,
        &out,
        &vol,
        wrap_top_dir,
        add_apps_symlink,
        raw_hfs_out.as_deref(),
    )
}

fn run_mkbom_cmd(args: &[String]) -> Result<()> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        println!("Usage: mkbom [-u uid] [-g gid] <root_dir> <out_bom>");
        return Ok(());
    }
    let mut uid: u32 = 0;
    let mut gid: u32 = 0;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-u" => {
                i += 1;
                uid = args.get(i).context("-u requires uid")?.parse()?;
            }
            "-g" => {
                i += 1;
                gid = args.get(i).context("-g requires gid")?.parse()?;
            }
            flag if flag.starts_with('-') => bail!("mkbom: unknown option {flag}"),
            pos => positional.push(pos.to_string()),
        }
        i += 1;
    }

    if positional.len() != 2 {
        bail!("mkbom: usage: mkbom [-u uid] [-g gid] <root_dir> <out_bom>");
    }
    bom::create_bom(&PathBuf::from(&positional[0]), &PathBuf::from(&positional[1]), uid, gid)
}

fn dispatch() -> Result<()> {
    let all_args: Vec<String> = env::args().collect();
    let argv0 = all_args
        .first()
        .and_then(|s| PathBuf::from(s).file_stem().map(|x| x.to_string_lossy().to_lowercase()))
        .unwrap_or_default();

    // Multi-call argv[0] dispatch so llvm-lipo.exe / libtool.exe / mkbom.exe can be direct copies/links
    match argv0.as_str() {
        "lipo" | "llvm-lipo" => return lipo::run_lipo(&all_args[1..]),
        "libtool" | "llvm-libtool-darwin" | "llvm-lib" => return libtool::run_libtool(&all_args[1..]),
        "mkbom" => return run_mkbom_cmd(&all_args[1..]),
        _ => {}
    }

    let sub = all_args.get(1).map(String::as_str).unwrap_or("--help");
    match sub {
        "dmg" => run_dmg_cmd(&all_args[2..]),
        "mkbom" => run_mkbom_cmd(&all_args[2..]),
        "lipo" => lipo::run_lipo(&all_args[2..]),
        "libtool" => libtool::run_libtool(&all_args[2..]),
        "--version" | "-V" | "version" => {
            let ver = option_env!("DARWINKIT_VERSION").filter(|s| !s.is_empty()).unwrap_or(env!("CARGO_PKG_VERSION"));
            println!("darwinkit-pkgtools {ver}");
            Ok(())
        }
        "--help" | "-h" | "help" => {
            println!(
                "Usage: darwinkit-pkgtools <dmg|mkbom|lipo|libtool> [args...]\n\
                 Multi-call aliases: llvm-lipo, lipo, libtool, llvm-libtool-darwin, mkbom"
            );
            Ok(())
        }
        other => bail!("unknown subcommand {other:?} (expected dmg, mkbom, lipo, or libtool)"),
    }
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("darwinkit-pkgtools: {err:#}");
            ExitCode::FAILURE
        }
    }
}
