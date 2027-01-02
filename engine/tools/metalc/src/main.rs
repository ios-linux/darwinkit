//! `darwinkit-metalc` CLI: zero-Darling Tier-1 Metal shader compiler and `MTLB`+`DKSV` packer.
//!
//! Subcommands:
//!   darwinkit-metalc compile <in.metal>... -o <out.metallib|.air> [-sdk <sdk>] [-D K[=V]] [-MF <dep>]
//!   darwinkit-metalc link <in.air|.metallib>... -o <out.metallib> [-sdk <sdk>]
//!   darwinkit-metalc inspect <file.metallib> [--json]
//!   darwinkit-metalc metal <xcode-metal-args...>
//!   darwinkit-metalc metallib <xcode-metallib-args...>

use darwinkit_metalc::msl::CompileError;
use darwinkit_metalc::mtlb::{pack_mtlb, parse_mtlb, MtlbFunction, MtlbOptions};
use darwinkit_metalc::sha256::hex;
use darwinkit_metalc::{compile_msl_to_functions, link_mtlb_archives, EXIT_TIER2_FALLBACK};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version" | "version") {
        println!("darwinkit-metalc {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let rc = match args[0].as_str() {
        "compile" | "metal" => run_compile(&args[1..]),
        "link" | "metallib" => run_link(&args[1..]),
        "inspect" => run_inspect(&args[1..]),
        _ => run_compile(&args),
    };
    ExitCode::from(rc.clamp(0, 255) as u8)
}

fn print_usage() {
    println!(
        "darwinkit-metalc {} (Zero-Darling Tier-1 Metal -> SPIR-V MTLB+DKSV compiler)\n\
         Usage:\n\
           darwinkit-metalc compile <file.metal>... -o <out.metallib|.air> [-sdk <sdk>] [-D K[=V]] [-MF <dep>]\n\
           darwinkit-metalc link <file.air|.metallib>... -o <out.metallib> [-sdk <sdk>]\n\
           darwinkit-metalc inspect <file.metallib> [--json]\n\
           darwinkit-metalc metal <args...>\n\
           darwinkit-metalc metallib <args...>",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_compile(args: &[String]) -> i32 {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut depfile: Option<PathBuf> = None;
    let mut sdk = String::from("iphonesimulator");
    let mut defines: Vec<(String, String)> = Vec::new();
    let mut compile_only = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-c" => {
                compile_only = true;
                i += 1;
            }
            "-o" => {
                if let Some(v) = args.get(i + 1) {
                    output = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("darwinkit-metalc: -o requires an output path");
                    return 2;
                }
            }
            "-sdk" | "--sdk" | "--target-os" => {
                if let Some(v) = args.get(i + 1) {
                    sdk = v.clone();
                    i += 2;
                } else {
                    eprintln!("darwinkit-metalc: {a} requires a value");
                    return 2;
                }
            }
            "-MF" => {
                if let Some(v) = args.get(i + 1) {
                    depfile = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("darwinkit-metalc: -MF requires a path");
                    return 2;
                }
            }
            "-D" => {
                if let Some(v) = args.get(i + 1) {
                    push_define(&mut defines, v);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "-I" | "-F" | "-target" | "-isysroot" | "-MT" | "-MQ" | "-std" | "-mios-version-min"
            | "-mios-simulator-version-min" | "-mmacosx-version-min" => {
                i += 2;
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                output = Some(PathBuf::from(&s[2..]));
                i += 1;
            }
            s if s.starts_with("-D") && s.len() > 2 => {
                push_define(&mut defines, &s[2..]);
                i += 1;
            }
            s if s.starts_with("-MF") && s.len() > 3 => {
                depfile = Some(PathBuf::from(&s[3..]));
                i += 1;
            }
            s if s.starts_with('-') => {
                i += 1;
            }
            path => {
                inputs.push(PathBuf::from(path));
                i += 1;
            }
        }
    }

    if inputs.is_empty() {
        eprintln!("darwinkit-metalc: no input shader files");
        return 2;
    }

    let out_path = output.unwrap_or_else(|| {
        if compile_only {
            inputs[0].with_extension("air")
        } else {
            PathBuf::from("default.metallib")
        }
    });

    // If all inputs are already `.air`/`.metallib`, delegate to link mode.
    if inputs
        .iter()
        .all(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("air" | "metallib")))
    {
        return link_paths(&inputs, &out_path, &sdk);
    }

    let mut all_funcs: Vec<MtlbFunction> = Vec::new();
    for input in &inputs {
        let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext == "air" || ext == "metallib" {
            let bytes = match std::fs::read(input) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("darwinkit-metalc: {}: {e}", input.display());
                    return 1;
                }
            };
            match parse_mtlb(&bytes) {
                Ok(parsed) => {
                    for f in parsed.functions {
                        all_funcs.push(MtlbFunction {
                            name: f.name,
                            stage: f.stage,
                            spirv_bytes: f.dksv.spirv_bytes,
                        });
                    }
                }
                Err(_) => {
                    // Non-DKSV Apple AIR bitcode object -> Tier-2 metallib linker required.
                    eprintln!(
                        "darwinkit-metalc: {} is not a Tier-1 DKSV archive; falling back to Tier-2",
                        input.display()
                    );
                    return EXIT_TIER2_FALLBACK;
                }
            }
            continue;
        }
        let source = match std::fs::read_to_string(input) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("darwinkit-metalc: {}: {e}", input.display());
                return 1;
            }
        };
        match compile_msl_to_functions(&source, &defines) {
            Ok(funcs) => all_funcs.extend(funcs),
            Err(CompileError::Tier2Required { feature, reason }) => {
                eprintln!(
                    "darwinkit-metalc: {} requires Tier-2 Metal ({feature}: {reason})",
                    input.display()
                );
                return EXIT_TIER2_FALLBACK;
            }
            Err(CompileError::ParseError(msg)) => {
                // Any MSL construct outside Tier-1's grammar delegates to Tier-2 Apple `metal`
                // (exit 42) so Auto mode either compiles valid MSL or surfaces Apple's exact error.
                eprintln!(
                    "darwinkit-metalc: {} unsupported by Tier-1 parser ({msg}); falling back to Tier-2",
                    input.display()
                );
                return EXIT_TIER2_FALLBACK;
            }
            Err(err) => {
                eprintln!("darwinkit-metalc: {}: {err}", input.display());
                return 1;
            }
        }
    }

    let opts = MtlbOptions::for_sdk(&sdk);
    let mtlb = match pack_mtlb(&all_funcs, &opts) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("darwinkit-metalc: pack error: {e}");
            return 1;
        }
    };
    if let Err(e) = write_output(&out_path, &mtlb) {
        eprintln!("darwinkit-metalc: {e}");
        return 1;
    }
    if let Some(df) = depfile {
        let deps: Vec<String> = inputs
            .iter()
            .map(|p| p.to_string_lossy().replace(' ', "\\ "))
            .collect();
        let line = format!(
            "{}: {}\n",
            out_path.to_string_lossy().replace(' ', "\\ "),
            deps.join(" ")
        );
        let _ = write_output(&df, line.as_bytes());
    }
    0
}

fn run_link(args: &[String]) -> i32 {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut sdk = String::from("iphonesimulator");
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-o" => {
                if let Some(v) = args.get(i + 1) {
                    output = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("darwinkit-metalc: -o requires an output path");
                    return 2;
                }
            }
            "-sdk" | "--sdk" => {
                if let Some(v) = args.get(i + 1) {
                    sdk = v.clone();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                output = Some(PathBuf::from(&s[2..]));
                i += 1;
            }
            s if s.starts_with('-') => {
                i += 1;
            }
            path => {
                inputs.push(PathBuf::from(path));
                i += 1;
            }
        }
    }
    if inputs.is_empty() {
        eprintln!("darwinkit-metalc link: no input files");
        return 2;
    }
    let out_path = output.unwrap_or_else(|| PathBuf::from("default.metallib"));
    link_paths(&inputs, &out_path, &sdk)
}

fn link_paths(inputs: &[PathBuf], out_path: &Path, sdk: &str) -> i32 {
    let mut blobs = Vec::with_capacity(inputs.len());
    for p in inputs {
        match std::fs::read(p) {
            Ok(b) => {
                if b.len() < 4 || &b[0..4] != b"MTLB" {
                    // Raw Apple LLVM AIR bitcode -> Tier-2 metallib required.
                    return EXIT_TIER2_FALLBACK;
                }
                blobs.push(b);
            }
            Err(e) => {
                eprintln!("darwinkit-metalc: {}: {e}", p.display());
                return 1;
            }
        }
    }
    let opts = MtlbOptions::for_sdk(sdk);
    match link_mtlb_archives(&blobs, &opts) {
        Ok(mtlb) => match write_output(out_path, &mtlb) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("darwinkit-metalc: {e}");
                1
            }
        },
        Err(e) => {
            eprintln!("darwinkit-metalc link: {e}");
            EXIT_TIER2_FALLBACK
        }
    }
}

fn run_inspect(args: &[String]) -> i32 {
    let mut json = false;
    let mut files = Vec::new();
    for a in args {
        if a == "--json" {
            json = true;
        } else if !a.starts_with('-') {
            files.push(PathBuf::from(a));
        }
    }
    if files.is_empty() {
        eprintln!("darwinkit-metalc inspect: missing metallib path");
        return 2;
    }
    for path in files {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("darwinkit-metalc: {}: {e}", path.display());
                return 1;
            }
        };
        let parsed = match parse_mtlb(&bytes) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("darwinkit-metalc: {}: {e}", path.display());
                return 1;
            }
        };
        if json {
            let funcs_json: Vec<String> = parsed
                .functions
                .iter()
                .map(|f| {
                    format!(
                        "{{\"name\":\"{}\",\"stage\":\"{}\",\"payload_bytes\":{},\"spirv_words\":{},\"sha256\":\"{}\"}}",
                        f.name,
                        f.stage.as_str(),
                        f.payload_size,
                        f.dksv.spirv_bytes.len() / 4,
                        hex(&f.hash)
                    )
                })
                .collect();
            let escaped_file = path
                .display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            println!(
                "{{\"file\":\"{}\",\"bytes\":{},\"format\":\"{}.{}\",\"functions\":[{}]}}",
                escaped_file,
                parsed.file_size,
                parsed.format_major,
                parsed.format_minor,
                funcs_json.join(",")
            );
        } else {
            println!(
                "{}: {} bytes, MTLB {}.{}, os={:#x} {}.{}, functions={}",
                path.display(),
                parsed.file_size,
                parsed.format_major,
                parsed.format_minor,
                parsed.os,
                parsed.os_major,
                parsed.os_minor,
                parsed.functions.len()
            );
            for f in &parsed.functions {
                println!(
                    "  {:20} {:8} dksv={} B  spirv={} words  sha256={}",
                    f.name,
                    f.stage.as_str(),
                    f.payload_size,
                    f.dksv.spirv_bytes.len() / 4,
                    hex(&f.hash)
                );
            }
        }
    }
    0
}

fn push_define(out: &mut Vec<(String, String)>, raw: &str) {
    if let Some((k, v)) = raw.split_once('=') {
        out.push((k.to_string(), v.to_string()));
    } else if !raw.is_empty() {
        out.push((raw.to_string(), "1".to_string()));
    }
}

fn write_output(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    std::fs::write(path, data).map_err(|e| format!("writing {}: {e}", path.display()))
}
