//! Darwin `libtool -static` shim delegating to `llvm-ar --format=darwin`.
//!
//! Required on Windows because official Windows LLVM omits `llvm-libtool-darwin.exe`, while
//! SwiftPM invokes `libtool -static -o <out> @<filelist>` when building Darwin static libraries.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

fn find_llvm_ar() -> Result<PathBuf> {
    if let Ok(explicit) = env::var("DARWINKIT_LLVM_AR") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Ok(p);
        }
    }
    let candidates = if cfg!(windows) {
        vec!["llvm-ar.exe", "llvm-ar"]
    } else {
        vec!["llvm-ar-18", "llvm-ar"]
    };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for cand in &candidates {
                let full = dir.join(cand);
                if full.is_file() {
                    return Ok(full);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let fallback = PathBuf::from(r"C:\Program Files\LLVM\bin\llvm-ar.exe");
        if fallback.is_file() {
            return Ok(fallback);
        }
    }
    bail!("libtool: llvm-ar not found on PATH (set DARWINKIT_LLVM_AR or install LLVM)")
}

fn expand_response_files(args: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for a in args {
        if let Some(file_path) = a.strip_prefix('@') {
            let text = fs::read_to_string(file_path)
                .with_context(|| format!("libtool: reading response file {file_path}"))?;
            // Parse whitespace/newline separated tokens with basic quote handling
            let mut cur = String::new();
            let mut in_quote: Option<char> = None;
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                if let Some(q) = in_quote {
                    if c == q {
                        in_quote = None;
                    } else if c == '\\' && q == '"' {
                        if let Some(n) = chars.next() {
                            cur.push(n);
                        }
                    } else {
                        cur.push(c);
                    }
                } else if c == '"' || c == '\'' {
                    in_quote = Some(c);
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(c);
                }
            }
            if !cur.is_empty() {
                out.push(cur);
            }
        } else {
            out.push(a.clone());
        }
    }
    Ok(out)
}

pub fn run_libtool(raw_args: &[String]) -> Result<()> {
    let args = expand_response_files(raw_args)?;
    let mut output: Option<PathBuf> = None;
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-static" | "-D" | "-no_warning_for_no_symbols" | "-c" | "-s" => {}
            "-o" => {
                i += 1;
                output = Some(PathBuf::from(
                    args.get(i).context("libtool: -o requires a path")?,
                ));
            }
            "-filelist" => {
                i += 1;
                let fl = args.get(i).context("libtool: -filelist requires a path")?;
                let content = fs::read_to_string(fl)
                    .with_context(|| format!("libtool: reading -filelist {fl}"))?;
                for line in content.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        inputs.push(PathBuf::from(trimmed));
                    }
                }
            }
            "-arch_only" | "-syslibroot" | "-dependency_info" => {
                i += 1; // skip value
            }
            "-V" | "--version" => {
                println!("darwinkit-pkgtools libtool (llvm-ar --format=darwin wrapper)");
                return Ok(());
            }
            flag if flag.starts_with('-') => {
                // Ignore benign Apple libtool flags like -L...
            }
            path => inputs.push(PathBuf::from(path)),
        }
        i += 1;
    }

    let out = output.context("libtool: missing -o <output>")?;
    if out.exists() {
        let _ = fs::remove_file(&out);
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let llvm_ar = find_llvm_ar()?;
    // Separate plain object files from any input `.a` archives (extracting archive members if present)
    let mut final_objs: Vec<PathBuf> = Vec::new();
    let mut temp_extract_dirs: Vec<PathBuf> = Vec::new();

    for (idx, inp) in inputs.iter().enumerate() {
        let is_archive = inp
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("a"))
            .unwrap_or(false);
        if is_archive {
            let td = env::temp_dir().join(format!(
                "dk-libtool-{}-{idx}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&td);
            fs::create_dir_all(&td)?;
            let status = Command::new(&llvm_ar)
                .arg("x")
                .arg(fs::canonicalize(inp).unwrap_or_else(|_| inp.clone()))
                .current_dir(&td)
                .status()
                .context("libtool: spawning llvm-ar x")?;
            if !status.success() {
                let _ = fs::remove_dir_all(&td);
                bail!("libtool: llvm-ar x failed on {}", inp.display());
            }
            for entry in fs::read_dir(&td)? {
                let p = entry?.path();
                if p.is_file() {
                    final_objs.push(p);
                }
            }
            temp_extract_dirs.push(td);
        } else {
            final_objs.push(inp.clone());
        }
    }

    let status = Command::new(&llvm_ar)
        .arg("--format=darwin")
        .arg("rcsD")
        .arg(&out)
        .args(&final_objs)
        .status()
        .with_context(|| format!("libtool: spawning {}", llvm_ar.display()))?;

    for td in temp_extract_dirs {
        let _ = fs::remove_dir_all(td);
    }

    if !status.success() {
        bail!(
            "libtool: {} --format=darwin rcsD {} exited with {}",
            llvm_ar.display(),
            Path::display(&out),
            status
        );
    }
    Ok(())
}
