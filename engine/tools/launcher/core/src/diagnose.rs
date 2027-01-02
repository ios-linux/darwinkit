//! simctl diagnose: x86Sim's and the devices' logs, crash reports, settings and state in one folder or archive, in
//! the layout of Apple's (Xcode 27.2's for an iOS 27.2 device; each file holds x86Sim's counterpart: its device set,
//! runtimes, host and logs), plus what a bug report on x86Sim needs. `gather` is also a failed test run's
//! simctl_diagnostics (xctest/writer.rs). Not here, nothing in x86Sim to gather: SharedWebCredentialsState.txt and
//! lsaw.csstoredump (CoreSimulator asks swcd / lsd through host-side SPI), dyld_cache_logs, simdiskimaged.log,
//! Simulator.log.
use crate::aot::repo_root;
use crate::devices::vkey;
use crate::exit::fail;
use crate::instance::Instance;
use crate::simctl::Dev;
use crate::simdevice::{describe, devices, find, Scan, State, RT_NAMES};
use anyhow::{Context, Result};
use plist::{Dictionary, Value as Pl};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const NOTICE: &str = "This collects x86Sim's own logs and the devices' logs, crash reports, settings and state into an archive for a
bug report. The files can hold personal information: your user name, file paths and names, app names and their logs,
network addresses. Look through it before you share it.
";

#[derive(Clone, Debug)]
pub struct Opts {
    /// seconds; None: no limit (-X)
    pub timeout: Option<f64>,
    pub output: Option<PathBuf>,
    pub archive: bool,
    pub all_logs: bool,
    pub data_containers: bool,
    pub udids: Vec<String>,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { timeout: Some(300.0), output: None, archive: true, all_logs: false, data_containers: false, udids: vec![] }
    }
}

/// The time left before the deadline (at least 1 s), a day without one
fn left(deadline: Option<Instant>) -> Duration {
    deadline.map_or(Duration::from_secs(86400), |d| d.saturating_duration_since(Instant::now()).max(Duration::from_secs(1)))
}

/// A command's output and errors, bounded by the time left
fn capture(cmd: &mut Command, deadline: Option<Instant>) -> Vec<u8> {
    match crate::devlife::run_within(cmd.current_dir(repo_root()), left(deadline)) {
        Ok(Some(o)) => [o.stdout, o.stderr].concat(),
        Ok(None) => b"\n(timed out)\n".to_vec(),
        Err(e) => format!("({e})\n").into_bytes(),
    }
}

/// Where the gathered files go
struct Sink<'a> {
    out: &'a Path,
    log: Option<&'a mut std::fs::File>,
}

impl Sink<'_> {
    fn put(&mut self, rel: &str, data: &[u8]) {
        let p = self.out.join(rel);
        let r = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::write(&p, data));
        self.note_err(&p, r);
    }

    fn file(&mut self, rel: &str, src: &Path) {
        let p = self.out.join(rel);
        let r = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::copy(src, &p).map(drop));
        self.note_err(src, r);
    }

    /// a file or a tree (symlinks kept, sockets and the like left out); missing ones skipped
    fn tree(&mut self, src: &Path, rel: &str) {
        let Ok(m) = std::fs::symlink_metadata(src) else { return };
        let dst = self.out.join(rel);
        let r = if m.is_symlink() {
            std::fs::create_dir_all(dst.parent().unwrap()).and_then(|_| std::os::unix::fs::symlink(std::fs::read_link(src)?, &dst))
        } else if m.is_dir() {
            let _ = std::fs::create_dir_all(&dst);
            for e in std::fs::read_dir(src).into_iter().flatten().flatten() {
                self.tree(&e.path(), &format!("{rel}/{}", e.file_name().to_string_lossy()));
            }
            Ok(())
        } else if m.is_file() {
            std::fs::create_dir_all(dst.parent().unwrap()).and_then(|_| std::fs::copy(src, &dst).map(drop))
        } else {
            Ok(())
        };
        self.note_err(src, r);
    }

    fn note_err(&mut self, p: &Path, r: std::io::Result<()>) {
        if let (Err(e), Some(l)) = (r, self.log.as_mut()) {
            let _ = writeln!(l, "copy {}: {e}", p.display());
        }
    }
}

/// Every regular file under `d` (relative path, path), sorted
pub(crate) fn files_under(d: &Path) -> Vec<(String, PathBuf)> {
    fn walk(base: &Path, d: &Path, out: &mut Vec<(String, PathBuf)>) {
        let mut es: Vec<_> = std::fs::read_dir(d).into_iter().flatten().flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                walk(base, &e.path(), out);
            } else if t.is_file() {
                out.push((e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned(), e.path()));
            }
        }
    }
    let mut v = vec![];
    walk(d, d, &mut v);
    v
}

/// A .logarchive's Info.plist (Apple's keys, read by `log show --archive`) from a device's timesync files: the
/// newest boot's UUID, its oldest and newest time references
fn logarchive_info(timesync: &Path) -> Option<Dictionary> {
    let le = |b: &[u8], o: usize, n: usize| b.get(o..o + n).map(|x| x.iter().rev().fold(0u64, |a, v| a << 8 | *v as u64));
    let mut boots: Vec<(String, Vec<(u64, i64)>)> = vec![];
    let mut names: Vec<_> = std::fs::read_dir(timesync).ok()?.flatten().map(|e| e.path()).collect();
    names.sort();
    for f in names {
        let b = std::fs::read(f).unwrap_or_default();
        let (mut i, mut cur) = (0, None);
        while i + 4 <= b.len() {
            if le(&b, i, 2) == Some(0xBBB0) {
                // a boot record: its UUID, its wall time
                let (Some(hs), Some(u), Some(wall)) = (le(&b, i + 2, 2), b.get(i + 8..i + 24), le(&b, i + 32, 8)) else { break };
                let u: String = u.iter().map(|x| format!("{x:02X}")).collect();
                let u = format!("{}-{}-{}-{}-{}", &u[..8], &u[8..12], &u[12..16], &u[16..20], &u[20..]);
                let k = boots.iter().position(|x| x.0 == u).unwrap_or_else(|| {
                    boots.push((u, vec![]));
                    boots.len() - 1
                });
                boots[k].1.push((0, wall as i64));
                cur = Some(k);
                i += if hs == 0 { 48 } else { hs as usize };
            } else if b[i..i + 4] == *b"Ts \0" {
                // a time sample: continuous and wall time
                if let Some(k) = cur {
                    let (Some(c), Some(w)) = (le(&b, i + 8, 8), le(&b, i + 16, 8)) else { break };
                    boots[k].1.push((c, w as i64));
                }
                i += 32;
            } else {
                i += 1;
            }
        }
    }
    let (u, mut ts) = boots.into_iter().max_by_key(|b| b.1.iter().map(|t| t.1).max())?;
    ts.sort_by_key(|t| t.1);
    let r = |t: (u64, i64)| Pl::Dictionary(Dictionary::from_iter([("ContinuousTime", Pl::from(t.0)), ("UUID", Pl::from(u.as_str())), ("WallTime", Pl::from(t.1))]));
    let mut d = Dictionary::new();
    d.insert("ArchiveIdentifier".into(), crate::rwi::uuid().into());
    d.insert("EndTimeRef".into(), r(*ts.last()?));
    d.insert("OSArchiveVersion".into(), 6.into());
    d.insert("OSLoggingSupportProject".into(), "libtrace-1966.40.15.0.2".into());
    d.insert("OSLoggingSupportVersion".into(), 1966.4.into());
    d.insert("SourceIdentifier".into(), crate::rwi::uuid().into());
    for k in ["HighVolume", "Live", "Persist", "Signpost", "Special"] {
        let mut m = Dictionary::from_iter([("OldestTimeRef", r(ts[0]))]);
        if k == "Special" {
            m.insert("TTL".into(), Pl::Dictionary(Dictionary::new()));
        }
        d.insert(format!("{k}Metadata"), Pl::Dictionary(m));
        if k != "Live" {
            d.insert(format!("{k}SizeLimit"), i64::MAX.into());
        }
    }
    d.sort_keys();
    Some(d)
}

fn plist_xml(d: Dictionary) -> Vec<u8> {
    let mut b = vec![];
    let _ = Pl::Dictionary(d).to_writer_xml(&mut b);
    b
}

/// system_profiler SPSoftwareDataType's text, of the machine x86Sim runs on
fn host_version() -> String {
    // SAFETY: uname fills the struct; its fields are NUL-terminated
    let mut un: libc::utsname = unsafe { std::mem::zeroed() };
    unsafe { libc::uname(&mut un) };
    let f = |x: &[libc::c_char]| unsafe { std::ffi::CStr::from_ptr(x.as_ptr()) }.to_string_lossy().into_owned();
    let u = (f(&un.sysname), f(&un.release), f(&un.nodename));
    let name =
        std::fs::read_to_string("/etc/os-release").ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim_matches('"').to_string())).unwrap_or_else(|| u.0.clone());
    let up = std::fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok()).map(|s| s as u64);
    let up = up.map_or(String::new(), |s| format!("{} days, {} hours, {} minutes", s / 86400, s % 86400 / 3600, s % 3600 / 60));
    format!(
        "Software:\n\n    System Software Overview:\n\n      System Version: {name} ({})\n      Kernel Version: {} {}\n      Computer Name: {}\n      Time since boot: {up}\n\n",
        u.1, u.0, u.1, u.2
    )
}

/// launchctl print's text of the host job running the device (Apple: user/<uid>/com.apple.CoreSimulator.SimDevice.
/// <UDID>): here the Linux process running its launchd_sim
fn host_launchd_state(d: &Instance) -> Option<String> {
    let want = format!("/Volumes/SystemRoot{}/data/var/run/launchd_bootstrap.plist", crate::devlife::realpath(&d.dir).display());
    let pid = std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let ok = std::fs::read_to_string(e.path().join("comm")).ok()?.trim() == "launchd_sim" && String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).ok()?).contains(&want);
        ok.then(|| e.file_name().to_string_lossy().into_owned())
    })?;
    let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?.split(|b| *b == 0).filter(|x| !x.is_empty()).map(|x| format!("\t\t{}", String::from_utf8_lossy(x))).collect();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let uid = unsafe { libc::getuid() };
    Some(format!(
        "user/{uid}/com.apple.CoreSimulator.SimDevice.{u} = {{\n\tstate = running\n\n\tprogram = {}\n\targuments = {{\n{}\n\t}}\n\n\tenvironment = {{\n\t\tXPC_SERVICE_NAME => com.apple.CoreSimulator.SimDevice.{u}\n\t}}\n\n\tdomain = user/{uid}\n\tpid = {pid}\n}}\n",
        exe.display(),
        argv.join("\n"),
        u = d.udid
    ))
}

/// simctl io enumerate's text: the device's main display (simfb's framebuffer)
fn io_enumerate(d: &Instance) -> String {
    let (Some(w), Some(h)) = (crate::simdevice::getenv(&d.dir, "SIMULATOR_MAINSCREEN_WIDTH"), crate::simdevice::getenv(&d.dir, "SIMULATOR_MAINSCREEN_HEIGHT")) else { return String::new() };
    format!(
        "Port:\n    UUID: {}\n    Class: Display\n    Port Identifier: com.apple.framebuffer.display\n    Power state: On\n    Display class: 0\n    Default width: {w}\n    Default height: {h}\n    Default pixel format: 'BGRA'\n",
        crate::mksimdevice::uuid5_url(format!("x86sim:display:{}", d.udid).as_bytes())
    )
}

fn rt_id(platform: &str, version: &str) -> String {
    let name = RT_NAMES.iter().find(|r| r.0 == platform).map_or("iOS", |r| r.1);
    format!("com.apple.CoreSimulator.SimRuntime.{name}-{}", version.replace('.', "-"))
}

/// CoreSimulator's device.plist of the device (its keys, Xcode 27.2)
fn device_plist(d: &Instance, st: State) -> Vec<u8> {
    let used = std::fs::metadata(d.dir.join("data")).and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now());
    let used = std::time::UNIX_EPOCH + Duration::from_secs(used.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs());
    let dtype: String = d.model.split(|c: char| !c.is_ascii_alphanumeric()).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    let version = d.ios.rsplit(' ').next().unwrap_or("");
    plist_xml(Dictionary::from_iter([
        ("UDID", Pl::from(d.udid.as_str())),
        ("deviceType", format!("com.apple.CoreSimulator.SimDeviceType.{dtype}").into()),
        ("isDeleted", false.into()),
        ("isEphemeral", false.into()),
        ("lastUsedAt", Pl::Date(used.into())),
        ("name", d.name.as_str().into()),
        ("runtime", rt_id(&d.platform, version).into()),
        ("runtimePolicy", "System".into()),
        ("state", (st as u8 as i64).into()),
    ]))
}

/// simctl runtime match list -v's text: each device SDK of the Darwin SDK bundle and the runtime its builds run on
/// here (the newest installed one of its platform)
fn runtime_match_list() -> String {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    let bundle = [&config, &home].iter().flat_map(|b| ["swiftpm/swift-sdks/darwin.artifactbundle", ".swiftpm/swift-sdks/darwin.artifactbundle"].map(|s| b.join(s))).find(|p| p.is_dir());
    let (mut known, mut evals) = (String::new(), vec![]);
    for (canon, pdir, plat, pid) in [
        ("appletvos", "AppleTVOS", "tvos", "com.apple.platform.appletvos"),
        ("iphoneos", "iPhoneOS", "ios", "com.apple.platform.iphoneos"),
        ("watchos", "WatchOS", "watchos", "com.apple.platform.watchos"),
        ("xros", "XROS", "xros", "com.apple.platform.xros"),
    ] {
        let Some(sdks) = bundle.as_ref().map(|b| b.join(format!("Developer/Platforms/{pdir}.platform/Developer/SDKs"))) else { continue };
        let mut found: Vec<PathBuf> = std::fs::read_dir(&sdks)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix(pdir)).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()) && r.ends_with(".sdk")))
            .collect();
        found.sort();
        let Some(sdk) = found.pop() else { continue };
        let ver = sdk.file_name().unwrap().to_string_lossy().trim_start_matches(pdir).trim_end_matches(".sdk").to_string();
        let build = plist::Value::from_file(sdk.join("System/Library/CoreServices/SystemVersion.plist"))
            .ok()
            .and_then(|v| v.as_dictionary()?.get("ProductBuildVersion")?.as_string().map(String::from))
            .unwrap_or_default();
        known += &format!("    {canon}{ver}\n");
        let best = crate::devices::runtimes(plat).into_iter().max_by_key(|r| (vkey(&r.version), r.build.clone()));
        let chosen = best.map_or("(null)".into(), |r| format!("{} {v} ({v} - {}) - {}", crate::sim::platform_name(plat), r.build, rt_id(plat, &r.version), v = r.version));
        evals.push(format!(
            "{canon}{ver}:\n    SDK Version: {ver}\n    SDK Build: {build}\n    SDK Directory: {}\n    Platform: {pid}\n    Chosen Runtime: {chosen}\n        User Override: (null)\n        Preferred: (null)\n        Default: {build}\n",
            sdk.display()
        ));
    }
    format!("== Known SDKs ==\n{known}\n\n== Preferred Build Map ==\n(None)\n\n\n== User Overrides ==\n(None)\n\n\n== Evaluation Results ==\n{}", evals.join("\n"))
}

/// Apple's simctl diagnose files of the devices `pick` into `out`; progress lines to `note`
pub fn gather(out: &Path, pick: &[Instance], scan: &Scan, note: &mut dyn FnMut(&str), deadline: Option<Instant>, archive: bool) {
    gather_into(&mut Sink { out, log: None }, pick, scan, note, deadline, archive)
}

fn gather_into(sink: &mut Sink, pick: &[Instance], scan: &Scan, note: &mut dyn FnMut(&str), deadline: Option<Instant>, archive: bool) {
    let mut reports = vec![];
    for d in pick {
        let st = scan.state(&d.dir);
        let who = format!("{} ({})", describe(d), d.udid);
        let u = if d.udid.is_empty() { d.id.clone() } else { d.udid.clone() };
        note(&format!("Gathering device info for {who}"));
        sink.put(&format!("{u}/device.plist"), &device_plist(d, st));
        let db = d.dir.join("data/var/db");
        if archive && db.join("diagnostics").is_dir() {
            note(&format!("Gathering logarchive for {who}"));
            // logd's tracev3 stores and uuidtext, and an Info.plist from its timesync boot records
            for n in ["Persist", "Special", "Signpost", "HighVolume", "timesync"] {
                for (rel, p) in files_under(&db.join("diagnostics").join(n)).into_iter().filter(|(r, _)| ![".log", ".jsonl", ".txt"].iter().any(|x| r.ends_with(x))) {
                    sink.file(&format!("{u}/system.logarchive/{n}/{rel}"), &p);
                }
            }
            for (rel, p) in files_under(&db.join("uuidtext")).into_iter().filter(|(r, _)| r.contains('/')) {
                sink.file(&format!("{u}/system.logarchive/{rel}"), &p);
            }
            if let Some(i) = logarchive_info(&db.join("diagnostics/timesync")) {
                sink.put(&format!("{u}/system.logarchive/Info.plist"), &plist_xml(i));
            }
        }
        if st == State::Booted {
            note(&format!("Gathering launchd state for {who}"));
            let b = std::cell::RefCell::new(vec![]);
            let r = crate::simctl::spawn(
                &Dev::new(&d.dir),
                "launchctl",
                &["dumpstate".into()],
                &Default::default(),
                left(deadline).as_secs_f64(),
                &mut |x| b.borrow_mut().extend_from_slice(x),
                &mut |l| b.borrow_mut().extend(format!("{l}\n").bytes()),
            );
            let mut b = b.into_inner();
            if let Err(e) = r {
                b.extend(format!("{e}\n").bytes());
            }
            sink.put(&format!("{u}/launchd_state.log"), &b);
        }
        note(&format!("Gathering io enumerate for {who}"));
        sink.put(&format!("{u}/io_enumerate.log"), io_enumerate(d).as_bytes());
        if let Some(h) = (st == State::Booted).then(|| host_launchd_state(d)).flatten() {
            note(&format!("Gathering host launchd state for {who}"));
            sink.put(&format!("{u}/hostLaunchd_state.log"), h.as_bytes());
        }
        note(&format!("Gathering device launchd bootstrap logs for {who}"));
        let bp = d.dir.join("data/var/run/launchd_bootstrap.plist");
        if bp.is_file() {
            sink.file(&format!("{u}/launchd_bootstrap.plist"), &bp);
        }
        note(&format!("Gathering logs for {who}"));
        let logs = d.dir.join("data/Library/Logs");
        for (rel, p) in files_under(&logs) {
            sink.file(&format!("{u}/logs/{rel}"), &p);
        }
        for (sub, ext) in [("DiagnosticReports", None), ("CrashReporter", Some("ips"))] {
            let files = std::fs::read_dir(logs.join(sub)).into_iter().flatten().flatten().map(|e| e.path());
            reports.extend(files.filter(|p| p.is_file() && ext.is_none_or(|x| p.extension().is_some_and(|e| e == x))));
        }
        if deadline.is_some_and(|t| Instant::now() >= t) {
            note("TIMEOUT - Waited for all devices to finish gathering but they never did.");
            break;
        }
    }
    let root = repo_root();
    sink.put("host_version.log", host_version().as_bytes());
    let git = String::from_utf8_lossy(&capture(Command::new("git").arg("-C").arg(&root).args(["describe", "--always", "--tags"]), deadline)).trim().to_string();
    sink.put("simulator_version.log", format!("Bundle 'x86Sim':\n\tpath: {}\n\tversion:{git}\n\n", root.display()).as_bytes());
    // `xcodebuild -version` and `-showsdks` of the dev toolchain's (nothing without a Darwin SDK)
    sink.put("xcode_version.log", crate::dev::xcodebuild::archive::version_and_sdks().as_bytes());
    sink.put("simctl_list.log", crate::devices::list_text().as_bytes());
    sink.put("simctl_runtime_match_list.log", runtime_match_list().as_bytes());
    sink.put("simctl_runtime_list.log", crate::devices::runtimes_text().as_bytes());
    // x86Sim's device service: its last 8 MB
    if let Ok(b) = std::fs::read(root.join("var/launcher.log")) {
        sink.put("CoreSimulator.log", &b[b.len().saturating_sub(8 << 20)..]);
    }
    let pairs = Dictionary::from_iter(
        crate::pairs::read().into_iter().map(|p| (p.id, Pl::Dictionary(Dictionary::from_iter([("active", Pl::from(p.active)), ("companion", p.phone.into()), ("gizmo", p.watch.into())])))),
    );
    sink.put(
        "device_set.plist",
        &plist_xml(Dictionary::from_iter([("DefaultDevices", Pl::Dictionary(Dictionary::from_iter([("version", Pl::from(0))]))), ("DevicePairs", Pl::Dictionary(pairs)), ("Version", 0.into())])),
    );
    if !reports.is_empty() {
        note(&format!("Gathering {} crash reports...", reports.len()));
    }
    for r in reports {
        sink.file(&format!("DiagnosticReports/{}", r.file_name().unwrap().to_string_lossy()), &r);
    }
}

/// The translator's log lines that mean a crash
const CRASH: [&str; 6] = ["no guest handler", "SIGABRT (code", "fatal native fault", "guest fault at pc", "stack overflow", "translator fatal: "];

/// Normalizes an output folder path by stripping trailing slashes so archiving into `<out>.tar.gz`
/// never places the archive inside `<out>/` (where `remove_dir_all(&out)` would delete it).
/// Returns `(normalized_out, parent_dir_for_tar, entry_name, archive_path)`.
fn archive_paths(out: &Path) -> Result<(PathBuf, PathBuf, std::ffi::OsString, PathBuf)> {
    let norm: PathBuf = out.components().collect();
    let name = norm
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow::anyhow!("x86sim diagnose: invalid output path '{}'", out.display()))?
        .to_os_string();
    let parent = match norm.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut arc_name = name.clone();
    arc_name.push(".tar.gz");
    let arc = parent.join(arc_name);
    Ok((norm, parent, name, arc))
}

/// simctl diagnose: gathers into the output folder (default under ~/.cache/x86sim/diagnose), then archives it
/// unless --no-archive; each progress line to `say`. The archive's (or folder's) path.
pub fn run(o: &Opts, say: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let scan = Scan::now();
    let all = devices();
    let booted: Vec<Instance> = all.iter().filter(|d| scan.state(&d.dir) == State::Booted).cloned().collect();
    let pick = if o.all_logs || (o.udids.is_empty() && booted.is_empty()) {
        all
    } else if !o.udids.is_empty() {
        o.udids.iter().map(|u| find(u, &scan).ok_or_else(|| fail(148, format!("Invalid device: {u}")))).collect::<Result<_>>()?
    } else {
        booted
    };
    let stamp = chrono_stamp();
    let raw_out = o.output.clone().unwrap_or_else(|| {
        let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache"));
        cache.join("x86sim/diagnose").join(format!("simctl_diagnose_{stamp}"))
    });
    let (out, parent, name, arc) = archive_paths(&raw_out)?;
    std::fs::create_dir_all(&out).with_context(|| format!("x86sim diagnose: {}", out.display()))?;
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(out.join("diagnose.log")).with_context(|| format!("x86sim diagnose: {}", out.display()))?;
    let deadline = o.timeout.filter(|t| t.is_finite()).map(|t| Instant::now() + Duration::from_secs_f64(t.clamp(0.0, 86400.0)));
    let mut note = |s: &str, log: &mut std::fs::File| {
        say(s);
        let _ = writeln!(log, "{s}");
    };
    note(&format!("Writing to {}", out.display()), &mut log);
    let root = repo_root();
    note("Getting x86Sim component versions...", &mut log);
    let run_to = |rel: &str, cmd: &mut Command| {
        let _ = std::fs::write(out.join(rel), capture(cmd, deadline));
    };
    run_to(
        "x86sim_version.log",
        Command::new("sh").args(["-c", "git -C \"$0\" describe --always --dirty --tags; git -C \"$0\" log -1 --format='%H %ci %s'; git -C \"$0\" submodule status"]).arg(&root),
    );
    note("Collecting x86Sim host logs...", &mut log);
    if crate::aot::bin().exists() {
        run_to("host_check.log", crate::aot::tool("aot").args(["check", "--no-aot"]));
    }
    let mut sink = Sink { out: &out, log: Some(&mut log) };
    for e in std::fs::read_dir(root.join("var")).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "log") {
            sink.tree(&e.path(), &format!("host_logs/{}", e.file_name().to_string_lossy()));
        }
    }
    let mut lines = vec![];
    let mut keep = |s: &str| {
        say(s);
        lines.push(s.to_string());
    };
    keep("Collecting device information (this may take some time)...");
    if let Some(t) = o.timeout {
        keep(&format!("This operation will time-out after {} seconds.", t as i64));
    }
    gather_into(&mut sink, &pick, &scan, &mut keep, deadline, true);
    // x86Sim's own, besides Apple's files: each device's settings, other logs, boot state, translator crash logs,
    // processes and apps
    let x = crate::aot::bin();
    for d in &pick {
        let st = scan.state(&d.dir);
        let u = if d.udid.is_empty() { d.id.clone() } else { d.udid.clone() };
        for n in ["sim.env", "features.json", "translator.conf", "launcher.json", "capabilities.plist", "gpu", "runtime", "model", "name"] {
            sink.tree(&d.dir.join(n), &format!("{u}/{n}"));
        }
        sink.tree(&d.prefix.join(format!("private/var/tmp/com.apple.CoreSimulator.SimDevice.{}/launchd.log", d.udid)), &format!("{u}/launchd.log"));
        sink.tree(&d.dir.join("data/var/log"), &format!("{u}/var_log"));
        sink.tree(&d.state_dir, &format!("{u}/state"));
        for sub in ["x86sim-a64", "x86sim-a64.prev"] {
            for e in std::fs::read_dir(d.prefix.join("private/var/tmp").join(sub)).into_iter().flatten().flatten() {
                let p = e.path();
                let small = e.metadata().is_ok_and(|m| m.len() < 64 << 20);
                if p.extension().is_some_and(|x| x == "log")
                    && small
                    && std::fs::read(&p).is_ok_and(|b| {
                        let t = String::from_utf8_lossy(&b);
                        CRASH.iter().any(|c| t.contains(c))
                    })
                {
                    sink.tree(&p, &format!("{u}/translator/{sub}/{}", e.file_name().to_string_lossy()));
                }
            }
        }
        if st == State::Booted {
            keep(&format!("Gathering process list for {} ({})", describe(d), d.udid));
            let _ = std::fs::write(out.join(&u).join("processes.log"), capture(Command::new(&x).arg("--phone").arg(&d.dir).arg("ps"), deadline));
            let _ = std::fs::write(out.join(&u).join("listapps.json"), capture(Command::new(&x).arg("listapps").arg(&d.dir).arg("--json"), deadline));
            if o.data_containers {
                keep(&format!("Gathering data container for {} ({})", describe(d), d.udid));
                let _ = std::fs::write(out.join(&u).join("data.copy.log"), capture(Command::new("cp").args(["-a", "--reflink=auto"]).arg(d.dir.join("data")).arg(out.join(&u).join("data")), deadline));
            }
        }
        if deadline.is_some_and(|t| Instant::now() > t) {
            keep(&format!("TIMEOUT - Waited {} seconds for all devices to finish gathering but they never did.", o.timeout.unwrap_or(0.0) as i64));
            break;
        }
    }
    for l in lines {
        let _ = writeln!(log, "{l}");
    }
    drop(log);
    if !o.archive {
        return Ok(out);
    }
    say("Compressing Archive...");
    let st = Command::new("tar").arg("-czf").arg(&arc).arg("-C").arg(&parent).arg(&name).status();
    if !st.is_ok_and(|s| s.success()) {
        anyhow::bail!("Error creating archive at '{}'. Files are still in {}", arc.display(), out.display());
    }
    let _ = std::fs::remove_dir_all(&out);
    Ok(arc)
}

/// Local time as simctl names its folder: 2026_12_03__10-20-30+0100
fn chrono_stamp() -> String {
    let o = Command::new("date").arg("+%Y_%m_%d__%H-%M-%S%z").output().ok();
    o.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "now".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timesync_info() {
        let d = std::env::temp_dir().join(format!("x86sim-diag-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let mut b = vec![0u8; 48];
        b[0..2].copy_from_slice(&0xBBB0u16.to_le_bytes());
        b[2..4].copy_from_slice(&48u16.to_le_bytes());
        b[8..24].copy_from_slice(&[0x11; 16]);
        b[32..40].copy_from_slice(&100i64.to_le_bytes());
        let mut ts = vec![0u8; 32];
        ts[0..4].copy_from_slice(b"Ts \0");
        ts[8..16].copy_from_slice(&7u64.to_le_bytes());
        ts[16..24].copy_from_slice(&200i64.to_le_bytes());
        b.extend(ts);
        std::fs::write(d.join("0000000000000001.timesync"), b).unwrap();
        let i = logarchive_info(&d).unwrap();
        let end = i.get("EndTimeRef").unwrap().as_dictionary().unwrap();
        assert_eq!(end.get("WallTime").unwrap().as_signed_integer(), Some(200));
        assert_eq!(end.get("UUID").unwrap().as_string(), Some("11111111-1111-1111-1111-111111111111"));
        assert_eq!(i.get("PersistMetadata").unwrap().as_dictionary().unwrap().get("OldestTimeRef").unwrap().as_dictionary().unwrap().get("WallTime").unwrap().as_signed_integer(), Some(100));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn archive_paths_strips_trailing_slash_and_handles_relative_names() {
        let (out, parent, name, arc) = archive_paths(Path::new("/tmp/diag-out///")).unwrap();
        assert_eq!(out, PathBuf::from("/tmp/diag-out"));
        assert_eq!(parent, PathBuf::from("/tmp"));
        assert_eq!(name, "diag-out");
        assert_eq!(arc, PathBuf::from("/tmp/diag-out.tar.gz"));
        assert!(!arc.starts_with(&out), "archive must never sit inside the folder about to be deleted");

        let (out2, parent2, name2, arc2) = archive_paths(Path::new("diag-rel/")).unwrap();
        assert_eq!(out2, PathBuf::from("diag-rel"));
        assert_eq!(parent2, PathBuf::from("."));
        assert_eq!(name2, "diag-rel");
        assert_eq!(arc2, PathBuf::from("./diag-rel.tar.gz"));

        assert!(archive_paths(Path::new("/")).is_err());
    }
}
