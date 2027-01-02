//! CLI entry point for `darwinkit-mlrt` (`mlrt info`, `mlrt bench`, `mlrt serve`, `mlrt --self-test`).

use mlrt::backend::BackendProbe;
use mlrt::run_accuracy_and_speed_suite;

fn print_usage() {
    println!(
        "Usage:\n  mlrt info [--json]\n  mlrt bench [--iters N] [--json]\n  mlrt serve [--sock PATH | --listen HOST:PORT]\n  mlrt --self-test"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");

    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return;
    }

    if args[0] == "--self-test" {
        let probe = BackendProbe::detect();
        let reports = run_accuracy_and_speed_suite(4);
        let all_ok = reports.iter().all(|r| r.pass_lt_1e3);
        if json {
            println!(
                "{{\"backend\":\"{}\",\"simd\":\"{}\",\"all_pass\":{},\"models\":[{{\"name\":\"{}\",\"max_abs_err\":{:.8},\"avg_ms\":{:.3}}},{{\"name\":\"{}\",\"max_abs_err\":{:.8},\"avg_ms\":{:.3}}}]}}",
                probe.selected.as_str(),
                probe.simd_isa,
                all_ok,
                reports[0].model_name,
                reports[0].max_abs_err,
                reports[0].avg_ms,
                reports[1].model_name,
                reports[1].max_abs_err,
                reports[1].avg_ms,
            );
        } else {
            println!(
                "mlrt --self-test: backend={} simd={} onnx={} vulkan={} directml={} llama={}",
                probe.selected.as_str(),
                probe.simd_isa,
                probe.onnx_runtime_available,
                probe.vulkan_available,
                probe.directml_available,
                probe.llama_cpp_available
            );
            for r in &reports {
                println!(
                    "  {}: max_abs_err={:.3e} (<1e-3: {}) avg={:.3} ms",
                    r.model_name,
                    r.max_abs_err,
                    if r.pass_lt_1e3 { "PASS" } else { "FAIL" },
                    r.avg_ms
                );
            }
        }
        if !all_ok {
            std::process::exit(1);
        }
        return;
    }

    match args[0].as_str() {
        "info" => {
            let p = BackendProbe::detect();
            if json {
                println!(
                    "{{\"selected\":\"{}\",\"simd_isa\":\"{}\",\"onnx_runtime\":{},\"vulkan\":{},\"directml\":{},\"llama_cpp\":{},\"caps_mask\":{}}}",
                    p.selected.as_str(),
                    p.simd_isa,
                    p.onnx_runtime_available,
                    p.vulkan_available,
                    p.directml_available,
                    p.llama_cpp_available,
                    p.caps_mask()
                );
            } else {
                println!(
                    "mlrt backend: selected={} simd={} onnx={} vulkan={} directml={} llama_cpp={} caps=0x{:x}",
                    p.selected.as_str(),
                    p.simd_isa,
                    p.onnx_runtime_available,
                    p.vulkan_available,
                    p.directml_available,
                    p.llama_cpp_available,
                    p.caps_mask()
                );
            }
        }
        "bench" => {
            let mut iters = 20usize;
            for i in 1..args.len() {
                if args[i] == "--iters" && i + 1 < args.len() {
                    if let Ok(n) = args[i + 1].parse::<usize>() {
                        iters = n.max(1);
                    }
                }
            }
            let reports = run_accuracy_and_speed_suite(iters);
            let all_ok = reports.iter().all(|r| r.pass_lt_1e3);
            if json {
                println!(
                    "{{\"iters\":{},\"all_pass\":{},\"models\":[{{\"name\":\"{}\",\"max_abs_err\":{:.8},\"avg_ms\":{:.3}}},{{\"name\":\"{}\",\"max_abs_err\":{:.8},\"avg_ms\":{:.3}}}]}}",
                    iters,
                    all_ok,
                    reports[0].model_name,
                    reports[0].max_abs_err,
                    reports[0].avg_ms,
                    reports[1].model_name,
                    reports[1].max_abs_err,
                    reports[1].avg_ms,
                );
            } else {
                for r in &reports {
                    println!(
                        "bench {}: avg={:.3} ms max_abs_err={:.3e} simd={} gate(<1e-3)={}",
                        r.model_name,
                        r.avg_ms,
                        r.max_abs_err,
                        r.simd_isa,
                        if r.pass_lt_1e3 { "PASS" } else { "FAIL" }
                    );
                }
            }
            if !all_ok {
                std::process::exit(1);
            }
        }
        "serve" => {
            let mut sock: Option<String> = None;
            let mut listen: Option<String> = None;
            for i in 1..args.len() {
                if args[i] == "--sock" && i + 1 < args.len() {
                    sock = Some(args[i + 1].clone());
                } else if args[i] == "--listen" && i + 1 < args.len() {
                    listen = Some(args[i + 1].clone());
                }
            }
            if let Some(addr) = listen {
                if let Err(e) = mlrt::server::tcp_transport::serve_tcp(&addr) {
                    eprintln!("mlrt serve --listen {addr} failed: {e}");
                    std::process::exit(1);
                }
                return;
            }
            #[cfg(unix)]
            {
                let path = sock
                    .or_else(|| std::env::var("X86SIM_ML_SOCK").ok())
                    .unwrap_or_else(|| "/tmp/darwinkit-mlrt.sock".to_string());
                if let Err(e) = mlrt::server::unix_transport::serve_unix(std::path::Path::new(&path)) {
                    eprintln!("mlrt serve --sock {path} failed: {e}");
                    std::process::exit(1);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = sock;
                let addr = "127.0.0.1:47821";
                if let Err(e) = mlrt::server::tcp_transport::serve_tcp(addr) {
                    eprintln!("mlrt serve {addr} failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!("mlrt: unknown subcommand '{other}'");
            print_usage();
            std::process::exit(2);
        }
    }
}
