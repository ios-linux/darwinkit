//! The no-Xcode mode (`x86sim dev setup --mode no-xcode`): build files without Xcode.xip, in
//! $XDG_DATA_HOME/omarchy-apple-dev/sdk-free:
//!   - iPhoneOS.sdk: link stubs (.tbd) cut from the shared cache of a connected iPhone, or of Apple's public iOS update
//!     download when none is (--ipsw[=BUILD], --device MODEL; SDKFREE_IPSW, SDKFREE_DEVICE), the public Objective-C
//!     runtime headers and the headers in tools/dev/nosdk/headers; toolset/ (ld64.lld, dsymutil); bin/actool;
//!   - swift/res: the Swift standard library modules built from the compiler's own source release, and the overlay
//!     modules (ObjectiveC, Darwin, Dispatch, CoreGraphics, Foundation) from the last open ones (swift-5.3) over a
//!     Darwin include tree from apple-oss-distributions.
//!
//! Test hooks: SDKFREE_TBD_DIR (ready .tbd files: no cache), SDKFREE_DSC_DIR (an unpacked shared cache: no download),
//! SDKFREE_ACTOOL (no actool build), SDKFREE_TMP (the download's scratch dir).
use super::super::status::Piece;
use super::super::{assets, data_dir, home as user_home, pins, stream, which};
use super::pods::{sh, tempdir};
use super::sdk::{fetch_commit, install};
use super::{download, Say};
use crate::dev::var as env;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// $SDKFREE_HOME, else $XDG_DATA_HOME/omarchy-apple-dev/sdk-free
pub fn home() -> PathBuf {
    std::env::var_os("SDKFREE_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| data_dir("sdk-free"))
}

fn sysroot() -> PathBuf {
    home().join("iPhoneOS.sdk")
}

fn res() -> PathBuf {
    home().join("swift/res")
}

pub fn piece() -> Piece {
    let swift = res().join("iphoneos/Foundation.swiftmodule").is_dir();
    let fix = "x86sim dev setup toolchain --mode no-xcode";
    match (sysroot().join("usr/lib/libSystem.tbd").is_file(), swift) {
        (true, true) => Piece::new("sysroot", "No-Xcode sysroot", "ok", format!("{} with the Swift modules", sysroot().display()), ""),
        (true, false) => Piece::new("sysroot", "No-Xcode sysroot", "warn", "link stubs and headers; the Swift modules are not built yet", fix),
        _ => Piece::new("sysroot", "No-Xcode sysroot", "missing", "not built yet (from a connected iPhone, or Apple's public iOS update)", fix),
    }
}

/// cp -R FROM/. TO/ (or a file)
fn cp(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(if from.is_dir() { to } else { to.parent().unwrap() })?;
    let src = if from.is_dir() { from.join(".") } else { from.to_path_buf() };
    sh(Command::new("cp").arg("-R").arg(src).arg(to))
}

fn out(c: &mut Command) -> Result<String> {
    let o = c.stderr(Stdio::inherit()).output().with_context(|| format!("running {:?}", c.get_program()))?;
    anyhow::ensure!(o.status.success(), "{:?} failed", c.get_program());
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The images whose link stubs the sysroot carries (the Swift ones and UIKitCore are optional: iOS 27 folds UIKitCore
/// into UIKit, and the Swift overlay libraries differ by release)
const IMAGES: &str = "/usr/lib/libSystem.B.dylib /usr/lib/libobjc.A.dylib /usr/lib/libc++.1.dylib /usr/lib/libc++abi.dylib \
    /System/Library/Frameworks/CoreFoundation.framework/CoreFoundation \
    /System/Library/Frameworks/Foundation.framework/Foundation \
    /System/Library/Frameworks/CoreGraphics.framework/CoreGraphics \
    /System/Library/Frameworks/QuartzCore.framework/QuartzCore /System/Library/Frameworks/UIKit.framework/UIKit \
    /System/Library/Frameworks/UIKitCore.framework/UIKitCore /System/Library/Frameworks/SwiftUI.framework/SwiftUI \
    /System/Library/Frameworks/SwiftUICore.framework/SwiftUICore \
    /System/Library/Frameworks/Combine.framework/Combine \
    /System/Library/Frameworks/CoreTransferable.framework/CoreTransferable \
    /System/Library/Frameworks/DeveloperToolsSupport.framework/DeveloperToolsSupport \
    /usr/lib/swift/libswiftCore.dylib /usr/lib/swift/libswiftSwiftOnoneSupport.dylib \
    /usr/lib/swift/libswift_Concurrency.dylib /usr/lib/swift/libswift_StringProcessing.dylib \
    /usr/lib/swift/libswift_RegexParser.dylib /usr/lib/swift/libswiftDarwin.dylib \
    /usr/lib/swift/libswiftObjectiveC.dylib /usr/lib/swift/libswiftDispatch.dylib \
    /usr/lib/swift/libswiftCoreFoundation.dylib /usr/lib/swift/libswiftFoundation.dylib \
    /usr/lib/swift/libswiftCoreGraphics.dylib /usr/lib/swift/libswiftUIKit.dylib \
    /usr/lib/swift/libswiftQuartzCore.dylib";

fn optional_image(i: &str) -> bool {
    i.ends_with("/UIKitCore") || i.starts_with("/usr/lib/swift/") || ["/SwiftUI", "/SwiftUICore", "/Combine", "/CoreTransferable", "/DeveloperToolsSupport"].iter().any(|s| i.ends_with(s))
}

/// The sysroot, the linker toolset and actool. Safe to run again: finished pieces are skipped.
pub fn setup(say: Say) -> Result<i32> {
    let h = home();
    std::fs::create_dir_all(&h)?;
    say("== 1. linker toolset (ld64.lld, dsymutil)");
    if !h.join("toolset/ld64.lld").is_file() {
        let tmp = tempdir(&std::env::temp_dir(), "x86sim-toolset")?;
        download(pins::get("sdkfree_toolset"), &tmp.0.join("t.tar.gz"), say)?;
        sh(Command::new("tar").arg("-xzf").arg(tmp.0.join("t.tar.gz")).arg("-C").arg(&tmp.0))?;
        std::fs::create_dir_all(h.join("toolset"))?;
        if tmp.0.join("bin/llvm").is_file() {
            let llvm = h.join("toolset/llvm");
            install(&tmp.0.join("bin/llvm"), &llvm, 0o755)?;
            // #528: raise PT_GNU_STACK p_memsz to 8 MiB on static musl ELF64 tools so ThinLTO workers
            // do not overflow musl's 128 KiB default thread stack.
            raise_elf_gnu_stack(&llvm)?;
            for b in ["ld64.lld", "dsymutil", "lipo", "llvm-objcopy"] {
                let dst = h.join("toolset").join(b);
                let _ = std::fs::remove_file(&dst);
                std::os::unix::fs::symlink("llvm", &dst)?;
            }
        } else {
            for b in ["ld64.lld", "dsymutil"] {
                let dst = h.join("toolset").join(b);
                install(&tmp.0.join("bin").join(b), &dst, 0o755)?;
                raise_elf_gnu_stack(&dst)?;
            }
        }
    }
    say("== 2. Objective-C runtime headers (public source, pinned commit)");
    let p = pins::get("objc4");
    let objc4 = user_home().join(".cache/omarchy-apple-dev").join(format!("objc4-{}", p.commit));
    fetch_commit(&p.repo, &p.commit, &objc4)?;

    say("== 3. link stubs (phone or public IPSW)");
    let tbd = match env("SDKFREE_TBD_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let tbd = h.join("cache/tbd");
            if !tbd.join("UIKit.tbd").is_file() {
                cut_stubs(&tbd, say)?;
            }
            tbd
        }
    };

    say("== 4. assemble the sysroot");
    let sr = sysroot();
    for d in ["usr/include/objc", "usr/lib/swift", "System/Library/Frameworks"] {
        std::fs::create_dir_all(sr.join(d))?;
    }
    for f in ["objc.h", "objc-api.h", "NSObject.h", "NSObjCRuntime.h", "runtime.h", "message.h", "Protocol.h"] {
        std::fs::copy(objc4.join("runtime").join(f), sr.join("usr/include/objc").join(f))?;
    }
    std::fs::copy(objc4.join("APPLE_LICENSE"), sr.join("usr/include/objc/APPLE_LICENSE"))?;
    // ipsw writes arm64e stubs; third-party apps are arm64, which exports the same names
    let stub = |from: &Path, to: &Path| -> Result<()> {
        let s = std::fs::read_to_string(from).with_context(|| from.display().to_string())?;
        std::fs::create_dir_all(to.parent().unwrap())?;
        Ok(std::fs::write(to, s.replace("[ arm64e-ios ]", "[ arm64-ios, arm64e-ios ]"))?)
    };
    for (from, to) in [("libSystem.B.dylib", "libSystem"), ("libobjc.A.dylib", "libobjc"), ("libc++.1.dylib", "libc++"), ("libc++abi.dylib", "libc++abi")] {
        stub(&tbd.join(format!("{from}.tbd")), &sr.join(format!("usr/lib/{to}.tbd")))?;
    }
    for f in ["UIKit", "UIKitCore", "Foundation", "CoreFoundation", "CoreGraphics", "QuartzCore", "SwiftUI", "SwiftUICore", "Combine", "CoreTransferable", "DeveloperToolsSupport"] {
        let t = tbd.join(format!("{f}.tbd"));
        if t.is_file() {
            stub(&t, &sr.join(format!("System/Library/Frameworks/{f}.framework/{f}.tbd")))?;
        }
    }
    // the Swift runtime stubs (libswiftCore and the overlay libraries the cache has)
    for e in std::fs::read_dir(&tbd)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(name) = n.strip_prefix("libswift").and_then(|r| r.strip_suffix(".dylib.tbd")) {
            stub(&e.path(), &sr.join(format!("usr/lib/swift/libswift{name}.tbd")))?;
        }
    }
    cp(&assets().join("nosdk/headers"), &sr)?;
    // Flutter reads the platform and build from the SDK directory
    if let Ok(b) = std::fs::read(h.join("cache/device-info.json")) {
        let info: serde_json::Value = serde_json::from_slice(&b)?;
        let mut d = plist::Dictionary::new();
        d.insert("ProductName".into(), "iPhone OS".into());
        d.insert("ProductVersion".into(), info["ProductVersion"].as_str().unwrap_or("").into());
        d.insert("ProductBuildVersion".into(), info["BuildVersion"].as_str().unwrap_or("").into());
        plist::to_file_xml(sr.join("System/Library/CoreServices/SystemVersion.plist"), &d)?;
    }
    say(&format!("sysroot: {}", sr.display()));

    say("== 5. asset catalog compiler");
    std::fs::create_dir_all(h.join("bin"))?;
    if let Some(a) = env("SDKFREE_ACTOOL") {
        install(Path::new(&a), &h.join("bin/actool"), 0o755)?;
    } else if !h.join("bin/actool").is_file() {
        install(&super::sdk::build_actool(say)?, &h.join("bin/actool"), 0o755)?;
    }
    // the build commands (cc.sh, flutter-build.sh, ...) and the shims, for this x86sim
    crate::dev::nosdk::write_wrappers()?;
    Ok(0)
}

/// The shared cache (from the iPhone, or Apple's iOS update), cut into .tbd stubs in TBD; the cache is deleted after
fn cut_stubs(tbd: &Path, say: Say) -> Result<()> {
    let h = home();
    let ipsw = user_home().join(".local/bin/ipsw");
    anyhow::ensure!(ipsw.is_file(), "ipsw is missing: x86sim dev setup toolchain");
    let pmd3 = super::device::venv().join("bin/pymobiledevice3");
    let device = env("SDKFREE_DEVICE").unwrap_or_else(|| "iPhone16,2".into());
    let ipsw_src = env("SDKFREE_IPSW");
    let dsc = env("SDKFREE_DSC_DIR").map(PathBuf::from).unwrap_or_else(|| h.join("cache/dsc"));
    let find_cache = |d: &Path| -> Option<PathBuf> {
        let o = Command::new("find").arg(d).args(["-name", "dyld_shared_cache_arm64e", "-print", "-quit"]).stderr(Stdio::null()).output().ok()?;
        Some(PathBuf::from(String::from_utf8_lossy(&o.stdout).trim())).filter(|p| !p.as_os_str().is_empty())
    };
    let ipsw_cmd = |args: &[&str]| {
        let mut c = Command::new(&ipsw);
        c.args(["download", "ipsw", "--device", &device]).args(args);
        c
    };
    let phone = || Command::new(&pmd3).args(["lockdown", "info"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    let mut cleanup = false;
    if find_cache(&dsc).is_none() {
        if ipsw_src.is_some() || !phone() {
            // no usable phone: the shared cache comes from Apple's public iOS update download
            let (build, latest) = match ipsw_src.as_deref() {
                Some(b) if b != "auto" => (b.to_string(), None),
                _ => (out(&mut ipsw_cmd(&["--latest", "--show-latest-build"]))?, Some(out(&mut ipsw_cmd(&["--latest", "--show-latest-version"]))?)),
            };
            let urls = out(&mut ipsw_cmd(&["--build", &build, "--urls"]))?;
            let url = urls.split_whitespace().find(|u| u.starts_with("https://") && u.ends_with("Restore.ipsw")).with_context(|| format!("no IPSW found for {device} build {build}"))?.to_string();
            // the version from the file name (DEVICE_VERSION_BUILD_Restore.ipsw) unless the latest was asked
            let ver = match latest {
                Some(v) => v,
                None => url
                    .rsplit('/')
                    .next()
                    .and_then(|f| f.strip_prefix(&format!("{device}_")))
                    .and_then(|f| f.strip_suffix(&format!("_{build}_Restore.ipsw")))
                    .map(String::from)
                    .with_context(|| format!("cannot read the iOS version for build {build} from {url}"))?,
            };
            std::fs::create_dir_all(h.join("cache"))?;
            std::fs::write(h.join("cache/device-info.json"), format!("{{\"ProductVersion\":\"{ver}\",\"BuildVersion\":\"{build}\"}}\n"))?;
            let fuse = apfs_fuse(say)?;
            say(&format!("Downloading the shared cache of {device} iOS {ver} ({build}) from Apple (several GB, once; it is deleted after the stubs are cut)"));
            let tmp = env("SDKFREE_TMP").map(PathBuf::from).unwrap_or_else(|| h.join("cache/tmp"));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp)?;
            let mut c = Command::new(&ipsw);
            // TMPDIR keeps ipsw's partial download off /tmp
            c.args(["extract", "--dyld", "--dyld-arch", "arm64e", "--remote", &url, "-o"]).arg(&dsc).env("TMPDIR", &tmp).env("IPSW_APFS_FUSE_PATH", &fuse);
            anyhow::ensure!(stream(c, say)? == 0, "ipsw extract failed");
            cleanup = true;
        } else {
            say("Copying the shared cache from the iPhone (about 7 GB, once; it is deleted after the stubs are cut)");
            from_phone(&pmd3, &dsc, say)?;
        }
    }
    let cache = find_cache(&dsc).context("no dyld_shared_cache_arm64e in the download")?;
    std::fs::create_dir_all(tbd)?;
    for image in IMAGES.split_whitespace() {
        let ok = Command::new(&ipsw).args(["dyld", "tbd"]).arg(&cache).arg(image).arg("-o").arg(tbd).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        match (ok, optional_image(image)) {
            (true, _) => {}
            (false, true) => say(&format!("note: {image} is not in this cache")),
            (false, false) => bail!("failed: {image}"),
        }
    }
    say(&format!("stubs written to {}", tbd.display()));
    if cleanup && dsc == h.join("cache/dsc") {
        let _ = std::fs::remove_dir_all(&dsc);
        let _ = std::fs::remove_dir_all(env("SDKFREE_TMP").map(PathBuf::from).unwrap_or_else(|| h.join("cache/tmp")));
    }
    Ok(())
}

/// The shared cache over the developer tunnel (sudo for the USB tunnel); the tunnel stops when this returns
fn from_phone(pmd3: &Path, dsc: &Path, say: Say) -> Result<()> {
    let log = tempdir(&std::env::temp_dir(), "x86sim-tunnel")?;
    let f = std::fs::File::create(log.0.join("log"))?;
    let tunnel = Command::new("sudo").arg(pmd3).args(["lockdown", "start-tunnel"]).stdout(f.try_clone()?).stderr(f).stdin(Stdio::null()).spawn()?;
    // stopped by its PID (sudo passes the signal on)
    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
            let _ = self.0.wait();
        }
    }
    let _stop = Stop(tunnel);
    let field = |text: &str, key: &str| text.split(key).nth(1).and_then(|r| r.split_whitespace().next()).map(String::from);
    let mut rsd = None;
    for _ in 0..30 {
        let text = std::fs::read_to_string(log.0.join("log")).unwrap_or_default();
        if let (Some(host), Some(port)) = (field(&text, "RSD Address: "), field(&text, "RSD Port: ")) {
            rsd = Some((host, port));
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let (host, port) = rsd.with_context(|| format!("the tunnel did not start: {}", std::fs::read_to_string(log.0.join("log")).unwrap_or_default()))?;
    let mut c = Command::new(pmd3);
    c.args(["developer", "fetch-symbols", "download"]).arg(dsc).args(["--rsd", &host, &port]);
    anyhow::ensure!(stream(c, say)? == 0, "fetching the shared cache failed");
    let info = out(Command::new(pmd3).args(["lockdown", "info"]))?;
    std::fs::write(home().join("cache/device-info.json"), format!("{info}\n"))?;
    Ok(())
}

/// apfs-fuse (ipsw mounts the iOS update's system image with it), built from a pinned commit
fn apfs_fuse(say: Say) -> Result<PathBuf> {
    if let Some(p) = env("IPSW_APFS_FUSE_PATH").map(PathBuf::from).filter(|p| p.is_file()) {
        return Ok(p);
    }
    let fuse = home().join("bin/apfs-fuse");
    if fuse.is_file() {
        return Ok(fuse);
    }
    let header = || {
        let Ok(mut c) = Command::new("cc").args(["-DFUSE_USE_VERSION=32", "-E", "-"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
        use std::io::Write;
        let _ = c.stdin.take().map(|mut i| i.write_all(b"#include <fuse3/fuse.h>\n"));
        c.wait().is_ok_and(|s| s.success())
    };
    anyhow::ensure!(
        ["cmake", "git", "cc"].iter().all(|t| which(t).is_some()) && header(),
        "apfs-fuse is missing and cannot be built: install the fuse3 headers, cmake, a C/C++ compiler, bzip2 and zlib (docs/BUILDING-APPS.md lists the package names per distribution)"
    );
    let p = pins::get("apfs_fuse");
    let src = user_home().join(".cache/omarchy-apple-dev").join(format!("apfs-fuse-{}", p.commit));
    if !src.join(".git").is_dir() {
        fetch_commit(&p.repo, &p.commit, &src)?;
        sh(Command::new("git").arg("-C").arg(&src).args(["submodule", "update", "-q", "--init", "--recursive"]))?;
    }
    say("Building apfs-fuse (ipsw uses it to read the iOS update)");
    // newer GCC and libstdc++ no longer leak uint32_t into every translation unit
    sh(Command::new("cmake")
        .arg("-S")
        .arg(&src)
        .arg("-B")
        .arg(src.join("build"))
        .args(["-DCMAKE_BUILD_TYPE=Release", "-DCMAKE_POLICY_VERSION_MINIMUM=3.5", "-DCMAKE_CXX_FLAGS=-include cstdint"])
        .stdout(Stdio::null()))?;
    sh(Command::new("cmake").arg("--build").arg(src.join("build")).arg("-j").stdout(Stdio::null()))?;
    std::fs::create_dir_all(fuse.parent().unwrap())?;
    install(&src.join("build/apfs-fuse"), &fuse, 0o755)?;
    Ok(fuse)
}

/// The swiftc on PATH, its toolchain's root and its release tag (as the swift repository names it)
fn compiler() -> Result<(PathBuf, PathBuf, String)> {
    let swiftc = which("swiftc").context("swiftc is not on PATH: x86sim dev setup swift")?;
    let tc = std::fs::canonicalize(&swiftc)?.parent().and_then(Path::parent).context("swiftc's toolchain")?.to_path_buf();
    let o = Command::new(&swiftc).arg("--version").output()?;
    let v = String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout);
    let mut tag =
        v.split(['(', ')']).find(|w| w.starts_with("swift-") && w.ends_with("-RELEASE")).with_context(|| format!("cannot read the release tag from: {}", v.lines().next().unwrap_or("")))?.to_string();
    // swiftc says swift-6.4-RELEASE where the repository's tag is swift-6.4.0-RELEASE
    let exists = |t: &str| {
        Command::new("git")
            .args(["ls-remote", "--exit-code", "--tags", "https://github.com/swiftlang/swift", &format!("refs/tags/{t}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if let Some(t) = env("SWIFT_SRC_TAG") {
        tag = t;
    } else if !exists(&tag) {
        tag = tag.replace("-RELEASE", ".0-RELEASE");
    }
    Ok((swiftc, tc, tag))
}

fn min() -> String {
    env("NOSDK_SWIFT_MIN").unwrap_or_else(|| "17.0".into())
}

/// swiftc ARGS, its output in LOG (the tail said on failure)
fn swiftc(swiftc: &Path, args: &[String], log: &Path, say: Say) -> Result<()> {
    std::fs::create_dir_all(log.parent().unwrap())?;
    let f = std::fs::File::create(log)?;
    let ok = Command::new(swiftc).args(args).stdout(f.try_clone()?).stderr(f).status()?.success();
    if !ok {
        let t = std::fs::read_to_string(log).unwrap_or_default();
        for l in t.lines().rev().take(30).collect::<Vec<_>>().into_iter().rev() {
            say(l);
        }
        bail!("swiftc failed (log: {})", log.display());
    }
    Ok(())
}

/// Copies a built module into the resource dir (and DIRS)
fn install_module(name: &str, built: &Path, dirs: &[PathBuf]) -> Result<()> {
    for d in dirs {
        let m = d.join(format!("{name}.swiftmodule"));
        std::fs::create_dir_all(&m)?;
        std::fs::copy(built, m.join("arm64-apple-ios.swiftmodule"))?;
        let doc = built.with_extension("swiftdoc");
        if doc.is_file() {
            std::fs::copy(&doc, m.join("arm64-apple-ios.swiftdoc"))?;
        }
    }
    Ok(())
}

fn built(name: &str) -> bool {
    res().join(format!("iphoneos/{name}.swiftmodule/arm64-apple-ios.swiftmodule")).is_file()
}

/// gyb (the Swift tree's own generator, a Python program) FILE.gyb into OUT
fn gyb(src: &Path, file: &Path, out: &Path, defs: &[String]) -> Result<()> {
    std::fs::create_dir_all(out.parent().unwrap())?;
    let o = Command::new("python3").arg(src.join("utils/gyb.py")).arg("-DCMAKE_SIZEOF_VOID_P=8").args(defs).arg("-o").arg(out).arg(file).output().context("python3 (gyb)")?;
    anyhow::ensure!(o.status.success(), "gyb {}: {}", file.display(), String::from_utf8_lossy(&o.stderr).chars().rev().take(400).collect::<String>().chars().rev().collect::<String>());
    Ok(())
}

/// The swiftc feature flags a stdlib module builds with, from the source tree's own CMake files
pub fn features(src: &Path, cmake: &[&str]) -> Result<Vec<String>> {
    let (mut exp, mut up) = (vec![], vec![]);
    let re = regex_lite::Regex::new(r#""-enable-(experimental|upcoming)-feature"\s+"([A-Za-z0-9]+)""#).unwrap();
    for f in cmake {
        let t = std::fs::read_to_string(src.join("stdlib").join(f)).with_context(|| f.to_string())?;
        for c in re.captures_iter(&t) {
            let v = if &c[1] == "experimental" { &mut exp } else { &mut up };
            if !v.contains(&c[2].to_string()) {
                v.push(c[2].to_string());
            }
        }
    }
    let mut a = vec![];
    for f in exp.into_iter().filter(|f| f != "Embedded") {
        a.extend(["-enable-experimental-feature".into(), f]);
    }
    for f in up {
        a.extend(["-enable-upcoming-feature".into(), f]);
    }
    Ok(a)
}

/// The core stdlib's sources: the CMake list's EMBEDDED / NORMAL entries + the SIMD vector files, .gyb ones generated
pub fn core_files(src: &Path, gen: &Path) -> Result<Vec<PathBuf>> {
    let core = src.join("stdlib/public/core");
    let cm = std::fs::read_to_string(core.join("CMakeLists.txt"))?;
    let re = regex_lite::Regex::new(r#"(?m)^\s*(?:EMBEDDED|NORMAL)\s+"?([^\s"]+\.swift(?:\.gyb)?)"?\s*(?:#.*)?$"#).unwrap();
    let mut names: Vec<String> = re.captures_iter(&cm).map(|c| c[1].to_string()).collect();
    names.extend(
        ["SIMDVector.swift", "SIMDIntegerConcreteOperations.swift.gyb", "SIMDFloatConcreteOperations.swift.gyb", "SIMDMaskConcreteOperations.swift.gyb", "SIMDVectorTypes.swift.gyb"].map(String::from),
    );
    let uni = src.join("utils/UnicodeData");
    let defs = [
        format!("-DunicodeGraphemeBreakPropertyFile={}", uni.join("GraphemeBreakProperty.txt").display()),
        format!("-DunicodeGraphemeBreakTestFile={}", uni.join("GraphemeBreakTest.txt").display()),
        "--line-directive".into(),
        "".into(),
    ];
    sources(&core, &gen.join("core"), names, |n| n.starts_with("Embedded"), true, &defs)
}

/// _Concurrency's sources (the CMake list, without the other platforms' executors), .gyb ones generated; a missing
/// file is skipped
pub fn conc_files(src: &Path, gen: &Path) -> Result<Vec<PathBuf>> {
    let c = src.join("stdlib/public/Concurrency");
    let cm = std::fs::read_to_string(c.join("CMakeLists.txt"))?;
    let re = regex_lite::Regex::new(r"(?m)^\s*([A-Za-z0-9_+/]+\.swift(?:\.gyb)?)\s*(?:#.*)?$").unwrap();
    let names = re.captures_iter(&cm).map(|c| c[1].to_string()).collect();
    let skip = |n: &str| {
        "Embedded PlatformExecutorCooperative PlatformExecutorNone PlatformExecutorLinux PlatformExecutorWindows PlatformExecutorFreeBSD PlatformExecutorOpenBSD PlatformExecutorAndroid"
            .split_whitespace()
            .any(|s| n.starts_with(s))
    };
    sources(&c, &gen.join("conc"), names, skip, false, &["--line-directive".into(), "".into()])
}

fn sources(dir: &Path, gen: &Path, names: Vec<String>, skip: impl Fn(&str) -> bool, strict: bool, defs: &[String]) -> Result<Vec<PathBuf>> {
    let mut seen = std::collections::HashSet::new();
    let mut files = vec![];
    for n in names.into_iter().filter(|n| seen.insert(n.clone()) && !skip(n)) {
        let p = dir.join(&n);
        if !p.exists() {
            anyhow::ensure!(!strict, "missing {n}");
            continue;
        }
        match n.strip_suffix(".gyb") {
            Some(out) => {
                let out = gen.join(out);
                gyb(dir.ancestors().nth(3).unwrap(), &p, &out, defs)?;
                files.push(out);
            }
            None => files.push(p),
        }
    }
    Ok(files)
}

fn s<P: AsRef<Path>>(p: P) -> String {
    p.as_ref().display().to_string()
}

/// The availability macros (SwiftStdlib x.y) as -define-availability flags
fn availability(src: &Path) -> Result<Vec<String>> {
    let t = std::fs::read_to_string(src.join("utils/availability-macros.def"))?;
    Ok(t.lines().filter(|l| l.starts_with("SwiftStdlib")).flat_map(|l| ["-Xfrontend".into(), "-define-availability".into(), "-Xfrontend".into(), l.to_string()]).collect())
}

fn w2(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// Whitespace-separated words
fn w(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn clone(url: &str, tag: &str, to: &Path, sparse: Option<&[&str]>) -> Result<()> {
    let mut c = Command::new("git");
    c.args(["clone", "-q", "--depth", "1"]);
    if sparse.is_some() {
        c.args(["--filter=blob:none", "--sparse"]);
    }
    sh(c.args(["--branch", tag, url]).arg(to))?;
    if let Some(dirs) = sparse {
        sh(Command::new("git").arg("-C").arg(to).args(["sparse-checkout", "set"]).args(dirs))?;
    }
    Ok(())
}

/// The Swift standard library modules (Swift, SwiftOnoneSupport, _Concurrency, _RegexParser, _StringProcessing) for
/// arm64 iOS, built as module interfaces from the compiler's own source release: the runtime stays on the iPhone
pub fn build_stdlib(say: Say) -> Result<()> {
    let h = home();
    let sr = sysroot();
    anyhow::ensure!(sr.join("usr/lib/swift").is_dir(), "no Swift runtime stubs in {}: the sysroot step first", sr.join("usr/lib/swift").display());
    let (swc, tc, tag) = compiler()?;
    let (out, res) = (h.join("swift"), res());
    let src = h.join(format!("cache/swift-src-{tag}"));
    let sp = h.join(format!("cache/string-processing-{tag}"));
    say(&format!("== 1. sources for {tag} (Apache-2.0, swiftlang)"));
    if !src.join("stdlib").is_dir() {
        clone("https://github.com/swiftlang/swift", &tag, &src, Some(&["stdlib", "utils", "include", "cmake"]))?;
    }
    if !sp.join("Sources").is_dir() {
        clone("https://github.com/swiftlang/swift-experimental-string-processing", &tag, &sp, None)?;
    }
    for d in ["gen", "log"] {
        std::fs::create_dir_all(out.join(d))?;
    }
    std::fs::create_dir_all(res.join("iphoneos"))?;
    for l in ["clang", "shims"] {
        super::sdk::link(&tc.join("lib/swift").join(l), &res.join(l))?;
    }
    say("== 2. flags from the source tree");
    let av = availability(&src)?;
    let defs = w("-DSWIFT_STDLIB_SUPPORT_BACK_DEPLOYMENT -DSWIFT_ENABLE_REFLECTION -DSWIFT_STDLIB_HAS_DLADDR \
                       -DSWIFT_STDLIB_HAS_DLSYM=1 -DSWIFT_STDLIB_HAS_FILESYSTEM -DSWIFT_STDLIB_HAS_DARWIN_LIBMALLOC=1 \
                       -DSWIFT_STDLIB_HAS_ASL -DSWIFT_STDLIB_HAS_STDIN -DSWIFT_STDLIB_HAS_ENVIRON -DSWIFT_STDLIB_HAS_LOCALE \
                       -DSWIFT_RUNTIME_OS_VERSIONING -DSWIFT_STDLIB_ENABLE_VECTOR_TYPES -DSWIFT_STDLIB_HAS_TYPE_PRINTING \
                       -DSWIFT_STDLIB_ENABLE_UNICODE_DATA -DSWIFT_THREADING_DARWIN -DSWIFT_LIBRARY_EVOLUTION=1");
    let shims = tc.join("lib/swift/shims");
    let mut common = vec!["-target".into(), format!("arm64-apple-ios{}", min()), "-sdk".into(), s(&sr), "-resource-dir".into(), s(&res)];
    common.extend(w("-parse-as-library -wmo -enable-library-evolution -swift-version 5 -Xfrontend -enable-lexical-lifetimes=false \
                          -Xfrontend -target-min-inlining-version -Xfrontend min -Xfrontend -disable-availability-checking -Xfrontend \
                          -disable-implicit-concurrency-module-import -Xfrontend -disable-implicit-string-processing-module-import"));
    common.extend(["-Xcc".into(), format!("-fmodule-map-file={}", shims.join("module.modulemap").display()), "-Xcc".into(), format!("-I{}", shims.display())]);
    common.extend(["-Xcc".into(), "-isystem".into(), "-Xcc".into(), s(sr.join("usr/include")), "-Xcc".into(), "-D__unused=__attribute__((unused))".into()]);
    let emit = |name: &str| vec!["-emit-module".to_string(), "-emit-module-path".into(), s(out.join(format!("{name}.swiftmodule")))];
    let inline = w2(&["-Xfrontend", "-target-min-inlining-version", "-Xfrontend", "min"]);
    let dirs = [res.join("iphoneos")];

    say("== 3. Swift (core standard library)");
    if !built("Swift") {
        let files = core_files(&src, &out.join("gen"))?;
        let mut a = w2(&["-module-name", "Swift", "-parse-stdlib", "-O"]);
        a.extend_from_slice(&inline);
        a.extend_from_slice(&av);
        a.extend_from_slice(&defs);
        a.extend(w2(&["-DSWIFT_STDLIB_HAS_COMMANDLINE", "-DswiftCore_EXPORTS", "-Xfrontend", "-enable-experimental-concise-pound-file"]));
        a.extend(features(&src, &["public/core/CMakeLists.txt", "cmake/modules/SwiftSource.cmake"])?);
        a.extend(w2(&["-Xfrontend", "-enable-ossa-modules", "-Xllvm", "-sil-inline-generics", "-Xllvm", "-sil-partial-specialization", "-enforce-exclusivity=checked"]));
        a.extend_from_slice(&common);
        a.extend(emit("Swift"));
        a.extend(files.iter().map(s));
        swiftc(&swc, &a, &out.join("log/core.log"), say)?;
        install_module("Swift", &out.join("Swift.swiftmodule"), &dirs)?;
    }
    say("== 4. SwiftOnoneSupport");
    if !built("SwiftOnoneSupport") {
        let mut a = w2(&["-module-name", "SwiftOnoneSupport", "-parse-stdlib", "-O", "-Xfrontend", "-disable-access-control"]);
        a.extend_from_slice(&av);
        a.extend_from_slice(&defs);
        a.extend_from_slice(&common);
        a.extend(emit("SwiftOnoneSupport"));
        a.push(s(src.join("stdlib/public/SwiftOnoneSupport/SwiftOnoneSupport.swift")));
        swiftc(&swc, &a, &out.join("log/onone.log"), say)?;
        install_module("SwiftOnoneSupport", &out.join("SwiftOnoneSupport.swiftmodule"), &dirs)?;
    }
    let internal = vec!["-I".to_string(), s(src.join("stdlib/public/Concurrency/InternalShims"))];
    say("== 5. _Concurrency");
    if !built("_Concurrency") {
        let files = conc_files(&src, &out.join("gen"))?;
        let mut a = w2(&["-module-name", "_Concurrency", "-parse-stdlib", "-O"]);
        a.extend_from_slice(&inline);
        a.extend_from_slice(&av);
        a.extend_from_slice(&defs);
        a.extend(w2(&["-DSWIFT_CONCURRENCY_USES_DISPATCH", "-Xfrontend", "-enable-ossa-modules", "-enforce-exclusivity=checked"]));
        a.extend(features(&src, &["public/Concurrency/CMakeLists.txt", "cmake/modules/SwiftSource.cmake"])?);
        a.push("-strict-memory-safety".into());
        a.extend_from_slice(&common);
        a.extend_from_slice(&internal);
        a.extend(emit("_Concurrency"));
        a.extend(files.iter().map(s));
        swiftc(&swc, &a, &out.join("log/conc.log"), say)?;
        install_module("_Concurrency", &out.join("_Concurrency.swiftmodule"), &dirs)?;
    }
    say("== 6. _RegexParser and _StringProcessing");
    for (m, log) in [("_RegexParser", "regexparser"), ("_StringProcessing", "stringprocessing")] {
        if built(m) {
            continue;
        }
        let mut files = vec![];
        walk(&sp.join("Sources").join(m), &mut files);
        files.retain(|f| f.extension().is_some_and(|e| e == "swift"));
        files.sort();
        let mut a = w2(&["-module-name", m]);
        a.extend_from_slice(&av);
        a.extend(w("-O -Xfrontend -enable-lexical-lifetimes=false -enable-experimental-feature Extern -enable-experimental-feature \
                         SuppressedAssociatedTypes -enable-experimental-feature AllowUnsafeAttribute -strict-memory-safety"));
        a.extend_from_slice(&internal);
        a.extend_from_slice(&common);
        a.extend(emit(m));
        a.extend(files.iter().map(s));
        swiftc(&swc, &a, &out.join(format!("log/{log}.log")), say)?;
        install_module(m, &out.join(format!("{m}.swiftmodule")), &dirs)?;
    }
    say(&format!("Swift modules for arm64-apple-ios{} in {}", min(), res.display()));
    Ok(())
}

fn walk(d: &Path, v: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&e.path(), v);
        } else {
            v.push(e.path());
        }
    }
}

/// `patch` with one of tools/dev/nosdk/overlay's patches on FILE (a drifted source fails it)
fn patch(file: &Path, name: &str) -> Result<()> {
    let p = assets().join("nosdk/overlay").join(name);
    let s = Command::new("patch").args(["-s", "-r", "-"]).arg(file).arg("-i").arg(&p).stdin(Stdio::null()).status()?;
    anyhow::ensure!(s.success(), "{name} does not apply to {} (the source drifted)", file.display());
    Ok(())
}

/// Replaces every line matching FROM with TO in the .h files under DIR (sed -i)
fn sed(dir: &Path, script: &str) -> Result<()> {
    sh(Command::new("find").arg(dir).args(["-name", "*.h", "-exec", "sed", "-i", script, "{}", "+"]))
}

/// The Swift overlay modules (ObjectiveC, Darwin, Dispatch, CoreGraphics, Foundation) and the C header trees they
/// import, so programs can `import Foundation` and Swift Flutter plugins compile and link
pub fn overlays(say: Say) -> Result<()> {
    let h = home();
    let sr = sysroot();
    let (out, res) = (h.join("swift"), res());
    let (darwin, sdkm, ovl, gen) = (out.join("darwin/usr/include"), out.join("sdkm"), out.join("ovl"), out.join("gen53"));
    let (cache, oss, s53) = (h.join("cache"), h.join("cache/oss"), h.join("cache/swift53"));
    anyhow::ensure!(sr.join("usr/lib/swift").is_dir(), "no Swift runtime stubs in {}: the sysroot step first", sr.display());
    anyhow::ensure!(built("Swift"), "no Swift module in {}: the standard library step first", res.display());
    for t in ["git", "python3", "cmake"] {
        anyhow::ensure!(which(t).is_some(), "missing: {t}");
    }
    let (swc, tc, tag) = compiler()?;
    let ov = assets().join("nosdk/overlay");

    say("== 1. sources");
    for (repo, t) in &pins::get("oss").tags {
        if !oss.join(repo).join(".git").is_dir() {
            clone(&format!("https://github.com/apple-oss-distributions/{repo}"), t, &oss.join(repo), None)?;
        }
    }
    if !s53.join("stdlib").is_dir() {
        let p = pins::get("swift53");
        clone(&p.repo, &p.version, &s53, Some(&["stdlib/public/Darwin", "stdlib/public/Platform", "stdlib/public/SwiftShims", "test/Inputs/clang-importer-sdk"]))?;
    }
    let src = cache.join(format!("swift-src-{tag}"));
    anyhow::ensure!(src.join("utils").is_dir(), "the swift source tree is missing: the standard library step first");

    say("== 2. Darwin C include tree");
    if !out.join("darwin/.done").is_file() {
        darwin_tree(&darwin, &oss, &sr, &ov)?;
        std::fs::write(out.join("darwin/.done"), b"")?;
    }

    say("== 3. framework module maps over the sysroot headers (sdkm)");
    if !sdkm.join(".done").is_file() {
        let fw = sdkm.join("Frameworks");
        for f in ["CoreFoundation", "CoreGraphics", "QuartzCore", "UIKit", "UserNotifications", "CoreMedia", "Foundation"] {
            let hd = sr.join(format!("System/Library/Frameworks/{f}.framework/Headers"));
            if !std::fs::read_dir(&hd).is_ok_and(|mut d| d.next().is_some()) {
                say(&format!("no sysroot headers for {f}: framework module skipped"));
                continue;
            }
            let d = fw.join(format!("{f}.framework"));
            cp(&hd, &d.join("Headers"))?;
            std::fs::create_dir_all(d.join("Modules"))?;
            std::fs::write(d.join("Modules/module.modulemap"), format!("framework module {f} [system] {{\n  umbrella header \"{f}.h\"\n  use ObjectiveC\n  use Darwin\n  export *\n}}\n"))?;
        }
        // libc first (the hand-written Foundation headers rely on it textually), the additions last, then the
        // fixes the Swift importer needs (overlay/sdkm-*.patch); the sysroot's copies stay as they are
        let fh = fw.join("Foundation.framework/Headers/Foundation.h");
        let body = std::fs::read_to_string(&fh)?;
        let pre: String = ["limits", "stdint", "stdbool", "stddef", "stdarg", "string", "stdlib", "math", "errno"].iter().map(|h| format!("#include <{h}.h>\n")).collect();
        std::fs::write(&fh, pre + &body + &std::fs::read_to_string(ov.join("Foundation.add.h"))?)?;
        patch(&fh, "sdkm-Foundation.patch")?;
        patch(&fw.join("UIKit.framework/Headers/UIKit.h"), "sdkm-UIKit.patch")?;
        // the open-source CoreFoundation public headers replace the hand-written ones
        let cfh = fw.join("CoreFoundation.framework/Headers");
        let umbrella = std::fs::read_to_string(oss.join("CF/CoreFoundation.h"))?;
        let re = regex_lite::Regex::new(r"<CoreFoundation/([A-Za-z_]*\.h)>").unwrap();
        let mut hs: Vec<String> = re.captures_iter(&umbrella).map(|c| c[1].to_string()).collect();
        hs.extend(["CoreFoundation.h", "CFAvailability.h", "CFBase.h", "CFBridgingExtras.h"].map(String::from));
        for hname in hs {
            if oss.join("CF").join(&hname).is_file() {
                std::fs::copy(oss.join("CF").join(&hname), cfh.join(&hname))?;
            }
        }
        patch(&cfh.join("CFBase.h"), "sdkm-CFBase.patch")?;
        // the shims the overlay modules import (the SwiftShims modules get real paths here)
        let os = sdkm.join("ovlshims");
        cp(&ov.join("shims"), &os)?;
        let mut mm = String::new();
        for m in ["Dispatch", "ObjectiveC", "OS", "SafariServices", "AppKit", "UIKit", "XCTest", "XPC", "CoreFoundation", "Network", "ClockKit", "CoreMedia"] {
            let hp = s53.join(format!("stdlib/public/SwiftShims/{m}OverlayShims.h"));
            if hp.is_file() {
                mm += &format!("module _Swift{m}OverlayShims {{\n  header \"{}\"\n}}\n", hp.display());
            }
        }
        mm += &format!("module _SwiftFoundationOverlayShims {{\n  header \"{}/ovlshims/FoundationOverlayShimsLite.h\"\n}}\n", sdkm.display());
        std::fs::write(os.join("module.modulemap"), mm)?;
        // apinotes: NSData <-> Data bridging and the option enums' Swift names (the swift project's test SDK's,
        // + overlay/Foundation.apinotes.patch)
        let mock = s53.join("test/Inputs/clang-importer-sdk/usr/include");
        let notes = res.join("apinotes");
        std::fs::create_dir_all(&notes)?;
        std::fs::copy(mock.join("Foundation.apinotes"), notes.join("Foundation.apinotes"))?;
        patch(&notes.join("Foundation.apinotes"), "Foundation.apinotes.patch")?;
        for d in ["Headers", "Modules", ""] {
            let to = fw.join("Foundation.framework").join(d);
            std::fs::create_dir_all(&to)?;
            std::fs::copy(notes.join("Foundation.apinotes"), to.join("Foundation.apinotes"))?;
        }
        std::fs::copy(mock.join("CoreGraphics.apinotes"), notes.join("CoreGraphics.apinotes"))?;
        std::fs::write(sdkm.join(".done"), b"")?;
    }

    say("== 4. gyb-generated 5.3 platform sources");
    if !gen.join("NSValue.swift").is_file() {
        for (out_name, f) in
            [("Darwin", "Platform/Darwin.swift.gyb"), ("tgmath", "Platform/tgmath.swift.gyb"), ("CGFloat", "Darwin/CoreGraphics/CGFloat.swift.gyb"), ("NSValue", "Darwin/Foundation/NSValue.swift.gyb")]
        {
            gyb(&src, &s53.join("stdlib/public").join(f), &gen.join(format!("{out_name}.swift")), &[])?;
        }
    }

    // every overlay module: the clang Darwin module from the include tree, the framework modules in sdkm, apinotes
    let shims = tc.join("lib/swift/shims");
    let mut common = vec!["-target".into(), format!("arm64-apple-ios{}", min()), "-sdk".into(), s(&sr), "-resource-dir".into(), s(&res)];
    common.extend(w("-parse-as-library -wmo -enable-library-evolution -swift-version 5 -Xfrontend -disable-availability-checking \
                          -Xfrontend -disable-implicit-string-processing-module-import -Xcc -fapinotes-modules -Xcc -fapinotes"));
    common.extend(["-Xcc".into(), format!("-fmodule-map-file={}", shims.join("module.modulemap").display()), "-Xcc".into(), format!("-I{}", shims.display())]);
    common.extend(["-I".into(), s(&ovl), "-I".into(), s(sdkm.join("ovlshims")), "-F".into(), s(sdkm.join("Frameworks")), "-Xcc".into(), "-F".into(), "-Xcc".into(), s(sdkm.join("Frameworks"))]);
    common.extend(["-I".into(), s(&darwin), "-Xcc".into(), "-isystem".into(), "-Xcc".into(), s(&darwin), "-Xcc".into(), "-isystem".into(), "-Xcc".into(), s(sr.join("usr/include"))]);
    common.extend(w2(&["-Xcc", "-D__unused=__attribute__((unused))", "-Xcc", "-DSWIFT_STDLIB_HAS_ENVIRON=1"]));
    let build_module = |m: &str, files: Vec<PathBuf>, say: Say| -> Result<()> {
        let b = ovl.join(format!("{m}.build"));
        std::fs::create_dir_all(&b)?;
        let mut a = w2(&["-module-name", m, "-O"]);
        a.extend_from_slice(&common);
        a.extend(["-emit-module".into(), "-emit-module-path".into(), s(b.join(format!("{m}.swiftmodule")))]);
        a.extend(files.iter().map(s));
        swiftc(&swc, &a, &out.join(format!("log/ovl-{m}.log")), say)?;
        install_module(m, &b.join(format!("{m}.swiftmodule")), &[ovl.clone(), res.join("iphoneos")])?;
        say(&format!("{m} ok"));
        Ok(())
    };
    say("== 5. overlay modules");
    let d53 = s53.join("stdlib/public/Darwin");
    let p53 = s53.join("stdlib/public/Platform");
    if !built("ObjectiveC") {
        build_module("ObjectiveC", vec![d53.join("ObjectiveC/ObjectiveC.swift")], say)?;
    }
    if !built("Darwin") {
        build_module("Darwin", vec![gen.join("Darwin.swift"), gen.join("tgmath.swift"), p53.join("MachError.swift"), p53.join("POSIXError.swift"), p53.join("TiocConstants.swift")], say)?;
    }
    if !built("Dispatch") {
        build_module("Dispatch", ["Block", "Data", "Dispatch", "IO", "Private", "Queue", "Source", "Time"].iter().map(|f| d53.join(format!("Dispatch/{f}.swift"))).collect(), say)?;
    }
    if !built("CoreGraphics") {
        build_module("CoreGraphics", vec![gen.join("CGFloat.swift")], say)?;
    }
    if !built("Foundation") {
        let fo = cache.join("ovlsrc/Foundation");
        let mut files = foundation_sources(&d53.join("Foundation"), &fo)?;
        files.push(gen.join("NSValue.swift"));
        build_module("Foundation", files, say)?;
    }

    say("== 6. SafariServices headers and module map");
    let hdrs = assets().join("nosdk/headers/System/Library/Frameworks/SafariServices.framework");
    for d in [sr.join("System/Library/Frameworks"), sdkm.join("Frameworks")] {
        let f = d.join("SafariServices.framework/Headers");
        if !f.join("SafariServices.h").is_file() {
            cp(&hdrs.join("Headers/SafariServices.h"), &f.join("SafariServices.h"))?;
        }
    }
    let tbd = sr.join("System/Library/Frameworks/SafariServices.framework/SafariServices.tbd");
    if !tbd.is_file() {
        std::fs::copy(hdrs.join("SafariServices.tbd"), tbd)?;
    }
    let mm = sdkm.join("Frameworks/SafariServices.framework/Modules/module.modulemap");
    if !mm.is_file() {
        std::fs::create_dir_all(mm.parent().unwrap())?;
        std::fs::write(mm, "framework module SafariServices [system] {\n  umbrella header \"SafariServices.h\"\n  use ObjectiveC\n  use Darwin\n  export *\n}\n")?;
    }
    say(&format!("Swift overlay modules for arm64-apple-ios{} in {}", min(), res.display()));
    Ok(())
}

/// The Darwin C include tree from the pinned apple-oss-distributions sources
fn darwin_tree(d: &Path, oss: &Path, sr: &Path, ov: &Path) -> Result<()> {
    let x = oss.join("xnu");
    std::fs::create_dir_all(d)?;
    cp(&oss.join("Libc/include"), d)?;
    cp(&x.join("bsd/sys"), &d.join("sys"))?;
    for sub in ["machine", "arm", "net", "netinet", "netinet6", "uuid"] {
        cp(&x.join("bsd").join(sub), &d.join(sub))?;
    }
    cp(&x.join("osfmk/mach"), &d.join("mach"))?;
    cp(&x.join("osfmk/mach_debug"), &d.join("mach_debug"))?;
    cp(&x.join("osfmk/arm/arch.h"), &d.join("arm/arch.h"))?;
    cp(&x.join("libkern/libkern"), &d.join("libkern"))?;
    std::fs::create_dir_all(d.join("os"))?;
    let _ = cp(&x.join("libkern/os"), &d.join("os"));
    cp(&oss.join("libpthread/include"), d)?;
    cp(&oss.join("libplatform/include"), d)?;
    let _ = cp(&oss.join("libclosure/Block.h"), &d.join("Block.h"));
    cp(&oss.join("libmalloc/include/malloc"), &d.join("malloc"))?;
    for h in ["Availability.h", "AvailabilityInternal.h", "AvailabilityMacros.h", "ConditionalMacros.h", "MacTypes.h", "Endian.h"] {
        std::fs::copy(oss.join("CarbonHeaders").join(h), d.join(h))?;
    }
    std::fs::copy(oss.join("Libm/Source/ARM/math.h"), d.join("math.h"))?;
    std::fs::copy(oss.join("Libm/Source/complex.h"), d.join("complex.h"))?;
    // the availability tables (AvailabilityVersions' cmake generator) and xnu's own generators
    let av = oss.join("av/dst");
    if !av.is_dir() {
        let (a, obj) = (oss.join("AvailabilityVersions"), oss.join("av/obj"));
        sh(Command::new("cmake")
            .arg("-S")
            .arg(&a)
            .arg("-B")
            .arg(&obj)
            .args(["-G", "Unix Makefiles"])
            .arg(format!("-DSRCROOT={}", a.display()))
            .arg(format!("-DOBJROOT={}", obj.display()))
            .arg(format!("-DSYMROOT={}", oss.join("av/sym").display()))
            .arg(format!("-DDSTROOT={}", av.display()))
            .args(["-DDRIVERKIT=0", "-DSYSTEM_PREFIX=", "-DINSTALL_KERNEL_HEADERS=1", "-DAV_VERSION=Local"])
            .stdout(Stdio::null()))?;
        sh(Command::new("make").arg("-C").arg(&obj).arg("install").stdout(Stdio::null()))?;
    }
    for e in std::fs::read_dir(av.join("usr/include"))?.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("Availability") && e.file_name().to_string_lossy().ends_with(".h")) {
        std::fs::copy(e.path(), d.join(e.file_name()))?;
    }
    std::fs::copy(av.join("usr/include/os/availability.h"), d.join("os/availability.h"))?;
    sh(Command::new("bash").arg(x.join("bsd/sys/make_symbol_aliasing.sh")).arg(&av).arg(d.join("sys/_symbol_aliasing.h")))?;
    sh(Command::new("bash").arg(x.join("bsd/sys/make_posix_availability.sh")).arg(d.join("sys/_posix_availability.h")))?;
    // the ObjC runtime headers from the sysroot (objc4): the ObjectiveC clang module and the Foundation framework
    // module resolve NSObject through one declaration
    std::fs::create_dir_all(d.join("objc"))?;
    for e in std::fs::read_dir(sr.join("usr/include/objc"))?.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "h")) {
        std::fs::copy(e.path(), d.join("objc").join(e.file_name()))?;
    }
    std::fs::copy(ov.join("TargetConditionals.h"), d.join("TargetConditionals.h"))?;
    let disp = d.join("dispatch");
    cp(&oss.join("libdispatch/dispatch"), &disp)?;
    for r in ["generic", "generic_static", "CMakeLists.txt", "Dispatch.apinotes"] {
        let p = disp.join(r);
        let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
    }
    for h in ["object.h", "workgroup.h", "workgroup_base.h", "workgroup_object.h", "workgroup_interval.h", "workgroup_parallel.h", "clock.h"] {
        std::fs::copy(oss.join("libdispatch/os").join(h), d.join("os").join(h))?;
    }
    cp(&x.join("libsyscall/mach/mach"), &d.join("mach"))?;
    std::fs::copy(x.join("libsyscall/wrappers/gethostuuid.h"), d.join("gethostuuid.h"))?;
    std::fs::copy(x.join("libsyscall/wrappers/spawn/spawn.h"), d.join("spawn.h"))?;
    std::fs::write(d.join("pthread.h"), "#include <pthread/pthread.h>\n")?;
    std::fs::write(d.join("sched.h"), "#include <pthread/sched.h>\n")?;
    // install-time stripping of //Begin-Libc blocks (the repository's headers carry kernel-only sections)
    sed(d, "/^\\/\\/Begin-Libc/,/^\\/\\/End-Libc/d")?;
    // libdispatch's headers use xros(...); the generated AvailabilityInternal.h knows only visionos
    let ai = d.join("AvailabilityInternal.h");
    let mut t = std::fs::read_to_string(&ai)?;
    t += "#ifndef __API_AVAILABLE_PLATFORM_xros\n#define __API_AVAILABLE_PLATFORM_xros(x) xros,introduced=x\n#define __API_DEPRECATED_PLATFORM_xros(x,y) xros,introduced=x,deprecated=y\n#define __API_OBSOLETED_PLATFORM_xros(x,y,z) xros,introduced=x,deprecated=y,obsoleted=z\n#define __API_UNAVAILABLE_PLATFORM_xros xros,unavailable\n#endif\n";
    std::fs::write(&ai, t)?;
    // modular builds: no clang-types cycle in machine _types.h
    sed(d, "s/#define USE_CLANG_STDDEF 1/#define USE_CLANG_STDDEF 0/; s/#define USE_CLANG_TYPES 1/#define USE_CLANG_TYPES 0/; s/#define USE_CLANG_LIMITS 1/#define USE_CLANG_LIMITS 0/")?;
    // the module map for the Darwin / Dispatch / os / ObjectiveC clang modules, and libdispatch's Swift names
    std::fs::copy(ov.join("modulemap.darwin"), d.join("module.modulemap"))?;
    std::fs::copy(oss.join("libdispatch/dispatch/Dispatch.apinotes"), d.join("Dispatch.apinotes"))?;
    // MacTypes' Boolean imports as Swift Bool (6.x has no importer special case for the typedef)
    let mt = d.join("MacTypes.h");
    let t = std::fs::read_to_string(&mt)?.replace("\ntypedef unsigned char                   Boolean;", "\ntypedef _Bool                        Boolean;");
    anyhow::ensure!(t.contains("typedef _Bool"), "MacTypes.h Boolean patch failed");
    std::fs::write(&mt, t)?;
    Ok(())
}

/// The swift-5.3 Foundation overlay files used, made to compile with today's swiftc against this sysroot. Every edit
/// must apply: a miss means the source drifted.
pub fn foundation_sources(src: &Path, out: &Path) -> Result<Vec<PathBuf>> {
    const FILES: &str = "String NSString NSArray NSDictionary NSSet NSNumber NSFastEnumeration Boxing NSRange NSGeometry \
        ReferenceConvertible Foundation Data DataProtocol ContiguousBytes Collections+DataProtocol NSData+DataProtocol \
        Pointers+DataProtocol NSError NSStringEncodings URL";
    const EDITS: &[(&str, &str, &str)] = &[
        ("NSStringEncodings", "    return String.localizedName(of: self)", "    return \"String.Encoding(\\(rawValue))\""),
        ("NSNumber", "if let nsDecimalNumber: NSDecimalNumber = self as? NSDecimalNumber {\n            return AnyHashable(nsDecimalNumber.decimalValue)\n        } else if self === kCFBooleanTrue", "if self === kCFBooleanTrue"),
        ("NSError", "      _errorDomainUserInfoProviderQueue.sync {\n        if NSError.userInfoValueProvider(forDomain: domain) != nil { return }\n        NSError.setUserInfoValueProvider(forDomain: domain) { (error, key) in", "      _errorDomainUserInfoProviderQueue.sync { () -> Void in\n        if NSError.userInfoValueProvider(forDomain: domain) != nil { return }\n        NSError.setUserInfoValueProvider(forDomain: domain) { (error: Error, key: String) -> Any? in"),
        ("NSDictionary", "      result = x as [NSObject : AnyObject] as? Dictionary\n      return result != nil", "      var d = Dictionary<Key, Value>(minimumCapacity: x.count)\n      for k in x.allKeys {\n        guard let kk = k as? Key, let v = x.object(forKey: k), let vv = v as? Value else { result = nil; return false }\n        d[kk] = vv\n      }\n      result = d\n      return true"),
        ("NSDictionary", "return Mirror(reflecting: self as [NSObject : AnyObject])", "return Mirror(self, children: [:])"),
        ("NSError", "    hasher.combine(_nsError)\n  }\n\n  @_alwaysEmitIntoClient public var hashValue: Int {\n    return _nsError.hashValue", "    hasher.combine(_nsError.hash)\n  }\n\n  @_alwaysEmitIntoClient public var hashValue: Int {\n    return _nsError.hash"),
        ("Foundation", "@_exported import Foundation // Clang module", "@_exported import Foundation // Clang module\n@_exported import ObjectiveC"),
        ("Foundation", "extension NSObject : CustomStringConvertible {}", "// (removed: description does not bridge in this setup yet)"),
        ("Foundation", "extension NSObject : CustomDebugStringConvertible {}", "// (removed)"),
        ("String", "extension String: CVarArg {}", "extension String: CVarArg {\n  public var _cVarArgEncoding: [Int] { return (self as NSString)._cVarArgEncoding }\n}"),
        ("NSSet", "extension Set: CVarArg {}", "extension Set: CVarArg {\n  public var _cVarArgEncoding: [Int] { return (self as NSSet)._cVarArgEncoding }\n}"),
        ("NSArray", "extension Array: CVarArg {}", "extension Array: CVarArg {\n  public var _cVarArgEncoding: [Int] { let o = self as NSArray; _autorelease(o); return _encodeBitsAsWords(o) }\n}"),
        ("NSDictionary", "extension Dictionary: CVarArg {}", "extension Dictionary: CVarArg {\n  public var _cVarArgEncoding: [Int] { let o = self as NSDictionary; _autorelease(o); return _encodeBitsAsWords(o) }\n}"),
    ];
    // blocks removed: the one opened by the first '{' after the text (REPEAT ones as often as they occur, maybe never)
    const REMOVE: &[(&str, &str)] = &[
        ("NSString", "  public class func localizedStringWithFormat("),
        ("NSRange", "    public init?(_ string: __shared String) {"),
        ("NSError", "public struct MachError : _BridgedStoredNSError {"),
        ("NSError", "  public var failureURLPeerTrust: SecTrust? {"),
        ("Data", "    @inlinable // This is @inlinable as a convenience initializer.\n    public init(contentsOf url: __shared URL, options: Data.ReadingOptions = []) throws {"),
        ("Data", "    public func write(to url: URL, options: Data.WritingOptions = []) throws {"),
        ("Foundation", "extension AnyHashable : _ObjectiveCBridgeable {"),
        ("NSSet", "extension NSOrderedSet {"),
        ("NSSet", "extension NSOrderedSet : ExpressibleByArrayLiteral {"),
        ("NSSet", "extension NSOrderedSet : Sequence {"),
        ("NSString", "  public convenience init(\n    format: __shared NSString, locale: Locale?, _ args: CVarArg...\n  ) {"),
    ];
    const REPEAT: &[(&str, &str)] = &[("NSError", "extension MachErrorCode"), ("NSError", "extension MachError")];
    // URL.swift: the resource-value and bookmark API (needs URLResourceKey & co; the plugins do not use it)
    const URL_FUNCS: &str = "removeAllCachedResourceValues removeCachedResourceValue promisedItemResourceValues setResourceValue \
        setResourceValues getResourceValue bookmarkData resourceValues writeBookmarkData setTemporaryResourceValue \
        checkPromisedItemIsReachable startAccessingSecurityScopedResource stopAccessingSecurityScopedResource";
    const URL_BLOCKS: &[&str] = &[
        "    @available(swift, obsoleted: 4.2)\n    public init?(resolvingBookmarkData",
        "public struct URLResourceValues {",
        "    public init(resolvingBookmarkData",
        "    public init(resolvingAliasFileAt",
    ];

    std::fs::create_dir_all(out)?;
    let mut text = std::collections::BTreeMap::new();
    for f in FILES.split_whitespace() {
        text.insert(f, std::fs::read_to_string(src.join(format!("{f}.swift"))).with_context(|| format!("missing {f}"))?);
    }
    for (f, old, new) in EDITS {
        let t = text.get_mut(f).unwrap();
        anyhow::ensure!(t.contains(old), "{f}.swift drifted: no {:?}", &old[..40.min(old.len())]);
        *t = t.replace(old, new);
    }
    // every file sees the ObjectiveC overlay (imports are file-scoped; the real SDK loads it through the clang module)
    for t in text.values_mut() {
        *t = t.replacen("@_exported import Foundation // Clang module", "@_exported import Foundation // Clang module\n@_exported import ObjectiveC", 1);
    }
    for (f, start) in REMOVE {
        let t = text.get_mut(f).unwrap();
        *t = remove_block(t, start).with_context(|| format!("{f}.swift drifted: no {:?}", &start[..50.min(start.len())]))?;
    }
    for (f, start) in REPEAT {
        let t = text.get_mut(f).unwrap();
        while let Some(r) = remove_block(t, start) {
            *t = r;
        }
    }
    let url = text.get_mut("URL").unwrap();
    let funcs: Vec<regex_lite::Regex> = URL_FUNCS.split_whitespace().map(|name| regex_lite::Regex::new(&format!(r"\n    public (?:mutating |static )?func {name}\b")).unwrap()).collect();
    for _ in 0..3 {
        for re in &funcs {
            while let Some(m) = re.find(url) {
                let Some(r) = remove_block(&url[m.start() + 1..], "public") else { break };
                *url = format!("{}{r}", &url[..m.start() + 1]);
            }
        }
    }
    for start in URL_BLOCKS {
        while let Some(r) = remove_block(url, start) {
            *url = r;
        }
    }
    url.push_str("\nfileprivate struct URLComponents {\n    var path: String = \"\"\n    var url: URL? = nil\n    init?(url: URL, resolvingAgainstBaseURL: Bool) { return nil }\n}\n");
    let mut files = vec![];
    for (f, t) in text {
        let p = out.join(format!("{f}.swift"));
        std::fs::write(&p, t)?;
        files.push(p);
    }
    Ok(files)
}

/// TEXT without the block that opens at the first '{' after START (through its matching '}')
fn remove_block(text: &str, start: &str) -> Option<String> {
    let i = text.find(start)?;
    let j = i + text[i..].find('{')?;
    let mut depth = 0;
    for (k, c) in text[j..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(format!("{}{}", &text[..i], &text[j + k + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

/// Raises `PT_GNU_STACK` `p_memsz` to 8 MiB on static or musl-linked ELF64 LE executables (#528).
/// Leaves non-ELF, glibc-linked, or already >= 8 MiB binaries untouched.
fn raise_elf_gnu_stack(path: &Path) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    const TARGET_STACK: u64 = 8 << 20;
    const PT_INTERP: u32 = 3;
    const PT_GNU_STACK: u32 = 0x6474_e551;

    let data = std::fs::read(path)?;
    if data.len() < 64 || &data[0..6] != b"\x7fELF\x02\x01" {
        return Ok(());
    }
    let u16le = |o: usize| u16::from_le_bytes(data[o..o + 2].try_into().unwrap());
    let u32le = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    let u64le = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
    let table = u64le(32) as usize;
    let stride = u16le(54) as usize;
    let count = u16le(56) as usize;
    if table < 64 || table > data.len() || stride < 56 || count > (data.len() - table) / stride {
        return Ok(());
    }
    let mut stack_off: Option<usize> = None;
    for i in 0..count {
        let h = table + i * stride;
        match u32le(h) {
            PT_INTERP => {
                let start = u64le(h + 8) as usize;
                let len = u64le(h + 32) as usize;
                let Some(end) = start.checked_add(len).filter(|&e| e <= data.len()) else { return Ok(()) };
                let bytes = &data[start..end];
                if bytes.last() != Some(&0) {
                    return Ok(());
                }
                let interp = std::str::from_utf8(bytes.split(|&b| b == 0).next().unwrap_or(&[])).unwrap_or("");
                if !interp.rsplit('/').next().is_some_and(|n| n.starts_with("ld-musl-")) {
                    return Ok(());
                }
            }
            PT_GNU_STACK => {
                if u64le(h + 40) < TARGET_STACK {
                    stack_off = Some(h + 40);
                }
            }
            _ => {}
        }
    }
    if let Some(off) = stack_off {
        let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
        f.seek(SeekFrom::Start(off as u64))?;
        f.write_all(&TARGET_STACK.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("x86sim-nosdk-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn blocks() {
        assert_eq!(remove_block("a struct X { b { c } } d", "struct X").unwrap(), "a  d");
        assert!(remove_block("a", "b").is_none());
        assert!(remove_block("x { unclosed", "x").is_none());
    }

    #[test]
    fn elf_gnu_stack_patch_only_musl_and_static() {
        let t = tmp("elfstack");
        let make = |interp: Option<&str>, mib: u64| -> Vec<u8> {
            let n = if interp.is_some() { 2usize } else { 1 };
            let mut b = vec![0u8; 64 + 56 * n];
            b[0..6].copy_from_slice(b"\x7fELF\x02\x01");
            b[32..40].copy_from_slice(&64u64.to_le_bytes());
            b[54..56].copy_from_slice(&56u16.to_le_bytes());
            b[56..58].copy_from_slice(&(n as u16).to_le_bytes());
            b[64..68].copy_from_slice(&0x6474_e551u32.to_le_bytes());
            b[104..112].copy_from_slice(&(mib << 20).to_le_bytes());
            if let Some(s) = interp {
                let off = b.len() as u64;
                b.extend_from_slice(s.as_bytes());
                b.push(0);
                b[120..124].copy_from_slice(&3u32.to_le_bytes());
                b[128..136].copy_from_slice(&off.to_le_bytes());
                b[152..160].copy_from_slice(&((s.len() + 1) as u64).to_le_bytes());
            }
            b
        };
        let p = t.join("tool");
        // static ELF with 0 stack -> patched to 8 MiB
        std::fs::write(&p, make(None, 0)).unwrap();
        raise_elf_gnu_stack(&p).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), make(None, 8));
        // musl ELF with 0 stack -> patched to 8 MiB
        std::fs::write(&p, make(Some("/lib/ld-musl-x86_64.so.1"), 0)).unwrap();
        raise_elf_gnu_stack(&p).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), make(Some("/lib/ld-musl-x86_64.so.1"), 8));
        // glibc ELF & already >= 8 MiB -> untouched
        let glibc = make(Some("/lib64/ld-linux-x86-64.so.2"), 0);
        std::fs::write(&p, &glibc).unwrap();
        raise_elf_gnu_stack(&p).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), glibc);
        let big = make(None, 12);
        std::fs::write(&p, &big).unwrap();
        raise_elf_gnu_stack(&p).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), big);
        std::fs::remove_dir_all(&t).unwrap();
    }

    // the fork's test_sdkfree_*: features.py, mk-core.py, mk-conc.py
    #[test]
    fn cmake_lists() {
        let t = tmp("cmake");
        let w = |p: &str, s: &str| {
            let p = t.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        w(
            "stdlib/public/core/CMakeLists.txt",
            "set(SOURCES\n  EMBEDDED Array.swift\n  NORMAL \"Bool.swift\" # comment\n  EMBEDDED EmbeddedRuntime.swift\n  NORMAL Array.swift\n)\n\"-enable-experimental-feature\" \"Foo\"\n",
        );
        w("stdlib/cmake/modules/SwiftSource.cmake", "\"-enable-experimental-feature\" \"Embedded\" \"-enable-upcoming-feature\" \"Bar\" \"-enable-experimental-feature\" \"Foo\"");
        for f in ["Array.swift", "Bool.swift", "SIMDVector.swift"] {
            w(&format!("stdlib/public/core/{f}"), "");
        }
        assert_eq!(features(&t, &["public/core/CMakeLists.txt", "cmake/modules/SwiftSource.cmake"]).unwrap(), ["-enable-experimental-feature", "Foo", "-enable-upcoming-feature", "Bar"]);
        // the SIMD .gyb files are not there: a missing core source is fatal
        assert!(core_files(&t, &t.join("gen")).unwrap_err().to_string().contains("missing SIMDIntegerConcreteOperations"));
        w("stdlib/public/Concurrency/CMakeLists.txt", "  Actor.swift\n  PlatformExecutorLinux.swift\n  Gone.swift # not there\n");
        w("stdlib/public/Concurrency/Actor.swift", "");
        w("stdlib/public/Concurrency/PlatformExecutorLinux.swift", "");
        let c = conc_files(&t, &t.join("gen")).unwrap();
        assert_eq!(c, [t.join("stdlib/public/Concurrency/Actor.swift")]);
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// X86SIM_TEST_SWIFT53=<swift-5.3-RELEASE checkout> X86SIM_TEST_SWIFT53_EXPECT=<mk-foundation-src.py's output>
    #[test]
    fn foundation_matches_the_old_generator() {
        let (Ok(src), Ok(want)) = (std::env::var("X86SIM_TEST_SWIFT53"), std::env::var("X86SIM_TEST_SWIFT53_EXPECT")) else { return };
        let t = tmp("fndcmp");
        let files = foundation_sources(&Path::new(&src).join("stdlib/public/Darwin/Foundation"), &t).unwrap();
        assert_eq!(files.len(), 21);
        for f in files {
            assert_eq!(std::fs::read_to_string(&f).unwrap(), std::fs::read_to_string(Path::new(&want).join(f.file_name().unwrap())).unwrap(), "{}", f.display());
        }
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn foundation_drift_fails() {
        let t = tmp("fnd");
        assert!(foundation_sources(&t, &t.join("out")).unwrap_err().to_string().contains("missing String"));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
