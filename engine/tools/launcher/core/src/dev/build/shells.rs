//! Cross-platform app shells and engine exports: the shell's own tool writes (or refreshes) the Xcode project on Linux,
//! then it builds with Swift Build like any Xcode project (xcode.rs). Kinds:
//!   capacitor     the web build (`<pm> run build`, when the app has one), then `npx cap add ios` once and
//!                 `npx cap sync ios`; an Ionic starter without @capacitor/ios gets it at its @capacitor/core version
//!                 (as `ionic capacitor add ios` does). The Xcode project is ios/App (capacitor.config.json's ios.path).
//!   cordova       `cordova prepare ios` (the app's own cordova CLI, else npx's); the Xcode project is platforms/ios.
//!   nativescript  `x86sim tool ns prepare ios` (ns, below); the Xcode project is platforms/ios.
//!   godot         the Godot editor's headless export into build/godot-ios; an iOS device build (the template's simulator
//!                 library is x86_64 only), converted for the simulator by x86Sim at install.
//!   unity         the Unity editor's export into build/unity-ios (IL2CPP, arm64 simulator), made buildable on Linux.
use super::{path_first, titled, xcode, Say};
use crate::dev::project::{has_dep, package_json, shell_native_dir};
use crate::dev::setup::pods::{bin_dir as pod_bin, pod, pod_home, tempdir};
use crate::dev::tools::{self, Place};
use crate::dev::{assets, command, data_dir, pins, stream, Kind};
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The shell's step, then the Xcode project's build: the .app
pub fn build(d: &Path, kind: Kind, platform: &str, device: bool, release: bool, say: Say) -> Result<PathBuf> {
    anyhow::ensure!(platform == "ios", "{kind} apps build for iPhone and iPad devices here (not {platform})");
    prepare(d, kind, say)?;
    let native = shell_native_dir(d, kind);
    anyhow::ensure!(xcode::container(&native).is_some(), "{}: no Xcode project after the {kind} step", native.display());
    xcode::build(&native, platform, kind == Kind::Godot || device, release, say).map_err(|e| e.context("the Xcode project's build"))
}

/// The CocoaPods wrapper first on PATH, for CLIs that run `pod install`
fn with_pod(c: &mut Command) {
    if pod().is_some() {
        path_first(c, &[pod_bin()]);
    }
}

/// node_modules, the web build, the shell's native project: what the Xcode build needs
fn prepare(d: &Path, kind: Kind, say: Say) -> Result<()> {
    let native = shell_native_dir(d, kind);
    match kind {
        Kind::Godot => {
            say("== Godot: export the iOS Xcode project");
            return godot_export(d, &native, say).map(drop);
        }
        Kind::Unity => return unity_export(d, &native, say),
        _ => {}
    }
    let pm = super::pods::node_modules(d, say)?;
    let mut pj = package_json(d).unwrap_or_default();
    let cmd = |args: &[&str]| {
        let mut c = command(args[0]);
        c.args(&args[1..]).current_dir(d);
        c
    };
    match kind {
        Kind::Capacitor => {
            if !has_dep(&pj, "@capacitor/ios") {
                // the iOS platform package at the version of the app's @capacitor/core (Ionic's `ionic capacitor add ios`)
                let core = pj["dependencies"]["@capacitor/core"].as_str().unwrap_or("latest").trim_start_matches(['^', '~']).to_string();
                let pkg = format!("@capacitor/ios@{core}");
                titled(cmd(&[pm, if pm == "npm" { "install" } else { "add" }, &pkg]), &format!("{pm} add {pkg} (the app had no iOS platform package)"), say)?;
                pj = package_json(d).unwrap_or_default();
            }
            // Ionic / Vite / Angular apps build their web assets into the web dir cap copies
            if pj["scripts"].get("build").is_some() {
                titled(cmd(&[pm, "run", "build"]), &format!("{pm} run build"), say)?;
            }
            // add ios once, then sync: copies the web assets and writes the plugins' Package.swift, or runs pod install
            // for an app on CocoaPods
            let verb = if native.is_dir() { "sync" } else { "add" };
            anyhow::ensure!(!native.join("Podfile").exists() || pod().is_some(), "{}: the app uses CocoaPods, which is not installed: x86sim dev setup cocoapods", d.display());
            let mut c = cmd(&["npx", "cap", verb, "ios"]);
            with_pod(&mut c);
            titled(c, &format!("cap {verb} ios"), say)
        }
        Kind::Cordova => {
            let local = d.join("node_modules/.bin/cordova");
            let mut c = if local.exists() { command(&local) } else { cmd(&["npx", "--yes", "cordova"]) };
            // prepare adds the platform package.json lists when it is missing, then copies www/ and config.xml
            c.args(["prepare", "ios", "--no-telemetry"]).current_dir(d);
            with_pod(&mut c);
            titled(c, "cordova prepare ios", say)
        }
        _ => {
            say("== ns prepare ios");
            let rc = ns(d, &["prepare".into(), "ios".into()], say)?;
            anyhow::ensure!(rc == 0, "ns prepare ios failed (exit {rc})");
            Ok(())
        }
    }
}

/// Runs C with its output to `say` (git, the compiler): an error with WHAT when it fails
fn run(mut c: Command, what: &str, say: Say) -> Result<()> {
    let o = c.stdin(Stdio::null()).output().with_context(|| what.to_string())?;
    String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).lines().for_each(say);
    anyhow::ensure!(o.status.success(), "{what} failed ({})", o.status);
    Ok(())
}

// --- Godot ----------------------------------------------------------------------------------------------------------

/// A Godot 4 project exported for iOS (OUT/<Name>.xcodeproj) by the official Linux editor, headless, with the official
/// iOS export template (its "export project only" mode: the .ipa is the only step Godot keeps for macOS). Editor and
/// template are Godot's release files (no account), checked against the release's SHA512-SUMS, in
/// data_dir("godot")/<version> (the editor self-contained, the template archive's ios.zip only); GODOT_VERSION picks the
/// release. Godot's Metal renderers need Apple3-family GPU features the simulator's Metal lacks: simulator runs use the
/// Compatibility renderer.
pub fn godot_export(proj: &Path, out: &Path, say: Say) -> Result<PathBuf> {
    let v = std::env::var("GODOT_VERSION").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| pins::get("godot").version.clone());
    let root = data_dir("godot").join(&v);
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        a => bail!("godot: no Linux editor for {a}"),
    };
    let editor = root.join(format!("Godot_v{v}-stable_linux.{arch}"));
    let templates = root.join(format!("editor_data/export_templates/{v}.stable"));
    if !(editor.is_file() && templates.join("ios.zip").is_file()) {
        say(&format!("== Godot {v}: editor and iOS export template (about 1.3 GB download, 350 MB kept)"));
        std::fs::create_dir_all(&root)?;
        let tmp = tempdir(&root, ".download")?;
        let url = format!("https://github.com/godotengine/godot/releases/download/{v}-stable");
        let get = |f: &str| {
            let mut c = Command::new("curl");
            c.args(["-fsSL", "--connect-timeout", "30", "--speed-limit", "1024", "--speed-time", "60", "--retry", "3", "--retry-delay", "2", "-o"])
                .arg(tmp.0.join(f))
                .arg(format!("{url}/{f}"))
                .stdin(Stdio::null());
            run(c, &format!("downloading {f}"), &mut |_| {})
        };
        let unzip = |args: &[&str], zip: &str, to: &Path, say: Say| {
            let mut c = Command::new("unzip");
            c.args(["-q", "-o"]).args(args).arg(tmp.0.join(zip)).args(if args.is_empty() { vec![] } else { vec!["templates/ios.zip", "templates/version.txt"] }).arg("-d").arg(to);
            run(c, "unzip", say)
        };
        get("SHA512-SUMS.txt")?;
        let sums = std::fs::read_to_string(tmp.0.join("SHA512-SUMS.txt"))?;
        let (zip, tpz) = (format!("Godot_v{v}-stable_linux.{arch}.zip"), format!("Godot_v{v}-stable_export_templates.tpz"));
        for f in [&zip, &tpz] {
            get(f)?;
            use sha2::Digest;
            let mut h = sha2::Sha512::new();
            std::io::copy(&mut std::fs::File::open(tmp.0.join(f))?, &mut h)?;
            let want = sums.lines().find(|l| l.ends_with(&format!(" {f}"))).and_then(|l| l.split_whitespace().next()).unwrap_or("");
            anyhow::ensure!(want == format!("{:x}", h.finalize()), "godot: checksum mismatch for {f}");
        }
        unzip(&[], &zip, &root, say)?;
        // self-contained: editor settings and templates under root
        std::fs::write(root.join("._sc_"), "")?;
        std::fs::create_dir_all(&templates)?;
        unzip(&["-j"], &tpz, &templates, say)?;
    }
    let proj = proj.canonicalize()?;
    std::fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    let text = std::fs::read_to_string(proj.join("project.godot")).with_context(|| format!("godot: no project.godot in {}", proj.display()))?;
    // the first preset whose platform is iOS
    let mut name = None;
    let presets = std::fs::read_to_string(proj.join("export_presets.cfg")).unwrap_or_default();
    let preset = presets.lines().find_map(|l| {
        if l.starts_with("name=") {
            name = l.split('"').nth(1).map(String::from);
        }
        l.starts_with("platform=\"iOS\"").then(|| name.clone()).flatten()
    });
    let preset = preset.filter(|p| !p.is_empty()).with_context(|| format!("godot: no iOS export preset in {}/export_presets.cfg (add one in the editor: Project > Export > iOS)", proj.display()))?;
    let app = text.lines().find_map(|l| l.strip_prefix("config/name=\"")?.strip_suffix('"')).unwrap_or("");
    let app: String = app.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    let app = if app.is_empty() { "app".into() } else { app };
    // an export dir inside the project must not be imported as project files
    if out.starts_with(&proj) {
        std::fs::write(out.join(".gdignore"), "")?;
    }
    say(&format!("== Godot {v}: import {}", proj.display()));
    let _ = Command::new(&editor).arg("--headless").arg("--path").arg(&proj).arg("--import").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    say(&format!("== Godot {v}: export \"{preset}\" to {} (Xcode project)", out.display()));
    let log = out.join("export.log");
    let f = std::fs::File::create(&log)?;
    // Godot returns non-zero when only the .ipa step (macOS) was skipped; the Xcode project is what counts
    let _ = Command::new(&editor)
        .arg("--headless")
        .arg("--path")
        .arg(&proj)
        .args(["--export-debug", &preset])
        .arg(out.join(format!("{app}.ipa")))
        .stdin(Stdio::null())
        .stdout(f.try_clone()?)
        .stderr(f)
        .status();
    for l in std::fs::read_to_string(&log).unwrap_or_default().lines().filter(|l| (l.starts_with("ERROR") || l.starts_with("WARNING")) && !l.contains(".ipa can only be built on macOS")) {
        say(l);
    }
    let x = crate::dev::project::entries(&out).into_iter().find(|p| p.extension().is_some_and(|e| e == "xcodeproj"));
    let x = x.with_context(|| format!("godot: the export wrote no Xcode project (log: {})", log.display()))?;
    say(&format!("xcodeproj: {}", x.display()));
    Ok(x)
}

// --- Unity ----------------------------------------------------------------------------------------------------------

/// Removes the build script the export copied into the project
struct Added(Option<PathBuf>);

impl Drop for Added {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_file(p.with_extension("cs.meta"));
        }
    }
}

/// A Unity project's iOS Xcode project (IL2CPP, the arm64 simulator) exported into OUT by the Unity editor for Linux
/// (iOS Build Support and an activated licence: `unity install <version> -m ios`, `unity auth login`, `unity license
/// activate --personal`). UNITY_EDITOR names the editor, else ~/Unity/Hub/Editor/<the project's version>/Editor/Unity;
/// UNITY_HOME is the home it runs with (its licence) when that is not $HOME. tools/dev/shells/unity/X86SimBuild.cs is
/// copied into Assets/Editor for the run.
pub fn unity_export(proj: &Path, out: &Path, say: Say) -> Result<()> {
    let proj = proj.canonicalize()?;
    std::fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    let pv = std::fs::read_to_string(proj.join("ProjectSettings/ProjectVersion.txt")).unwrap_or_default();
    let ver = pv.lines().find_map(|l| l.strip_prefix("m_EditorVersion:")).map(str::trim).unwrap_or("");
    let uhome = std::env::var_os("UNITY_HOME").map(PathBuf::from).unwrap_or_else(crate::dev::home);
    let editor = std::env::var_os("UNITY_EDITOR").map(PathBuf::from).unwrap_or_else(|| uhome.join(format!("Unity/Hub/Editor/{ver}/Editor/Unity")));
    anyhow::ensure!(editor.is_file(), "unity: no editor at {} (unity install {ver} -m ios --accept-eula, or set UNITY_EDITOR)", editor.display());
    let edir = editor.parent().unwrap();
    let ios = edir.join("Data/PlaybackEngines/iOSSupport").is_dir()
        || edir.join("../../PlaybackEngines/iOSSupport").is_dir()
        || crate::dev::project::entries(&edir.join("Data/PlaybackEngines")).iter().any(|p| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("ios")));
    anyhow::ensure!(ios, "unity: the editor has no iOS Build Support (unity install-modules -v {ver} -m ios)");
    let script = proj.join("Assets/Editor/X86SimBuild.cs");
    let _added = Added((!script.is_file()).then(|| script.clone()));
    if _added.0.is_some() {
        std::fs::create_dir_all(script.parent().unwrap())?;
        std::fs::copy(assets().join("shells/unity/X86SimBuild.cs"), &script)?;
    }
    let log = PathBuf::from(format!("{}.unity.log", out.display()));
    say(&format!("== Unity {ver}: export {} for iOS (IL2CPP) -> {}", proj.display(), out.display()));
    let mut c = Command::new(&editor);
    c.args(["-batchmode", "-quit", "-nographics", "-projectPath"]).arg(&proj).args(["-executeMethod", "X86SimBuild.IOS", "-buildOutput"]).arg(&out).arg("-logFile").arg(&log).env("HOME", &uhome);
    let rc = stream(c, say)?;
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    if rc != 0 || !text.contains("x86sim: build Succeeded") {
        let re = regex_lite::Regex::new("x86sim:|[Ll]icense|error CS|Error").unwrap();
        let hits: Vec<&str> = text.lines().filter(|l| re.is_match(l) && !l.trim().is_empty()).collect();
        hits[hits.len().saturating_sub(15)..].iter().for_each(|l| say(l));
        bail!("unity: the export failed (log: {})", log.display());
    }
    unity_fix(&out, edir, say)?;
    say(&format!("xcodeproj: {}", out.join("Unity-iPhone.xcodeproj").display()));
    Ok(())
}

const ANCHOR: &str = r#"    if [ -n \"$SDKROOT\" ] && [ -d \"$SDKROOT\" ]; then"#;
const OVERLAY: &str = concat!(
    r#"    # x86Sim: on Linux, the toolchain plus a libtool stand-in\n"#,
    r#"    if [ \"$(uname -s)\" = Linux ]; then\n"#,
    r#"        LINUX_TC=\"$PROJECT_DIR/Il2CppOutputProject/linux-toolchain\"\n"#,
    r#"        mkdir -p \"$LINUX_TC/usr/bin\"\n"#,
    r#"        for t in \"$UNITY_TOOLCHAIN_DIR\"/usr/bin/*; do ln -sfn \"$t\" \"$LINUX_TC/usr/bin/\"; done\n"#,
    r#"        cp -f \"$PROJECT_DIR/Il2CppOutputProject/linux-libtool\" \"$LINUX_TC/usr/bin/libtool\"\n"#,
    r#"        UNITY_TOOLCHAIN_DIR=\"$LINUX_TC\"\n"#,
    r#"    fi\n"#,
);

/// After the export: the IL2CPP step made to run on Linux. The export carries IL2CPP for macOS
/// (Il2CppOutputProject/IL2CPP/build/deploy_<arch>), which the GameAssembly script phase runs: deploy_<machine> becomes a
/// link to the Linux editor's own. IL2CPP archives the game's C++ with Apple's `libtool -static`: the script phase gets
/// a toolchain overlay with `x86sim tool libtool`. The "Check Unity Framework ABI" phase (validate-tbd.sh) lists symbols
/// with `nm -arch` (llvm-nm on Linux) and declares no inputs, so the framework binary becomes its input (Swift Build
/// could run it before UnityFramework is linked).
pub fn unity_fix(proj: &Path, editor: &Path, say: Say) -> Result<()> {
    let il2cpp = editor.join("Data/il2cpp/build/deploy");
    anyhow::ensure!(il2cpp.join("il2cpp").is_file(), "unity: no Linux IL2CPP in {}", il2cpp.display());
    let dst = proj.join(format!("Il2CppOutputProject/IL2CPP/build/deploy_{}", std::env::consts::ARCH));
    if dst.is_symlink() || dst.is_file() {
        std::fs::remove_file(&dst)?;
    } else if dst.exists() {
        std::fs::remove_dir_all(&dst)?;
    }
    std::os::unix::fs::symlink(&il2cpp, &dst)?;
    let lt = format!("#!/bin/sh\nexec \"{}\" tool libtool --dir \"$(dirname \"$0\")\" \"$@\"\n", tools::exe().display());
    tools::write_file(&proj.join("Il2CppOutputProject"), "linux-libtool", &lt)?;
    let pbx = proj.join("Unity-iPhone.xcodeproj/project.pbxproj");
    let mut s = std::fs::read_to_string(&pbx)?;
    let old = s.clone();
    // the ABI check reads the linked framework: say so, for Swift Build's ordering
    let abi = regex_lite::Regex::new(r#"(isa = PBXShellScriptBuildPhase;\s*buildActionMask = \d+;\s*files = \(\s*\);)(\s*name = "Check Unity Framework ABI";)"#).unwrap();
    if let Some(m) = abi.captures(&s) {
        let (all, one) = (m.get(0).unwrap(), m.get(1).unwrap());
        let mut e = (all.end() + 200).min(s.len());
        while !s.is_char_boundary(e) {
            e -= 1;
        }
        if !s[all.start()..e].contains("inputPaths") {
            s.insert_str(one.end(), "\n\t\t\tinputPaths = (\n\t\t\t\t\"$(BUILT_PRODUCTS_DIR)/UnityFramework.framework/UnityFramework\",\n\t\t\t);");
        }
    }
    if !s.contains("Il2CppOutputProject/linux-libtool") {
        anyhow::ensure!(s.contains(ANCHOR), "unity: the GameAssembly script phase is not the one this knows (no SDKROOT check)");
        s = s.replacen(ANCHOR, &format!("{OVERLAY}{ANCHOR}"), 1);
    }
    if s != old {
        std::fs::write(pbx.with_extension("pbxproj.tmp"), &s)?;
        std::fs::rename(pbx.with_extension("pbxproj.tmp"), &pbx)?;
    }
    let tbd = proj.join("validate-tbd.sh");
    if let Ok(t) = std::fs::read_to_string(&tbd) {
        let nm = "FRAMEWORK_SYMBOLS=$(nm -arch";
        if t.contains(nm) {
            let with = "NM=nm; [ \"$(uname -s)\" = Linux ] && NM=$(command -v llvm-nm || echo /usr/lib/swift/usr/bin/llvm-nm)\nFRAMEWORK_SYMBOLS=$($NM -arch";
            std::fs::write(&tbd, t.replacen(nm, with, 1))?;
        }
    }
    say(&format!("unity: IL2CPP for Linux in {}; libtool stand-in in the IL2CPP script phase", dst.strip_prefix(proj).unwrap_or(&dst).display()));
    Ok(())
}

/// `x86sim tool libtool [--dir DIR] ARGS`: Apple's `libtool -static` as IL2CPP's iOS build calls it
/// (`[-static] [-arch_only ARCH] [-no_warning_for_no_symbols] [-filelist LIST[,DIR]] -o OUT [FILE...]`): llvm-ar
/// (DIR's, the one the overlay links from the build's toolchain, else the Swift toolchain's, else PATH's) writes OUT
/// with a Darwin symbol table. Only static archives.
pub fn libtool(argv: Vec<OsString>) -> Result<i32> {
    let a = crate::dev::tools::strings(argv);
    let (here, a) = match a.first().map(String::as_str) {
        Some("--dir") if a.len() > 1 => (Some(PathBuf::from(&a[1])), &a[2..]),
        _ => (None, &a[..]),
    };
    let (mut out, mut files) = (None, vec![]);
    let mut it = a.iter();
    while let Some(x) = it.next() {
        match x.as_str() {
            "-arch_only" => _ = it.next(),
            "-o" => out = it.next(),
            "-filelist" => {
                let v = it.next().context("-filelist LIST")?;
                let (list, base) = v.split_once(',').unwrap_or((v, ""));
                for l in std::fs::read_to_string(list)?.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    files.push(if base.is_empty() { l.to_string() } else { format!("{base}/{l}") });
                }
            }
            "-dynamic" => bail!("only -static archives (Linux stand-in)"),
            x if x.starts_with('-') => {}
            x => files.push(x.to_string()),
        }
    }
    let out = out.context("no -o (Linux stand-in)")?;
    let ar = here.map(|h| h.join("llvm-ar")).into_iter().chain([PathBuf::from("/usr/lib/swift/usr/bin/llvm-ar")]).chain(crate::dev::shims::on_path("llvm-ar"));
    use std::os::unix::fs::PermissionsExt;
    let ar = ar.into_iter().find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)).context("llvm-ar not found (Linux stand-in)")?;
    let _ = std::fs::remove_file(out);
    let rsp = format!("{out}.rsp");
    std::fs::write(&rsp, files.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join("\n"))?;
    let rc = Command::new(ar).args(["crs", "--format=darwin", out, &format!("@{rsp}")]).status().map(|s| s.code().unwrap_or(1));
    let _ = std::fs::remove_file(&rsp);
    Ok(rc?)
}

// --- NativeScript ---------------------------------------------------------------------------------------------------

/// The NativeScript CLI (`ns`) on Linux for iOS, in DIR (the app's): its own CLI (node_modules/.bin/ns), else npx's,
/// with tools/dev/shells/nativescript/ns-linux.js preloaded (the CLI's macOS-only gates on the iOS platform), the bin
/// tools (xcodebuild -version, xcode-select, xcrun) and the CocoaPods / Flutter shims first on PATH, and CocoaPods' Ruby
/// (the xcodeproj gem the CLI merges xcconfigs with; pod for plugins with a Podfile). After a successful prepare /
/// platform add for iOS: the Linux metadata generator in, the project's file references typed (ns_fix). `ns build ios`
/// calls xcodebuild before that fix: build with x86sim dev build after `ns prepare ios`.
pub fn ns(dir: &Path, args: &[String], say: Say) -> Result<i32> {
    let local = dir.join("node_modules/.bin/ns");
    let mut c = Command::new(if local.is_file() { local.as_path() } else { Path::new("npx") });
    if !local.is_file() {
        c.args(["--yes", "nativescript"]);
    }
    c.envs(crate::dev::env()).args(args).current_dir(dir);
    let h = pod_home();
    if h.join("ruby/bin/ruby").is_file() {
        c.env("GEM_HOME", h.join("gems")).env("GEM_PATH", h.join("gems"));
        path_first(&mut c, &[h.join("bin"), h.join("gems/bin"), h.join("ruby/bin")]);
    } else {
        say("ns (Linux): CocoaPods' Ruby is not installed (x86sim dev setup cocoapods): the CLI's xcconfig step needs its xcodeproj gem");
    }
    let mut first = vec![tools::ready(Place::Bin)?];
    first.extend(crate::dev::shims::path_dirs());
    path_first(&mut c, &first);
    let js = assets().join("shells/nativescript/ns-linux.js");
    let node = std::env::var("NODE_OPTIONS").ok().filter(|o| !o.is_empty()).map_or(String::new(), |o| format!(" {o}"));
    c.env("NODE_OPTIONS", format!("--require \"{}\"{node}", js.display())).env("NS_TELEMETRY_DISABLED", "1");
    let rc = stream(c, say)?;
    let ios = args.iter().any(|a| a == "ios" || a == "iOS");
    let step = args.iter().any(|a| matches!(a.as_str(), "prepare" | "add" | "platform"));
    if rc == 0 && ios && step && dir.join("platforms/ios/internal").is_dir() {
        let generator = metadata_generator(say)?;
        ns_fix(&dir.join("platforms/ios"), &generator, say)?;
    }
    Ok(rc)
}

/// `x86sim tool ns ARGS` in the current directory
pub fn ns_main(argv: Vec<OsString>) -> Result<i32> {
    let args = crate::dev::tools::strings(argv);
    ns(&std::env::current_dir()?, &args, &mut |l| println!("{l}"))
}

/// NativeScript's iOS metadata generator built on Linux (the runtime ships objc-metadata-generator only for macOS; an
/// app's link step runs it to turn the SDK's headers into the metadata its JavaScript calls native code through): its
/// source (NativeScript/ios at the pinned commit, metadata-generator/) against the system's clang and LLVM, with
/// tools/dev/shells/nativescript/metadata-generator-clang22.patch. Built once into
/// data_dir("nativescript")/metadata-generator-<commit>/bin (next to lib/clang/<version>, the system clang's built-in
/// headers, which clang's libraries look for beside the binary); its bin dir.
fn metadata_generator(say: Say) -> Result<PathBuf> {
    let pin = pins::get("nativescript");
    let root = data_dir("nativescript");
    let dest = root.join(format!("metadata-generator-{}", &pin.commit[..12]));
    if dest.join("bin/objc-metadata-generator").is_file() {
        return Ok(dest.join("bin"));
    }
    let cxx = std::env::var("CXX").ok().filter(|c| !c.is_empty()).unwrap_or("clang++".into());
    anyhow::ensure!(crate::dev::shims::on_path(&cxx).is_some(), "nativescript: {cxx} not found (clang and the clang/LLVM development files)");
    let line = |prog: &str, args: &[&str]| crate::dev::output(Path::new(prog), args).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let resource = PathBuf::from(line("clang", &["-print-resource-dir"]).context("clang -print-resource-dir")?);
    let inc = line("llvm-config", &["--includedir"]).unwrap_or("/usr/include".into());
    let libdir = line("llvm-config", &["--libdir"]).unwrap_or("/usr/lib".into());
    anyhow::ensure!(Path::new(&inc).join("clang/Tooling/Tooling.h").is_file(), "nativescript: clang's development headers are missing ({inc}/clang/Tooling/Tooling.h)");
    std::fs::create_dir_all(&root)?;
    let work = tempdir(&root, ".build")?;
    let w = &work.0;
    say(&format!("== NativeScript/ios {}: metadata-generator", &pin.commit[..12]));
    let src = w.join("src");
    let git = |args: &[&str]| {
        let mut c = Command::new("git");
        c.arg("-C").arg(if args[0] == "init" { w } else { &src }).args(args);
        c
    };
    run(git(&["init", "-q", "src"]), "git init", say)?;
    run(git(&["remote", "add", "origin", &pin.repo]), "git remote", say)?;
    run(git(&["sparse-checkout", "set", "metadata-generator"]), "git sparse-checkout", say)?;
    run(git(&["fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", &pin.commit]), "git fetch", say)?;
    run(git(&["checkout", "-q", "FETCH_HEAD"]), "git checkout", say)?;
    let patch = assets().join("shells/nativescript/metadata-generator-clang22.patch");
    run(git(&["apply", &patch.to_string_lossy()]), "git apply", say)?;
    let srcdir = src.join("metadata-generator/src");
    let (obj, out) = (w.join("obj"), w.join("out"));
    for d in [obj.clone(), out.join("bin/lib/clang"), out.join("lib/clang")] {
        std::fs::create_dir_all(d)?;
    }
    let mut cpps = vec![];
    let mut stack = vec![srcdir.clone()];
    while let Some(d) = stack.pop() {
        for p in crate::dev::project::entries(&d) {
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "cpp") {
                cpps.push(p);
            }
        }
    }
    cpps.sort();
    let rver = resource.file_name().unwrap_or_default().to_string_lossy().into_owned();
    say(&format!("== compile ({cxx}, clang {rver})"));
    let jobs: usize = std::env::var("JOBS").ok().and_then(|j| j.parse().ok()).unwrap_or(4).max(1);
    let queue = std::sync::Mutex::new(cpps.iter());
    let failed = std::sync::Mutex::new(vec![]);
    std::thread::scope(|sc| {
        for _ in 0..jobs {
            sc.spawn(|| loop {
                let Some(f) = queue.lock().unwrap().next() else { return };
                let o = obj.join(format!("{}.o", f.strip_prefix(&srcdir).unwrap_or(f).to_string_lossy().replace('/', "_")));
                let mut c = Command::new("nice");
                c.args([&cxx, "-std=c++17", "-O2", "-fno-rtti", "-c"]).arg(f).arg(format!("-I{}", srcdir.display())).arg(format!("-I{inc}")).arg("-I/usr/include/libxml2").arg("-o").arg(o);
                let r = c.stdin(Stdio::null()).output();
                if !r.as_ref().is_ok_and(|r| r.status.success()) {
                    failed.lock().unwrap().push((f.clone(), r.map(|r| String::from_utf8_lossy(&r.stderr).into_owned()).unwrap_or_else(|e| e.to_string())));
                }
            });
        }
    });
    if let Some((f, err)) = failed.into_inner().unwrap().into_iter().next() {
        err.lines().for_each(&mut *say);
        bail!("nativescript: compiling {} failed", f.display());
    }
    let mut objs: Vec<PathBuf> = crate::dev::project::entries(&obj);
    objs.sort();
    let mut link = Command::new(&cxx);
    link.args(&objs).arg("-o").arg(out.join("bin/objc-metadata-generator")).arg(format!("-L{libdir}")).arg(format!("-Wl,-rpath,{libdir}")).args(["-lclang-cpp", "-lLLVM", "-lxml2"]);
    run(link, "linking the metadata generator", say)?;
    std::fs::copy(src.join("metadata-generator/build-step-metadata-generator.py"), out.join("bin/build-step-metadata-generator.py"))?;
    // clang's libraries find their built-in headers at <binary>/../lib/clang/<version>; the build step passes -I. from
    // bin/ too (bin/lib/clang/<version> in the macOS package)
    std::os::unix::fs::symlink(&resource, out.join("lib/clang").join(&rver))?;
    std::os::unix::fs::symlink(&resource, out.join("bin/lib/clang").join(&rver))?;
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&out, &dest)?;
    Ok(dest.join("bin"))
}

/// File types the CLI's pbxproj writer (the `xcode` npm package) leaves `unknown`, by extension
const TYPES: &str = "xcframework:wrapper.xcframework framework:wrapper.framework a:archive.ar bundle:wrapper.plug-in m:sourcecode.c.objc
    mm:sourcecode.cpp.objcpp swift:sourcecode.swift c:sourcecode.c.c cpp:sourcecode.cpp.cpp h:sourcecode.c.h modulemap:sourcecode.module-map
    storyboard:file.storyboard xib:file.xib xcassets:folder.assetcatalog strings:text.plist.strings plist:text.plist.xml json:text.json
    xcprivacy:text.xml png:image.png";

/// A pbxproj's file references with `= undefined;` / `lastKnownFileType = unknown;` spelled out (sweetpad's project
/// reader takes them literally: sources not compiled, an .xcframework copied whole): the text, the references matched
fn type_refs(s: &str) -> (String, usize) {
    let path = regex_lite::Regex::new(r#"path = "?([^";]+)"?;"#).unwrap();
    let mut n = 0;
    let lines: Vec<String> = s
        .split('\n')
        .map(|l| {
            let hit = l.find("isa = PBXFileReference;").is_some_and(|i| l[i..].contains("= undefined;") || l[i..].contains("lastKnownFileType = unknown;"));
            if !hit {
                return l.to_string();
            }
            n += 1;
            let mut l = l.replace(" explicitFileType = undefined;", "").replace(" fileEncoding = undefined;", "");
            if l.contains("lastKnownFileType = unknown;") {
                let ext = path.captures(&l).map(|c| c[1].rsplit('.').next().unwrap_or("").to_string()).unwrap_or_default();
                if let Some(t) = super::lookup(TYPES, &ext) {
                    l = l.replace("lastKnownFileType = unknown;", &format!("lastKnownFileType = {t};"));
                }
            }
            l
        })
        .collect();
    (lines.join("\n"), n)
}

/// After `ns prepare ios`: platforms/ios made to build with Swift Build and run on an arm64 simulator: the Linux metadata
/// generator in internal/metadata-generator-<machine>/bin (what internal/nsld.sh runs at link time), the file
/// references typed, and simulator builds arm64 (nativescript-build.xcconfig excludes arm64 on x86_64 hosts, for an
/// Intel Mac's simulator; x86Sim's, like Apple's on Apple silicon, runs arm64)
fn ns_fix(ios: &Path, generator: &Path, say: Say) -> Result<()> {
    let internal = ios.join("internal");
    let dst = internal.join(format!("metadata-generator-{}/bin", std::env::consts::ARCH));
    if dst.canonicalize().ok() != generator.canonicalize().ok() {
        let parent = dst.parent().unwrap();
        let _ = std::fs::remove_dir_all(parent);
        std::fs::create_dir_all(parent)?;
        std::os::unix::fs::symlink(generator, &dst)?;
    }
    let mut n = 0;
    for x in crate::dev::project::entries(ios).into_iter().filter(|p| p.extension().is_some_and(|e| e == "xcodeproj")) {
        let pbx = x.join("project.pbxproj");
        let Ok(s) = std::fs::read_to_string(&pbx) else { continue };
        let (fixed, k) = type_refs(&s);
        n += k;
        if fixed != s {
            std::fs::write(pbx.with_extension("pbxproj.tmp"), fixed)?;
            std::fs::rename(pbx.with_extension("pbxproj.tmp"), &pbx)?;
        }
    }
    let xc = internal.join("nativescript-build.xcconfig");
    let arch = std::fs::read_to_string(&xc).ok().is_some_and(|s| {
        let from = "EXCLUDED_ARCHS[sdk=iphonesimulator*] = i386 armv6 armv7 armv7s armv8 $(EXCLUDED_ARCHS_$(NATIVE_ARCH_64_BIT))";
        s.contains(from) && std::fs::write(&xc, s.replace(from, "EXCLUDED_ARCHS[sdk=iphonesimulator*] = i386 armv6 armv7 armv7s armv8 x86_64")).is_ok()
    });
    say(&format!(
        "nativescript: Linux metadata generator in {}; {n} file references typed; {}",
        dst.strip_prefix(ios).unwrap_or(&dst).display(),
        if arch { "simulator builds arm64" } else { "architectures unchanged" }
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_refs() {
        let s = "\t\tA /* x.swift */ = {isa = PBXFileReference; explicitFileType = undefined; fileEncoding = undefined; lastKnownFileType = unknown; name = \"x.swift\"; path = \"src/x.swift\"; sourceTree = \"<group>\"; };\n\t\tB = {isa = PBXFileReference; lastKnownFileType = unknown; path = Foo.xcframework; };\n\t\tC = {isa = PBXFileReference; lastKnownFileType = sourcecode.c.h; path = y.h; };";
        let (t, n) = type_refs(s);
        assert_eq!(n, 2);
        assert!(t.contains("{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; name"));
        assert!(t.contains("lastKnownFileType = wrapper.xcframework; path = Foo.xcframework"));
        assert!(t.ends_with("path = y.h; };"));
    }

    #[test]
    fn unity_fix_edits() {
        let d = std::env::temp_dir().join(format!("x86sim-unityfix-{}", std::process::id()));
        let ed = d.join("Editor");
        std::fs::create_dir_all(ed.join("Data/il2cpp/build/deploy")).unwrap();
        std::fs::write(ed.join("Data/il2cpp/build/deploy/il2cpp"), "").unwrap();
        let p = d.join("out");
        std::fs::create_dir_all(p.join("Il2CppOutputProject/IL2CPP/build")).unwrap();
        std::fs::create_dir_all(p.join("Unity-iPhone.xcodeproj")).unwrap();
        let pbx = format!("\t\tX = {{\n\t\t\tisa = PBXShellScriptBuildPhase;\n\t\t\tbuildActionMask = 2147483647;\n\t\t\tfiles = (\n\t\t\t);\n\t\t\tname = \"Check Unity Framework ABI\";\n\t\t}};\n\t\t\tshellScript = \"x\\n{ANCHOR}\\n\";\n");
        std::fs::write(p.join("Unity-iPhone.xcodeproj/project.pbxproj"), &pbx).unwrap();
        std::fs::write(p.join("validate-tbd.sh"), "FRAMEWORK_SYMBOLS=$(nm -arch arm64 x)\n").unwrap();
        unity_fix(&p, &ed, &mut |_| {}).unwrap();
        let once = std::fs::read_to_string(p.join("Unity-iPhone.xcodeproj/project.pbxproj")).unwrap();
        assert!(once.contains("files = (\n\t\t\t);\n\t\t\tinputPaths = (\n\t\t\t\t\"$(BUILT_PRODUCTS_DIR)/UnityFramework.framework/UnityFramework\",\n\t\t\t);\n\t\t\tname = \"Check"));
        assert!(once.contains(&format!("x\\n{OVERLAY}{ANCHOR}")));
        unity_fix(&p, &ed, &mut |_| {}).unwrap();
        assert_eq!(std::fs::read_to_string(p.join("Unity-iPhone.xcodeproj/project.pbxproj")).unwrap(), once);
        assert!(std::fs::read_to_string(p.join("validate-tbd.sh")).unwrap().starts_with("NM=nm; [ \"$(uname -s)\" = Linux ]"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
