#!/usr/bin/env python3
"""darwinkit CI: assertions on built .app bundles (Mach-O platform, embedded parts, resources, symbols).

  check_bundle.py xcode-multitarget APP     the Multi.xcworkspace MultiApp build (xtool #15, #16, #20, #27)
  check_bundle.py original-host APP         the xtool.yml v2 original host (xtool #20)
  check_bundle.py swift-export APP          the Kotlin Swift Export host (xtool #41)
  check_bundle.py metallib FILE...          Apple metallib containers (xtool #15)

Prints one PASS/FAIL line per check; exit status 1 when any check failed.
"""
import plistlib
import struct
import subprocess
import sys
from pathlib import Path

FAILS = []
PLATFORM_IOSSIMULATOR = 7


def check(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (f"  [{detail}]" if detail else ""), flush=True)
    if not ok:
        FAILS.append(name)
    return ok


def macho(path):
    """(cputype, filetype, [platforms]) of a thin 64-bit Mach-O, else None."""
    try:
        data = Path(path).read_bytes()
    except OSError:
        return None
    if len(data) < 32 or struct.unpack_from("<I", data)[0] != 0xFEEDFACF:
        return None
    _, cpu, _, ftype, ncmds, _ = struct.unpack_from("<6I", data)
    off, plats = 32, []
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, off)
        if cmd == 0x32:  # LC_BUILD_VERSION
            plats.append(struct.unpack_from("<I", data, off + 8)[0])
        off += size
    return cpu, ftype, plats


def symbols(path):
    for nm in ("llvm-nm-18", "llvm-nm", "nm"):
        try:
            out = subprocess.run([nm, "-g", str(path)], capture_output=True, text=True, check=True).stdout
            return {line.split()[-1] for line in out.splitlines() if line.split()}
        except (OSError, subprocess.CalledProcessError):
            continue
    return set()


def sim_executable(name, path, filetype=2):
    m = macho(path)
    return check(f"{name}: arm64 iOS-simulator Mach-O ({Path(path).name})",
                 bool(m) and m[0] == 0x0100000C and m[1] == filetype and PLATFORM_IOSSIMULATOR in m[2], str(m))


def metallib(name, path):
    p = Path(path)
    head = p.read_bytes()[:4] if p.is_file() else b""
    return check(f"{name}: {p.name} is a metallib (MTLB)", head == b"MTLB", repr(head))


def info(app):
    try:
        return plistlib.loads((Path(app) / "Info.plist").read_bytes())
    except (OSError, plistlib.InvalidFileException, ValueError):
        return {}


def multitarget(app):
    app = Path(app)
    i = info(app)
    check("#16 Info.plist bundle id", i.get("CFBundleIdentifier") == "dev.darwinkit.fixture.MultiApp", str(i.get("CFBundleIdentifier")))
    exe = app / i.get("CFBundleExecutable", "MultiApp")
    sim_executable("#16 app", exe)
    # Debug builds of Xcode 16+ put the code in <name>.debug.dylib next to a small stub executable (ENABLE_DEBUG_DYLIB)
    syms = symbols(exe).union(*(symbols(d) for d in app.glob("*.debug.dylib")))
    for sym, why in (("_corelib_sum", "#16 C++ static library from Core.xcodeproj linked"),
                     ("_corelib_scale", "#16 C file of the static library linked"),
                     ("_OBJC_CLASS_$_Legacy", "#20 Objective-C class (header search + framework search) compiled"),
                     ("_OBJC_CLASS_$_Bridge", "#16 Objective-C++ class compiled")):
        check(why, sym in syms or any(s.endswith(sym) for s in syms), sym)
    metallib("#15 app Metal phase", app / "default.metallib")
    metallib("#15/#16 metal-library target embedded", app / "shaders_metal.metallib")
    check("#16 resource data.json", (app / "data.json").is_file())
    strings = app / "en.lproj" / "Localizable.strings"
    check("#16 localized strings", strings.is_file())
    stamp = app / "build-stamp.txt"
    check("#16 shell-script phase output", stamp.is_file() and stamp.read_text().startswith("MultiApp iphonesimulator"),
          stamp.read_text().strip() if stamp.is_file() else "missing")
    appex = app / "PlugIns" / "Stickers.appex"
    ai = info(appex)
    check("#27 sticker pack embedded", appex.is_dir() and ai.get("NSExtension", {}).get("NSExtensionPointIdentifier")
          == "com.apple.message-payload-provider", str(ai.get("NSExtension")))
    stub = appex / ai.get("CFBundleExecutable", "Stickers")
    sim_executable("#27 sticker pack executable (copied MessagesApplicationExtensionStub)", stub)
    check("#27 sticker assets compiled", (appex / "Assets.car").is_file() or any(appex.glob("*.car")))


def original_host(app):
    app = Path(app)
    i = info(app)
    check("#20 Info.plist bundle id", i.get("CFBundleIdentifier") == "dev.darwinkit.fixture.originalhost", str(i.get("CFBundleIdentifier")))
    exe = app / i.get("CFBundleExecutable", "OriginalHost")
    sim_executable("#20 host", exe)
    syms = symbols(exe)
    check("#20 Objective-C pass compiled with header search", any(s.endswith("_OBJC_CLASS_$_DKBridge") for s in syms))
    check("#20 Swift + bridging PCH linked against the prebuilt framework", "_vendor_answer" in syms)
    sim_executable("#20 embedded prebuilt framework", app / "Frameworks/Vendor.framework/Vendor", filetype=6)


def swift_export(app):
    app = Path(app)
    i = info(app)
    check("#41 Info.plist bundle id", i.get("CFBundleIdentifier") == "dev.darwinkit.fixture.swiftexport", str(i.get("CFBundleIdentifier")))
    exe = app / i.get("CFBundleExecutable", "SwiftExportHost")
    sim_executable("#41 Swift host", exe)
    out = subprocess.run(["llvm-nm-18", "--defined-only", str(exe)], capture_output=True, text=True).stdout
    check("#41 Kotlin code linked (Kotlin/Native runtime + exported Greeter)",
          "Kotlin" in out and "Greeter" in out, f"{len(out.splitlines())} defined symbols")
    check("#41 Swift Export bridge called from Swift (Shared module symbols)", "Shared" in out)


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    kind, args = sys.argv[1], sys.argv[2:]
    if kind == "xcode-multitarget":
        multitarget(args[0])
    elif kind == "original-host":
        original_host(args[0])
    elif kind == "swift-export":
        swift_export(args[0])
    elif kind == "metallib":
        for a in args:
            metallib("#15", a)
    else:
        sys.exit(__doc__)
    print(f"{len(FAILS)} failed" if FAILS else "all checks passed")
    sys.exit(1 if FAILS else 0)


if __name__ == "__main__":
    main()
