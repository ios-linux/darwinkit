//! `darwinkit-cache` sidecar daemon CLI.
//!
//! Usage:
//!   darwinkit-cache [--listen 127.0.0.1:9090] [--dir <cache-dir>] [--max-mb 4096]
//!                   [--token-env DARWINKIT_CACHE_TOKEN]

use darwinkit_cache::http::{CacheServer, ServerConfig};
use darwinkit_cache::store::CacheStore;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut listen = std::env::var("DARWINKIT_CACHE_LISTEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:9090".to_string());
    let mut dir = std::env::var("DARWINKIT_CACHE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("darwinkit-cache"));
    let mut max_mb: u64 = 4096;
    let mut token_env: Option<String> = Some("DARWINKIT_CACHE_TOKEN".to_string());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                println!(
                    "darwinkit-cache {} (REAPI v2 HTTP CAS + sccache WebDAV + Gradle Remote Cache)\n\
                     Usage: darwinkit-cache [--listen 127.0.0.1:9090] [--dir DIR] [--max-mb 4096] [--token-env VAR]",
                    env!("CARGO_PKG_VERSION")
                );
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" | "version" => {
                println!("darwinkit-cache {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--listen" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-cache: --listen requires HOST:PORT");
                    return ExitCode::from(2);
                };
                listen = v.clone();
                i += 2;
            }
            "--dir" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-cache: --dir requires a path");
                    return ExitCode::from(2);
                };
                dir = PathBuf::from(v);
                i += 2;
            }
            "--max-mb" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-cache: --max-mb requires an integer");
                    return ExitCode::from(2);
                };
                match v.parse::<u64>() {
                    Ok(n) if n > 0 => max_mb = n,
                    _ => {
                        eprintln!("darwinkit-cache: invalid --max-mb value '{v}'");
                        return ExitCode::from(2);
                    }
                }
                i += 2;
            }
            "--token-env" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("darwinkit-cache: --token-env requires a variable name");
                    return ExitCode::from(2);
                };
                token_env = if v.is_empty() { None } else { Some(v.clone()) };
                i += 2;
            }
            other => {
                eprintln!("darwinkit-cache: unknown argument '{other}'");
                return ExitCode::from(2);
            }
        }
    }

    let max_bytes = max_mb.saturating_mul(1024 * 1024);
    let auth_token = token_env
        .as_deref()
        .and_then(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let store = match CacheStore::open(&dir, max_bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darwinkit-cache: failed to open store at {}: {e}", dir.display());
            return ExitCode::from(1);
        }
    };
    let server = match CacheServer::bind(
        &listen,
        store,
        ServerConfig {
            auth_token,
            ..Default::default()
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darwinkit-cache: failed to bind {listen}: {e}");
            return ExitCode::from(1);
        }
    };
    println!(
        "darwinkit-cache listening on http://{} (dir={}, max={} MiB)",
        server.local_addr(),
        dir.display(),
        max_mb
    );
    server.serve_blocking();
    ExitCode::SUCCESS
}
