#!/usr/bin/env python3
"""x86Sim: `x86sim dev flutter build` with a fake Flutter SDK, offline: no Flutter SDK, no iPhone.

tests/dev/fixtures/flutter/fake is the fake: bin/flutter logs its argv and, for `assemble`, hands out Flutter.framework,
App.framework and a native-asset framework (real arm64 dylibs built here with clang and the Darwin SDK); plugins
hello_swift (SwiftPM, a resource bundle), hello_objc (SwiftPM, Objective-C) and hello_pod (podspec only: CocoaPods,
a reflink copy of the user's install, and xcbuild). The app is Flutter's stock iOS template
(tests/dev/fixtures/flutter/stock) with the Runner sources `flutter create` writes.

  stock    a release build
  options  BUILD_NUMBER, SPLIT_DEBUG_INFO, DART_OBFUSCATION and two --dart-defines
  ext      the template plus a WidgetKit extension target (tests/dev/fixtures/flutter/extensions' objects) and a target
           with no Swift (skipped)
  sim      the simulator build (`--simulator`: debug, the fake's simulator frameworks): build/ios-linux-sim/Runner.app,
           every Mach-O for the simulator platform, the simulator's Info.plist keys, signed

Each must give the exit code, the Payload tree, the load commands of every Mach-O (dylibs, weak, rpaths, platform and
minimum OS), the Info.plist keys (without the SDK's DT* stamps) and the fake flutter's argv recorded in
tests/dev/fixtures/flutter/expect.json. --record rewrites it (review the diff).

Usage: tests/dev/flutter_e2e.py [--only stock,options,ext,sim] [--record] [--keep] [--x86sim PATH]
Needs the Darwin SDK and Swift Build (`x86sim dev setup sdk`, `swiftbuild`); CocoaPods for hello_pod (else skipped).
Exit status: failed checks.
"""
import argparse
import json
import os
import plistlib
import re
import shutil
import struct
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import devrig  # noqa: E402
from devrig import write  # noqa: E402

FX = os.path.join(devrig.FIXTURES, "flutter")
EXPECT = os.path.join(FX, "expect.json")
BUNDLE = os.path.join(devrig.REAL["XDG_CONFIG_HOME"], "swiftpm/swift-sdks/darwin.artifactbundle")
SDK = f"{BUNDLE}/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"
SIM_SDK = f"{BUNDLE}/Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator.sdk"
PODS = os.path.join(devrig.REAL["XDG_DATA_HOME"], "omarchy-apple-dev/cocoapods")
SWIFTBUILD = os.path.join(devrig.REAL["XDG_DATA_HOME"], "omarchy-apple-dev/swiftbuild")
CASES = {"stock": ("app", {}, []), "options": ("app", {"BUILD_NUMBER": "46", "SPLIT_DEBUG_INFO": "SYMS", "DART_OBFUSCATION": "true"}, ["A=1", "B=two words"]),
         "ext": ("app-ext", {}, []), "sim": ("app", {}, [])}
SIM = {"sim"}


def sdk_frameworks(w):
    """the fake SDK: bin/flutter, the engine artifacts it names, and the frameworks assemble copies (device ones in
    frameworks/, simulator ones in frameworks-sim/)"""
    write(f"{w}/app.c", "int kDartVmSnapshotData = 1;\n")
    write(f"{w}/native.c", "int fake_native(void) { return 7; }\n")
    frameworks(w, f"{w}/frameworks", "arm64-apple-ios13.0", SDK)
    frameworks(w, f"{w}/frameworks-sim", "arm64-apple-ios13.0-simulator", SIM_SDK)
    write(f"{w}/frameworks-sim/App.framework/flutter_assets/kernel_blob.bin", "kernel\n")
    s = f"{w}/flutter"
    write(f"{s}/bin/flutter", open(f"{FX}/fake/flutter").read(), 0o755)
    e = f"{s}/bin/cache/artifacts/engine/ios-release"
    os.makedirs(e, exist_ok=True)
    shutil.copy("/usr/bin/true", f"{e}/gen_snapshot_arm64")  # x86sim checks it is a Linux (ELF) build
    write(f"{e}/Flutter.xcframework/ios-arm64/dSYMs/Flutter.framework.dSYM/Contents/Resources/DWARF/Flutter", "dwarf\n")


def frameworks(w, f, target, sdk):
    """Flutter, App and a native-asset framework in F for TARGET (real dylibs: the build links and embeds them)"""
    for d in ("Flutter.framework/Headers", "Flutter.framework/Modules", "App.framework", "native_assets/fake_native.framework"):
        os.makedirs(f"{f}/{d}")
    shutil.copy(f"{FX}/fake/engine/Flutter.h", f"{f}/Flutter.framework/Headers/")
    shutil.copy(f"{FX}/fake/engine/module.modulemap", f"{f}/Flutter.framework/Modules/")
    cc = ["clang", "-target", target, "-isysroot", sdk, "-fuse-ld=lld", "-mlinker-version=1167", "-dynamiclib"]
    for args in ([f"{FX}/fake/engine/flutter.m", "-fobjc-arc", "-fmodules", f"-I{f}/Flutter.framework/Headers", "-framework", "UIKit", "-install_name", "@rpath/Flutter.framework/Flutter", "-o", f"{f}/Flutter.framework/Flutter"],
                 ["-g", f"{w}/app.c", "-install_name", "@rpath/App.framework/App", "-o", f"{f}/App.framework/App"],
                 [f"{w}/native.c", "-install_name", "@rpath/fake_native.framework/fake_native", "-o", f"{f}/native_assets/fake_native.framework/fake_native"]):
        subprocess.run(cc + args, check=True)
    shutil.rmtree(f"{f}/App.framework/App.dSYM", ignore_errors=True)  # clang -g ran dsymutil next to it
    subprocess.run(["dsymutil", f"{f}/App.framework/App", "-o", f"{f}/App.framework.dSYM"], capture_output=True)
    for fw in ("Flutter", "App", "native_assets/fake_native"):
        n = os.path.basename(fw)
        write(f"{f}/{fw}.framework/Info.plist", plistlib.dumps({"CFBundleExecutable": n, "CFBundleIdentifier": f"io.flutter.{n}", "CFBundlePackageType": "FMWK", "MinimumOSVersion": "13.0"}, fmt=plistlib.FMT_BINARY))


def app(w, pods):
    """the stock template app (and app-ext, the same with an extension target) with the plugins"""
    a = f"{w}/app"
    shutil.copytree(f"{FX}/stock", f"{a}/ios")
    write(f"{a}/lib/main.dart", open(f"{devrig.ROOT}/tests/dev/samples/flutter/main.dart").read())
    write(f"{a}/pubspec.yaml", "name: fx_app\nversion: 1.2.3+45\n")
    icons = f"{a}/ios/Runner/Assets.xcassets/AppIcon.appiconset"
    shutil.rmtree(icons)
    write(f"{icons}/Icon-1024.png", devrig.png(1024))
    write(f"{icons}/Contents.json", json.dumps({"images": [{"filename": "Icon-1024.png", "idiom": "universal", "platform": "ios", "size": "1024x1024"}], "info": {"author": "xcode", "version": 1}}))
    for f in ("AppDelegate.swift", "Runner-Bridging-Header.h", "GeneratedPluginRegistrant.h", "GeneratedPluginRegistrant.m"):
        shutil.copy(f"{FX}/fake/runner/{f}", f"{a}/ios/Runner/")
    shutil.copy(f"{FX}/fake/runner/AppFrameworkInfo.plist", f"{a}/ios/Flutter/")
    shutil.copytree(f"{FX}/fake/plugins", f"{w}/plugins")
    names = ["hello_objc", "hello_swift"] + (["hello_pod"] if pods else [])
    if not pods:
        reg = f"{a}/ios/Runner/GeneratedPluginRegistrant.m"
        write(reg, re.sub(r"#if __has_include\(<hello_pod/.*?#endif\n\n|  \[HelloPodPlugin[^\n]*\n", "", open(reg).read(), flags=re.S))
    write(f"{a}/.flutter-plugins-dependencies", json.dumps({"plugins": {"ios": [{"name": n, "path": f"{w}/plugins/{n}/", "native_build": True, "dependencies": [], "dev_dependency": False}
                                                                             for n in sorted(names)]}}))
    # app-ext: a WidgetKit extension (Swift, an asset catalog, a string catalog, a resource) and a target with no Swift
    e = f"{w}/app-ext"
    shutil.copytree(a, e, symlinks=True)
    wd = f"{e}/ios/Widget"
    write(f"{wd}/Widget.swift", "import Foundation\n\n@objc(WidgetProvider) public class WidgetProvider: NSObject {}\n")
    write(f"{wd}/Info.plist", plistlib.dumps({"NSExtension": {"NSExtensionPointIdentifier": "com.apple.widgetkit-extension", "NSExtensionPrincipalClass": "$(PRODUCT_MODULE_NAME).WidgetProvider"},
                                              "KeychainGroups": ["$(AppIdentifierPrefix)ly.example.stockApp"]}))
    write(f"{wd}/Localizable.xcstrings", json.dumps({"sourceLanguage": "en", "strings": {"Hello": {"localizations": {"de": {"stringUnit": {"state": "translated", "value": "Hallo"}}}}}, "version": "1.0"}))
    write(f"{wd}/Assets.xcassets/Contents.json", '{"info":{"author":"xcode","version":1}}\n')
    write(f"{wd}/Assets.xcassets/Color.colorset/Contents.json", json.dumps({"colors": [{"color": {"color-space": "srgb", "components": {"alpha": "1.000", "blue": "0.5", "green": "0.5", "red": "0.5"}}, "idiom": "universal"}],
                                                                           "info": {"author": "xcode", "version": 1}}))
    write(f"{wd}/data.json", '{"k": 1}\n')
    write(f"{e}/ios/Bare/Notes.md", "nothing buildable\n")
    pbx = f"{e}/ios/Runner.xcodeproj/project.pbxproj"
    src = open(f"{FX}/extensions/project.pbxproj").read()

    def obj(i):  # one "\t\tID ... = {...};" object of the fixture, single- or multi-line
        return re.search(r"\n(\t\t%s [^\n]*= \{(?:[^\n]*\};|.*?\n\t\t\};))" % i, src, re.S).group(1)
    ids = "AAAA6 EEEE3 AAAA7 AAAA8 AAAA4 AAAA5 EEEE6 EEEE4 EEEE5 DDDD2 DDDD3 CCCC2 CCCC3".split()
    body = "\n".join(obj(i[:4] + i[4:].rjust(20, "0")) for i in ids).replace("containerPortal = AAAA00000000000000000000", "containerPortal = 97C146E61CF9000F007C117D")
    t = open(pbx).read()
    at = t.index("\t};\n\trootObject")
    t = t[:at] + body + "\n" + t[at:]
    dep = t.index("dependencies = (\n", t.index("97C146ED1CF9000F007C117D /* Runner */ = {")) + len("dependencies = (\n")
    write(pbx, t[:dep] + "\t\t\t\tEEEE00000000000000000004 /* PBXTargetDependency */,\n\t\t\t\tEEEE00000000000000000006 /* PBXTargetDependency */,\n" + t[dep:])


LC = {0xC: "load", 0x80000018: "weak", 0x8000001F: "reexport", 0xD: "id", 0x8000001C: "rpath"}
PLATFORM = {2: "ios", 7: "ios-simulator"}


def load_commands(path):
    """dylibs, weak dylibs, rpaths, the install name and the platform / minimum OS of a thin 64-bit Mach-O"""
    b = open(path, "rb").read()
    if b[:4] != b"\xcf\xfa\xed\xfe":
        return None
    n, out, o = struct.unpack_from("<I", b, 16)[0], [], 32
    for _ in range(n):
        cmd, size = struct.unpack_from("<II", b, o)
        if cmd in LC:
            off = struct.unpack_from("<I", b, o + 8)[0]
            out.append(f"{LC[cmd]} {b[o + off:o + size].split(b'\0')[0].decode()}")
        elif cmd == 0x32:
            plat, minos = struct.unpack_from("<II", b, o + 8)
            out.append(f"platform {PLATFORM.get(plat, plat)} {minos >> 16}.{(minos >> 8) & 0xFF}")
        o += size
    return out


def result(w, a, log, sim=False):
    root = f"{a}/build/ios-linux-sim" if sim else f"{a}/build/ios-linux/Payload"
    tree, macho, plists = [], {}, {}
    for d, dirs, files in os.walk(f"{root}/Runner.app"):
        dirs.sort()
        for n in sorted(files):
            p = os.path.join(d, n)
            rel = os.path.relpath(p, root)
            tree.append(rel)
            lc = load_commands(p)
            if lc is not None:
                macho[rel] = [l.replace(w, "W") for l in lc]  # (a debug Runner's rpaths name its build folder)
            if n == "Info.plist" and re.search(r"\.(app|appex)/Info.plist$", rel):
                plists[rel] = {k: v for k, v in plistlib.load(open(p, "rb")).items() if not k.startswith("DT") and k != "BuildMachineOSBuild"}
    argv = [l.replace(w, "W").replace(SDK, "SDK").replace(SIM_SDK, "SIM_SDK") for l in (open(log).read().splitlines() if os.path.exists(log) else [])]
    return {"tree": tree, "macho": macho, "plists": json.loads(json.dumps(plists, default=str)), "flutter": argv}


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--only", default=",".join(CASES))
    ap.add_argument("--record", action="store_true", help="rewrite expect.json from this run")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--x86sim", default=devrig.X86SIM)
    a = ap.parse_args()
    devrig.need(a.x86sim, SDK, SWIFTBUILD, "clang", "dsymutil")
    guard = devrig.Guard()
    c = devrig.Checks()
    w = devrig.scratch("flutter_e2e-")
    pods = os.path.isfile(f"{PODS}/bin/pod")
    if not pods:
        print("note: no CocoaPods install (x86sim dev setup cocoapods): hello_pod left out")
    sdk_frameworks(w)
    app(w, pods)
    h = f"{w}/home"
    # read only through links: the SDK bundle (and Swift Build's sweetpad it names); CocoaPods as a reflink copy (its
    # wrapper rewritten for this x86sim)
    os.makedirs(f"{h}/.config/swiftpm/swift-sdks")
    os.symlink(BUNDLE, f"{h}/.config/swiftpm/swift-sdks/darwin.artifactbundle")
    os.makedirs(f"{h}/.local/share/omarchy-apple-dev")
    os.symlink(SWIFTBUILD, f"{h}/.local/share/omarchy-apple-dev/swiftbuild")
    # rcodesign signs the simulator build (ad hoc), where `x86sim dev setup` puts it
    rcs = shutil.which("rcodesign") or os.path.join(devrig.REAL_HOME, ".local/bin/rcodesign")
    if os.path.isfile(rcs):
        os.makedirs(f"{h}/.local/bin")
        os.symlink(rcs, f"{h}/.local/bin/rcodesign")
    if pods:
        subprocess.run(["cp", "-a", "--reflink=auto", PODS, f"{h}/.local/share/omarchy-apple-dev/cocoapods"], check=True)
        write(f"{h}/.local/share/omarchy-apple-dev/cocoapods/bin/pod", f'#!/bin/sh\nexec "{a.x86sim}" tool pod "$@"\n', 0o755)
    expect = json.load(open(EXPECT)) if os.path.exists(EXPECT) else {}
    got = {}
    try:
        for name in a.only.split(","):
            src, extra, defines = CASES[name]
            d = f"{w}/{name}"
            shutil.copytree(f"{w}/{src}", d, symlinks=True)
            log = f"{w}/{name}.flutter.log"
            env = devrig.private_env(h, path=f"{w}/flutter/bin:/usr/local/bin:/usr/bin:/bin", FAKE_FLUTTER_LOG=log, **{k: v.replace("SYMS", f"{w}/syms") for k, v in extra.items()})
            with open(f"{w}/{name}.log", "w") as lf:
                sim = name in SIM
                rc, out = devrig.run([a.x86sim, "dev", "flutter", "build", *(["--simulator"] if sim else []), d, *defines], env, cwd=w, timeout=900, log=lf)
            got[name] = {"rc": rc, **result(w, d, log, sim)}
            if name == "options":
                c.check("options: split debug info", os.path.isfile(f"{w}/syms/app.ios-arm64.symbols"))
            if name in SIM:
                c.check(f"{name}: Runner.app, signed", os.path.isfile(f"{d}/build/ios-linux-sim/Runner.app/_CodeSignature/CodeResources"), out[-1500:])
            else:
                c.check(f"{name}: Runner.ipa", os.path.isfile(f"{d}/build/ios-linux/Runner.ipa"), out[-1500:])
            want = expect.get(name)
            if want is None:
                c.check(f"{name}: has an expectation (--record)", a.record)
                continue
            if not pods:
                want = json.loads(json.dumps(want).replace("hello_pod", "\0"))
            for k in got[name]:
                if not pods and "\0" in json.dumps(want[k]):
                    continue
                c.check(f"{name}: {k}", got[name][k] == want[k], f"\n   want {json.dumps(want[k])[:1500]}\n   got  {json.dumps(got[name][k])[:1500]}\n   output: {out[-1200:]}")
    finally:
        if a.record:
            json.dump({**expect, **got}, open(EXPECT, "w"), indent=1, sort_keys=True)
            open(EXPECT, "a").write("\n")
            print(f"recorded {len(got)} builds in {EXPECT}")
        if a.keep:
            print("work kept in", w)
        else:
            devrig.remove(w)
    c.finish(guard)


if __name__ == "__main__":
    main()
