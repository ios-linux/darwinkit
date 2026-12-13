//! The programs around the stand-in that others run by name or path: sweetpad's swbuild wrapper (swbuild-events) and
//! provisioning adjuster (xcode-provisioning), the ld Swift Build's clang finds on PATH, Apple's tool lines around
//! sweetpad's stand-ins (codesign, appintentsmetadataprocessor, appintentsnltrainingprocessor), xcode-select and
//! fastlane. Their wrappers are `x86sim tool` files in shim dirs ([`crate::dev::tools`]); the stand-in writes the ones
//! it hands to sweetpad itself, so a build works right after an update.
//!
//! The environment between the stand-in and these children is their private protocol:
//! X86SIM_SWBUILD_{REAL,EVENTS,CONTINUE_AFTER_ERRORS,TOOL_LINES,XCODE_PROVISIONING}, X86SIM_PROVISIONING_{REAL,LOG,AS_IS}.
use crate::dev::tools::strings;
use crate::dev::tools::{self, Place};
use crate::dev::var as env;
use crate::macho::{le32, Fat, LoadCommands, MH_MAGIC_64};
use anyhow::{Context, Result};
use plist::Value;
use std::ffi::OsString;
#[cfg(unix)]
use std::io::{BufRead, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::process::Command;

fn shim(dir: &'static str, name: &str) -> Result<PathBuf> {
    let d = &tools::dirs(Place::Shims(dir))[0];
    tools::write_wrapper(d, name)?;
    Ok(d.join(tools::file_name(name)))
}

/// sweetpad's SWEETPAD_SWBUILD
pub fn swbuild_events() -> Result<PathBuf> {
    shim("swiftbuild", "swbuild-events")
}

/// the dir with the stand-in's ld, first on Swift Build's PATH
pub fn ld_dir() -> Result<PathBuf> {
    Ok(shim("swiftbuild-bin", "ld@swiftbuild")?.parent().unwrap().to_path_buf())
}

/// What CocoaPods' scripts ask of a Mac (plutil, ditto, ...), second on Swift Build's PATH
pub fn cocoapods_shims() -> Result<PathBuf> {
    tools::ready(Place::Shims("cocoapods"))
}

/// the Apple tool lines' dir (codesign, actool, appintentsmetadataprocessor, appintentsnltrainingprocessor, exutil)
fn tool_lines_dir() -> Result<PathBuf> {
    for n in ["codesign@lines", "actool@lines", "appintentsmetadataprocessor", "appintentsnltrainingprocessor", "exutil"] {
        shim("apple-tool-lines", n)?;
    }
    Ok(tools::dirs(Place::Shims("apple-tool-lines"))[0].clone())
}

/// Resolves our patched Linux `actool` binary, ignoring SweetPad's cached multi-call symlink (`.../SweetPad/Tools/*/actool`).
pub(crate) fn resolve_patched_actool() -> Option<PathBuf> {
    for var in ["XTOOL_ACTOOL", "ACTOOL_BIN"] {
        if let Some(p) = env(var).map(PathBuf::from).filter(|p| p.is_file()) {
            return Some(p);
        }
    }
    #[cfg(unix)]
    {
        let built = crate::dev::setup::sdk::actool_bin();
        if built.is_file() {
            return Some(built);
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(p) = crate::platform::find_on_path("actool") {
            return Some(p);
        }
    }
    None
}

#[cfg(unix)]
/// Formats a self-contained POSIX shell wrapper that execs `patched_actool` by absolute path so
/// `env -i` invocations (e.g. Swift Build's `actool --print-asset-tag-combinations`) work without `HOME`/`ACTOOL_BIN`.
fn actool_exec_wrapper_bytes(patched_actool: &Path) -> Vec<u8> {
    let escaped = patched_actool.to_string_lossy().replace('\'', "'\\''");
    format!("#!/bin/sh\nexec '{escaped}' \"$@\"\n").into_bytes()
}

/// Atomically replaces any cached `.../SweetPad/Tools/<hash>/actool` symlink with a self-contained wrapper
/// invoking our patched `actool` by absolute path so Swift Build uses it even under `env -i` (#55).
#[cfg(unix)]
fn replace_sweetpad_cached_actool(dir: &Path, patched_actool: &Path) -> bool {
    let target = dir.join("actool");
    if std::fs::symlink_metadata(&target).is_err() {
        return false;
    }
    let bytes = actool_exec_wrapper_bytes(patched_actool);
    let tmp = dir.join(format!(".actool.x86sim.{}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    if std::fs::rename(&tmp, &target).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&tmp);
    false
}

/// Marker header written into `SweetPad/Tools/<hash>/strip` wrappers so replacement is idempotent.
#[cfg(unix)]
const STRIP_WRAPPER_MARKER: &str = "#!/bin/sh\n# x86sim-strip-wrapper\n";

#[cfg(unix)]
/// Formats a self-contained POSIX shell wrapper around SweetPad's cached `strip` that falls back to leaving
/// Mach-O binaries unstripped when `llvm-strip` rejects newer Apple load commands such as `LC_ATOM_INFO` (`cmd=0x36`).
fn strip_exec_wrapper_bytes(orig_strip: &Path) -> Vec<u8> {
    let escaped = orig_strip.to_string_lossy().replace('\'', "'\\''");
    format!(
        "{STRIP_WRAPPER_MARKER}\
PATH=\"${{PATH:-/usr/local/bin:/usr/bin:/bin}}\"\n\
orig='{escaped}'\n\
err=$(mktemp \"${{TMPDIR:-/tmp}}/x86sim-strip.XXXXXX\") || exec \"$orig\" \"$@\"\n\
\"$orig\" \"$@\" 2>\"$err\"\n\
rc=$?\n\
if [ \"$rc\" -eq 0 ]; then\n\
    cat \"$err\" >&2\n\
    rm -f \"$err\"\n\
    exit 0\n\
fi\n\
if grep -q \"unsupported load command\" \"$err\"; then\n\
    input=\"\"\n\
    output=\"\"\n\
    prev=\"\"\n\
    for arg in \"$@\"; do\n\
        if [ \"$prev\" = \"-o\" ]; then\n\
            output=\"$arg\"\n\
            prev=\"\"\n\
            continue\n\
        elif [ \"$prev\" = \"skip\" ]; then\n\
            prev=\"\"\n\
            continue\n\
        fi\n\
        case \"$arg\" in\n\
            -o) prev=\"-o\" ;;\n\
            -arch|-s|-R|-d) prev=\"skip\" ;;\n\
            -*) prev=\"\" ;;\n\
            *) input=\"$arg\"; prev=\"\" ;;\n\
        esac\n\
    done\n\
    if [ -n \"$input\" ] && [ -f \"$input\" ]; then\n\
        if [ -n \"$output\" ] && [ \"$output\" != \"$input\" ]; then\n\
            if cp -f \"$input\" \"$output\"; then\n\
                rm -f \"$err\"\n\
                exit 0\n\
            fi\n\
        else\n\
            rm -f \"$err\"\n\
            exit 0\n\
        fi\n\
    fi\n\
fi\n\
cat \"$err\" >&2\n\
rm -f \"$err\"\n\
exit \"$rc\"\n"
    )
    .into_bytes()
}

/// Atomically wraps any cached `.../SweetPad/Tools/<hash>/strip` symlink so `llvm-strip` failures on newer
/// Apple Mach-O load commands (e.g. `LC_ATOM_INFO`, `cmd=0x36` in Xcode 15+ prebuilt xcframeworks) fall back
/// cleanly to copying/leaving the valid unstripped Mach-O binary.
#[cfg(unix)]
fn replace_sweetpad_cached_strip(dir: &Path) -> bool {
    let target = dir.join("strip");
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        if let Ok(existing) = std::fs::read(&target) {
            if existing.starts_with(STRIP_WRAPPER_MARKER.as_bytes()) {
                return true;
            }
        }
    }
    let orig_dir = dir.join(".x86sim-orig");
    if std::fs::create_dir_all(&orig_dir).is_err() {
        return false;
    }
    let orig_strip = orig_dir.join("strip");
    if meta.file_type().is_symlink() {
        let Ok(link_dest) = std::fs::read_link(&target) else {
            return false;
        };
        let resolved = if link_dest.is_relative() { dir.join(&link_dest) } else { link_dest };
        let _ = std::fs::remove_file(&orig_strip);
        if std::os::unix::fs::symlink(&resolved, &orig_strip).is_err() {
            return false;
        }
    } else if std::fs::copy(&target, &orig_strip).is_err() {
        return false;
    }
    let bytes = strip_exec_wrapper_bytes(&orig_strip);
    let tmp = dir.join(format!(".strip.x86sim.{}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    if std::fs::rename(&tmp, &target).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&tmp);
    false
}

/// Extracts the `.../SweetPad/Tools/<hash>` directory from any path inside it.
#[cfg(unix)]
fn sweetpad_tools_hash_dir(p: &Path) -> Option<PathBuf> {
    let s = p.to_string_lossy();
    let idx = s.find("SweetPad/Tools/")?;
    let after = &s[idx + "SweetPad/Tools/".len()..];
    let hash = after.split('/').next().filter(|h| !h.is_empty())?;
    let dir = PathBuf::from(format!("{}{}", &s[..idx + "SweetPad/Tools/".len()], hash));
    dir.is_dir().then_some(dir)
}

/// Public helper for `passthrough()` to obtain the patched `actool` path directly (safe under `env -i`).
pub(crate) fn actool_wrapper_path() -> Option<PathBuf> {
    resolve_patched_actool()
}

// ------------------------------------------------------------------------------------------------ swbuild-events

/// x86Sim's own variables that change from run to run and that Swift Build and its tools do not read: Swift Build
/// keys its build description by its environment too, so they would make every build a new description
#[cfg(unix)]
const PER_RUN: [&str; 4] = ["X86SIM_SWBUILD_EVENTS", "X86SIM_SWBUILD_REAL", "X86SIM_XCODEBUILD_NOTES", "XCODEBUILD_SWBUILD_EVENTS"];

#[cfg(unix)]
pub fn swbuild_events_main(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    if args.first().is_some_and(|a| a == "--record") {
        return super::package::record(&args[1..]);
    }
    let real = env("X86SIM_SWBUILD_REAL").map(PathBuf::from).unwrap_or_else(|| crate::dev::data_dir("swiftbuild/current/libexec/sweetpad/swbuild"));
    if env("X86SIM_SWBUILD_CONTINUE_AFTER_ERRORS").as_deref() == Some("1") {
        if let Some(req) = args.iter().position(|a| a == "--buildRequestFile").and_then(|i| args.get(i + 1)) {
            if let Some(mut r) = std::fs::read(req).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
                if r["continueBuildingAfterErrors"] == false {
                    r["continueBuildingAfterErrors"] = true.into();
                    let _ = std::fs::write(req, r.to_string());
                }
            }
        }
    }
    let mut cmd = Command::new(&real);
    cmd.args(&args);
    // Apple's tools' own lines around sweetpad's stand-ins: first on swbuild's PATH
    if env("X86SIM_SWBUILD_TOOL_LINES").unwrap_or("1".into()) == "1" {
        if let Ok(d) = tool_lines_dir() {
            // Override cached SweetPad/Tools/<hash>/{actool,strip} symlinks with self-contained wrappers:
            // - actool: invoke our patched Linux actool even under `env -i` (#55).
            // - strip: fall back to unstripped Mach-O when llvm-strip hits unsupported Apple load commands (e.g. LC_ATOM_INFO cmd=0x36).
            let mut tool_dirs: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter_map(|p| sweetpad_tools_hash_dir(&p))
                .collect();
            if let Some(req) = args.iter().position(|a| a == "--buildRequestFile").and_then(|i| args.get(i + 1)) {
                if let Ok(txt) = std::fs::read_to_string(req) {
                    let mut rest = txt.as_str();
                    while let Some(idx) = rest.find("SweetPad/Tools/") {
                        let start = rest[..idx].rfind('"').map(|i| i + 1).unwrap_or(0);
                        let tail = &rest[idx..];
                        let end = tail.find('"').unwrap_or(tail.len());
                        let full = &rest[start..idx + end];
                        if let Some(dir) = sweetpad_tools_hash_dir(Path::new(full)) {
                            if !tool_dirs.iter().any(|x| x == &dir) {
                                tool_dirs.push(dir);
                            }
                        }
                        rest = &rest[idx + 15..];
                    }
                }
            }
            let patched_actool = resolve_patched_actool();
            for td in tool_dirs {
                if let Some(ref pa) = patched_actool {
                    let _ = replace_sweetpad_cached_actool(&td, pa);
                }
                let _ = replace_sweetpad_cached_strip(&td);
            }
            cmd.env("PATH", std::env::join_paths(std::iter::once(d).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())))?);
        }
    }
    // Xcode's provisioning answers (xcode-provisioning between swbuild and sweetpad's tool)
    if let (Some(sp), true) = (env("SWEETPAD_PROVISIONING"), env("X86SIM_SWBUILD_XCODE_PROVISIONING").unwrap_or("1".into()) == "1") {
        let prov = shim("swiftbuild", "xcode-provisioning")?;
        if Path::new(&sp) != prov {
            cmd.env("X86SIM_PROVISIONING_REAL", sp).env("SWEETPAD_PROVISIONING", &prov);
        }
    }
    let out = env("X86SIM_SWBUILD_EVENTS");
    for k in PER_RUN {
        cmd.env_remove(k);
    }
    let Some(out) = out else {
        let e = cmd.exec();
        anyhow::bail!("{}: {e}", real.display());
    };
    let mut child = cmd.stdout(Stdio::piped()).spawn().with_context(|| real.display().to_string())?;
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&out)?;
    let mut sink = std::io::stdout().lock();
    let mut r = std::io::BufReader::new(child.stdout.take().unwrap());
    let (mut line, mut expect) = (vec![], false); // (the line after a length line is an event)
    while r.read_until(b'\n', &mut line)? > 0 {
        sink.write_all(&line)?;
        sink.flush()?;
        let s = line.trim_ascii();
        if expect && s.starts_with(b"{") {
            if let Ok(serde_json::Value::Object(mut ev)) = serde_json::from_slice(s) {
                ev.insert("_t".into(), crate::services::now().into());
                writeln!(log, "{}", serde_json::Value::Object(ev))?;
            }
        }
        expect = !s.is_empty() && s.iter().all(u8::is_ascii_digit);
        line.clear();
    }
    let st = child.wait()?;
    use std::os::unix::process::ExitStatusExt;
    Ok(st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)))
}

// ------------------------------------------------------------------------------------------------ xcode-provisioning

/// sweetpad's answer as Xcode 27.2's provisioning gives it for an ad hoc ("-") simulator build: a test bundle with no
/// entitlements of its own gets no simulated entitlements (no "Write Entitlements-Simulated.plist" / "Process product
/// packaging" / "Generate DER entitlements" tasks); a UI-test runner's are its project's with $(AppIdentifierPrefix)
/// resolved, without the product type's get-task-allow
fn xcode_answer(inp: &plist::Dictionary, mut ans: plist::Dictionary) -> plist::Dictionary {
    let Some(sim) = ans.get("simulatedEntitlements").and_then(Value::as_dictionary).cloned() else { return ans };
    if inp.get("signingCertificateIdentifier").and_then(Value::as_string) != Some("-") {
        return ans;
    }
    let get = |d: &plist::Dictionary, k: &str| d.get(k).and_then(Value::as_string).unwrap_or("").to_string();
    let (prefix, team) = (get(&ans, "appIdentifierPrefix"), get(&ans, "teamIdentifierPrefix"));
    fn resolve(v: &Value, p: &str, t: &str) -> Value {
        match v {
            Value::String(s) => Value::String(s.replace("$(AppIdentifierPrefix)", p).replace("$(TeamIdentifierPrefix)", t)),
            Value::Array(a) => Value::Array(a.iter().map(|x| resolve(x, p, t)).collect()),
            Value::Dictionary(d) => Value::Dictionary(d.iter().map(|(k, x)| (k.clone(), resolve(x, p, t))).collect()),
            v => v.clone(),
        }
    }
    let set = |v: Option<&Value>| match v {
        None => false,
        Some(Value::Boolean(b)) => *b,
        Some(Value::Dictionary(d)) => !d.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    match get(inp, "productTypeIdentifier").as_str() {
        "com.apple.product-type.bundle.unit-test" if !set(inp.get("supportsEntitlements")) && !set(inp.get("productTypeEntitlements")) && !set(inp.get("projectEntitlements")) => {
            ans.insert("simulatedEntitlements".into(), Value::Dictionary(Default::default()));
        }
        "com.apple.product-type.bundle.ui-testing" => {
            let ent: plist::Dictionary = sim.into_iter().filter(|(k, _)| k != "com.apple.security.get-task-allow").collect();
            ans.insert("simulatedEntitlements".into(), resolve(&Value::Dictionary(ent), &prefix, &team));
        }
        _ => {}
    }
    ans
}

/// `x86sim tool xcode-provisioning` (sweetpad's SWEETPAD_PROVISIONING while the stand-in builds): sweetpad's
/// provisioning tool ($X86SIM_PROVISIONING_REAL) answers, this adjusts it to Xcode's. $X86SIM_PROVISIONING_LOG: each
/// call's arguments, input and both answers as one JSON line
#[cfg(unix)]
pub fn provisioning_main(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    let Some(real) = env("X86SIM_PROVISIONING_REAL") else {
        eprintln!("xcode-provisioning: no X86SIM_PROVISIONING_REAL");
        return Ok(127);
    };
    let mut data = vec![];
    if unsafe { libc::isatty(0) } == 0 {
        std::io::stdin().read_to_end(&mut data)?;
    }
    let mut child = Command::new(&real).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().with_context(|| real.clone())?;
    let mut si = child.stdin.take().unwrap();
    let feed = data.clone();
    let writer = std::thread::spawn(move || si.write_all(&feed));
    let r = child.wait_with_output()?;
    let _ = writer.join();
    let rc = r.status.code().unwrap_or(1);
    let mut out = r.stdout.clone();
    if rc == 0 && env("X86SIM_PROVISIONING_AS_IS").as_deref() != Some("1") {
        if let (Ok(inp), Ok(ans)) = (plist::from_bytes::<plist::Dictionary>(&data), plist::from_bytes::<plist::Dictionary>(&r.stdout)) {
            out = super::xctestrun::plist_xml(&Value::Dictionary(xcode_answer(&inp, ans)));
        }
    }
    if let Some(log) = env("X86SIM_PROVISIONING_LOG") {
        let t = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let line = serde_json::json!({"argv": args, "stdin": t(&data), "sweetpad": t(&r.stdout), "stdout": t(&out), "stderr": t(&r.stderr), "rc": rc});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
        writeln!(f, "{line}")?;
    }
    std::io::stdout().write_all(&out)?;
    std::io::stderr().write_all(&r.stderr)?;
    Ok(rc)
}

// ------------------------------------------------------------------------------------------------ ld

/// `x86sim tool ld@swiftbuild`: ld for clang links that name no linker (-fuse-ld): a Darwin link goes to the SDK
/// bundle's ld64.lld, anything else to the system ld. Swift Build makes the stub binary of an embedded static
/// framework that way (clang -dynamiclib with no -mlinker-version), so clang passes the old -<os>_version_min flags,
/// which ld64.lld does not take: they become -platform_version
pub fn ld_main(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    const PLATFORM: [(&str, &str); 9] = [
        ("-ios_simulator_version_min", "ios-simulator"),
        ("-iphoneos_version_min", "ios"),
        ("-macosx_version_min", "macos"),
        ("-tvos_simulator_version_min", "tvos-simulator"),
        ("-tvos_version_min", "tvos"),
        ("-watchos_simulator_version_min", "watchos-simulator"),
        ("-watchos_version_min", "watchos"),
        ("-xros_simulator_version_min", "xros-simulator"),
        ("-xros_version_min", "xros"),
    ];
    let darwin = |a: &str| matches!(a, "-arch" | "-platform_version" | "-dylib" | "-syslibroot" | "-dynamic") || PLATFORM.iter().any(|p| p.0 == a);
    if !args.iter().any(|a| darwin(a)) {
        #[cfg(unix)]
        {
            let e = Command::new("/usr/bin/ld").arg0("ld").args(&args).exec();
            anyhow::bail!("/usr/bin/ld: {e}");
        }
        #[cfg(not(unix))]
        {
            let mut cmd = Command::new("ld");
            cmd.args(&args);
            return crate::platform::exec_replace(&mut cmd);
        }
    }
    let mut out = vec![];
    let mut have_pv = args.iter().any(|a| a == "-platform_version");
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let (Some((_, plat)), true) = (PLATFORM.iter().find(|p| p.0 == a), i + 1 < args.len()) {
            if !have_pv {
                let mut ver = args[i + 1].clone();
                // a version the stub got from a static archive (no LC_BUILD_VERSION): keep it loadable
                if ver.split('.').next().and_then(|m| m.parse::<u64>().ok()).unwrap_or(0) > 50 {
                    ver = "15.0".into();
                }
                out.extend(["-platform_version".to_string(), plat.to_string(), ver.clone(), ver]);
                have_pv = true;
            }
            i += 2;
            continue;
        }
        if a == "-sdk_version" && i + 1 < args.len() {
            i += 2;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    let bundle = env("DARWIN_SDK_BUNDLE").or_else(|| env("SWEETPAD_DARWIN_SDK")).map(PathBuf::from).unwrap_or_else(|| crate::dev::home().join(".config/swiftpm/swift-sdks/darwin.artifactbundle"));
    let lld = bundle.join(format!("toolset/bin/ld64.lld{}", crate::platform::EXE_SUFFIX));
    #[cfg(unix)]
    {
        let e = Command::new(&lld).arg0("ld64.lld").args(&out).exec();
        anyhow::bail!("{}: {e}", lld.display())
    }
    #[cfg(not(unix))]
    {
        let mut cmd = Command::new(&lld);
        cmd.args(&out);
        crate::platform::exec_replace(&mut cmd)
    }
}

// ------------------------------------------------------------------------------------------------ Apple's tool lines

const LINKER_SIGNED: u32 = 0x20000;

/// The next program of this name on PATH after the tool lines' own dir
fn real_tool(name: &str, here: &Path) -> Option<PathBuf> {
    let here = std::fs::canonicalize(here).ok();
    let me = here.as_ref().map(|h| h.join(name));
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|d| !d.as_os_str().is_empty() && std::fs::canonicalize(d).ok() != here)
        .map(|d| d.join(name))
        .find(|p| crate::dev::xcrun::command_v(&p.to_string_lossy()).is_some() && std::fs::canonicalize(p).ok() != me)
}

fn log_line(tool: &str, msg: &str) {
    let now = crate::platform::now_secs();
    let tid = crate::platform::current_tid();
    #[cfg(unix)]
    eprintln!("{} {tool}[{}:{tid}] {msg}", crate::xctest::local_ms(now), std::process::id());
    #[cfg(not(unix))]
    eprintln!("{now:.3} {tool}[{}:{tid}] {msg}", std::process::id());
}

/// The Mach-O a code path names: the file, or a bundle's main executable
fn executable(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return path.is_file().then(|| path.to_path_buf());
    }
    for info in [path.join("Info.plist"), path.join("Contents/Info.plist")] {
        let Some(exe) = plist::from_file::<_, plist::Dictionary>(&info).ok().and_then(|d| d.get("CFBundleExecutable")?.as_string().map(String::from)) else { continue };
        if let Some(p) = [path.join(&exe), path.join("Contents/MacOS").join(&exe)].into_iter().find(|p| p.is_file()) {
            return Some(p);
        }
    }
    None
}

/// The CodeDirectory flags of a Mach-O's signature (its first slice), None when it has none
fn signature_flags(path: &Path) -> Option<u32> {
    let d = std::fs::read(path).ok()?;
    let be = |o: usize| d.get(o..o + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    let off = if Fat::parse(&d).is_some() { be(16)? as usize } else { 0 };
    let img = d.get(off..)?;
    if le32(img, 0)? != MH_MAGIC_64 {
        return None;
    }
    // a walk cut short finds no signature
    for c in LoadCommands::new(img)? {
        if c.cmd == 0x1d {
            let sig = off + le32(img, c.off + 8)? as usize;
            if be(sig)? != 0xfade0cc0 {
                return None;
            }
            for i in 0..be(sig + 8)? as usize {
                let boff = be(sig + 12 + 8 * i + 4)? as usize;
                if be(sig + boff)? == 0xfade0c02 {
                    return be(sig + boff + 12);
                }
            }
            return None;
        }
    }
    None
}

/// `x86sim tool codesign@lines` / appintentsmetadataprocessor / appintentsnltrainingprocessor: the lines Apple's build
/// tools print around sweetpad's stand-ins (the next program of that name on PATH), so a task's output in Xcode's
/// build log is what Xcode 27.2 shows: codesign's "<path>: replacing existing signature" for code signed by other than
/// the linker; the App Intents processors' os_log lines (metadata extraction skipped without AppIntents.framework, no
/// App Shortcuts found)
pub fn tool_lines_main(tool: &str, argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    let here = tools::dirs(Place::Shims("apple-tool-lines"))[0].clone();
    let Some(exe) = real_tool(tool, &here) else {
        eprintln!("{tool}: no {tool} on PATH after {}", here.display());
        return Ok(127);
    };
    let opt = |n: &str| args.iter().position(|a| a == n).and_then(|i| args.get(i + 1));
    let mut before = vec![];
    match tool {
        "codesign" if args.iter().any(|a| a == "--sign" || a == "-s") => {
            for a in args.iter().filter(|a| !a.starts_with('-') && Path::new(a).exists()) {
                if executable(Path::new(a)).and_then(|m| signature_flags(&m)).is_some_and(|f| f & LINKER_SIGNED == 0) {
                    before.push(format!("{a}: replacing existing signature"));
                }
            }
        }
        "appintentsmetadataprocessor" => {
            log_line(tool, "Starting App Intents metadata extraction");
            let links = opt("--binary-file").and_then(|b| std::fs::read(b).ok()).is_some_and(|b| b.windows(32).any(|w| w == b"/AppIntents.framework/AppIntents"));
            if !links {
                log_line(tool, "warning: Metadata extraction skipped, no AppIntents.framework dependency found");
            }
        }
        "appintentsnltrainingprocessor" => {
            log_line(tool, "Parsing options for appintentsnltrainingprocessor");
            log_line(tool, "Starting AppIntents SSU YAML Generation");
            fn any_file(d: &Path) -> bool {
                std::fs::read_dir(d).into_iter().flatten().flatten().any(|e| {
                    let p = e.path();
                    if p.is_dir() {
                        any_file(&p)
                    } else {
                        std::fs::read(&p).is_ok_and(|b| b.windows(11).any(|w| w == b"AppShortcut"))
                    }
                })
            }
            if !opt("--extracted-metadata-path").is_some_and(|m| any_file(Path::new(m))) {
                log_line(tool, "No AppShortcuts found - Skipping.");
            }
        }
        _ => {}
    }
    let rc = Command::new(&exe).args(&args).status()?.code().unwrap_or(1);
    if rc == 0 {
        before.iter().for_each(|l| eprintln!("{l}"));
    }
    Ok(rc)
}

pub fn codesign_lines(a: Vec<OsString>) -> Result<i32> {
    tool_lines_main("codesign", a)
}

/// `x86sim tool actool@lines`: delegates directly to our patched Linux `actool` (`$XTOOL_ACTOOL`, `$ACTOOL_BIN`,
/// `sdk::actool_bin()`, or SDK `Developer/usr/bin/actool`), bypassing SweetPad's stale cached `actool` (#55).
pub fn actool_lines(argv: Vec<OsString>) -> Result<i32> {
    let here = tools::dirs(Place::Shims("apple-tool-lines"))[0].clone();
    let exe = resolve_patched_actool().or_else(|| {
        let sdk = env("SWEETPAD_DARWIN_SDK")
            .or_else(|| env("DARWIN_SDK_BUNDLE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::dev::xdg("XDG_CONFIG_HOME", ".config").join("swiftpm/swift-sdks/darwin.artifactbundle"));
        for plat in ["iPhoneSimulator.platform", "iPhoneOS.platform", "MacOSX.platform"] {
            let p = sdk.join("Developer/Platforms").join(plat).join("Developer/usr/bin/actool");
            if p.is_file() {
                return Some(p);
            }
        }
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|d| d != &here && !d.to_string_lossy().contains("SweetPad/Tools/"))
            .map(|d| d.join("actool"))
            .find(|p| p.is_file())
    });
    let Some(exe) = exe else {
        eprintln!("actool: no actool found on PATH or in Darwin SDK");
        return Ok(127);
    };
    let mut cmd = Command::new(&exe);
    cmd.args(&argv);
    crate::platform::exec_replace(&mut cmd)
}

pub fn metadata_lines(a: Vec<OsString>) -> Result<i32> {
    tool_lines_main("appintentsmetadataprocessor", a)
}

pub fn nltraining_lines(a: Vec<OsString>) -> Result<i32> {
    tool_lines_main("appintentsnltrainingprocessor", a)
}

/// `x86sim tool exutil`: minimal Linux stand-in for Xcode's ExtensionKit `exutil generate-appextension-plist`.
/// Emits a valid empty XML partial Info.plist at `--output <path>` so `ProcessInfoPlistFile` preserves the target's
/// source `EXAppExtensionAttributes` verbatim without overwriting sub-keys.
pub fn exutil_main(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    if args.iter().any(|a| a == "--version" || a == "-v") {
        println!("exutil 1.0 (x86sim)");
        return Ok(0);
    }
    let mut out: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if (args[i] == "--output" || args[i] == "-o") && i + 1 < args.len() {
            out = Some(args[i + 1].clone());
            i += 2;
        } else if let Some(v) = args[i].strip_prefix("--output=") {
            out = Some(v.to_string());
            i += 1;
        } else {
            i += 1;
        }
    }
    let Some(out_path) = out else {
        eprintln!("exutil: missing --output path");
        return Ok(2);
    };
    let path = Path::new(&out_path);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Value::Dictionary(plist::Dictionary::new()).to_file_xml(path)?;
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ xcode-select

/// The Developer dir `xcode-select -p` answers (made on its first call)
pub fn developer_dir() -> PathBuf {
    crate::dev::xdg("XDG_CACHE_HOME", ".cache").join("omarchy-apple-dev/Developer")
}

/// `x86sim tool xcode-select`: for build scripts that ask where Xcode is (-p) and then use $DEVELOPER_DIR/usr/bin/
/// xcodebuild or $DEVELOPER_DIR/Platforms/...: a Developer dir of the Darwin SDK bundle's Platforms and Toolchains and
/// the xcodebuild / xcode-select wrappers, in ~/.cache/omarchy-apple-dev/Developer. $DEVELOPER_DIR wins when it has a
/// usr/bin/xcodebuild, as on a Mac
pub fn xcode_select_main(argv: Vec<OsString>) -> Result<i32> {
    let args = strings(argv);
    match args.first().map(String::as_str).unwrap_or("") {
        "-p" | "--print-path" | "-print-path" => {
            if let Some(d) = env("DEVELOPER_DIR").filter(|d| crate::dev::xcrun::command_v(&format!("{d}/usr/bin/xcodebuild")).is_some()) {
                println!("{d}");
                return Ok(0);
            }
            let b = env("SWEETPAD_DARWIN_SDK")
                .or_else(|| env("DARWIN_SDK_BUNDLE"))
                .map(PathBuf::from)
                .unwrap_or_else(|| crate::dev::xdg("XDG_CONFIG_HOME", ".config").join("swiftpm/swift-sdks/darwin.artifactbundle"));
            let d = developer_dir();
            std::fs::create_dir_all(d.join("usr/bin"))?;
            for (src, dst) in [(b.join("Developer/Platforms"), d.join("Platforms")), (b.join("Developer/Toolchains"), d.join("Toolchains"))] {
                let _ = std::fs::remove_file(&dst);
                let _ = std::fs::remove_dir_all(&dst);
                crate::platform::symlink_auto(&src, &dst)?;
            }
            for t in ["xcodebuild", "xcode-select"] {
                tools::write_wrapper(&d.join("usr/bin"), t)?;
            }
            println!("{}", d.display());
        }
        "-v" | "--version" | "-version" => println!("xcode-select version 2409 (Linux)"),
        "-h" | "--help" | "" => println!("usage: xcode-select -p | --version (Linux: Xcode is the darwin SDK bundle)"),
        x => {
            eprintln!("xcode-select: {x} is not supported on Linux (Xcode is the darwin SDK bundle)");
            return Ok(1);
        }
    }
    Ok(0)
}

// ------------------------------------------------------------------------------------------------ fastlane

/// `x86sim tool fastlane`: the fastlane next on PATH (gem install fastlane), with tools/dev/fastlane/linux.rb loaded so
/// it takes the stand-in as its Xcode. With Bundler: RUBYOPT="-r<x86Sim>/tools/dev/fastlane/linux.rb" bundle exec
/// fastlane ... (and x86Sim's dev bin dir first on PATH)
pub fn fastlane_main(argv: Vec<OsString>) -> Result<i32> {
    let rb = crate::dev::assets().join("fastlane/linux.rb");
    let opt = format!("-r{}{}", rb.display(), env("RUBYOPT").map(|o| format!(" {o}")).unwrap_or_default());
    let bin = tools::dirs(Place::Bin)[0].clone();
    for t in ["xcodebuild", "xcrun", "xcode-select", "fastlane"] {
        tools::write_wrapper(&bin, t)?;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    // (the real one: not a wrapper of this tool, in x86Sim's bin dir or a test's own)
    let wrapper = |p: &Path| std::fs::read_to_string(p).is_ok_and(|s| s.starts_with("#!/bin/sh\nexec ") && s.trim_end().ends_with(" tool fastlane \"$@\""));
    let fl = std::env::split_paths(&path).map(|d| d.join("fastlane")).find(|p| crate::dev::xcrun::command_v(&p.to_string_lossy()).is_some() && !wrapper(p));
    let Some(fl) = fl else {
        eprintln!("fastlane: not installed (gem install fastlane)");
        return Ok(127);
    };
    let new_path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)))?;
    let mut cmd = Command::new(&fl);
    cmd.args(&argv)
        .env("RUBYOPT", opt)
        .env("PATH", new_path)
        .env("FASTLANE_SKIP_UPDATE_CHECK", env("FASTLANE_SKIP_UPDATE_CHECK").unwrap_or("1".into()));
    crate::platform::exec_replace(&mut cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioning_like_xcode() {
        let d = |kv: &[(&str, Value)]| kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<plist::Dictionary>();
        let sim = Value::Dictionary(d(&[("application-identifier", "$(AppIdentifierPrefix)com.x".into()), ("com.apple.security.get-task-allow", true.into())]));
        let ans = d(&[("simulatedEntitlements", sim), ("appIdentifierPrefix", "T.".into())]);
        let ui = xcode_answer(&d(&[("signingCertificateIdentifier", "-".into()), ("productTypeIdentifier", "com.apple.product-type.bundle.ui-testing".into())]), ans.clone());
        assert_eq!(ui["simulatedEntitlements"], Value::Dictionary(d(&[("application-identifier", "T.com.x".into())])));
        let unit = xcode_answer(&d(&[("signingCertificateIdentifier", "-".into()), ("productTypeIdentifier", "com.apple.product-type.bundle.unit-test".into())]), ans.clone());
        assert_eq!(unit["simulatedEntitlements"], Value::Dictionary(Default::default()));
        let signed = xcode_answer(&d(&[("signingCertificateIdentifier", "ABC".into())]), ans.clone());
        assert_eq!(signed, ans);
    }

    #[test]
    fn exutil_writes_empty_partial_plist() {
        let dir = std::env::temp_dir().join(format!("x86sim-exutil-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("nested/BackgroundUploadExtension-appextension-generated-info.plist");
        let args = vec![
            OsString::from("generate-appextension-plist"),
            OsString::from("--module-name"),
            OsString::from("BackgroundUploadExtension"),
            OsString::from("--output"),
            out.as_os_str().to_os_string(),
            OsString::from("Foo.swiftconstvalues"),
        ];
        assert_eq!(exutil_main(args).unwrap(), 0);
        let val = Value::from_file(&out).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(val, Value::Dictionary(plist::Dictionary::new()));
    }

    #[cfg(unix)]
    #[test]
    fn replaces_sweetpad_cached_actool_symlink_atomically() {
        let dir = std::env::temp_dir().join(format!("x86sim-actool-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tools_dir = dir.join("DerivedData/Build/Intermediates.noindex/SweetPad/Tools/3431e045868cd24b");
        std::fs::create_dir_all(&tools_dir).unwrap();
        let fake_sweetpad = dir.join("sweetpad");
        std::fs::write(&fake_sweetpad, b"original-sweetpad-binary").unwrap();
        std::os::unix::fs::symlink(&fake_sweetpad, tools_dir.join("actool")).unwrap();
        let fake_patched = dir.join("patched-actool");
        std::fs::write(&fake_patched, b"patched-actool-binary").unwrap();

        assert!(replace_sweetpad_cached_actool(&tools_dir, &fake_patched));
        assert_eq!(
            std::fs::read(tools_dir.join("actool")).unwrap(),
            format!("#!/bin/sh\nexec '{}' \"$@\"\n", fake_patched.display()).into_bytes()
        );
        assert_eq!(std::fs::read(&fake_sweetpad).unwrap(), b"original-sweetpad-binary");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn replaces_sweetpad_cached_strip_and_falls_back_on_unsupported_load_command() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("x86sim-strip-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tools_dir = dir.join("DerivedData/Build/Intermediates.noindex/SweetPad/Tools/3632f8cded8ad021");
        std::fs::create_dir_all(&tools_dir).unwrap();
        let fake_sweetpad = dir.join("sweetpad-tools");
        std::fs::write(
            &fake_sweetpad,
            "#!/bin/sh\n\
if [ \"$(basename \"$0\")\" != \"strip\" ]; then echo \"bad argv0: $0\" >&2; exit 2; fi\n\
for a in \"$@\"; do\n\
  case \"$a\" in\n\
    *bad_load_cmd*) echo 'strip: llvm-strip: error: unsupported load command (cmd=0x36)' >&2; exit 1 ;;\n\
    *missing_file*) echo 'strip: llvm-strip: error: no such file' >&2; exit 1 ;;\n\
  esac\n\
done\n\
exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sweetpad, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&fake_sweetpad, tools_dir.join("strip")).unwrap();

        assert!(replace_sweetpad_cached_strip(&tools_dir));
        // Idempotent on second call.
        assert!(replace_sweetpad_cached_strip(&tools_dir));

        let input = dir.join("bad_load_cmd.bin");
        let output = dir.join("out.bin");
        std::fs::write(&input, b"fake-macho-with-lc-atom-info").unwrap();

        // Works even under `env -i` (empty environment).
        let out = Command::new(tools_dir.join("strip"))
            .env_clear()
            .args(["-D", "-S", "-no_atom_info"])
            .arg(&input)
            .arg("-o")
            .arg(&output)
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read(&output).unwrap(), b"fake-macho-with-lc-atom-info");

        // Real errors (not unsupported load command) still propagate failure + stderr.
        let fail = Command::new(tools_dir.join("strip"))
            .env_clear()
            .args(["-S", "missing_file.bin", "-o"])
            .arg(dir.join("never.bin"))
            .output()
            .unwrap();
        assert!(!fail.status.success());
        assert!(String::from_utf8_lossy(&fail.stderr).contains("no such file"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
