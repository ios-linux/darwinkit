//! `x86sim dev setup flutter`: Flutter ships its iOS AOT compiler, gen_snapshot, as a macOS binary only. This builds
//! the same compiler from the Dart SDK at the revision the Flutter on PATH pins (DEPS' dart_revision), targeting iOS
//! from a Linux host (tools/dev/flutter/dart-ios-target-on-linux.patch: one GN argument), and puts it where Flutter
//! looks: bin/cache/artifacts/engine/ios-release/gen_snapshot_arm64, the macOS one kept beside it as
//! gen_snapshot_arm64.macos (move it back to undo). Each step is skipped when done; a Flutter upgrade restores the macOS
//! binary, and the build asks for this step again.
//!
//! Network: depot_tools (chromium.googlesource.com) and the Dart SDK with its build dependencies (dart.googlesource.com,
//! 7 GB on disk); `gclient sync` runs the Dart SDK's DEPS hooks, which download prebuilt build tools (clang, gn, ninja,
//! sysroots, a bootstrap Dart SDK) that run during the build. `flutter precache --ios` fetches Flutter's iOS engine
//! artifacts. Env: FLUTTER (default: flutter on PATH), FLUTTER_IOS_WORK (default ~/.cache/omarchy-apple-dev/flutter).
use super::super::{assets, home, stream, which};
use super::Say;
use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The Dart revision a Flutter checkout's DEPS pins
pub fn dart_revision(deps: &str) -> Option<String> {
    let re = regex_lite::Regex::new(r"(?m)^ *'dart_revision': '([0-9a-f]*)',").unwrap();
    re.captures(deps).map(|c| c[1].to_string()).filter(|r| !r.is_empty())
}

fn install_exe(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = to.with_extension("x86sim-tmp");
    std::fs::copy(from, &tmp).with_context(|| format!("{} -> {}", from.display(), to.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, to)?;
    Ok(())
}

/// GEN_SNAPSHOT as the ios-release gen_snapshot_arm64 of the Flutter at ROOT (the macOS one kept as .macos; ios-profile
/// needs a profile-mode VM, which is not built: only its macOS binary is moved aside)
pub fn place(root: &Path, gen_snapshot: &Path) -> Result<()> {
    let built = std::fs::read(gen_snapshot)?;
    for mode in ["ios-release", "ios-profile"] {
        let dir = root.join("bin/cache/artifacts/engine").join(mode);
        if !dir.is_dir() {
            continue;
        }
        let gs = dir.join("gen_snapshot_arm64");
        let mac = dir.join("gen_snapshot_arm64.macos");
        if gs.is_file() && std::fs::read(&gs)? != built && !mac.exists() {
            std::fs::rename(&gs, &mac)?;
        }
        if mode == "ios-release" {
            install_exe(gen_snapshot, &gs)?;
        }
    }
    Ok(())
}

fn run(c: &mut Command, what: &str, say: Say) -> Result<()> {
    let rc = stream(std::mem::replace(c, Command::new("")), say)?;
    ensure!(rc == 0, "{what} failed (exit {rc})");
    Ok(())
}

pub fn install(say: Say) -> Result<i32> {
    let flutter = std::env::var_os("FLUTTER").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| which("flutter"));
    let Some(flutter) = flutter else { bail!("flutter is not on PATH; set FLUTTER=/path/to/flutter/bin/flutter") };
    let root = std::fs::canonicalize(&flutter)?.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    let work = std::env::var_os("FLUTTER_IOS_WORK").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".cache/omarchy-apple-dev/flutter"));
    std::fs::create_dir_all(&work)?;
    let (arch, out_dir) = match std::env::consts::ARCH {
        "x86_64" => ("simarm64", "ProductSIMARM64"),
        "aarch64" => ("arm64", "ProductARM64"),
        a => bail!("unsupported host architecture {a}"),
    };
    let rev = dart_revision(&std::fs::read_to_string(root.join("DEPS")).unwrap_or_default()).with_context(|| format!("could not read dart_revision from {}", root.join("DEPS").display()))?;
    say(&format!("== Flutter at {} pins Dart {rev}", root.display()));

    say("== 1. Flutter's iOS engine artifacts");
    let cache = root.join("bin/cache/artifacts/engine/ios-release");
    if !cache.join("Flutter.xcframework").is_dir() {
        let skip = ["--no-android", "--no-web", "--no-linux", "--no-windows", "--no-macos", "--no-fuchsia", "--no-universal"];
        run(Command::new(&flutter).args(["precache", "--ios"]).args(skip), "flutter precache", say)?;
    }
    let built = work.join(format!("gen_snapshot-{rev}"));
    if !built.is_file() {
        say(&format!("== 2. Dart SDK source at {rev}"));
        let depot = work.join("depot_tools");
        if !depot.is_dir() {
            run(Command::new("git").args(["clone", "-q", "--depth", "1", "https://chromium.googlesource.com/chromium/tools/depot_tools.git"]).arg(&depot), "cloning depot_tools", say)?;
        }
        let path = std::env::join_paths(std::iter::once(depot.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())))?;
        let tool = |p: &str| {
            let mut c = Command::new(p);
            c.env("PATH", &path).env("DEPOT_TOOLS_UPDATE", "0");
            c
        };
        let dart = work.join("dart");
        std::fs::create_dir_all(&dart)?;
        std::fs::write(
            dart.join(".gclient"),
            "solutions = [\n  {\n    \"name\": \"sdk\",\n    \"url\": \"https://dart.googlesource.com/sdk.git\",\n    \"deps_file\": \"DEPS\",\n    \"managed\": True,\n    \"custom_vars\": {\"download_emscripten\": False, \"checkout_llvm\": False},\n  },\n]\n",
        )?;
        let sdk = dart.join("sdk");
        let head = tool("git").arg("-C").arg(&sdk).args(["rev-parse", "HEAD"]).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        if head.as_deref() != Some(rev.as_str()) {
            // a previous revision's patch would block the checkout; it is applied again below
            if sdk.join(".git").is_dir() {
                run(tool("git").arg("-C").arg(&sdk).args(["checkout", "-q", "--", "runtime/BUILD.gn", "runtime/runtime_args.gni"]), "git checkout", say)?;
            }
            run(tool("gclient").args(["sync", "--no-history", "-D", "-r", &format!("sdk@{rev}")]).current_dir(&dart), "gclient sync", say)?;
        }
        say("== 3. gen_snapshot targeting iOS, hosted on Linux");
        if !std::fs::read_to_string(sdk.join("runtime/runtime_args.gni")).unwrap_or_default().contains("dart_target_os_override") {
            run(tool("git").arg("-C").arg(&sdk).arg("apply").arg(assets().join("flutter/dart-ios-target-on-linux.patch")), "applying the iOS target patch", say)?;
        }
        run(tool("python3").args(["tools/build.py", "-m", "product", "-a", arch, "--gn-args=dart_target_os_override=\"ios\"", "gen_snapshot"]).current_dir(&sdk), "building gen_snapshot", say)?;
        install_exe(&sdk.join("out").join(out_dir).join("gen_snapshot"), &built)?;
    }

    say("== 4. Put it where Flutter looks");
    place(&root, &built)?;
    let v = Command::new(cache.join("gen_snapshot_arm64")).arg("--version").output()?;
    let text = [v.stdout, v.stderr].concat();
    say(String::from_utf8_lossy(&text).lines().next().unwrap_or(""));
    say("Done. Build an app with: x86sim dev flutter build <flutter app dir>");
    Ok(0)
}
