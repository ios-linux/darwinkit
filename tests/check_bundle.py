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


def _arm64_slice(data):
    """The thin 64-bit Mach-O inside data: itself, or the arm64 slice of a fat file (lipo -extract keeps the fat header)."""
    if len(data) >= 8 and struct.unpack_from(">I", data)[0] in (0xCAFEBABE, 0xCAFEBABF):
        fat64 = struct.unpack_from(">I", data)[0] == 0xCAFEBABF
        (n,) = struct.unpack_from(">I", data, 4)
        off = 8
        for _ in range(min(n, 32)):
            if fat64:
                cpu, _, start, size, _, _ = struct.unpack_from(">iiQQII", data, off)
                off += 32
            else:
                cpu, _, start, size, _ = struct.unpack_from(">iiIII", data, off)
                off += 20
            if cpu == 0x0100000C:
                return data[start:start + size]
        return b""
    return data


def _load(path):
    try:
        data = _arm64_slice(Path(path).read_bytes())
    except (OSError, struct.error):
        return None
    if len(data) < 32 or struct.unpack_from("<I", data)[0] != 0xFEEDFACF:
        return None
    return data


def _commands(data):
    _, _, _, _, ncmds, _ = struct.unpack_from("<6I", data)
    off = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, off)
        yield cmd, off
        off += size


def macho(path):
    """(cputype, filetype, [platforms]) of a 64-bit Mach-O (thin, or the arm64 slice of a fat file), else None."""
    data = _load(path)
    if data is None:
        return None
    _, cpu, _, ftype, _, _ = struct.unpack_from("<6I", data)
    plats = [struct.unpack_from("<I", data, off + 8)[0] for cmd, off in _commands(data) if cmd == 0x32]  # LC_BUILD_VERSION
    return cpu, ftype, plats


def objc_classnames(path):
    """Strings of the __TEXT,__objc_classname section (class names the binary defines or references)."""
    data = _load(path)
    if data is None:
        return set()
    names = set()
    for cmd, off in _commands(data):
        if cmd != 0x19:  # LC_SEGMENT_64
            continue
        nsects = struct.unpack_from("<I", data, off + 64)[0]
        for i in range(nsects):
            so = off + 72 + i * 80
            sect = data[so:so + 16].rstrip(b"\0").decode(errors="replace")
            seg = data[so + 16:so + 32].rstrip(b"\0").decode(errors="replace")
            size, foff = struct.unpack_from("<Q", data, so + 40)[0], struct.unpack_from("<I", data, so + 48)[0]
            if seg == "__TEXT" and sect == "__objc_classname":
                names.update(x.decode(errors="replace") for x in data[foff:foff + size].split(b"\0") if x)
    return names


def symbols(path, flag="--defined-only"):
    """Defined symbols (local ones too: ld64.lld -dead_strip may demote ObjC class symbols of an executable),
    or with flag="--undefined-only" the symbols the binary imports from its dylibs/frameworks."""
    out = nm_output(path, flag)
    return {line.split()[-1] for line in out.splitlines() if line.split()}


def nm_output(path, flag="--defined-only"):
    """llvm-nm's output for path: the first of llvm-nm-18/-20, llvm-nm, nm that runs ("" when none does)."""
    for nm in ("llvm-nm-18", "llvm-nm-20", "llvm-nm", "nm"):
        try:
            return subprocess.run([nm, flag, str(path)], capture_output=True, text=True, check=True).stdout
        except (OSError, subprocess.CalledProcessError):
            continue
    return ""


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
                     ("_corelib_scale", "#16 C file of the static library linked")):
        check(why, sym in syms or any(s.endswith(sym) for s in syms), sym)
    # an ObjC class compiled into the app has its _OBJC_CLASS_$_ symbol defined (global or local) and its name in
    # __objc_classname (written only for the class_ro_t of classes this image defines, not for referenced ones)
    binaries = [exe, *app.glob("*.debug.dylib")]
    for cls, why in (("Legacy", "#20 Objective-C class (header search + framework search) compiled"),
                     ("Bridge", "#16 Objective-C++ class compiled")):
        sym = f"_OBJC_CLASS_$_{cls}"
        named = any(cls in objc_classnames(b) for b in binaries)
        check(why, sym in syms or any(s.endswith(sym) for s in syms) or named,
              f"{sym} defined={sym in syms} classname={named}")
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
    # actool --include-sticker-content writes "<pack>.stickerpack/{Info.plist,images}" (plus Assets.car for icons)
    packs = [p for p in appex.glob("*.stickerpack") if (p / "Info.plist").is_file() and any(p.glob("*.png"))]
    check("#27 sticker assets compiled", bool(packs) or (appex / "Assets.car").is_file(),
          ", ".join(sorted(x.name for x in appex.iterdir())) if appex.is_dir() else "missing")


def original_host(app):
    app = Path(app)
    i = info(app)
    check("#20 Info.plist bundle id", i.get("CFBundleIdentifier") == "dev.darwinkit.fixture.originalhost", str(i.get("CFBundleIdentifier")))
    exe = app / i.get("CFBundleExecutable", "OriginalHost")
    sim_executable("#20 host", exe)
    syms = symbols(exe)
    check("#20 Objective-C pass compiled with header search", any(s.endswith("_OBJC_CLASS_$_DKBridge") for s in syms))
    # vendor_answer lives in the embedded Vendor.framework: the host imports it (undefined, bound by dyld)
    check("#20 Swift + bridging PCH linked against the prebuilt framework", "_vendor_answer" in symbols(exe, "--undefined-only"))
    sim_executable("#20 embedded prebuilt framework", app / "Frameworks/Vendor.framework/Vendor", filetype=6)


def swift_export(app):
    app = Path(app)
    i = info(app)
    check("#41 Info.plist bundle id", i.get("CFBundleIdentifier") == "dev.darwinkit.fixture.swiftexport", str(i.get("CFBundleIdentifier")))
    exe = app / i.get("CFBundleExecutable", "SwiftExportHost")
    sim_executable("#41 Swift host", exe)
    out = nm_output(exe)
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
