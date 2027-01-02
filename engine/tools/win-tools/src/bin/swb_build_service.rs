//! `SWBBuildService`: Native Rust Windows-compatible SwiftBuild service shim & delegator.
//!
//! When official Swift 6.4+ for Windows ships `SWBBuildService.exe`, transparently delegates to
//! it; otherwise speaks the 12-byte-framed `SWBBuildService` session/PIF/build-plan IPC natively.

use darwinkit_win_tools::json::{obj, JsonValue};
use darwinkit_win_tools::swb_protocol::{find_real_swb_build_service, SwbSessionEngine};
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let self_exe = std::env::current_exe().ok();

    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "-h" | "--help" => {
                println!("Usage: SWBBuildService [--version | --probe | --native-shim]");
                println!();
                println!("Delegates to Swift for Windows SWBBuildService.exe when present, or serves");
                println!("the 12-byte-framed SWBBuildService PIF/session protocol natively over stdio.");
                return ExitCode::from(0);
            }
            "-V" | "--version" => {
                println!("SWBBuildService 0.1.0 (darwinkit-win-tools)");
                return ExitCode::from(0);
            }
            "--probe" => {
                let real = find_real_swb_build_service(self_exe.as_deref());
                let report = obj([
                    ("tool", JsonValue::String("SWBBuildService".to_string())),
                    (
                        "realSwbBuildService",
                        real.map(|p| JsonValue::String(p.display().to_string()))
                            .unwrap_or(JsonValue::Null),
                    ),
                    ("nativeShimReady", JsonValue::Bool(true)),
                ]);
                println!("{}", report.to_json_string());
                return ExitCode::from(0);
            }
            _ => {}
        }
    }

    let force_shim = args.iter().any(|a| a == "--native-shim");
    if !force_shim {
        if let Some(real) = find_real_swb_build_service(self_exe.as_deref()) {
            match Command::new(&real).args(&args).status() {
                Ok(st) => return ExitCode::from(st.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("SWBBuildService: failed delegating to {}: {e}", real.display());
                    return ExitCode::from(1);
                }
            }
        }
    }

    let mut engine = SwbSessionEngine::new();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    match engine.serve_stdio(&mut reader, &mut writer) {
        Ok(()) => ExitCode::from(0),
        Err(e) => {
            eprintln!("SWBBuildService: {e}");
            ExitCode::from(1)
        }
    }
}
