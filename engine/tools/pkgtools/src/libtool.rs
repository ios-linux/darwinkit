//! Darwin `libtool -static` shim delegating to `llvm-ar --format=darwin`.
//!
//! Required on Windows because official Windows LLVM omits `llvm-libtool-darwin.exe`, while
//! SwiftPM invokes `libtool -static -o <out> @<filelist>` when building Darwin static libraries.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
            let bytes = fs::read(file_path)
                .with_context(|| format!("libtool: reading response file {file_path}"))?;
            // Support UTF-16LE/BE response files emitted by Windows LLVM/Swift tools (darwinkit#39).
            let text = if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() % 2 == 0 {
                let u16s: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&u16s)
            } else if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() % 2 == 0 {
                let u16s: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&u16s)
            } else {
                let s = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                String::from_utf8(s.to_vec())
                    .with_context(|| format!("libtool: response file {file_path} is not valid UTF-8"))?
            };
            // Parse whitespace/newline separated tokens with basic quote handling
            let mut cur = String::new();
            let mut in_quote: Option<char> = None;
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                if let Some(q) = in_quote {
                    if c == q {
                        in_quote = None;
                    } else if c == '\\' && q == '"' {
                        match chars.peek().copied() {
                            Some('"') => {
                                chars.next();
                                cur.push('"');
                            }
                            Some('\\') => {
                                chars.next();
                                cur.push('\\');
                            }
                            _ => cur.push('\\'),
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

fn is_ar_op_flag(s: &str) -> bool {
    let stripped = s.strip_prefix('-').unwrap_or(s);
    !stripped.is_empty()
        && stripped.bytes().any(|b| matches!(b, b'r' | b'c' | b'q'))
        && stripped
            .bytes()
            .all(|b| matches!(b, b'r' | b'c' | b's' | b'u' | b'v' | b'q' | b'S' | b'D' | b'T'))
}

fn parse_libtool_args(args: &[String]) -> Result<(Option<PathBuf>, Vec<PathBuf>, Option<PathBuf>, bool)> {
    let mut output: Option<PathBuf> = None;
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut dep_info: Option<PathBuf> = None;
    let mut i = 0;

    // Support POSIX/GNU `ar` invocation style used by SwiftPM native build system:
    //   `libtool crs <out.a> <obj1> ...` or `libtool rcsD <out.a> @LinkFileList`
    if args.len() >= 2 && is_ar_op_flag(&args[0]) && !args.iter().any(|a| a == "-o" || a == "-static") {
        output = Some(PathBuf::from(&args[1]));
        for p in &args[2..] {
            if !p.starts_with('-') {
                inputs.push(PathBuf::from(p));
            }
        }
        return Ok((output, inputs, None, false));
    }

    while i < args.len() {
        let cur = args[i].as_str();
        if let Some(val) = cur
            .strip_prefix("/OUT:")
            .or_else(|| cur.strip_prefix("/out:"))
            .or_else(|| cur.strip_prefix("-out:"))
            .or_else(|| cur.strip_prefix("-OUT:"))
        {
            output = Some(PathBuf::from(val));
            i += 1;
            continue;
        }
        if cur.starts_with('/') && !Path::new(cur).exists() {
            // Only ignore known benign MSVC lib.exe flags (e.g. /NOLOGO, /MACHINE:ARM64),
            // never arbitrary nonexistent POSIX absolute object paths like /path/to/missing.o (darwinkit#39).
            let upper = cur[1..].to_ascii_uppercase();
            let is_msvc_flag = matches!(
                upper.as_str(),
                "NOLOGO" | "VERBOSE" | "WX" | "LTCG" | "NODEFAULTLIB"
            ) || upper.starts_with("MACHINE:")
                || upper.starts_with("IGNORE:")
                || upper.starts_with("SUBSYSTEM:")
                || upper.starts_with("LIBPATH:")
                || upper.starts_with("DEF:")
                || upper.starts_with("EXPORT:")
                || upper.starts_with("NODEFAULTLIB:")
                || upper.starts_with("LINKREPRO:");
            if is_msvc_flag {
                i += 1;
                continue;
            }
        }
        match cur {
            "-static" | "-D" | "-no_warning_for_no_symbols" | "-c" | "-s" => {}
            "-o" => {
                i += 1;
                output = Some(PathBuf::from(
                    args.get(i).context("libtool: -o requires a path")?,
                ));
            }
            s if s.starts_with("-o") && s.len() > 2 => {
                output = Some(PathBuf::from(&s[2..]));
            }
            "-filelist" => {
                i += 1;
                let fl = args.get(i).context("libtool: -filelist requires a path")?;
                let content = fs::read_to_string(fl)
                    .with_context(|| format!("libtool: reading -filelist {fl}"))?;
                for raw_line in content.strip_prefix('\u{feff}').unwrap_or(&content).lines() {
                    let mut trimmed = raw_line.trim();
                    if trimmed.len() >= 2
                        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
                            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
                    {
                        trimmed = &trimmed[1..trimmed.len() - 1];
                    }
                    if !trimmed.is_empty() {
                        inputs.push(PathBuf::from(trimmed));
                    }
                }
            }
            "-dependency_info" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    dep_info = Some(PathBuf::from(p));
                }
            }
            "-arch_only"
            | "-syslibroot"
            | "-L"
            | "-l"
            | "-framework"
            | "-weak_framework"
            | "-seg1addr"
            | "-compatibility_version"
            | "-current_version"
            | "-install_name" => {
                i += 1; // skip value token for 2-argument Apple libtool flags
            }
            "-V" | "--version" => {
                return Ok((None, Vec::new(), None, true));
            }
            flag if flag.starts_with('-') => {
                // Ignore benign Apple libtool flags like -L...
            }
            path => inputs.push(PathBuf::from(path)),
        }
        i += 1;
    }
    Ok((output, inputs, dep_info, false))
}

fn write_darwin_dependency_info(dep_path: &Path, inputs: &[PathBuf], output: &Path) -> Result<()> {
    if let Some(parent) = dep_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut buf = Vec::new();
    // Apple ld64 dependency_info format: opcode (u8) + NUL-terminated UTF-8 path.
    // 0x00 = version, 0x10 = input file, 0x40 = output file.
    buf.push(0x00);
    buf.extend_from_slice(b"darwinkit-libtool\0");
    for inp in inputs {
        buf.push(0x10);
        buf.extend_from_slice(inp.to_string_lossy().as_bytes());
        buf.push(0x00);
    }
    buf.push(0x40);
    buf.extend_from_slice(output.to_string_lossy().as_bytes());
    buf.push(0x00);
    fs::write(dep_path, buf).with_context(|| format!("libtool: writing {}", dep_path.display()))
}

pub fn run_libtool(raw_args: &[String]) -> Result<()> {
    if raw_args.iter().any(|a| matches!(a.as_str(), "-h" | "--help" | "help")) {
        println!("Usage: libtool -static -o <out.a> <inputs...>");
        return Ok(());
    }
    let args = expand_response_files(raw_args)?;
    let (output, inputs, dep_info, show_version) = parse_libtool_args(&args)?;
    if show_version {
        println!("darwinkit-pkgtools libtool (llvm-ar --format=darwin wrapper)");
        return Ok(());
    }

    let out = output.with_context(|| format!("libtool: missing -o <output> (argv={args:?})"))?;
    if out.exists() {
        let _ = fs::remove_file(&out);
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let llvm_ar = find_llvm_ar()?;
    // Use an MRI script (`llvm-ar --format=darwin -M`) streamed over stdin so we never hit
    // Windows's 32 KB CreateProcessW command-line limit and never clobber duplicate object
    // basenames across merged static archives.
    let mut mri = String::new();
    let quote_mri = |p: &Path| -> String {
        let s = p.to_string_lossy().replace('\\', "/");
        format!("\"{}\"", s.replace('"', "\\\""))
    };
    mri.push_str(&format!("CREATE {}\n", quote_mri(&out)));
    for inp in &inputs {
        let is_archive = is_static_archive(inp);
        let abs = fs::canonicalize(inp).unwrap_or_else(|_| inp.clone());
        let stripped = abs
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .map(PathBuf::from)
            .unwrap_or(abs);
        if is_archive {
            mri.push_str(&format!("ADDLIB {}\n", quote_mri(&stripped)));
        } else {
            mri.push_str(&format!("ADDMOD {}\n", quote_mri(&stripped)));
        }
    }
    mri.push_str("SAVE\nEND\n");

    let mut child = Command::new(&llvm_ar)
        .arg("--format=darwin")
        .arg("-M")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("libtool: spawning {}", llvm_ar.display()))?;
    // Write the MRI script on a dedicated thread so large scripts cannot deadlock against piped
    // stdout/stderr while llvm-ar emits diagnostics (darwinkit#39).
    let stdin_writer = child.stdin.take().map(|mut stdin| {
        let mri_bytes = mri.into_bytes();
        std::thread::spawn(move || stdin.write_all(&mri_bytes))
    });
    let res = child
        .wait_with_output()
        .with_context(|| format!("libtool: waiting on {}", llvm_ar.display()))?;
    let write_res = stdin_writer.map(|handle| {
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("libtool: MRI stdin writer thread panicked"))
            .and_then(|r| r.context("libtool: writing MRI script to llvm-ar stdin"))
    });

    let _ = std::io::stdout().write_all(&res.stdout);
    let _ = std::io::stderr().write_all(&res.stderr);

    if !res.status.success() {
        bail!(
            "libtool: {} --format=darwin rcsD {} exited with {}",
            llvm_ar.display(),
            Path::display(&out),
            res.status
        );
    }
    if let Some(Err(e)) = write_res {
        return Err(e);
    }
    if let Some(dep_path) = dep_info {
        write_darwin_dependency_info(&dep_path, &inputs, &out)?;
    }
    Ok(())
}

fn is_static_archive(path: &Path) -> bool {
    if let Ok(mut f) = fs::File::open(path) {
        let mut magic = [0u8; 8];
        if std::io::Read::read_exact(&mut f, &mut magic).is_ok() {
            return &magic == b"!<arch>\n" || &magic == b"!<thin>\n";
        }
    }
    path.extension()
        .and_then(|s| s.to_str())
        .map(|e| e.eq_ignore_ascii_case("a"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_two_arg_apple_flags_and_handles_bom_quoted_filelist() {
        let dir = std::env::temp_dir().join(format!("pkgtools-libtool-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let fl = dir.join("files.txt");
        fs::write(&fl, "\u{feff}\"path with spaces/a.o\"\n'b.o'\nc.o\n").unwrap();
        let (out, inputs, _, _) = parse_libtool_args(&[
            "-static".into(),
            "-L".into(),
            "/some/lib/dir".into(),
            "-l".into(),
            "z".into(),
            "-framework".into(),
            "Foundation".into(),
            "-weak_framework".into(),
            "SwiftUI".into(),
            "-filelist".into(),
            fl.to_string_lossy().into_owned(),
            "-o".into(),
            "out.a".into(),
            "d.o".into(),
        ])
        .unwrap();
        assert_eq!(out, Some(PathBuf::from("out.a")));
        assert_eq!(
            inputs,
            vec![
                PathBuf::from("path with spaces/a.o"),
                PathBuf::from("b.o"),
                PathBuf::from("c.o"),
                PathBuf::from("d.o"),
            ]
        );

        let fw_bin = dir.join("StaticFramework");
        fs::write(&fw_bin, b"!<arch>\nrest").unwrap();
        assert!(is_static_archive(&fw_bin));
        let obj_bin = dir.join("plain.o");
        fs::write(&obj_bin, b"\xcf\xfa\xed\xfe0000").unwrap();
        assert!(!is_static_archive(&obj_bin));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_darwin_ar_and_msvc_styles() {
        let (o1, i1, _, _) = parse_libtool_args(&[
            "-static".into(),
            "-o".into(),
            "out.a".into(),
            "a.o".into(),
            "b.o".into(),
        ])
        .unwrap();
        assert_eq!(o1, Some(PathBuf::from("out.a")));
        assert_eq!(i1, vec![PathBuf::from("a.o"), PathBuf::from("b.o")]);

        let (o2, i2, _, _) = parse_libtool_args(&[
            "crs".into(),
            "libCounterModel.a".into(),
            r"D:\a\build\Counter.swift.o".into(),
        ])
        .unwrap();
        assert_eq!(o2, Some(PathBuf::from("libCounterModel.a")));
        assert_eq!(i2, vec![PathBuf::from(r"D:\a\build\Counter.swift.o")]);

        let (o3, i3, _, _) = parse_libtool_args(&[
            "/NOLOGO".into(),
            "/OUT:libFoo.a".into(),
            "foo.o".into(),
        ])
        .unwrap();
        assert_eq!(o3, Some(PathBuf::from("libFoo.a")));
        assert_eq!(i3, vec![PathBuf::from("foo.o")]);
    }

    #[test]
    fn response_file_preserves_windows_backslashes_in_quotes() {
        let dir = env::temp_dir().join(format!("dk-libtool-rsp-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rsp = dir.join("Objects.LinkFileList");
        fs::write(&rsp, "\"D:\\a\\work\\Counter.swift.o\"\r\n\"D:\\a\\work\\Other File.o\"\r\n").unwrap();
        let expanded = expand_response_files(&[format!("@{}", rsp.display())]).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            expanded,
            vec![
                r"D:\a\work\Counter.swift.o".to_string(),
                r"D:\a\work\Other File.o".to_string(),
            ]
        );
    }
}
