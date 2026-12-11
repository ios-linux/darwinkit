//! x86sim translator: a device's translator settings (core jitconf.rs, <device>/translator.conf).
use crate::x86sim_parts::args::flag_all;
use anyhow::{bail, Result};
use x86sim_core::{instance, jitconf};

pub const USAGE: &str = "  translator [show] [--json]           the device's translator settings (<device>/translator.conf)
  translator set [--program P] KEY=VALUE...
                                       X86SIM_A64_KEY for every process of the device (--program: one program, by
                                       its file name: SpringBoard, an app's executable); processes started from now
                                       on get it. A setting that changes translated code runs that program without
                                       the shared pre-translated image
  translator unset [--program P|--all] KEY...  |  translator clear";

/// `args`: what follows `translator`
pub fn run(inst: &instance::Instance, mut args: Vec<String>) -> Result<()> {
    let json = flag_all(&mut args, "--json");
    let mut program = None;
    let mut all = false;
    let mut rest = vec![];
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--program" | "-P" => program = it.next(),
            "--all" => all = true,
            _ => rest.push(a),
        }
    }
    let cmd = if rest.is_empty() { "show".to_string() } else { rest.remove(0) };
    let v = match cmd.as_str() {
        "show" | "list" | "ls" => jitconf::load(&inst.dir),
        "set" => {
            if rest.is_empty() {
                bail!("translator set [--program P] KEY=VALUE...");
            }
            jitconf::set(&inst.dir, program.as_deref(), &rest)?
        }
        "unset" | "rm" => {
            if rest.is_empty() {
                bail!("translator unset [--program P|--all] KEY...");
            }
            jitconf::unset(&inst.dir, program.as_deref(), &rest, all)?
        }
        "clear" => {
            jitconf::clear(&inst.dir)?;
            vec![]
        }
        c => bail!("translator {c}: show, set, unset or clear\n{USAGE}"),
    };
    if json {
        return x86sim_core::json::print(&jitconf::info(inst, !matches!(cmd.as_str(), "show" | "list" | "ls")));
    }
    println!("{}: {}", inst.name, jitconf::describe(&v).replace('\n', &format!("\n{}  ", " ".repeat(inst.name.len()))));
    if cmd != "show" && cmd != "list" && cmd != "ls" {
        let running = instance::summaries_unprobed(0).into_iter().find(|s| s.id == inst.id).is_some_and(|s| s.state != "off");
        if running && !jitconf::boot_reads_it(&inst.dir) {
            println!("(this boot predates per-device settings: restart the device to apply)");
        } else if running {
            println!("(processes started from now on; restart an app, or the device for its daemons)");
        }
    }
    Ok(())
}
