//! x86sim aot: the chunked AOT image, feature toggles and sim control from the command line.
//!
//!   x86sim aot [--jc DIR] status [--json] [--all]       per-chunk state: up to date / stale (why) / missing; exit 2
//!                                                        when the installed translator can't use the image
//!   x86sim aot translator [--json]                      can the installed translator use the images x86sim aot names
//!                                                        (one line; exit 2 when not; the boot logs it)
//!   x86sim aot [--jc DIR] update [--workers N]          rebuild only stale and missing chunks, then assemble
//!   x86sim aot [--jc DIR] build [--full] [--workers N] [--only NAME]
//!   x86sim aot [--jc DIR] measure [--workers N]         every chunk of the scope, unlimited, sizes only
//!   x86sim aot [--jc DIR] config [KEY VALUE]            scope (hot|loaded|all), budget_mb, follow_features, training
//!   x86sim aot [--jc DIR] --device D app install APP...  place an installed app and build its chunks (one transaction)
//!   x86sim aot [--jc DIR] --device D app prune [DATA]     drop the rows / chunks of apps that exist on no phone
//!   x86sim aot [--jc DIR] maintain                        boot upkeep: an image for the current placement, cleanup
//!   x86sim aot [--jc DIR] gc                              the cleanup alone (AOT cache 1: appcache.rs)
//!   x86sim aot features list|get ID|set ID on|off|preset full|lean|minimal [--device DIR]
//!   x86sim aot sim status|start|stop|restart [--device DIR|NAME]   status: every phone
//!   x86sim aot check [--json] [--no-aot]                  can a phone run here: host, GPU, runtimes + AOT, devices
//!   x86sim aot setup check|install-darling|link-runtime DIR|done [--json]   the launcher's setup steps (docs/RELEASE.md)
use super::args::{flag as has, opt_drop as take};
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use x86sim_core::{aot, features, instance, sim};

static CANCEL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    CANCEL.store(true, Ordering::Relaxed);
}

pub fn main(args: Vec<String>) -> ExitCode {
    // `| head` ends quietly
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    x86sim_core::log::init("aot");
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("x86sim-aot: {e:#}");
            ExitCode::from(x86sim_core::exit::code(&e) as u8)
        }
    }
}

fn fmt_s(s: f64) -> String {
    if s >= 60.0 {
        format!("{}m{:02}s", (s / 60.0) as u64, s as u64 % 60)
    } else {
        format!("{s:.0}s")
    }
}

fn run(mut args: Vec<String>) -> Result<()> {
    // Load configured defaults (`X86SIM_DEVICE`, etc.) even though `x86sim.rs` dispatches `aot` early.
    x86sim_core::config::apply();
    // a phone brings its iOS version, and with it the cache dir (27.0: the default one, others jc-<build>)
    // --device: a path, a folder (device-a64-qa) or a phone's name ("QA")
    // an existing path is made absolute: it ends up inside Darling under /Volumes/SystemRoot, where a relative
    // "var/device-a64" became "/Volumes/SystemRootvar/device-a64" and launchd_sim aborted on the missing plist
    let explicit_jc = take(&mut args, "--jc").map(PathBuf::from);
    let mut dev = take(&mut args, "--device").map(|d| {
        if std::path::Path::new(&d).exists() {
            std::fs::canonicalize(&d).unwrap_or_else(|_| PathBuf::from(&d))
        } else {
            instance::find(&d).map(|i| i.dir).unwrap_or_else(|| PathBuf::from(&d))
        }
    });
    // When invoked bare (e.g., `darwinkit doctor` -> `x86sim aot status --json`) with neither `--device`
    // nor `--jc` nor `X86SIM_A64_JITCACHE_DIR`, default to the active/configured simulator device if one
    // exists so status inspects that device's trained `jc-<build>` hot-set image instead of the legacy
    // untrained `jitcache` directory.
    if dev.is_none() && explicit_jc.is_none() && std::env::var_os("X86SIM_A64_JITCACHE_DIR").is_none() {
        let cfg_dev = x86sim_core::devlife::configured_device();
        if cfg_dev.join("sim.env").is_file() {
            dev = Some(cfg_dev);
        } else if let Some(first) = instance::list().into_iter().next() {
            dev = Some(first.dir);
        }
    }
    let rt = dev.as_deref().map(sim::device_runtime);
    let jc = explicit_jc.or_else(|| rt.as_deref().map(sim::jc_for)).unwrap_or_else(aot::Paths::default_jc);
    let p = aot::Paths::new(&jc);
    let mut cfg = p.load_config();
    if let (Some(d), Some(r)) = (dev, rt) {
        cfg.device = Some(d);
        cfg.runtime_root = r;
    }
    let json = has(&mut args, "--json");
    let cmd = if args.is_empty() { "status".to_string() } else { args.remove(0) };
    match cmd.as_str() {
        "status" => {
            let all = has(&mut args, "--all");
            let st = aot::plan(&p, &cfg)?.status(&p);
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
                if st.translator_mismatch.is_some() {
                    std::process::exit(2);
                }
                return Ok(());
            }
            println!("translator codegen {:#x} (from {:?})", st.codegen, st.codegen_source);
            if let Some(why) = &st.translator_mismatch {
                println!("translator mismatch: {why}");
            }
            if let Some(why) = &st.translator_behind {
                println!("translator note: {why}");
            }
            println!(
                "image {} ({})",
                st.image,
                if st.image_current {
                    "current"
                } else if st.translator_mismatch.is_some() {
                    if st.image_present {
                        "present, not usable by the installed translator"
                    } else {
                        "missing"
                    }
                } else if st.image_present {
                    "present, not current"
                } else {
                    "missing"
                }
            );
            if st.image_mb > 0 {
                println!(
                    "image code {} MB: {} MB of each process's code cache left for its own code{}",
                    st.image_mb,
                    st.process_room_mb,
                    if st.room_low { " (low: busy apps continue in the overflow region; x86sim aot maintain, at every boot, trims it)" } else { "" }
                );
            }
            println!(
                "scope {} budget {} MB; {} chunks: {} up to date, {} stale, {} missing{} ({} libraries over budget stay lazy); training: {} profiles, {} hot blocks",
                st.scope,
                st.budget_mb,
                st.total,
                st.up_to_date,
                st.stale,
                st.missing,
                if st.failed > 0 { format!(", {} failed (left out, see below)", st.failed) } else { String::new() },
                st.dropped,
                st.training_files,
                st.hot_blocks
            );
            if let Some(w) = &st.coverage_low {
                println!("warning: {w}");
            }
            let need = st.stale + st.missing;
            if need > 0 {
                println!("{need} of {} chunks need rebuilding (x86sim aot update)", st.total);
            }
            for c in st.chunks.iter().filter(|c| all || c.state != "up-to-date") {
                println!("  {:10} {:6.1} MB  {}{}", c.state, c.slot_mb, c.name, if c.reasons.is_empty() { String::new() } else { format!("  [{}]", c.reasons.join("; ")) });
            }
            if st.translator_mismatch.is_some() {
                std::process::exit(2);
            }
        }
        "build" | "update" | "measure" => {
            if let Some(s) = take(&mut args, "--scope") {
                cfg.scope = s;
            }
            if let Some(b) = take(&mut args, "--budget") {
                cfg.budget_mb = b.parse()?;
            }
            let mut o = aot::BuildOpts::default();
            if let Some(w) = take(&mut args, "--workers") {
                o.workers = w.parse()?;
            }
            o.full = cmd == "build" && has(&mut args, "--full");
            o.measure = cmd == "measure";
            o.only = take(&mut args, "--only").map(|s| s.split(',').map(String::from).collect());
            o.force = has(&mut args, "--force");
            let flag = Arc::new(AtomicBool::new(false));
            o.cancel = flag.clone();
            unsafe {
                libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
                libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            }
            std::thread::spawn(move || loop {
                if CANCEL.load(Ordering::Relaxed) {
                    flag.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            });
            let mut last = std::time::Instant::now() - std::time::Duration::from_secs(10);
            let r = aot::build(&p, &cfg, &o, &mut |pr| {
                if last.elapsed().as_secs() >= 5 || matches!(pr.state.as_str(), "done" | "error" | "cancelled" | "assembling") {
                    last = std::time::Instant::now();
                    if json {
                        println!("{}", serde_json::to_string(pr).unwrap_or_default());
                    } else {
                        println!(
                            "[{}] {} {}/{} chunks ({} skipped), {} blocks, {:.0} MB, {} elapsed{}{}",
                            pr.state,
                            pr.message,
                            pr.chunks_done,
                            pr.chunks_total,
                            pr.chunks_skipped,
                            pr.blocks,
                            pr.mb_written,
                            fmt_s(pr.elapsed_ms as f64 / 1000.0),
                            pr.eta_ms.map(|e| format!(", ETA {}", fmt_s(e as f64 / 1000.0))).unwrap_or_default(),
                            if pr.current.is_empty() { String::new() } else { format!(" — {}", pr.current.join(", ")) }
                        );
                    }
                }
            })?;
            if r.state != "done" {
                bail!("{}: {}", r.state, r.message);
            }
        }
        // AOT cache 1 (appcache.rs): the app tier's transactions and the cache dir's upkeep, run by `x86sim install`,
        // `x86sim uninstall` and the boot; never needed by hand
        "app" => {
            let sub = if args.is_empty() { String::new() } else { args.remove(0) };
            let workers = take(&mut args, "--workers").map(|w| w.parse()).transpose()?.unwrap_or(2);
            let msg = match sub.as_str() {
                "install" if !args.is_empty() => x86sim_core::appcache::app_install(&p, &cfg, &args.iter().map(PathBuf::from).collect::<Vec<_>>(), workers)?,
                "prune" => x86sim_core::appcache::app_prune(&p, &cfg, args.first().map(std::path::Path::new), workers)?,
                _ => bail!("app install APP... | app prune [DATA_DIR]"),
            };
            println!("{msg}");
        }
        "maintain" => println!("{}", x86sim_core::appcache::maintain(&p, &cfg)?),
        "gc" => {
            let _l = aot::Lock::acquire(&aot::jc_lock_path(&p), "the AOT cache")?;
            println!("{}", x86sim_core::appcache::collect(&p, &cfg, true)?);
        }
        // export-training [--out FILE] [--merge FILE]... [DIR...]: the shipped training file from this cache dir's
        // profiles (and DIRs), with earlier training files folded in
        "export-training" => {
            let out = take(&mut args, "--out").map(PathBuf::from).or_else(|| aot::shipped_training(&p)).context("no output path")?;
            let mut merge = vec![];
            while let Some(f) = take(&mut args, "--merge") {
                merge.push(PathBuf::from(f));
            }
            let mut dirs: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
            dirs.push(p.jc.clone());
            let uuid = x86sim_core::dyldcache::Cache::open(&cfg.runtime_root)?.uuid_hex();
            let n = x86sim_core::hot::write_shipped(&dirs, &uuid, &out, &merge)?;
            println!("{n} blocks -> {} ({:.1} MB)", out.display(), std::fs::metadata(&out)?.len() as f64 / 1e6);
            return Ok(());
        }
        "config" => {
            if args.len() >= 2 {
                let (k, v) = (args[0].as_str(), args[1].clone());
                match k {
                    "scope" => cfg.scope = v,
                    "budget_mb" => cfg.budget_mb = v.parse()?,
                    "follow_features" => cfg.follow_features = v == "true" || v == "on" || v == "1",
                    "training" => cfg.training = v.split(',').map(PathBuf::from).collect(),
                    "runtime_root" => cfg.runtime_root = v.into(),
                    "device" => cfg.device = Some(v.into()),
                    _ => bail!("unknown config key {k}"),
                }
                p.save_config(&cfg)?;
            }
            println!("{}", serde_json::to_string_pretty(&cfg)?);
        }
        "features" => {
            let dev = cfg.device.clone().ok_or_else(|| anyhow::anyhow!("no device (--device DIR)"))?;
            let sub = if args.is_empty() { "list".to_string() } else { args.remove(0) };
            match sub.as_str() {
                "list" => {
                    let l = features::list(&dev);
                    if json {
                        let inst = instance::load(&dev);
                        x86sim_core::json::print(&features::Features::of(&inst))?;
                    } else {
                        let prof = features::load(&dev);
                        println!("device {} (preset: {}); changes apply at the next boot", dev.display(), features::preset_of(&prof).unwrap_or("custom".into()));
                        for f in l {
                            println!(
                                "  [{}] {:10} ~{:4} MB ({})  {}{}",
                                if f.enabled { "x" } else { " " },
                                f.id,
                                f.cost_mb,
                                if f.when == "boot" { "every boot" } else { "when used" },
                                f.title,
                                if f.enabled != f.default { " (changed)" } else { "" }
                            );
                        }
                    }
                }
                "get" => {
                    let id = args.first().ok_or_else(|| anyhow::anyhow!("features get ID"))?;
                    println!("{}", if features::load(&dev).enabled(id) { "on" } else { "off" });
                }
                "set" => {
                    if args.len() < 2 {
                        bail!("features set ID on|off");
                    }
                    let on = matches!(args[1].as_str(), "on" | "true" | "1" | "yes");
                    features::set(&dev, &args[0], on)?;
                    println!("{} {} (restart the sim to apply)", args[0], if on { "on" } else { "off" });
                }
                "preset" => {
                    let name = args.first().ok_or_else(|| anyhow::anyhow!("features preset full|lean|minimal"))?;
                    features::apply_preset(&dev, name)?;
                    println!("preset {name} (restart the sim to apply)");
                }
                _ => bail!("features list|get|set|preset"),
            }
        }
        "translator" => {
            // cheap (the library's symbol table only, no plan): the boot logs this line before the phone starts
            let (f, why, behind) = (x86sim_core::key::translator_facts(), x86sim_core::key::translator_mismatch(), x86sim_core::key::translator_behind_source());
            if json {
                x86sim_core::json::print(&x86sim_core::key::translator_check())?;
            } else if let Some(w) = &why {
                println!("translator mismatch: {w}");
            } else if f.key_scheme.is_none() {
                println!("translator: {} not readable", x86sim_core::key::translator().display());
            } else {
                println!("translator ok (codegen {:#x}, cache key kind {}){}", f.codegen.unwrap_or(0), f.key_scheme.unwrap_or(0), behind.map(|b| format!("; note: {b}")).unwrap_or_default());
            }
            if why.is_some() {
                std::process::exit(2);
            }
        }
        "check" => {
            // can a phone run here, what is missing (core hostcheck.rs; MCP host_check)
            let r = x86sim_core::hostcheck::run(!args.iter().any(|a| a == "--no-aot"));
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", x86sim_core::hostcheck::text(&r));
            }
            if !r.ready {
                std::process::exit(1);
            }
        }
        "setup" => {
            use x86sim_core::setup;
            let sub = if args.is_empty() { "check".to_string() } else { args.remove(0) };
            match sub.as_str() {
                "check" => {
                    let c = setup::checks();
                    if json {
                        x86sim_core::json::print(&setup::Checks { version: setup::version(), data: aot::repo_root(), checks: c, needed: setup::needed(), ..Default::default() })?;
                    } else {
                        println!("x86Sim {} · data {}", setup::version(), aot::repo_root().display());
                        for k in &c {
                            println!("{:5} {:20} {}{}", format!("{:?}", k.level).to_lowercase(), k.name, k.detail, if k.fix.is_empty() { String::new() } else { format!("\n{:27}{}", "", k.fix) });
                        }
                        println!("setup needed: {}", setup::needed());
                    }
                }
                "install-darling" => {
                    setup::install_darling(&|s| eprintln!("{s}"))?;
                    println!("Darling installed in {}", setup::OPT_DARLING);
                }
                "link-runtime" => {
                    let d = args.first().ok_or_else(|| anyhow::anyhow!("setup link-runtime DIR"))?;
                    println!("runtimes/{}", setup::link_runtime(std::path::Path::new(d))?);
                }
                "done" => setup::mark_done()?,
                _ => bail!("setup check|install-darling|link-runtime DIR|done"),
            }
        }
        "sim" => {
            let dev = cfg.device.clone().ok_or_else(|| anyhow::anyhow!("no device (--device DIR)"))?;
            let sub = if args.is_empty() { "status".to_string() } else { args.remove(0) };
            // start --wait S: at a host limit (core limits.rs) wait up to S seconds for room (default: refused at once)
            let mut wait_s = 0;
            if let Some(i) = args.iter().position(|a| a == "--wait") {
                args.remove(i);
                anyhow::ensure!(i < args.len(), "--wait SECONDS");
                wait_s = args.remove(i).parse().map_err(|_| anyhow::anyhow!("--wait SECONDS"))?;
            }
            // `sim stop var/device-a64-ram3` used to ignore the path and stop the --device default (the main phone)
            if matches!(sub.as_str(), "start" | "stop" | "restart") && !args.is_empty() {
                bail!("sim {sub}: unexpected argument {:?} (the device is --device DIR)", args[0]);
            }
            match sub.as_str() {
                "status" => {
                    let all = instance::summaries(1000);
                    if json {
                        x86sim_core::json::print(&instance::Phones { phones: all, limits: x86sim_core::limits::status_now().ok(), ..Default::default() })?;
                    } else {
                        for s in all {
                            let live =
                                if s.state == "off" { String::new() } else { format!("  {:.0} MB  {:.0}% CPU  {} procs{}", s.memory_mb, s.cpu_pct, s.processes, if s.home { "  home" } else { "" }) };
                            // running, but SpringBoard does not answer (core liveness.rs): say so, and why
                            let (state, why) = if s.hung { ("hung".to_string(), format!("  (SpringBoard does not answer: {}; restart it)", s.hung_reason)) } else { (s.state.clone(), String::new()) };
                            println!("{:20} {:18} {:10} {:9}{}{}{}", s.name, s.model, s.os, state, if s.installed { "" } else { "  (iOS not installed)" }, live, why);
                        }
                    }
                }
                "start" => println!("booting (pid {})", sim::start_wait(&dev, wait_s)?),
                "stop" => {
                    sim::stop(&dev)?;
                    println!("stopped");
                }
                "restart" => println!("restarting (pid {})", sim::restart(&dev)?),
                _ => bail!("sim status|start [--wait S]|stop|restart"),
            }
        }
        _ => bail!("unknown command {cmd} (status, update, build, measure, config, features, sim)"),
    }
    Ok(())
}
