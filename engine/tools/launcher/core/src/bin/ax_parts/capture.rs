//! x86sim capture: a device's screen, last seconds of video, accessibility snapshot, app log and state in one folder
//! (core capture.rs), and the frame keeper that holds the last seconds.
use crate::x86sim_parts::args::{flag_all as flag, need as opt};
use anyhow::{bail, Result};
use std::path::PathBuf;
use x86sim_core::{capture, instance};

pub const USAGE: &str = "  capture [--out DIR] [--app BUNDLEID] [--label TEXT] [--note TEXT] [--attach FILE]... [--secs S] [--json]
                                       one capture bundle now: screen.png, video.mp4 (the last seconds, when the frame
                                       keeper runs), ax.txt/ax.json, app.log (crash report + os_log; default app: the one
                                       in front), state.json, summary.md, index.html (default DIR: scratch/captures/)
  capture ring start [--secs 12] [--fps 8] [--owner PID] [--max-life S] | ring stop | ring status
                                       the frame keeper: the device's last S seconds of screen in memory (ends with its
                                       owner process, at stop, or after --max-life, default 3600 s)
  capture ring dump OUT.mp4 [--secs S] the kept seconds as a video
  capture index DIR                    index.html and summary.md over the bundles in DIR";

fn num(args: &mut Vec<String>, name: &str, default: f64) -> Result<f64> {
    Ok(match opt(args, name)? {
        Some(v) => v.parse().map_err(|_| anyhow::anyhow!("{name}: a number, not {v:?}"))?,
        None => default,
    })
}

fn print<T: serde::Serialize>(v: &T, json: bool, text: String) -> Result<()> {
    if json {
        return x86sim_core::json::print(v);
    }
    println!("{text}");
    Ok(())
}

/// `args`: what follows `capture`; `inst`: the device (index needs none)
pub fn run(inst: impl FnOnce() -> Result<instance::Instance>, mut args: Vec<String>) -> Result<()> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("usage: x86sim capture [PHONE] ...\n{USAGE}");
        return Ok(());
    }
    let json = flag(&mut args, "--json");
    match args.first().map(String::as_str) {
        Some("index") => {
            let Some(d) = args.get(1) else { bail!("capture index DIR") };
            let v = capture::index(std::path::Path::new(d))?;
            print(&v, json, format!("{} captures: {}/index.html", v.captures, d))
        }
        Some("ring") => {
            let inst = inst()?;
            args.remove(0);
            let sub = if args.is_empty() { "status".to_string() } else { args.remove(0) };
            match sub.as_str() {
                "start" => {
                    let secs = num(&mut args, "--secs", capture::DEFAULT_SECS)?;
                    let fps = num(&mut args, "--fps", capture::DEFAULT_FPS)?;
                    let life = num(&mut args, "--max-life", capture::DEFAULT_LIFE)?;
                    let owner = opt(&mut args, "--owner")?.map(|o| o.parse::<u32>()).transpose().map_err(|_| anyhow::anyhow!("--owner: a pid"))?;
                    let v = capture::ring_start(&inst, secs, fps, owner, life)?;
                    let k = v.keeper.clone().unwrap_or_default();
                    print(&v, json, format!("{}: frame keeper {} ({} s at {} fps)", inst.name, if v.started { "started" } else { "already running" }, k.window_ms / 1000, k.fps))?;
                }
                "serve" => {
                    let secs = num(&mut args, "--secs", capture::DEFAULT_SECS)?;
                    let fps = num(&mut args, "--fps", capture::DEFAULT_FPS)?;
                    let life = num(&mut args, "--max-life", capture::DEFAULT_LIFE)?;
                    let owner = opt(&mut args, "--owner")?.and_then(|o| o.parse::<u32>().ok());
                    capture::serve(&inst, secs, fps, owner, life)?;
                }
                "stop" => {
                    let v = capture::ring_stop(&inst);
                    print(&v, json, format!("{}: {}", inst.name, if v.stopped { "frame keeper stopped" } else { "no frame keeper ran" }))?;
                }
                "status" => {
                    let v = capture::ring_status(&inst);
                    let t = match &v.keeper {
                        Some(k) => format!("{}: keeping {} frames over {:.1} s ({} KB), pid {}", inst.name, k.frames, k.span_ms as f64 / 1000.0, k.kept_kb, k.pid),
                        None => format!("{}: no frame keeper", inst.name),
                    };
                    print(&v, json, t)?;
                }
                "dump" => {
                    let secs = opt(&mut args, "--secs")?.and_then(|s| s.parse().ok());
                    let Some(out) = args.first() else { bail!("capture ring dump OUT.mp4 [--secs S]") };
                    let v = capture::ring_dump(&inst, std::path::Path::new(out), secs)?;
                    let p = v.path.as_ref().or(v.frames_dir.as_ref()).map(|p| p.display().to_string()).unwrap_or_default();
                    print(&v, json, p)?;
                }
                o => bail!("capture ring start|stop|status|dump, not {o}"),
            }
            Ok(())
        }
        _ => {
            let inst = inst()?;
            let mut o = capture::BundleOpts {
                app: opt(&mut args, "--app")?,
                label: opt(&mut args, "--label")?,
                note: opt(&mut args, "--note")?,
                secs: opt(&mut args, "--secs")?.and_then(|s| s.parse().ok()),
                log_lines: opt(&mut args, "--lines")?.and_then(|s| s.parse().ok()),
                ..Default::default()
            };
            while let Some(f) = opt(&mut args, "--attach")? {
                o.attach.push(PathBuf::from(f));
            }
            let out = opt(&mut args, "--out")?;
            if let Some(x) = args.first() {
                bail!("capture: unknown argument {x}");
            }
            let dir = out.map(PathBuf::from).unwrap_or_else(|| {
                let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                x86sim_core::aot::scratch().join("captures").join(format!("{}-{t}", inst.name.replace(['/', ' '], "_")))
            });
            let v = capture::bundle(&inst, &dir, &o)?;
            let mut t = format!("{}/index.html", dir.display());
            for (k, e) in &v.capture.errors {
                t += &format!("\nnot captured: {k}: {e}");
            }
            print(&v, json, t)
        }
    }
}
