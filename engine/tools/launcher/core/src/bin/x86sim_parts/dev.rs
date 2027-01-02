//! x86sim dev: build apps on Linux and run them on x86Sim's phones. The logic is x86sim_core::dev, shared with the MCP
//! server and the hub.
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use x86sim_core::dev::{self, setup};

const USAGE: &str = "usage: x86sim dev <command> [args]

Toolchain (Swift, xtool, the iOS SDK; nothing needs root)
  status [--json]      every piece: Swift, xtool, SDK, device tools, and a running setup job
  setup [STEP] [--mode full|no-xcode] [--xip Xcode.xip] [--bg]
                       STEP: all (default: Swift if missing, then the installer), swift (swift.org's toolchain into
                       ~/.local/share/x86sim-dev), toolchain (xtool, rcodesign, ipsw, pymobiledevice3; the SDK too with
                       --xip; --mode no-xcode: the sysroot from a connected iPhone, or Apple's iOS update with
                       --ipsw[=BUILD] [--device MODEL]), sdk --xip PATH, repair (after an x86Sim
                       update or a Swift swap: rewrites the tool files, re-registers the SDK; downloads nothing), verify (build a
                       new app end to end),
                       lldb (the Swift toolchain's lldb for x86sim debug: a private libpython, about 75 MB; also
                       done on the first x86sim debug), xcode [VERSION] [--dir D] [--delete-xip] (download Xcode.xip
                       with the Apple Account sign-in, then the SDK from it: x86sim account download-xcode),
                       cocoapods (a pinned user-local Ruby and CocoaPods for React
                       Native / Expo apps and Flutter plugins with a Podfile, about 70 MB), swiftbuild (Apple's Swift
                       Build for Xcode projects and xcodebuild, about 220 MB), carthage (Carthage built here from
                       source, for apps with a Cartfile), xcodegen (XcodeGen, for a project.yml), tuist (Tuist's
                       ProjectDescription for Linux, for a Tuist Project.swift; needs xcodegen), rust (the iOS targets
                       for rustup), dotnet (.NET for iOS: its own SDK, the iOS workload, about 1.5 GB), flutter
                       (Flutter's iOS gen_snapshot built for Linux from the Dart SDK, about 7 GB: Flutter apps).
                       The mode (full or no-xcode) is remembered for later runs.
                       --bg runs it in the background (the launcher's Develop page and MCP dev_status show it)
  job [--follow|--cancel]
                       the background setup job: its step and log
  auth                 xtool auth: Apple ID sign-in (interactive), for installs on a real iPhone
  env                  shell exports for using xtool / swift directly (eval \"$(x86sim dev env)\")

Projects (DIR defaults to the current directory)
  new NAME [PARENT]    a new SwiftUI app (xtool new), for every platform x86Sim runs
  projects [--json]    recent projects
  build [DIR] [--phone P | --platform ios|tvos|watchos|xros] [--release]
                       simulator build (xtool, laid out as Xcode does; for a React Native / Expo app: npm install, expo
                       prebuild, pod install and the CocoaPods workspace, built on Linux; for an .xcodeproj /
                       .xcworkspace: Swift Build, scheme $XCODE_SCHEME or the project's name); the .app's path is the
                       last line
  run [DIR] [--phone P] [--start] [--release] [--no-build] [--hot-reload] [-- APP ARGS]
                       build for the phone's platform, install and launch it (--start: boot the phone if off)
  watch [DIR] [--phone P] [--hot-reload] [--start] [--poll-ms N] [--port PORT] [--sock PATH]
                       watch Swift/Obj-C sources and live-patch running simulator process (<1.5s) without restart
  test [DIR] [--phone P] [--start] [--secs N] [--shot OUT.png]
                       run, wait N s (default 10), check it still runs, take a screenshot; exit 1 if it died
  test --xctest [DIR] [--phone P] [-- x86sim test OPTIONS]
                       the package's XCTest / Swift Testing tests: swift build --build-tests for the phone's
                       simulator, run in the phone by `x86sim test --spm` (per-test results, junit.xml; exit 1 if one
                       failed). App-hosted and UI test bundles come from Xcode: see docs/TESTING.md

Real devices and publishing (run in DIR)
  device [DIR] [--lldb|--attach [--sudo]] [--network] [-u UDID]
                       build, icon, sign, install and launch on a USB iPhone (xtool); --lldb / --attach: LLDB on
                       it (Swift p/po; LLDB_CMDS, LLDB_LOAD_LEVEL, LLDB_PYTHONHOME, LLDB_PLAIN); a React Native /
                       Expo app: a Release device build installed with xtool; a Flutter app: x86sim dev flutter build
                       --install (ARGS: KEY=VALUE dart defines)
  device [DIR] --rsd HOST PORT PKG | --over-tailnet HOST PKG [--console [SECS]] [--symbolicate [DIR]]
                       a signed .app / .ipa through an RSD address or over the tailnet (iOS 27, sudo): install,
                       launch, stream its console, pull its crash reports symbolicated
  device tailnet-pair | tailnet HOST [--hold S] | symbolicate REPORT.ips [--binary MACHO]... | lldb-shadow
                       pair once over USB for the tailnet; a held tunnel (prints RSD HOST PORT); a crash report
                       symbolicated; the Swift-expression lldb
  ship [DIR] [--upload] [--xcarchive [PATH]] | --device [TEAMID] | --simulator
                       an App Store .ipa: built, signed (the local TEST identity unless ASC_KEY_ID is set), validated
                       offline, --upload to TestFlight; --device / --simulator: the app laid out for an install
                       (a Flutter app: x86sim dev flutter ship)
  ship validate IPA | upload IPA | publish IPA|APP NOTES.json | xcarchive APP [-o OUT] | provision-dev --bundle-id ID...
       | sign-dev APP OUT.ipa | fill-team-prefix --team T|--profile P|--from-xtool-auth BUNDLE... | stamp | stamp-sdk
       | frameworks | identity | given-identity | test-identity | appintents
                       one step on its own (x86sim dev ship --help)
  flutter build [--install] [DIR] [KEY=VALUE ...] | flutter ship [--upload] [DIR]
                       a Flutter app for a real iPhone: build/ios-linux/Runner.ipa (unsigned) and dSYMs, --install
                       with xtool; ship: signed for the App Store (as x86sim dev ship), validated, --upload (env:
                       x86sim dev flutter build --help; x86sim dev setup flutter first)
  ship-mac [DIR] [--notarize] | ship-mac [DIR] provision [ENTITLEMENTS] [--force]
                       the SwiftPM package's macOS .app (extensions, nibs, icon) signed with Developer ID (else ad
                       hoc) and zipped, --notarize: notarized and stapled; provision: its Developer ID profiles
  nosdk CMD [ARGS]     the no-Xcode mode's builds for a real iPhone (setup --mode no-xcode; docs/NO-XCODE.md): cc,
                       rncc, swiftc, swiftui-build, flutter-build [--debug] APP, ship [--upload] APP, rn-build, rn-js,
                       chk-undef, dumpgen, fixplist, setmin (`x86sim dev nosdk help`); the same as cc.sh, swiftc.sh,
                       flutter-build.sh, ... under ~/.local/share/omarchy-apple-dev/sdk-free
  convert APP.xcodeproj [--target T] [--out DIR] [--configuration NAME] [--bundle-id ID]
                       an Xcode project as an xtool package (Package.swift, xtool.yml, Info.plist, Sources/ links;
                       default DIR: <project dir>/omarchy-xtool)
  xtool ARGS           xtool itself, with the toolchain's PATH
  pod [DIR] ARGS       CocoaPods (x86sim dev setup cocoapods) in DIR, e.g. x86sim dev pod ios install
  metro [DIR] [--stop] Metro for a React Native / Expo app (run starts it for Debug builds; it serves edits by
                       Fast Refresh until stopped)
  reload               reload the JavaScript of the apps connected to Metro (r in Metro's terminal)
  path                 the dev toolchain's own files (tools/dev)";

/// `x86sim dev` (help: USAGE; every subcommand rejects unknown flags)
#[derive(clap::Parser, Debug)]
#[command(name = "x86sim dev", override_help = USAGE, arg_required_else_help = true)]
enum Cmd {
    Status {
        #[arg(long)]
        json: bool,
    },
    Setup(Setup),
    Job {
        #[arg(long, short)]
        follow: bool,
        #[arg(long)]
        cancel: bool,
    },
    New {
        name: String,
        parent: Option<PathBuf>,
    },
    Projects {
        #[arg(long)]
        json: bool,
    },
    Build {
        dir: Option<PathBuf>,
        #[arg(long)]
        phone: Option<String>,
        #[arg(long, conflicts_with = "phone")]
        platform: Option<String>,
        #[arg(long)]
        release: bool,
        #[arg(long)]
        explicit_modules: bool,
        #[arg(long)]
        hot_reload: bool,
    },
    Run(Run),
    Watch {
        dir: Option<PathBuf>,
        #[arg(long)]
        phone: Option<String>,
        #[arg(long)]
        hot_reload: bool,
        #[arg(long)]
        start: bool,
        #[arg(long, default_value_t = 150)]
        poll_ms: u64,
        #[arg(long, default_value_t = 19888)]
        port: u16,
        #[arg(long)]
        sock: Option<PathBuf>,
    },
    Test {
        #[command(flatten)]
        run: Run,
        #[arg(long, default_value_t = 10)]
        secs: u64,
        #[arg(long)]
        shot: Option<PathBuf>,
        /// the package's XCTest / Swift Testing tests (x86sim test --spm); x86sim test options after --
        #[arg(long)]
        xctest: bool,
    },
    Metro {
        dir: Option<PathBuf>,
        #[arg(long)]
        stop: bool,
    },
    Reload,
    Path,
    Env,
    // their own command lines, passed through whole
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(clap::Args, Debug)]
struct Setup {
    #[arg(default_value = "all", value_parser = clap::builder::PossibleValuesParser::new(setup::job::STEPS.iter().copied()))]
    step: String,
    /// xcode: the Xcode version
    version: Option<String>,
    #[arg(long, value_parser = ["full", "no-xcode"])]
    mode: Option<String>,
    #[arg(long)]
    xip: Option<PathBuf>,
    #[arg(long)]
    bg: bool,
    /// no-xcode: Apple's iOS update (latest, or a build) for a device model
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "auto")]
    ipsw: Option<String>,
    #[arg(long)]
    device: Option<String>,
    // xcode (x86sim account download-xcode)
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long)]
    no_setup: bool,
    #[arg(long)]
    no_devicetypes: bool,
    #[arg(long)]
    update_devicetypes: bool,
    #[arg(long)]
    delete_xip: bool,
}

#[derive(clap::Args, Debug)]
struct Run {
    dir: Option<PathBuf>,
    #[arg(long)]
    phone: Option<String>,
    #[arg(long)]
    start: bool,
    #[arg(long)]
    release: bool,
    #[arg(long)]
    no_build: bool,
    #[arg(long)]
    hot_reload: bool,
    /// the app's arguments (after --)
    #[arg(last = true)]
    args: Vec<String>,
}

/// The first argument when it is a directory (the project), else the current directory
fn take_dir(args: &mut Vec<String>) -> PathBuf {
    if args.first().is_some_and(|a| !a.starts_with('-') && Path::new(a).is_dir()) {
        PathBuf::from(args.remove(0))
    } else {
        PathBuf::from(".")
    }
}

fn print(l: &str) {
    println!("{l}");
}

fn state_mark(s: &str) -> &'static str {
    match s {
        "ok" => "ok     ",
        "warn" => "check  ",
        "stale" => "update ",
        _ => "missing",
    }
}

fn exec(mut c: std::process::Command) -> anyhow::Result<i32> {
    let mut child = x86sim_core::proc_guard::spawn_guarded(&mut c)?;
    Ok(child.wait()?.code().unwrap_or(1))
}

pub fn main(args: Vec<String>) -> ExitCode {
    let r = x86sim_core::exit::parse::<Cmd>("x86sim dev", &args).and_then(|c| run(c, &args));
    let code = x86sim_core::exit::report(r);
    // Never clamp a crashed/signaled negative exit code (e.g. -1) to 0 (success).
    let exit_byte = if code < 0 { 1 } else { code.min(255) as u8 };
    ExitCode::from(exit_byte)
}

fn run(cmd: Cmd, raw: &[String]) -> anyhow::Result<i32> {
    let dir = |d: Option<PathBuf>| d.unwrap_or_else(|| PathBuf::from("."));
    Ok(match cmd {
        Cmd::Status { json } => {
            let st = dev::status();
            if json {
                x86sim_core::json::print(&st)?;
                return Ok(0);
            }
            for p in &st.pieces {
                println!("{} {:<18} {}", state_mark(p.state), p.title, p.detail);
                if !p.fix.is_empty() {
                    println!("        -> {}", p.fix);
                }
            }
            println!("mode: {}", if st.mode.is_empty() { "(not chosen yet: full)" } else { &st.mode });
            println!("simulator builds: {}   real devices: {}", if st.ready_sim { "ready" } else { "not ready" }, if st.ready_device { "ready" } else { "not ready" });
            if let Some(j) = &st.job {
                println!("setup job {}: {} {}", j.kind, if j.running { "running".to_string() } else { format!("finished, exit {}", j.rc.unwrap_or(-1)) }, j.step);
            }
            0
        }
        Cmd::Setup(o) => setup(o, raw)?,
        Cmd::Job { follow, cancel } => {
            if cancel {
                dev::cancel_job()?;
                println!("cancelled");
                return Ok(0);
            }
            let Some(j) = dev::job() else {
                println!("no setup job yet");
                return Ok(0);
            };
            if follow && j.running && j.pid > 0 {
                let mut c = std::process::Command::new("tail");
                c.args(["-n", "+1", "-F", "--pid"]).arg(j.pid.to_string()).arg(&j.log);
                exec(c)?;
            } else {
                print!("{}", dev::tail_bytes(&j.log, 4000));
            }
            let j = dev::job().unwrap_or(j);
            println!("-- setup {}: {} ({})", j.kind, if j.running { "running".to_string() } else { format!("finished, exit {}", j.rc.unwrap_or(-1)) }, j.step);
            if j.running {
                0
            } else {
                match j.rc {
                    Some(rc) if rc >= 0 => rc,
                    _ => 1,
                }
            }
        }
        Cmd::New { name, parent } => {
            let parent = dir(parent);
            let d = dev::new_project(&name, &parent.canonicalize().unwrap_or(parent.clone()), &mut |l| println!("{l}"))?;
            dev::remember(&d, None);
            println!("{}", d.display());
            0
        }
        Cmd::Projects { json } => {
            let r = dev::recent();
            if json {
                x86sim_core::json::print(&dev::Projects { projects: r, ..Default::default() })?;
            } else {
                for p in r {
                    println!("{:<20} {:<8} {:<32} {}", p.name, p.kind, p.bundle_id, p.dir.display());
                }
            }
            0
        }
        Cmd::Build { dir: d, phone, platform, release, explicit_modules, hot_reload } => {
            if explicit_modules {
                std::env::set_var("DARWINKIT_SWIFT_EXPLICIT_MODULES", "1");
            }
            if hot_reload {
                std::env::set_var("DARWINKIT_HOT_RELOAD", "1");
            }
            let platform = match (platform, phone) {
                (Some(p), _) => p,
                (None, Some(ph)) => dev::pick_phone(Some(&ph))?.platform,
                (None, None) => "ios".into(),
            };
            let app = dev::build(&dir(d), &dev::BuildOpts { platform, release }, &mut |l| eprintln!("{l}"))?;
            println!("{}", app.display());
            0
        }
        Cmd::Watch { dir: d, phone, hot_reload, start, poll_ms, port, sock } => {
            watch_project(&dir(d), phone.as_deref(), hot_reload, start, poll_ms, port, sock.as_deref())?
        }
        Cmd::Test { run: r, xctest: true, .. } => {
            // XCTest bundles of a Swift package, run by x86sim test --spm (x86sim ctl test, core xctest/)
            let inst = dev::pick_phone(r.phone.as_deref())?;
            let d = dir(r.dir);
            let mut c = dev::command(x86sim_core::aot::bin());
            c.env("X86SIM_DEVICE", &inst.dir).args(["ctl", "test", "--spm"]).arg(d.canonicalize().unwrap_or(d)).args(&r.args);
            exec(c)?
        }
        Cmd::Run(r) => {
            if r.hot_reload {
                std::env::set_var("DARWINKIT_HOT_RELOAD", "1");
            }
            let inst = dev::pick_phone(r.phone.as_deref())?;
            let res = dev::run(&dir(r.dir.clone()), &inst, &opts(r), &mut |l| println!("{l}"))?;
            println!("== {} running on {} ({:.0} s)", res.bundle_id, res.phone, res.secs);
            0
        }
        Cmd::Test { run: r, secs, shot, .. } => {
            let inst = dev::pick_phone(r.phone.as_deref())?;
            let t = dev::smoke_test(&dir(r.dir.clone()), &inst, &opts(r), secs, shot.as_deref(), &mut |l| println!("{l}"))?;
            let id = &t.run.bundle_id;
            println!("== {}: {id} {} after {secs} s", if t.passed { "PASS" } else { "FAIL" }, if t.passed { "still running" } else { "not running" });
            (!t.passed).into()
        }
        Cmd::Metro { dir: d, stop } => {
            let p = dev::project(&dir(d))?;
            anyhow::ensure!(p.kind.is_js(), "{}: not a React Native / Expo app", p.dir.display());
            if stop {
                println!("{}", if dev::build::pods::stop_metro(&p.dir)? { "stopped" } else { "no Metro started by x86sim dev for this app" });
            } else {
                dev::build::pods::start_metro(&p.dir, p.kind.as_str(), &mut |l| println!("{l}"))?;
                println!("Metro: http://localhost:8081");
            }
            0
        }
        Cmd::Reload => {
            dev::build::pods::reload()?;
            println!("reloaded");
            0
        }
        Cmd::Path => {
            println!("{}", dev::assets().display());
            0
        }
        Cmd::Env => {
            for (k, v) in dev::env() {
                println!("export {k}='{}'", v.replace('\'', "'\\''"));
            }
            0
        }
        Cmd::Other(mut a) => {
            let cmd = a.remove(0);
            // Strip only the first `--` separator so forwarded tool arguments keep any literal `--`.
            if let Some(pos) = a.iter().position(|x| x == "--") {
                a.remove(pos);
            }
            match cmd.as_str() {
                "nosdk" => dev::nosdk::run(a.into_iter().map(Into::into).collect())?,
                "device" => dev::device::main(&take_dir(&mut a), &a).map(|_| 0)?,
                // in this process, on the terminal
                "ship" => dev::ship::main(&take_dir(&mut a), &a)?,
                "ship-mac" => dev::shipmac::main(&take_dir(&mut a), &a)?,
                "flutter" => dev::flutter::main(&a)?,
                "convert" => dev::convert::cli(&a),
                "auth" | "xtool" => {
                    let mut c = dev::command(dev::which("xtool").unwrap_or_else(|| PathBuf::from("xtool")));
                    c.args((cmd == "auth").then_some("auth")).args(&a);
                    exec(c)?
                }
                "pod" => exec(setup::pods::pod_command(&take_dir(&mut a), &a)?)?,
                c => return Err(x86sim_core::exit::fail(2, format!("x86sim dev: no command {c} (x86sim dev --help)"))),
            }
        }
    })
}

fn opts(r: Run) -> dev::RunOpts {
    dev::RunOpts { release: r.release, start: r.start, no_build: r.no_build, args: r.args }
}

fn watch_project(
    project_dir: &Path,
    phone: Option<&str>,
    hot_reload: bool,
    start: bool,
    poll_ms: u64,
    port: u16,
    sock: Option<&Path>,
) -> anyhow::Result<i32> {
    use dev::hotreload::{
        execute_patch_plan, find_hotreload_runtime_dylib, inject_patch, stage_hotreload_runtime,
        EditCompatibility, GuestEndpoint, InjectResult, PatchSession, PatchTargetConfig,
    };

    let inst = dev::pick_phone(phone)?;
    let root = project_dir.canonicalize().unwrap_or_else(|_| project_dir.to_path_buf());
    let proj = dev::project(&root)?;
    let bundle = dev::sdk_bundle();
    let patch_dir = inst.dir.join("data/tmp/darwinkit-hotreload");
    std::fs::create_dir_all(&patch_dir)?;

    let mut live_patch_active = false;
    if hot_reload {
        std::env::set_var("DARWINKIT_HOT_RELOAD", "1");
        let candidates = vec![
            dev::repo_root_dir().join("host/hotreload/arm64/libDKHotReload.dylib"),
            dev::repo_root_dir().join("engine/host/hotreload/arm64/libDKHotReload.dylib"),
            bundle.join("toolset/lib/libDKHotReload.dylib"),
            x86sim_core::platform::xdg_dir("XDG_DATA_HOME", ".local/share")
                .join("darwinkit/lib/libDKHotReload.dylib"),
        ];
        if let Some(dylib_path) = find_hotreload_runtime_dylib(&candidates) {
            let guest_sock_owned = sock.map(|s| {
                let data_root = inst.dir.join("data");
                if let Ok(rel) = s.strip_prefix(&data_root) {
                    format!("/{}", rel.to_string_lossy().replace('\\', "/"))
                } else {
                    s.to_string_lossy().into_owned()
                }
            });
            let envs = stage_hotreload_runtime(
                &dylib_path,
                &patch_dir,
                port,
                guest_sock_owned.as_deref(),
            )?;
            for (k, v) in &envs {
                std::env::set_var(k, v);
            }
            live_patch_active = true;
            println!(
                "== hot-reload runtime staged from {} (DYLD_INSERT_LIBRARIES=/tmp/darwinkit-hotreload/libDKHotReload.dylib)",
                dylib_path.display()
            );
        } else {
            eprintln!(
                "hot-reload: libDKHotReload.dylib not found (build with engine/host/hotreload/build.sh or set DARWINKIT_HOTRELOAD_DYLIB); falling back to full rebuild on edits"
            );
        }
    }

    let run_opts = dev::RunOpts {
        release: false,
        start,
        no_build: false,
        args: vec![],
    };
    let res = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}"))?;
    println!(
        "== watching {} ({}, hot_reload={hot_reload}, live_patch={live_patch_active})",
        proj.name, res.bundle_id
    );

    let plat_dir = match inst.platform.as_str() {
        "tvos" => "AppleTVSimulator",
        "watchos" => "WatchSimulator",
        "xros" => "XRSimulator",
        _ => "iPhoneSimulator",
    };
    let triple_os = match inst.platform.as_str() {
        "tvos" => "tvos17.0",
        "watchos" => "watchos10.0",
        "xros" => "xros1.0",
        _ => "ios17.0",
    };
    let sdk_root = bundle.join(format!(
        "Developer/Platforms/{plat_dir}.platform/Developer/SDKs/{plat_dir}.sdk"
    ));
    let swiftc = dev::which("swiftc").unwrap_or_else(|| PathBuf::from("swiftc"));
    let clang = dev::which("clang").unwrap_or_else(|| PathBuf::from("clang"));
    let lld = bundle.join("toolset/bin/ld64.lld");

    let mut module_search_paths = vec![root.join(".build/debug")];
    if let Ok(entries) = std::fs::read_dir(root.join(".build")) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("debug");
            if candidate.is_dir() && !module_search_paths.contains(&candidate) {
                module_search_paths.push(candidate);
            }
        }
    }
    module_search_paths.push(root.join(".build"));
    module_search_paths.push(root.join("build/x86sim"));

    let cfg = PatchTargetConfig {
        module_name: proj.name.clone(),
        triple: format!("arm64-apple-{triple_os}-simulator"),
        sdk_root,
        swiftc,
        clang,
        ld64_lld: lld.is_file().then_some(lld),
        swift_resources_dir: Some(bundle.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift")),
        module_search_paths,
        framework_search_paths: vec![res.app.join("Frameworks")],
        header_search_paths: vec![root.clone()],
        bridging_header: None,
        extra_swift_flags: vec![],
        patch_output_dir: patch_dir.clone(),
    };
    let mut session = PatchSession::new(cfg);
    let count = session.index_directory(&root)?;
    println!("== indexed {count} Swift/Obj-C source file(s); waiting for edits (Ctrl-C to stop)");

    let endpoint = if let Some(s) = sock {
        GuestEndpoint::Unix(s.to_path_buf())
    } else {
        GuestEndpoint::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
    };

    let poll = std::time::Duration::from_millis(poll_ms.max(50));
    loop {
        std::thread::sleep(poll);
        let events = session.poll_changed(&root);
        if events.is_empty() {
            continue;
        }
        for (changed_path, compat) in events {
            if !live_patch_active {
                println!("== changed {}: rebuilding and relaunching", changed_path.display());
                let _ = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}"));
                continue;
            }
            if let Some(msg) = compat.fallback_message() {
                eprintln!("{msg}");
                if let Err(e) = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}")) {
                    eprintln!("hot-reload full rebuild failed: {e:#}");
                }
                continue;
            }
            debug_assert_eq!(compat, EditCompatibility::HotPatchable);
            let t0 = std::time::Instant::now();
            match session.next_patch_plan(&changed_path) {
                Ok(plan) => match execute_patch_plan(&plan) {
                    Ok(compile_dur) => {
                        let guest_path = format!(
                            "/tmp/darwinkit-hotreload/{}",
                            plan.output_dylib
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        );
                        match inject_patch(&endpoint, &guest_path) {
                            Ok(InjectResult::Applied { sequence, classes_patched, guest_ms }) => {
                                println!(
                                    "hot-reload: patch-{sequence}.dylib applied in {} ms (compile={} ms, guest={guest_ms:.1} ms, patched={classes_patched}, 0 restarts)",
                                    t0.elapsed().as_millis(),
                                    compile_dur.as_millis()
                                );
                            }
                            Ok(InjectResult::FallbackRequired(reason)) => {
                                eprintln!("hot-reload guest requested fallback ({reason}); rebuilding and relaunching");
                                let _ = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}"));
                            }
                            Err(e) => {
                                eprintln!("hot-reload inject failed ({e:#}); falling back to full rebuild");
                                let _ = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}"));
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("hot-reload patch compile failed: {e:#}");
                    }
                },
                Err(e) => {
                    eprintln!("hot-reload fallback ({e:#}); rebuilding and relaunching");
                    let _ = dev::run(&root, &inst, &run_opts, &mut |l| println!("{l}"));
                }
            }
        }
    }
}

fn setup(o: Setup, raw: &[String]) -> anyhow::Result<i32> {
    let kind = o.step.as_str();
    if o.bg {
        // the same command line in the background, without --bg and only the first positional matching the step
        let mut stripped_step = false;
        let mut skip_val = false;
        let mut rest = Vec::new();
        for a in raw.iter().skip(1) {
            if skip_val {
                skip_val = false;
                rest.push(a.clone());
                continue;
            }
            if a == "--bg" {
                continue;
            }
            if matches!(a.as_str(), "--mode" | "--xip" | "--device" | "--dir") {
                skip_val = true;
                rest.push(a.clone());
                continue;
            }
            if !stripped_step && a == kind {
                stripped_step = true;
                continue;
            }
            rest.push(a.clone());
        }
        let j = dev::start_job(kind, &rest)?;
        println!("setup {} started (pid {}); follow it: x86sim dev job --follow   log: {}", j.kind, j.pid, j.log.display());
        return Ok(0);
    }
    // the no-Xcode sysroot's source: Apple's iOS update (latest or a build) for a device model
    if let Some(d) = &o.device {
        std::env::set_var("SDKFREE_DEVICE", d);
    }
    if let Some(i) = &o.ipsw {
        std::env::set_var("SDKFREE_IPSW", i);
    }
    let xip = o.xip.or_else(|| std::env::var_os("XCODE_XIP").map(PathBuf::from));
    if let Some(x) = &xip {
        let mut s = dev::load_settings();
        s.xip = x.to_string_lossy().into_owned();
        let _ = dev::save_settings(&s);
    }
    let mode = o.mode.as_deref();
    let mut say = print;
    Ok(match kind {
        "swift" => dev::install_swift(&mut say).map(|_| 0)?,
        "toolchain" | "sdk" | "all" => {
            if kind == "sdk" {
                anyhow::ensure!(xip.is_some() || mode == Some("no-xcode"), "setup sdk needs --xip /path/to/Xcode.xip (or --mode no-xcode)");
            }
            if dev::swift().is_none() {
                println!("== swift (none on PATH: swift.org's {} into {})", dev::SWIFT_VERSION, dev::dev_home().display());
                dev::install_swift(&mut say)?;
            }
            let rc = dev::run_installer(mode, xip.as_deref(), false, &mut say)?;
            let st = dev::status();
            if kind == "all" && st.ready_sim {
                dev::verify(&mut say)?;
                println!("== verified: a new app builds for the simulator");
                // the Swift lldb for x86sim debug: optional (x86sim debug falls back to /usr/bin/lldb)
                if dev::setup_lldb(&mut say).unwrap_or(1) != 0 {
                    println!("the Swift lldb is not set up (x86sim dev setup lldb shows why): x86sim debug uses /usr/bin/lldb");
                }
            }
            if rc != 0 && st.pieces.iter().any(|p| p.id == "sdk" && p.state != "ok") && st.pieces.iter().any(|p| p.id == "xtool" && p.state != "missing") {
                println!("toolchain ready except the iOS SDK: x86sim dev setup sdk --xip /path/to/Xcode.xip");
            }
            rc
        }
        "repair" => dev::run_installer(mode, xip.as_deref(), true, &mut say)?,
        // Download Xcode with the Apple Account sign-in (x86sim account download-xcode; the launcher's Develop page)
        "xcode" => {
            let g = x86sim_core::account::GetXcode {
                dir: o.dir,
                setup_sdk: !o.no_setup,
                devicetypes: !o.no_devicetypes,
                update_devicetypes: o.update_devicetypes,
                delete_xip: o.delete_xip,
                version: o.version,
            };
            x86sim_core::account::get_xcode(&g, &mut say).map(|_| 0)?
        }
        "lldb" => dev::setup_lldb(&mut say)?,
        "cocoapods" => setup::pods::install(&mut say)?,
        "swiftbuild" => setup::swiftbuild::install(&mut say)?,
        "metal" => dev::metal::install(&mut say)?,
        "rust" => setup::rust::install(&mut say)?,
        "dotnet" => setup::dotnet::install(&mut say)?,
        "flutter" => setup::flutter::install(&mut say)?,
        "verify" => {
            println!("== verified: {}", dev::verify(&mut say)?.display());
            0
        }
        k => setup::gen::install(k, &mut say)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> anyhow::Result<Cmd> {
        x86sim_core::exit::parse::<Cmd>("x86sim dev", &a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// `x86sim dev setup --help` once ran `setup all` (a leading flag meant "no step"): help and unknown flags never
    /// reach a step now
    #[test]
    fn setup_help_runs_nothing() {
        for (a, code) in [(&["setup", "--help"][..], 0), (&["setup", "-h"], 0), (&["setup", "--bogus"], 2), (&["setup", "repair", "--bogus"], 2), (&["setup", "nope"], 2)] {
            let e = parse(a).expect_err(&a.join(" "));
            assert_eq!(x86sim_core::exit::code(&e), code, "{}", a.join(" "));
        }
        assert!(matches!(parse(&["setup"]), Ok(Cmd::Setup(Setup { ref step, .. })) if step == "all"));
        assert!(matches!(parse(&["setup", "--ipsw", "--mode", "no-xcode"]), Ok(Cmd::Setup(Setup { ipsw: Some(ref i), .. })) if i == "auto"));
        assert!(matches!(parse(&["build", "--bogus"]), Err(e) if x86sim_core::exit::code(&e) == 2));
        assert!(matches!(
            parse(&["watch", "--hot-reload", "--poll-ms", "100"]),
            Ok(Cmd::Watch { hot_reload: true, poll_ms: 100, .. })
        ));
        assert!(matches!(
            parse(&["build", "--explicit-modules", "--hot-reload"]),
            Ok(Cmd::Build { explicit_modules: true, hot_reload: true, .. })
        ));
    }
}
