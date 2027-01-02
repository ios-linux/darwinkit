//! `OpenAppleMacrosServer`: Native Rust Windows-compatible Swift compiler macro plugin server.
//!
//! Speaks Apple's length-prefixed `PluginMessage` protocol over binary stdin/stdout, or
//! transparently delegates to a staged native Swift `OpenAppleMacrosServer` when
//! `DARWINKIT_REAL_MACROS_SERVER` is configured.

use darwinkit_win_tools::macros_protocol::{
    MacroPluginServer, BUILTIN_APPLE_MACRO_MODULES, PROTOCOL_VERSION,
};
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "-h" | "--help" => {
                println!("Usage: OpenAppleMacrosServer [--version | --list-macros]");
                println!();
                println!("Speaks Apple Swift Compiler PluginMessage protocol (v{PROTOCOL_VERSION}) over stdio.");
                return ExitCode::from(0);
            }
            "-V" | "--version" => {
                println!(
                    "OpenAppleMacrosServer 0.1.0 (darwinkit-win-tools protocol v{PROTOCOL_VERSION})"
                );
                return ExitCode::from(0);
            }
            "--list-macros" => {
                for m in BUILTIN_APPLE_MACRO_MODULES {
                    println!("{m}");
                }
                return ExitCode::from(0);
            }
            _ => {}
        }
    }

    if let Some(real) = std::env::var_os("DARWINKIT_REAL_MACROS_SERVER").filter(|v| !v.is_empty()) {
        let p = std::path::PathBuf::from(real);
        if p.is_file() {
            match Command::new(&p).args(&args).status() {
                Ok(st) => return ExitCode::from(st.code().unwrap_or(1) as u8),
                Err(e) => {
                    eprintln!("OpenAppleMacrosServer: failed delegating to {}: {e}", p.display());
                    return ExitCode::from(1);
                }
            }
        }
    }

    let mut server = MacroPluginServer::new();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    match server.serve_stdio(&mut reader, &mut writer) {
        Ok(()) => ExitCode::from(0),
        Err(e) => {
            eprintln!("OpenAppleMacrosServer: {e}");
            ExitCode::from(1)
        }
    }
}
