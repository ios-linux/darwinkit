//! Darwin `libtool -static` shim delegating to `llvm-ar --format=darwin`.
//!
//! Required on Windows because official Windows LLVM omits `llvm-libtool-darwin.exe`, while
//! SwiftPM invokes `libtool -static -o <out> @<filelist>` when building Darwin static libraries.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default)]
struct LibtoolOpts {
    output: Option<PathBuf>,
    inputs: Vec<PathBuf>,
    dep_info: Option<PathBuf>,
    arch_only: Option<String>,
    ar_update: bool,
    show_version: bool,
}

struct TempCleanup(Vec<PathBuf>);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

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

fn strip_win_verbatim_prefix(p: &Path) -> PathBuf {
    if let Some(s) = p.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

fn expand_response_files(args: &[String]) -> Result<Vec<String>> {
    expand_response_files_depth(args, 0)
}

fn expand_response_files_depth(args: &[String], depth: usize) -> Result<Vec<String>> {
    if depth > 16 {
        bail!("libtool: response file @include nesting exceeded limit (16)");
    }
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
            // Parse whitespace/newline separated tokens with quote handling.
            // Only treat `'` or `"` as opening a quote at the start of a token so unquoted
            // apostrophes in paths like `C:\Users\O'Brien\foo.o` stay literal.
            let mut nested = Vec::new();
            let mut cur = String::new();
            let mut has_token = false;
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
                } else if (c == '"' || c == '\'') && !has_token {
                    in_quote = Some(c);
                    has_token = true;
                } else if c.is_whitespace() {
                    if has_token {
                        nested.push(std::mem::take(&mut cur));
                        has_token = false;
                    }
                } else {
                    #[cfg(not(windows))]
                    if c == '\\' {
                        if let Some(next) = chars.peek().copied() {
                            if next.is_whitespace() || matches!(next, '"' | '\'' | '\\') {
                                chars.next();
                                cur.push(next);
                                has_token = true;
                                continue;
                            }
                        }
                    }
                    cur.push(c);
                    has_token = true;
                }
            }
            if has_token {
                nested.push(cur);
            }
            let expanded = expand_response_files_depth(&nested, depth + 1)?;
            out.extend(expanded);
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

fn parse_libtool_args(args: &[String]) -> Result<LibtoolOpts> {
    let mut opts = LibtoolOpts::default();
    let mut i = 0;

    // Support POSIX/GNU `ar` invocation style used by SwiftPM native build system:
    //   `libtool crs <out.a> <obj1> ...` or `libtool rcsD <out.a> @LinkFileList`
    if args.len() >= 2 && is_ar_op_flag(&args[0]) && !args.iter().any(|a| a == "-o" || a == "-static") {
        let op = args[0].strip_prefix('-').unwrap_or(&args[0]);
        opts.ar_update = op.bytes().any(|b| matches!(b, b'r' | b'q'));
        opts.output = Some(PathBuf::from(&args[1]));
        for p in &args[2..] {
            if !p.starts_with('-') {
                opts.inputs.push(PathBuf::from(p));
            }
        }
        return Ok(opts);
    }

    while i < args.len() {
        let cur = args[i].as_str();
        if let Some(val) = cur
            .strip_prefix("/OUT:")
            .or_else(|| cur.strip_prefix("/out:"))
            .or_else(|| cur.strip_prefix("-out:"))
            .or_else(|| cur.strip_prefix("-OUT:"))
        {
            opts.output = Some(PathBuf::from(val));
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
            "-dynamic" => {
                bail!("libtool: -dynamic is not supported (only -static archives are supported)");
            }
            "-o" => {
                i += 1;
                opts.output = Some(PathBuf::from(
                    args.get(i).context("libtool: -o requires a path")?,
                ));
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
                        opts.inputs.push(PathBuf::from(trimmed));
                    }
                }
            }
            "-dependency_info" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    opts.dep_info = Some(PathBuf::from(p));
                }
            }
            "-arch_only" => {
                i += 1;
                opts.arch_only = Some(
                    args.get(i)
                        .context("libtool: -arch_only requires an architecture")?
                        .clone(),
                );
            }
            "-platform_version" => {
                // `-platform_version <platform> <min_version> <sdk_version>` takes 3 value tokens.
                if i + 3 >= args.len() {
                    bail!("libtool: -platform_version requires 3 arguments");
                }
                i += 3;
            }
            "-syslibroot"
            | "-L"
            | "-l"
            | "-framework"
            | "-weak_framework"
            | "-seg1addr"
            | "-compatibility_version"
            | "-current_version"
            | "-install_name"
            | "-object_path_lto"
            | "-order_file"
            | "-arch"
            | "-macosx_version_min"
            | "-ios_version_min"
            | "-iphoneos_version_min"
            | "-ios_simulator_version_min"
            | "-tvos_version_min"
            | "-watchos_version_min"
            | "-sdk_version" => {
                i += 1; // skip value token for 2-argument Apple libtool flags
            }
            "-V" | "--version" => {
                opts.show_version = true;
                return Ok(opts);
            }
            flag if flag.starts_with('-') => {
                // Ignore benign single-token Apple libtool flags like -L/dir or -warnings_as_errors
            }
            path => opts.inputs.push(PathBuf::from(path)),
        }
        i += 1;
    }
    Ok(opts)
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

fn quote_mri(p: &Path) -> String {
    let s = strip_win_verbatim_prefix(p).to_string_lossy().replace('\\', "/");
    format!("\"{}\"", s.replace('"', "\\\""))
}

fn resolve_mri_path(p: &Path) -> PathBuf {
    let abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    strip_win_verbatim_prefix(&abs)
}

fn build_mri_script(
    stage_out: &Path,
    existing_out: Option<&Path>,
    inputs: &[PathBuf],
    arch_only: Option<&str>,
    cleanup: &mut TempCleanup,
) -> Result<String> {
    let mut mri = String::new();
    mri.push_str(&format!("CREATE {}\n", quote_mri(stage_out)));
    if let Some(existing) = existing_out {
        if existing.is_file() && is_static_archive(existing) {
            let existing_canon = resolve_mri_path(existing);
            let already_listed = inputs
                .iter()
                .any(|inp| resolve_mri_path(inp) == existing_canon);
            if !already_listed {
                mri.push_str(&format!("ADDLIB {}\n", quote_mri(&existing_canon)));
            }
        }
    }
    for inp in inputs {
        // Handle universal/fat Mach-O inputs (especially fat static archives) by extracting the
        // requested `-arch_only` slice into a temporary file instead of corrupting the archive
        // with `ADDMOD`.
        let actual_path = if let Some(slice_bytes) = crate::lipo::extract_fat_slice(inp, arch_only)? {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let ext = if slice_bytes.starts_with(b"!<arch>\n") || slice_bytes.starts_with(b"!<thin>\n") {
                "a"
            } else {
                "o"
            };
            let tmp = env::temp_dir().join(format!(
                "dk-libtool-slice-{}-{seq}.{ext}",
                std::process::id()
            ));
            fs::write(&tmp, &slice_bytes)
                .with_context(|| format!("libtool: writing thinned slice {}", tmp.display()))?;
            cleanup.0.push(tmp.clone());
            tmp
        } else {
            inp.clone()
        };

        let is_archive = is_static_archive(&actual_path);
        let stripped = resolve_mri_path(&actual_path);
        if is_archive {
            mri.push_str(&format!("ADDLIB {}\n", quote_mri(&stripped)));
        } else {
            mri.push_str(&format!("ADDMOD {}\n", quote_mri(&stripped)));
        }
    }
    mri.push_str("SAVE\nEND\n");
    Ok(mri)
}

pub fn run_libtool(raw_args: &[String]) -> Result<()> {
    if matches!(raw_args.first().map(String::as_str), Some("help"))
        || raw_args.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("Usage: libtool -static -o <out.a> <inputs...>");
        return Ok(());
    }
    let args = expand_response_files(raw_args)?;
    let opts = parse_libtool_args(&args)?;
    if opts.show_version {
        println!("darwinkit-pkgtools libtool (llvm-ar --format=darwin wrapper)");
        return Ok(());
    }

    let out = opts
        .output
        .with_context(|| format!("libtool: missing -o <output> (argv={args:?})"))?;
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    // Build into a sibling temp archive and atomically move into place only after llvm-ar succeeds.
    // Never delete `out` before llvm-ar runs so in-place merges (`libtool -static -o a.a a.a b.o`)
    // and POSIX `ar rcs`/`q` updates preserve existing members.
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out.a".to_string());
    let stage_out = out.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut cleanup = TempCleanup(vec![stage_out.clone()]);

    let existing_out = if opts.ar_update { Some(out.as_path()) } else { None };
    let mri = build_mri_script(
        &stage_out,
        existing_out,
        &opts.inputs,
        opts.arch_only.as_deref(),
        &mut cleanup,
    )?;

    let llvm_ar = find_llvm_ar()?;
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
            "libtool: {} --format=darwin -M ({}) exited with {}",
            llvm_ar.display(),
            Path::display(&out),
            res.status
        );
    }
    if let Some(Err(e)) = write_res {
        return Err(e);
    }

    #[cfg(windows)]
    if out.exists() {
        let _ = fs::remove_file(&out);
    }
    fs::rename(&stage_out, &out).with_context(|| {
        format!(
            "libtool: moving staged archive {} to {}",
            stage_out.display(),
            out.display()
        )
    })?;
    cleanup.0.retain(|p| p != &stage_out);

    if let Some(dep_path) = opts.dep_info {
        write_darwin_dependency_info(&dep_path, &opts.inputs, &out)?;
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
        let opts = parse_libtool_args(&[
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
        assert_eq!(opts.output, Some(PathBuf::from("out.a")));
        assert_eq!(
            opts.inputs,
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
        let o1 = parse_libtool_args(&[
            "-static".into(),
            "-o".into(),
            "out.a".into(),
            "a.o".into(),
            "b.o".into(),
        ])
        .unwrap();
        assert_eq!(o1.output, Some(PathBuf::from("out.a")));
        assert_eq!(o1.inputs, vec![PathBuf::from("a.o"), PathBuf::from("b.o")]);
        assert!(!o1.ar_update);

        let o2 = parse_libtool_args(&[
            "crs".into(),
            "libCounterModel.a".into(),
            r"D:\a\build\Counter.swift.o".into(),
        ])
        .unwrap();
        assert_eq!(o2.output, Some(PathBuf::from("libCounterModel.a")));
        assert_eq!(
            o2.inputs,
            vec![PathBuf::from(r"D:\a\build\Counter.swift.o")]
        );
        assert!(o2.ar_update);

        let o3 = parse_libtool_args(&[
            "/NOLOGO".into(),
            "/OUT:libFoo.a".into(),
            "foo.o".into(),
        ])
        .unwrap();
        assert_eq!(o3.output, Some(PathBuf::from("libFoo.a")));
        assert_eq!(o3.inputs, vec![PathBuf::from("foo.o")]);
    }

    #[test]
    fn object_path_lto_and_multi_arg_flags_do_not_corrupt_output() {
        let opts = parse_libtool_args(&[
            "-static".into(),
            "-o".into(),
            "libReal.a".into(),
            "-object_path_lto".into(),
            "lto.o".into(),
            "-order_file".into(),
            "symbols.order".into(),
            "-platform_version".into(),
            "ios".into(),
            "17.0".into(),
            "17.5".into(),
            "-arch_only".into(),
            "arm64".into(),
            "a.o".into(),
        ])
        .unwrap();
        assert_eq!(opts.output, Some(PathBuf::from("libReal.a")));
        assert_eq!(opts.arch_only.as_deref(), Some("arm64"));
        assert_eq!(opts.inputs, vec![PathBuf::from("a.o")]);

        assert!(parse_libtool_args(&["-dynamic".into(), "-o".into(), "libx.dylib".into()]).is_err());
    }

    #[test]
    fn strips_windows_verbatim_drive_and_unc_prefixes() {
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\C:\work\a.o")),
            PathBuf::from(r"C:\work\a.o")
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new(r"\\?\UNC\server\share\a.o")),
            PathBuf::from(r"\\server\share\a.o")
        );
        assert_eq!(
            strip_win_verbatim_prefix(Path::new("/usr/lib/libfoo.a")),
            PathBuf::from("/usr/lib/libfoo.a")
        );
    }

    #[test]
    fn response_file_preserves_windows_backslashes_apostrophes_and_nested_rsp() {
        let dir = env::temp_dir().join(format!("dk-libtool-rsp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let inner = dir.join("inner.rsp");
        fs::write(&inner, r"C:\Users\O'Brien\foo.o").unwrap();
        let rsp = dir.join("Objects.LinkFileList");
        fs::write(
            &rsp,
            format!(
                "\"D:\\a\\work\\Counter.swift.o\"\r\n\"D:\\a\\work\\Other File.o\"\r\n\"@{}\"\r\n",
                inner.display()
            ),
        )
        .unwrap();
        let expanded = expand_response_files(&[format!("@{}", rsp.display())]).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            expanded,
            vec![
                r"D:\a\work\Counter.swift.o".to_string(),
                r"D:\a\work\Other File.o".to_string(),
                r"C:\Users\O'Brien\foo.o".to_string(),
            ]
        );
    }

    #[test]
    fn mri_script_preserves_existing_archive_for_inplace_merge_and_ar_update() {
        let dir = env::temp_dir().join(format!("dk-libtool-mri-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("libfoo.a");
        let new_obj = dir.join("bar.o");
        let staged = dir.join(".libfoo.a.tmp");
        fs::write(&existing, b"!<arch>\n").unwrap();
        fs::write(&new_obj, b"\xcf\xfa\xed\xfe0000").unwrap();

        // 1. In-place merge: `libtool -static -o libfoo.a libfoo.a bar.o`
        let mut cleanup = TempCleanup(vec![]);
        let mri_inplace = build_mri_script(
            &staged,
            None,
            &[existing.clone(), new_obj.clone()],
            None,
            &mut cleanup,
        )
        .unwrap();
        assert!(existing.is_file(), "must not delete existing archive before llvm-ar runs");
        assert!(mri_inplace.contains("CREATE "));
        assert!(mri_inplace.contains("ADDLIB "));
        assert!(mri_inplace.contains("ADDMOD "));

        // 2. POSIX `ar rcs libfoo.a bar.o` update preserves existing members via ADDLIB.
        let mri_update = build_mri_script(
            &staged,
            Some(&existing),
            &[new_obj.clone()],
            None,
            &mut cleanup,
        )
        .unwrap();
        assert!(mri_update.contains("ADDLIB "));
        assert!(mri_update.contains("libfoo.a"));
        assert!(mri_update.contains("ADDMOD "));
        assert!(mri_update.contains("bar.o"));

        let _ = fs::remove_dir_all(&dir);
    }
}
