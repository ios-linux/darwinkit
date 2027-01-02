//! x86sim devapp: turn an .ipa / .xcarchive / device .app into a simulator .app (x86sim-core's devapp module). INPUT
//! may be a .zip / .tar.gz / .tgz / .tar holding the app, and an http(s) URL of any of these (downloaded first).
//! `x86sim install` runs it before installing; on its own:
//!   x86sim devapp convert INPUT [--work DIR] [--json]   prints the .app to install (the input for a simulator .app)
//!   x86sim devapp inspect INPUT [--json]                what it is: platform, encryption, slices per binary (changes
//!                                                       nothing; an .ipa is unpacked into a work dir, removed after)
use std::process::ExitCode;
use x86sim_core::devapp;

pub fn main(a: Vec<String>) -> ExitCode {
    let json = a.iter().any(|x| x == "--json");
    let work_opt = a.iter().position(|x| x == "--work").and_then(|i| a.get(i + 1)).map(std::path::PathBuf::from);
    let (Some(cmd), Some(input)) = (
        a.first().filter(|c| matches!(c.as_str(), "convert" | "inspect")),
        a.iter().skip(1).find(|x| !x.starts_with("--") && Some(*x) != work_opt.as_ref().map(|w| w.to_string_lossy().into_owned()).as_ref()),
    ) else {
        eprintln!("usage: x86sim devapp convert|inspect INPUT(.ipa|.app|.xcarchive|.zip|.tar.gz|URL) [--work DIR] [--json]");
        return ExitCode::from(2);
    };
    let owned_work = work_opt.is_none();
    let work = work_opt.unwrap_or_else(|| devapp::work_dir().join(format!("{}-{}", if cmd == "inspect" { "inspect" } else { "convert" }, std::process::id())));
    let r = devapp::fetch(input).and_then(|f| if cmd == "inspect" { devapp::inspect(&f, &work) } else { devapp::prepare(&f, &work) });
    match r {
        Ok(p) => {
            if json {
                let _ = x86sim_core::json::print(&p);
            } else if cmd == "inspect" {
                println!("{}: {}", input, p.kind);
                for b in &p.binaries {
                    println!("  {:<50} {}{}{}", b.path, b.platform_name, if b.entitlements { ", entitlements" } else { "" }, if b.dropped_slices.is_empty() { String::new() } else { format!(", dropped {}", b.dropped_slices.join(" ")) });
                }
                for n in &p.notes {
                    println!("  note: {n}");
                }
            } else {
                for n in &p.notes {
                    eprintln!("devapp: {n}");
                }
                if p.converted {
                    eprintln!("devapp: {} -> simulator app ({} binaries retagged)", p.kind, p.binaries.iter().filter(|b| b.changed).count());
                }
                println!("{}", p.app.display());
            }
            // Never delete a caller-supplied `--work DIR`.
            if owned_work && cmd == "inspect" && work.exists() {
                let _ = std::fs::remove_dir_all(&work);
            }
        }
        Err(e) => {
            if owned_work && work.exists() {
                let _ = std::fs::remove_dir_all(&work);
            }
            eprintln!("x86sim devapp: {e:#}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
