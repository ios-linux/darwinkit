//! The actions of the ninja file, one step file each (gen.rs writes them, `x86sim tool xcbuild step FILE` runs one)
use super::path;
use super::settings::modifier;
use anyhow::{bail, Context, Result};
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Step {
    /// the target's directories
    Prepare {
        dirs: Vec<String>,
        stamp: String,
    },
    /// a shell script phase, the target's settings in its environment
    Script {
        script: String,
        script_path: String,
        shell: String,
        env: Option<String>,
        cwd: String,
        inputs: Vec<String>,
        outputs: Vec<String>,
        input_lists: Vec<String>,
        output_lists: Vec<String>,
        stamp: String,
        name: String,
    },
    /// (src, dst) copies; headers also the module map
    Copy {
        copies: Vec<(String, String)>,
        stamp: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        modulemap: Option<(String, String)>,
    },
    /// a target's Swift sources, one whole-module compile
    Swiftc {
        swiftc: String,
        flags: Vec<String>,
        files: Vec<String>,
        obj: String,
        module: String,
        header: String,
        parse_as_library: bool,
        install_header: bool,
        public_headers: String,
    },
    Archive {
        ar: String,
        objs: Vec<String>,
        out: String,
    },
    /// Tier-1 (`darwinkit-metalc`) / Tier-2 (`x86sim tool metal`) Metal shader compilation
    Metal {
        sources: Vec<String>,
        out: String,
        sdk: String,
    },
    Link {
        clang: String,
        flags: Vec<String>,
        objs: Vec<String>,
        libs: Vec<String>,
        out: String,
        filelist: String,
    },
    /// (path, file type, localization) of each resource
    Resources {
        files: Vec<(String, String, String)>,
        dest: String,
        stamp: String,
        sdk: String,
        platform_dir: String,
        appicon: String,
        accent: String,
        min: String,
        family: String,
        partial: String,
        ibtool_tmp: String,
    },
    Infoplist {
        src: String,
        dst: String,
        settings: BTreeMap<String, String>,
        product_kind: String,
        sdk: String,
        platform: String,
        sdk_version: String,
        min_key: String,
        partial: String,
        pkginfo: String,
    },
}

#[derive(Deserialize)]
struct StepFile {
    target: String,
    #[serde(flatten)]
    step: Step,
}

pub fn touch(p: &str) -> Result<()> {
    std::fs::create_dir_all(path::dirname(p))?;
    let f = std::fs::OpenOptions::new().create(true).append(true).open(p).with_context(|| p.to_string())?;
    f.set_modified(std::time::SystemTime::now())?;
    Ok(())
}

fn mkdirs(p: &str) -> Result<()> {
    std::fs::create_dir_all(if p.is_empty() { "." } else { p }).with_context(|| p.to_string())
}

/// A file copied with its mode and times (a link's target). Uses ReFS Dev Drive CoW cloning on Windows.
pub fn copy2(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        crate::platform::clone_file_cow(src, dst)
            .with_context(|| format!("cloning {} to {}", src.display(), dst.display()))?;
    }
    #[cfg(not(windows))]
    {
        std::fs::copy(src, dst).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
    }
    let m = std::fs::metadata(src)?;
    let times = std::fs::FileTimes::new().set_accessed(m.accessed()?).set_modified(m.modified()?);
    std::fs::File::options().write(true).open(dst)?.set_times(times)?;
    Ok(())
}

/// A directory merged into DST: links kept as links, files copied with copy2
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let (s, d) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type()?;
        if ft.is_symlink() {
            let _ = std::fs::remove_file(&d);
            let target = std::fs::read_link(&s)?;
            crate::platform::symlink_auto(&target, &d)?;
        } else if ft.is_dir() {
            copy_tree(&s, &d)?;
        } else {
            copy2(&s, &d)?;
        }
    }
    #[cfg(unix)]
    std::fs::set_permissions(dst, std::fs::metadata(src)?.permissions())?;
    Ok(())
}

/// A binary plist, keys sorted
pub fn write_plist(p: &Path, d: plist::Dictionary) -> Result<()> {
    crate::dev::sorted_plist(plist::Value::Dictionary(d)).to_file_binary(p).with_context(|| p.display().to_string())
}

fn exit_code(s: std::process::ExitStatus) -> i32 {
    s.code().unwrap_or(1)
}

fn run_cmd(c: &mut Command) -> Result<i32> {
    Ok(exit_code(c.status().with_context(|| format!("running {}", c.get_program().to_string_lossy()))?))
}

/// One step file
pub fn run(file: &Path) -> Result<i32> {
    let f: StepFile = serde_json::from_slice(&std::fs::read(file).with_context(|| file.display().to_string())?)?;
    match f.step {
        Step::Prepare { dirs, stamp } => {
            dirs.iter().try_for_each(|d| mkdirs(d))?;
            touch(&stamp)?;
        }
        Step::Script { script, script_path, shell, env, cwd, inputs, outputs, input_lists, output_lists, stamp, name } => {
            mkdirs(path::dirname(&script_path))?;
            #[cfg(windows)]
            let script_body = script.replace("\r\n", "\n");
            #[cfg(not(windows))]
            let script_body = script;
            std::fs::write(&script_path, script_body)?;
            let mut lines = vec![];
            let mut list = |what: &str, xs: &[String]| {
                for (i, x) in xs.iter().enumerate() {
                    lines.push(format!("export SCRIPT_{what}_{i}={}", path::quote(x)));
                }
                lines.push(format!("export SCRIPT_{what}_COUNT={}", xs.len()));
            };
            list("INPUT_FILE", &inputs);
            list("OUTPUT_FILE", &outputs);
            list("INPUT_FILE_LIST", &input_lists);
            list("OUTPUT_FILE_LIST", &output_lists);
            for o in &outputs {
                mkdirs(path::dirname(o))?;
            }
            // /bin/sh is bash on macOS; scripts written there use bash features.
            // On Windows, execute through our per-user MSYS2 shadow `posix-root` (Fix #3)
            // so unmodified Xcode scripts resolve real `/bin/sh`, `/usr/bin/plutil`,
            // and `/usr/libexec/PlistBuddy` without mutating `C:\Program Files\Git`.
            #[cfg(unix)]
            let rc = {
                let shell = if matches!(shell.as_str(), "/bin/sh" | "sh" | "/bin/bash") {
                    super::super::shims::on_path("bash").map_or("/bin/bash".into(), |p| p.to_string_lossy().into_owned())
                } else {
                    shell
                };
                let cmd = format!(". {}\n{}\nexec {} {}\n", path::quote(&env.unwrap_or_default()), lines.join("\n"), path::quote(&shell), path::quote(&script_path));
                run_cmd(Command::new("bash").args(["-c", &cmd]).current_dir(&cwd))?
            };
            #[cfg(windows)]
            let rc = {
                let me = crate::dev::tools::exe();
                let posix = crate::platform::ensure_posix_root(&me)?;
                let env_msys = crate::platform::to_msys_path(&env.unwrap_or_default());
                let script_msys = crate::platform::to_msys_path(&script_path);
                let inner_shell = if matches!(shell.as_str(), "/bin/sh" | "sh" | "/bin/bash") {
                    "/usr/bin/bash".to_string()
                } else {
                    shell
                };
                let cmd = format!(
                    ". {}\nexport PATH=\"/usr/bin:$PATH\"\n{}\nexec {} {}\n",
                    path::quote(&env_msys),
                    lines.join("\n"),
                    path::quote(&inner_shell),
                    path::quote(&script_msys)
                );
                let mut c = Command::new(&posix.bash_exe);
                c.args(["-c", &cmd])
                    .current_dir(&cwd)
                    .env("MSYS2_ARG_CONV_EXCL", "*")
                    .env("MSYS", "winsymlinks:native");
                run_cmd(&mut c)?
            };
            if rc != 0 {
                bail!(crate::exit::Exit(rc, format!("error: script phase '{name}' of {} failed (exit {rc})", f.target)));
            }
            touch(&stamp)?;
        }
        Step::Copy { copies, stamp, modulemap } => {
            for (src, dst) in &copies {
                let s = Path::new(src);
                if !s.exists() {
                    eprintln!("xcbuild: warning: {src} does not exist (copy to {dst})");
                    continue;
                }
                mkdirs(path::dirname(dst))?;
                if s.is_dir() {
                    copy_tree(s, Path::new(dst))?;
                } else {
                    copy2(s, Path::new(dst))?;
                }
            }
            if let Some((src, dst)) = modulemap.filter(|(s, d)| !s.is_empty() && !d.is_empty()) {
                mkdirs(path::dirname(&dst))?;
                copy2(Path::new(&src), Path::new(&dst))?;
            }
            touch(&stamp)?;
        }
        Step::Swiftc { swiftc, flags, files, obj, module, header, parse_as_library, install_header, public_headers } => {
            for p in [&obj, &module, &header] {
                mkdirs(path::dirname(p))?;
            }
            let mut args = flags;
            if parse_as_library {
                args.push("-parse-as-library".into());
            }
            args.extend(["-wmo", "-c", "-o", &obj, "-emit-module", "-emit-module-path", &module, "-emit-objc-header", "-emit-objc-header-path", &header].map(String::from));
            args.extend(files);
            let total_len: usize = args.iter().map(|a| a.len() + 3).sum();
            let rc = if cfg!(windows) && total_len < 24_000 {
                // Pass directly on Windows to avoid swift-driver @rsp quoting/encoding quirks on small invocations.
                let mut cmd = Command::new(&swiftc);
                cmd.args(&args).env_remove("SDKROOT");
                run_cmd(&mut cmd)?
            } else {
                let rsp = format!("{obj}.rsp");
                #[cfg(windows)]
                let rsp_body = args
                    .iter()
                    .map(|a| {
                        if a.is_empty() || a.contains([' ', '\t', '"', '\'']) {
                            format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
                        } else {
                            a.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                #[cfg(not(windows))]
                let rsp_body = args.iter().map(|a| path::quote(a)).collect::<Vec<_>>().join("\n");
                std::fs::write(&rsp, rsp_body)?;
                let mut cmd = Command::new(&swiftc);
                cmd.arg(format!("@{rsp}"));
                #[cfg(windows)]
                cmd.env_remove("SDKROOT");
                run_cmd(&mut cmd)?
            };
            if rc != 0 {
                return Ok(rc);
            }
            if !Path::new(&obj).is_file() {
                bail!("swiftc exited 0 without producing expected object file: {obj} (compiler={swiftc})");
            }
            if install_header && !public_headers.is_empty() {
                mkdirs(&public_headers)?;
                copy2(Path::new(&header), &Path::new(&public_headers).join(path::basename(&header)))?;
            }
        }
        Step::Archive { ar, objs, out } => {
            mkdirs(path::dirname(&out))?;
            let _ = std::fs::remove_file(&out);
            let rsp = format!("{out}.rsp");
            #[cfg(windows)]
            let rsp_body = objs
                .iter()
                .map(|o| {
                    if o.is_empty() || o.contains([' ', '\t', '"', '\'']) {
                        format!("\"{}\"", o.replace('\\', "\\\\").replace('"', "\\\""))
                    } else {
                        o.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            #[cfg(not(windows))]
            let rsp_body = objs.iter().map(|o| path::quote(o)).collect::<Vec<_>>().join("\n");
            std::fs::write(&rsp, rsp_body)?;
            return run_cmd(Command::new(&ar).args(["crs", "--format=darwin", &out, &format!("@{rsp}")]));
        }
        Step::Metal { sources, out, sdk } => {
            mkdirs(path::dirname(&out))?;
            let me = crate::dev::tools::exe();
            let mut cmd = Command::new(&me);
            cmd.args(["tool", "metal", "-sdk", &sdk]);
            cmd.args(&sources);
            cmd.args(["-o", &out]);
            return run_cmd(&mut cmd);
        }
        Step::Link { clang, flags, objs, libs, out, filelist } => {
            mkdirs(path::dirname(&out))?;
            std::fs::write(&filelist, objs.join("\n") + "\n")?;
            let mut args = flags;
            args.extend(["-Xlinker", "-filelist", "-Xlinker", &filelist].map(String::from));
            for p in libs {
                let base = path::basename(&p);
                if p.ends_with(".framework") {
                    args.extend(["-framework".into(), path::splitext(base).0.to_string()]);
                } else if base.starts_with("lib") && [".a", ".dylib", ".tbd"].iter().any(|e| p.ends_with(e)) {
                    args.push(format!("-l{}", path::splitext(&base[3..]).0));
                } else if !p.ends_with(".xcframework") {
                    args.push(p);
                }
            }
            args.extend(["-o".into(), out]);
            let mut cmd = Command::new(&clang);
            cmd.args(args);
            #[cfg(windows)]
            cmd.env_remove("SDKROOT");
            return run_cmd(&mut cmd);
        }
        Step::Resources { files, dest, stamp, sdk, platform_dir, appicon, accent, min, family, partial, ibtool_tmp } => {
            resources(&files, &dest, &sdk, &platform_dir, &appicon, &accent, &min, &family, &partial, &ibtool_tmp)?;
            touch(&stamp)?;
        }
        Step::Infoplist { src, dst, settings, product_kind, sdk, platform, sdk_version, min_key, partial, pkginfo } => {
            let mut info = plist::Dictionary::new();
            if !src.is_empty() && Path::new(&src).exists() {
                let data = std::fs::read(&src)?;
                info = match plist::from_bytes::<plist::Value>(&data) {
                    Ok(plist::Value::Dictionary(d)) => d,
                    // a JSON plist (the plutil shim reads JSON); others left empty
                    _ if data.trim_ascii_start().starts_with(b"{") => serde_json::from_slice(&data).with_context(|| src.clone())?,
                    _ => plist::Dictionary::new(),
                };
                info = expand_plist(plist::Value::Dictionary(info), &settings).into_dictionary().unwrap_or_default();
            }
            let st = |k: &str| settings.get(k).map_or("", String::as_str);
            let dflt = |info: &mut plist::Dictionary, k: &str, v: plist::Value| {
                if !info.contains_key(k) {
                    info.insert(k.to_string(), v);
                }
            };
            if st("GENERATE_INFOPLIST_FILE").eq_ignore_ascii_case("yes") {
                for (k, v) in &settings {
                    if let Some(key) = k.strip_prefix("INFOPLIST_KEY_").filter(|_| !v.is_empty()) {
                        let v = match v.to_uppercase().as_str() {
                            "YES" => true.into(),
                            "NO" => false.into(),
                            _ => v.clone().into(),
                        };
                        dflt(&mut info, key, v);
                    }
                }
                dflt(&mut info, "CFBundleIdentifier", st("PRODUCT_BUNDLE_IDENTIFIER").into());
                dflt(&mut info, "CFBundleExecutable", st("EXECUTABLE_NAME").into());
                dflt(&mut info, "CFBundleName", st("PRODUCT_NAME").into());
                dflt(&mut info, "CFBundleShortVersionString", settings.get("MARKETING_VERSION").map_or("1.0", String::as_str).into());
                dflt(&mut info, "CFBundleVersion", settings.get("CURRENT_PROJECT_VERSION").map_or("1", String::as_str).into());
                dflt(&mut info, "CFBundleInfoDictionaryVersion", "6.0".into());
                dflt(&mut info, "CFBundleDevelopmentRegion", Some(st("DEVELOPMENT_LANGUAGE")).filter(|l| !l.is_empty()).unwrap_or("en").into());
            }
            let kind = product_kind.as_str();
            if info.get("CFBundlePackageType").is_some_and(|v| !truthy(v)) {
                info.remove("CFBundlePackageType");
            }
            let pt = match kind {
                "app" => "APPL",
                "appex" => "XPC!",
                "framework" => "FMWK",
                _ => "BNDL",
            };
            dflt(&mut info, "CFBundlePackageType", pt.into());
            if matches!(kind, "app" | "appex" | "framework") {
                info.insert("CFBundleSupportedPlatforms".into(), plist::Value::Array(vec![platform.into()]));
                info.insert("DTPlatformName".into(), sdk.clone().into());
                info.insert("DTPlatformVersion".into(), sdk_version.clone().into());
                info.insert("DTSDKName".into(), format!("{sdk}{sdk_version}").into());
                for (k, v) in [("DTPlatformBuild", ""), ("DTSDKBuild", ""), ("DTXcode", "2700"), ("DTCompiler", "com.apple.compilers.llvm.clang.1_0")] {
                    dflt(&mut info, k, v.into());
                }
                if !st(&min_key).is_empty() {
                    info.insert("MinimumOSVersion".into(), st(&min_key).into());
                }
                let fam: Vec<plist::Value> = st("TARGETED_DEVICE_FAMILY")
                    .trim()
                    .split([' ', ','])
                    .filter(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))
                    .filter_map(|x| x.parse::<i64>().ok())
                    .map(Into::into)
                    .collect();
                if !fam.is_empty() && matches!(kind, "app" | "appex") {
                    info.insert("UIDeviceFamily".into(), plist::Value::Array(fam));
                }
            }
            if matches!(kind, "app" | "appex") {
                if let Ok(p) = plist::from_file::<_, plist::Dictionary>(&partial) {
                    info.extend(p);
                }
            }
            mkdirs(path::dirname(&dst))?;
            write_plist(Path::new(&dst), info)?;
            if !pkginfo.is_empty() {
                std::fs::write(&pkginfo, "APPL????")?;
            }
        }
    }
    Ok(0)
}

/// Python truthiness of a plist value (an empty string, container or zero is false)
fn truthy(v: &plist::Value) -> bool {
    match v {
        plist::Value::String(s) => !s.is_empty(),
        plist::Value::Array(a) => !a.is_empty(),
        plist::Value::Dictionary(d) => !d.is_empty(),
        plist::Value::Boolean(b) => *b,
        plist::Value::Integer(i) => i.as_signed() != Some(0),
        plist::Value::Real(r) => *r != 0.0,
        _ => true,
    }
}

static PLIST_VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(([^)]*)\)|\$\{([^}]*)\}").unwrap());

/// $(VAR) / ${VAR} (with modifiers) in an Info.plist's strings, from the target's settings
fn expand_plist(v: plist::Value, st: &BTreeMap<String, String>) -> plist::Value {
    use plist::Value as V;
    match v {
        V::String(s) => V::String(
            PLIST_VAR
                .replace_all(&s, |c: &regex_lite::Captures| {
                    let expr = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
                    let mut parts = expr.split(':');
                    let mut val = st.get(parts.next().unwrap_or("")).cloned().unwrap_or_default();
                    for m in parts {
                        if let Some(x) = modifier(m, &val) {
                            val = x;
                        }
                    }
                    val
                })
                .into_owned(),
        ),
        V::Array(a) => V::Array(a.into_iter().map(|x| expand_plist(x, st)).collect()),
        V::Dictionary(d) => V::Dictionary(d.into_iter().map(|(k, x)| (k, expand_plist(x, st))).collect()),
        v => v,
    }
}

/// Run a tool, its output kept: (ok, the last part of what it said)
fn quiet(c: &mut Command, tail: usize) -> (bool, String) {
    match c.output() {
        Ok(o) => {
            let text = if o.stderr.is_empty() { o.stdout } else { o.stderr };
            let t = String::from_utf8_lossy(&text).trim().to_string();
            let cut = t.char_indices().rev().nth(tail.saturating_sub(1)).map_or(0, |(i, _)| i);
            (o.status.success(), t[cut..].to_string())
        }
        Err(e) => (false, format!("{}: {e}", c.get_program().to_string_lossy())),
    }
}

#[allow(clippy::too_many_arguments)]
fn resources(files: &[(String, String, String)], dst: &str, sdk: &str, platform_dir: &str, appicon: &str, accent: &str, min: &str, family: &str, partial: &str, ibtool_tmp: &str) -> Result<()> {
    mkdirs(dst)?;
    let bindir = Path::new(platform_dir).join("Developer/usr/bin");
    let min = if min.is_empty() { "15.0" } else { min };
    let mut catalogs = vec![];
    for (p, _, lproj) in files {
        let src = Path::new(p);
        if !src.exists() {
            eprintln!("xcbuild: warning: resource {p} does not exist");
            continue;
        }
        let name = path::basename(p);
        let out_dir = if lproj.is_empty() { dst.to_string() } else { path::join(dst, &format!("{lproj}.lproj")) };
        mkdirs(&out_dir)?;
        let (stem, ext) = path::splitext(name);
        match ext {
            ".xcassets" => catalogs.push(p.clone()),
            ".storyboard" | ".xib" => {
                let ib = bindir.join(format!("ibtool{}", crate::platform::EXE_SUFFIX));
                let common = ["--target-device", "iphone", "--target-device", "ipad", "--minimum-deployment-target", min];
                let (ok, why) = if ext == ".storyboard" {
                    // compile into a scratch directory, then link into the bundle (Xcode's two steps)
                    let tmp = path::join(ibtool_tmp, if lproj.is_empty() { "root" } else { lproj });
                    mkdirs(&tmp)?;
                    match quiet(Command::new(&ib).args(common).arg(p).args(["--compilation-directory", &tmp]), 300) {
                        (true, _) => {
                            quiet(Command::new(&ib).args(["--target-device", "iphone", "--target-device", "ipad", "--link", &out_dir, &path::join(&tmp, &format!("{stem}.storyboardc"))]), 300)
                        }
                        r => r,
                    }
                } else {
                    quiet(Command::new(&ib).args(common).args(["--compile", &path::join(&out_dir, &format!("{stem}.nib")), p]), 300)
                };
                if !ok {
                    eprintln!("xcbuild: warning: ibtool could not compile {name}; it is left out ({why})");
                }
            }
            ".xcdatamodeld" | ".xcdatamodel" => {
                let out = path::join(&out_dir, &format!("{stem}{}", if ext == ".xcdatamodeld" { ".momd" } else { ".mom" }));
                let _ = Command::new(bindir.join(format!("momc{}", crate::platform::EXE_SUFFIX))).args([p, &out]).status();
            }
            _ if src.is_dir() => copy_tree(src, &Path::new(&out_dir).join(name))?,
            _ => copy2(src, &Path::new(&out_dir).join(name))?,
        }
    }
    if catalogs.is_empty() {
        return Ok(());
    }
    let mut cmd: Vec<String> =
        ["--compile", dst, "--platform", sdk, "--minimum-deployment-target", min, "--output-partial-info-plist", partial, "--output-format", "human-readable-text"].map(String::from).into();
    if !appicon.is_empty() {
        cmd.extend(["--app-icon".into(), appicon.into()]);
    }
    if !accent.is_empty() {
        cmd.extend(["--accent-color".into(), accent.into()]);
    }
    for fam in Some(family).filter(|f| !f.is_empty()).unwrap_or("1").replace(',', " ").split_whitespace() {
        let dev = match fam {
            "2" => "ipad",
            "3" => "tv",
            "4" => "watch",
            "7" => "vision",
            _ => "iphone",
        };
        cmd.extend(["--target-device".into(), dev.into()]);
    }
    let actool = bindir.join(format!("actool{}", crate::platform::EXE_SUFFIX));
    let (mut ok, mut why) = quiet(Command::new(&actool).args(&cmd).args(&catalogs), 200);
    if !ok && !appicon.is_empty() {
        // Xcode warns about an app icon set with empty slots (React Native's template) and goes on
        eprintln!("xcbuild: warning: actool refused the app icon {appicon} ({why}); building the catalogs without it");
        let i = cmd.iter().position(|a| a == "--app-icon").unwrap_or(0);
        cmd.drain(i..i + 2);
        (ok, why) = quiet(Command::new(&actool).args(&cmd).args(&catalogs), usize::MAX);
    }
    if !ok {
        eprintln!("{why}");
        bail!(crate::exit::Exit(1, format!("error: actool failed for {}", catalogs.join(", "))));
    }
    Ok(())
}
