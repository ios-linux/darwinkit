//! Apple's own xcresulttool on Linux, with no Mac (x86sim xcresulttool, the stand-in's xcrun xcresulttool, the parity
//! suite's reader). Xcode 27.2's xcresulttool is a standalone arm64 Swift program linking only system libraries every
//! simulator runtime has, so it runs in an x86Sim device once a local copy is told it is a simulator program:
//! - taken from the user's Xcode.xip at setup (`x86sim dev setup sdk --xip`: the step after the SDK, mandatory), in the
//!   same read of the archive as Apple's simulator parts (applesim.rs), never committed
//! - LC_BUILD_VERSION: macOS -> the device's simulator platform; system framework install names in the simulator's
//!   flat layout (Foundation.framework/Versions/C/Foundation -> Foundation.framework/Foundation)
//! - the macOS-only Swift runtime entry point it imports (_stdlib_isOSVersionAtLeastOrVariantVersion) looked up flat,
//!   from a small shim (host/xcrt, prebuilt per platform); on tvOS / watchOS also the volume's "available capacity for important usage"
//!   (API_UNAVAILABLE there, so dyld refused the tool)
//! - a batch runner (host/xcrt, prebuilt): one spawn into the device runs many calls, several at once
//!
//! Its output equals the Mac's byte for byte. The tools live in $XDG_DATA_HOME/x86sim/xcrt (stamp.json: the Xcode build
//! they came from; check says stale when the Darwin SDK's Xcode differs). They run in a booted device: $X86SIM_XCRT_PHONE,
//! the one `x86sim --phone` names, else the first one running. Xcode's logic-test agents (xctest) come along.
use super::{dv, PLATFORMS};
use crate::macho::{arm64_slice, u32le, Fat, MH_MAGIC_64};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const TOOL: &str = "xcresulttool";
const TOOL_MEMBER: &str = "Contents/Developer/usr/bin/xcresulttool";
const AGENT: &str = "Developer/Library/Xcode/Agents/xctest";
const FLAT: &str = "_$ss042_stdlib_isOSVersionAtLeastOrVariantVersiondE0yBi1_Bw_BwBwBwBwBwtF";
/// tvOS / watchOS: imports their runtimes do not export, looked up flat from the shim
const NO_IMPORTANT_USAGE: [&str; 2] = ["_$s10Foundation17URLResourceValuesV40volumeAvailableCapacityForImportantUsages5Int64VSgvg", "_NSURLVolumeAvailableCapacityForImportantUsageKey"];
/// a setup older than this is redone, as a new Xcode's is
const PATCH: i64 = 2;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

pub fn tools_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".local/share")).join("x86sim/xcrt")
}

/// The Xcode build the Darwin SDK was made from (its version.plist)
fn sdk_xcode_build() -> Option<String> {
    let home = home();
    let config = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    for base in [config, home] {
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with("swiftpm") && !n.starts_with('.') {
                let v = e.path().join("swift-sdks/darwin.artifactbundle/version.plist");
                if let Some(b) = plist::Value::from_file(&v).ok().and_then(|p| p.into_dictionary()?.get("ProductBuildVersion")?.as_string().map(String::from)) {
                    return Some(b);
                }
            }
        }
    }
    None
}

/// An arm64 macOS Mach-O made a simulator program: its platform, flat-layout framework install names, and `flat`
/// imports looked up in any image (two-level namespace dropped for them)
pub fn retarget(src: &Path, dst: &Path, platform: &str, flat: &[&str]) -> Result<()> {
    let mut b = std::fs::read(src).with_context(|| src.display().to_string())?;
    if let Some((off, size)) = arm64_slice(&b).filter(|_| Fat::parse(&b).is_some()) {
        b = b[off..off + size].to_vec();
    }
    anyhow::ensure!(b.len() > 32 && u32le(&b, 0) == MH_MAGIC_64, "xcrt: {} is not an arm64 Mach-O", src.display());
    let pid = match platform {
        "tvos" => 8,
        "watchos" => 9,
        "xros" => 12,
        _ => 7,
    };
    let fw = regex_lite::Regex::new(r"^(/System/Library/(?:Private)?Frameworks/([^/]+)\.framework)/Versions/[A-Z]/([^/]+)$").unwrap();
    let mut p = 32;
    for _ in 0..u32le(&b, 16) {
        let (cmd, size) = (u32le(&b, p), u32le(&b, p + 4) as usize);
        match cmd {
            0x32 => {
                // LC_BUILD_VERSION: the simulator platform, minos / sdk 27.0 / 27.2
                b[p + 8..p + 12].copy_from_slice(&(pid as u32).to_le_bytes());
                b[p + 12..p + 16].copy_from_slice(&(27u32 << 16).to_le_bytes());
                b[p + 16..p + 20].copy_from_slice(&((27u32 << 16) | (2 << 8)).to_le_bytes());
            }
            0xc | 0x80000018 | 0x8000001f | 0x80000023 => {
                let noff = u32le(&b, p + 8) as usize;
                let raw = b[p + noff..p + size].to_vec();
                let name = String::from_utf8_lossy(raw.split(|c| *c == 0).next().unwrap_or(&[])).into_owned();
                if let Some(c) = fw.captures(&name).filter(|c| c[2] == c[3]) {
                    let new = format!("{}/{}", &c[1], &c[2]);
                    let mut nb = new.into_bytes();
                    nb.resize(raw.len(), 0);
                    b[p + noff..p + size].copy_from_slice(&nb);
                }
            }
            0x80000034 if !flat.is_empty() => {
                // LC_DYLD_CHAINED_FIXUPS: these imports looked up flat (library ordinal -2)
                let h = u32le(&b, p + 8) as usize;
                let (imports, symbols, count, fmt) = (u32le(&b, h + 8) as usize, u32le(&b, h + 12) as usize, u32le(&b, h + 16) as usize, u32le(&b, h + 20));
                let width = match fmt {
                    1 => 4,
                    2 => 8,
                    _ => 16,
                };
                for k in 0..count {
                    let e = h + imports + k * width;
                    let (v, nameoff) = if fmt == 3 {
                        let v = crate::macho::u64le(&b, e);
                        (v, (v >> 32) as usize)
                    } else {
                        let v = u32le(&b, e) as u64;
                        (v, (v >> 9) as usize)
                    };
                    let s = h + symbols + nameoff;
                    let end = b[s..].iter().position(|c| *c == 0).map_or(b.len(), |x| s + x);
                    if flat.iter().any(|f| f.as_bytes() == &b[s..end]) {
                        if fmt == 3 {
                            b[e..e + 8].copy_from_slice(&((v & !0xffff) | 0xfffe).to_le_bytes());
                        } else {
                            b[e..e + 4].copy_from_slice(&(((v & !0xff) | 0xfe) as u32).to_le_bytes());
                        }
                    }
                }
            }
            _ => {}
        }
        p += size;
    }
    std::fs::write(dst, &b)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// host/xcrt: the shim's and batch's sources and, per platform, the binaries built from them (arm64[-<platform>]/)
fn src_dir() -> PathBuf {
    crate::aot::repo_root().join("host/xcrt")
}

/// The hash of host/xcrt's sources (its files, sorted), as build/mac-build-arm64-shims.sh xcrt writes it to xcrt.src
fn src_hash() -> Option<String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(src_dir()).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    super::targets::sha_files(&files, b"")
}

/// The shim and batch for a platform into `dir` (libxcrtshim-<p>.dylib, batch-<p>): the prebuilt ones (a release has
/// no toolchain to build them, issue #184) when built from these sources, else built here (a checkout that changed them)
fn shim_and_batch(platform: &str, dir: &Path) -> Result<()> {
    let (shim, batch) = (dir.join(format!("libxcrtshim-{platform}.dylib")), dir.join(format!("batch-{platform}")));
    let pre = src_dir().join(if platform == "ios" { "arm64".to_string() } else { format!("arm64-{platform}") });
    if src_hash().is_some_and(|h| std::fs::read_to_string(pre.join("xcrt.src")).is_ok_and(|s| s.trim() == h)) {
        std::fs::copy(pre.join("libxcrtshim.dylib"), &shim)?;
        std::fs::copy(pre.join("batch"), &batch)?;
        return Ok(());
    }
    let flags = if matches!(platform, "tvos" | "watchos") { "-DXCRT_NO_IMPORTANT_USAGE -framework CoreFoundation" } else { "" };
    compile_c("xcrtshim.c", &shim, platform, true, flags)?;
    compile_c("batch.c", &batch, platform, false, "")
}

/// A C file of host/xcrt built for a simulator platform with the Linux toolchain (build/linux-env.sh's xcrun clang)
fn compile_c(src: &str, out: &Path, platform: &str, dylib: bool, flags: &str) -> Result<()> {
    let p = super::platform(platform);
    let triple = format!("arm64-apple-{}27.0-simulator", p.triple.split('-').nth(2).unwrap_or("ios"));
    let root = crate::aot::repo_root();
    let env = root.join("build/linux-env.sh");
    anyhow::ensure!(env.is_file(), "xcrt: host/xcrt's prebuilt {platform} binaries are not from its sources, and there is no {} to build {src} (a source checkout's)", env.display());
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
    let opts = if dylib { format!("-dynamiclib -install_name /usr/lib/libxcrtshim.dylib {flags}") } else { flags.to_string() };
    let cmd = format!(". {} >/dev/null && xcrun -sdk {} clang -target {triple} -O1 {opts} -o {} {}", q(&env), p.sdk, q(out), q(&src_dir().join(src)));
    let o = std::process::Command::new("bash").args(["-c", &cmd]).env("X86SIM_ROOT", &root).output()?;
    if !o.status.success() || !out.exists() {
        let e = String::from_utf8_lossy(&o.stderr);
        bail!("xcrt: building {} failed:\n{}", out.display(), &e[e.len().saturating_sub(2000)..]);
    }
    Ok(())
}

fn agent_name(platform: &str) -> String {
    format!("agent-xctest-{platform}")
}

/// Extracts xcresulttool and Xcode's xctest agents from Xcode.xip (with Apple's simulator parts, one read of the
/// archive) and patches the tool for every simulator platform into tools_dir(); stamp.json
pub fn setup(xip: &Path, say_: &mut dyn FnMut(&str)) -> Result<()> {
    let d = tools_dir();
    let tmp = PathBuf::from(format!("{}.new", d.display()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let mut members = vec![(TOOL_MEMBER.to_string(), tmp.join(format!("{TOOL}.orig"))), ("Contents/version.plist".to_string(), tmp.join("version.plist.orig"))];
    for p in &PLATFORMS {
        members.push((format!("Contents/Developer/Platforms/{}.platform/{AGENT}", p.name), tmp.join(agent_name(p.id))));
    }
    crate::applesim::extract(xip, &members, say_)?;
    use std::os::unix::fs::PermissionsExt;
    for (_, f) in &members {
        anyhow::ensure!(f.is_file(), "xcrt: {} not in {}", super::file_name(f), xip.display());
    }
    for p in &PLATFORMS {
        std::fs::set_permissions(tmp.join(agent_name(p.id)), std::fs::Permissions::from_mode(0o755))?;
    }
    let ver = plist::Value::from_file(tmp.join("version.plist.orig"))?.into_dictionary().unwrap_or_default();
    let vs = |k: &str| ver.get(k).and_then(|v| v.as_string()).unwrap_or("").to_string();
    for p in &PLATFORMS {
        let no_usage = matches!(p.id, "tvos" | "watchos");
        let mut flat = vec![FLAT];
        if no_usage {
            flat.extend(NO_IMPORTANT_USAGE);
        }
        retarget(&tmp.join(format!("{TOOL}.orig")), &tmp.join(format!("{TOOL}-{}", p.id)), p.id, &flat)?;
        shim_and_batch(p.id, &tmp)?;
    }
    for e in std::fs::read_dir(&tmp)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".orig") {
            std::fs::remove_file(e.path())?;
        }
    }
    let stamp = json!({"xcode": vs("CFBundleShortVersionString"), "build": vs("ProductBuildVersion"), "xip": super::file_name(xip), "patch": PATCH, "tools": [TOOL],
        "platforms": PLATFORMS.iter().map(|p| p.id).collect::<Vec<_>>(), "agents": PLATFORMS.iter().map(|p| agent_name(p.id)).collect::<Vec<_>>()});
    std::fs::write(tmp.join("stamp.json"), serde_json::to_string_pretty(&stamp)?)?;
    let _ = std::fs::remove_dir_all(&d);
    std::fs::rename(&tmp, &d)?;
    say_(&format!("Apple's {TOOL} and xctest agents (Xcode {} {}) ready in {}", vs("CFBundleShortVersionString"), vs("ProductBuildVersion"), d.display()));
    Ok(())
}

/// (ok, detail): the tool (and the agents) there for every platform, from the SDK's Xcode
pub fn check(agents: bool) -> (bool, String) {
    let d = tools_dir();
    let Some(st) = std::fs::read(d.join("stamp.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return (false, "missing: x86sim dev setup sdk --xip Xcode.xip (Apple's xcresulttool comes from it)".into());
    };
    let missing: Vec<String> = PLATFORMS.iter().flat_map(|p| std::iter::once(format!("{TOOL}-{}", p.id)).chain(agents.then(|| agent_name(p.id)))).filter(|n| !d.join(n).exists()).collect();
    if !missing.is_empty() {
        return (false, format!("incomplete ({}): x86sim dev setup sdk --xip Xcode.xip", missing.iter().take(3).cloned().collect::<Vec<_>>().join(", ")));
    }
    if st["patch"].as_i64().unwrap_or(1) < PATCH {
        return (false, "stale (an older x86Sim's patching): x86sim dev setup sdk --xip Xcode.xip".into());
    }
    let build = st["build"].as_str().unwrap_or("");
    if let Some(sdk) = sdk_xcode_build().filter(|s| s != build) {
        return (false, format!("stale: from Xcode {build}, the SDK is from {sdk}: x86sim dev setup sdk --xip Xcode.xip"));
    }
    let tools: Vec<&str> = st["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    (true, format!("Xcode {} ({build}): {}", st["xcode"].as_str().unwrap_or(""), tools.join(", ")))
}

/// Xcode's xctest agent for a simulator platform (from the setup)
pub fn agent(platform: &str) -> Option<PathBuf> {
    Some(tools_dir().join(agent_name(platform))).filter(|p| p.is_file())
}

/// xcresulttool in a device: many(argument lists) -> [(status, stdout, stderr)]
pub struct Device {
    dev: PathBuf,
    tool: PathBuf,
    shim: PathBuf,
    batch: PathBuf,
    jobs: usize,
}

const PATH_OPTS: [&str; 4] = ["--path", "--output-path", "--baseline-path", "--result-bundle-path"];

impl Device {
    pub fn new(dev: &Path, platform: &str, jobs: usize) -> Result<Device> {
        let (ok, detail) = check(false);
        if !ok {
            bail!("xcrt: Apple's xcresulttool is {detail}");
        }
        let d = tools_dir();
        Ok(Device { dev: dev.into(), tool: d.join(format!("{TOOL}-{platform}")), shim: d.join(format!("libxcrtshim-{platform}.dylib")), batch: d.join(format!("batch-{platform}")), jobs })
    }

    /// Linux paths (existing, or new in an existing directory; relative ones from here) as the device sees them: an
    /// option's path value, a bundle given alone (merge's / compare's)
    fn guest_args(args: &[String]) -> Vec<String> {
        args.iter()
            .enumerate()
            .map(|(k, a)| {
                let after_opt = k > 0 && PATH_OPTS.contains(&args[k - 1].as_str());
                let bundle = !a.starts_with('-') && a.trim_end_matches('/').ends_with(".xcresult");
                let abs = std::path::absolute(a).unwrap_or_else(|_| a.into());
                if (after_opt || bundle) && (Path::new(a).exists() || (after_opt && abs.parent().is_some_and(Path::is_dir))) {
                    dv(&abs)
                } else {
                    a.clone()
                }
            })
            .collect()
    }

    /// The tool's translations are saved once: every call saving them again cost ~1.5 s
    fn cached(&self) -> bool {
        let name = format!(".{}.bin", super::file_name(&self.tool));
        std::fs::read_dir(crate::aot::scratch())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("jc-"))
            .any(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten().any(|f| f.file_name().to_string_lossy().ends_with(&name)))
    }

    pub fn many(&self, cmds: &[Vec<String>]) -> Result<Vec<(i32, String, String)>> {
        if cmds.is_empty() {
            return Ok(vec![]);
        }
        let work = crate::aot::scratch().join(format!("xcrt-{}", crate::simctl::rand_hex(8)));
        std::fs::create_dir_all(&work)?;
        let r = (|| {
            let mut list = String::new();
            for a in cmds {
                let line = std::iter::once(dv(&self.tool)).chain(Self::guest_args(a)).collect::<Vec<_>>().join("\t");
                anyhow::ensure!(!line.contains('\n'), "xcrt: a newline in an argument");
                list += &line;
                list.push('\n');
            }
            std::fs::write(work.join("list"), list)?;
            let shim = dv(&self.shim);
            let mut env = Map::new();
            env.insert("DYLD_INSERT_LIBRARIES".into(), json!(shim));
            env.insert("X86SIM_A64_GENV_DYLD_INSERT_LIBRARIES".into(), json!(shim));
            if self.cached() {
                env.insert("X86SIM_A64_JITCACHE_AUTOSAVE".into(), json!("0"));
            }
            let dev = crate::simctl::Dev::new(&self.dev);
            let mut said = vec![];
            let args = vec![dv(work.join("list")), dv(&work), self.jobs.to_string()];
            crate::simctl::run_in_device(&dev, &dv(&self.batch), &args, &env, (3 * cmds.len()).max(300) as f64, &mut |b| said.extend_from_slice(b), &mut |_| {})?;
            let said = String::from_utf8_lossy(&said).into_owned();
            Ok((0..cmds.len())
                .map(|k| {
                    let rd = |ext: &str| std::fs::read(work.join(format!("{k}.{ext}"))).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
                    let rc = rd("rc");
                    // (the translator's own lines on the tool's stderr are not the tool's)
                    let err: String = super::actionlog::lines_keep(&rd("err").unwrap_or_default()).into_iter().filter(|l| !l.starts_with("arm64host: ")).collect();
                    let status = rc.as_deref().and_then(|r| r.trim().parse().ok()).unwrap_or(125);
                    (status, rd("out").unwrap_or_default(), if rc.is_some() { err } else { format!("xcrt: no status ({})", &said[said.len().saturating_sub(300)..]) })
                })
                .collect())
        })();
        let _ = std::fs::remove_dir_all(&work);
        r
    }
}

/// (device dir, platform) to run in: $X86SIM_XCRT_PHONE, `x86sim --phone`'s, else the first one running
pub fn running_device() -> Option<(PathBuf, String)> {
    let want = std::env::var("X86SIM_XCRT_PHONE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("X86SIM_PHONE_GIVEN").ok().filter(|v| !v.is_empty()).and_then(|_| std::env::var("X86SIM_DEVICE").ok()));
    let i = match want {
        Some(w) => crate::instance::pick(&w)?,
        None => crate::instance::list().into_iter().find(|i| crate::devlife::running(&i.dir))?,
    };
    Some((i.dir.clone(), super::device_platform(&i.dir).0))
}

/// `x86sim xcresulttool check --json`: is Apple's xcresulttool set up
#[derive(Debug, Default, serde::Serialize, schemars::JsonSchema)]
pub struct Check {
    pub schema: crate::json::Schema<1>,
    /// ok or missing
    pub state: String,
    pub detail: String,
}

/// `x86sim xcresulttool ARGS` (as xcrun xcresulttool), `setup --xip Xcode.xip`, `check [--json]`, and `_batch` for
/// tools: a JSON list of argument lists on stdin, [[status, stdout, stderr], ...] on stdout
pub fn main(a: Vec<String>) -> Result<i32> {
    match a.first().map(String::as_str) {
        Some("setup") => {
            let xip = (a.get(1).map(String::as_str) == Some("--xip")).then(|| a.get(2)).flatten().ok_or_else(|| crate::exit::fail(2, "usage: x86sim ctl xcrt setup --xip Xcode.xip"))?;
            setup(Path::new(xip), &mut |l| eprintln!("{l}"))?;
            Ok(0)
        }
        Some("check") => {
            let (ok, detail) = check(true);
            if a.iter().any(|x| x == "--json") {
                crate::json::print(&Check { state: if ok { "ok" } else { "missing" }.into(), detail, ..Default::default() })?;
            } else {
                println!("{detail}");
            }
            Ok(if ok { 0 } else { 1 })
        }
        Some("_batch") => {
            let (dev, plat) = running_device().ok_or_else(|| crate::exit::fail(1, "xcrt: no booted device"))?;
            let cmds: Vec<Vec<String>> = serde_json::from_reader(std::io::stdin())?;
            let jobs = std::env::var("XCRT_JOBS").ok().and_then(|j| j.parse().ok()).unwrap_or(6);
            let r = Device::new(&dev, &plat, jobs)?.many(&cmds)?;
            println!("{}", serde_json::to_string(&r)?);
            Ok(0)
        }
        _ => {
            let Some((dev, plat)) = running_device() else {
                eprintln!("x86sim xcresulttool: Apple's xcresulttool runs in a booted device: start one (x86sim boot, the launcher) or name it ($X86SIM_XCRT_PHONE)");
                return Ok(1);
            };
            let (rc, out, err) = Device::new(&dev, &plat, 1)?.many(&[a])?.remove(0);
            use std::io::Write;
            let _ = std::io::stdout().write_all(out.as_bytes());
            let _ = std::io::stderr().write_all(err.as_bytes());
            Ok(rc)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// issue #184: the shim and batch a release uses are prebuilt; a change to host/xcrt's sources needs them rebuilt
    /// (X86SIM_PLATFORM=<p> build/mac-build-arm64-shims.sh xcrt for each platform)
    #[test]
    fn prebuilt_shim_is_current() {
        let h = src_hash().expect("host/xcrt sources");
        for p in PLATFORMS {
            let pre = src_dir().join(if p.id == "ios" { "arm64".to_string() } else { format!("arm64-{}", p.id) });
            assert_eq!(std::fs::read_to_string(pre.join("xcrt.src")).unwrap_or_default().trim(), h, "{}: rebuild host/xcrt", p.id);
            assert!(pre.join("libxcrtshim.dylib").is_file() && pre.join("batch").is_file(), "{}", p.id);
        }
    }

    /// the installed (already patched) tool patched again is unchanged
    #[test]
    fn retarget_is_idempotent() {
        for p in ["ios", "tvos"] {
            let src = tools_dir().join(format!("{TOOL}-{p}"));
            if !src.exists() {
                return;
            }
            let dst = std::env::temp_dir().join(format!("xcrt-test-{p}-{}", std::process::id()));
            let mut flat = vec![FLAT];
            if p == "tvos" {
                flat.extend(NO_IMPORTANT_USAGE);
            }
            retarget(&src, &dst, p, &flat).unwrap();
            assert_eq!(std::fs::read(&src).unwrap(), std::fs::read(&dst).unwrap());
            let _ = std::fs::remove_file(&dst);
        }
    }
}
