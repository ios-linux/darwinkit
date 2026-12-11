#!/usr/bin/env python3
"""x86Sim: `x86sim dev device` against stub device tools, offline: no iPhone, no root, no network.

tests/dev/fixtures/device/stubs fakes pymobiledevice3 (lockdown, mounter, apps, crash pull, the debugserver and dvt
services, the kernel tunnel), the tailnet tunnel glue in its venv, xtool, ipsw, lldb, sudo, lsusb and actool; each
logs its argv. Every case in fixtures/device/cases.txt (name|env|args: USB, --network, --rsd, --over-tailnet,
--console, --lldb / --attach / --sudo, --symbolicate, Ctrl-C, argument errors) runs `x86sim dev device ARGS` in a
fake xtool project with a private HOME, and must give the exit code, the stubs' argv sequence, the project tree and
the symbolicated frames recorded in fixtures/device/expect.json. --record rewrites expect.json from this run (review the diff).

Usage: tests/dev/device_e2e.py [--only CASE,...] [--record] [--keep] [--x86sim PATH]
Exit status: failed checks.
"""
import argparse
import json
import os
import plistlib
import re
import shutil
import signal
import subprocess
import sys
import time
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import devrig  # noqa: E402
from devrig import write  # noqa: E402

FX = os.path.join(devrig.FIXTURES, "device")
EXPECT = os.path.join(FX, "expect.json")


def world(w):
    """the fake devices, toolchain, project, app packages and crash logs under W"""
    shutil.copytree(f"{FX}/stubs", f"{w}/stubs")
    h = f"{w}/home"
    for src, dst in [("pymobiledevice3", "home/pymobile3-venv/bin/pymobiledevice3"), ("venv-python", "home/pymobile3-venv/bin/python"), ("xtool", "home/.local/bin/xtool"),
                     ("ipsw", "home/.local/bin/ipsw"), ("lldb", "tc/usr/bin/lldb"), ("sudo", "pathbin/sudo"), ("lsusb", "pathbin/lsusb"), ("actool", "pathbin/actool")]:
        write(f"{w}/{dst}", open(f"{FX}/stubs/{src}").read(), 0o755)
    write(f"{w}/tc/usr/bin/swift", "#!/bin/sh\necho stub swift\n", 0o755)
    write(f"{w}/tc/usr/lib/liblldb.so.21.0.0", "liblldb\n")
    for d in ("tc/usr/lib/swift/linux", "tc/usr/lib/swift/host", "proj", "ddi/Restore/Firmware",
              "home/.config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/iphoneos",
              "home/.config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"):
        os.makedirs(f"{w}/{d}", exist_ok=True)
    write(f"{h}/.local/share/pymobiledevice3/remote_00008140-ABC.plist", "")

    def ident(chip, dmg):
        return {"ApChipID": chip, "Manifest": {"PersonalizedDMG": {"Info": {"Path": dmg}}, "LoadableTrustCache": {"Info": {"Path": f"Firmware/{dmg}.trustcache"}}}}
    write(f"{w}/ddi/Restore/BuildManifest.plist", plistlib.dumps({"BuildIdentities": [{"ApChipID": "0x8120", "Manifest": {}}, ident("0x8130", "other.dmg"), ident("0x8140", "022-20190-411.dmg")]}))
    write(f"{w}/proj/Package.swift", '// swift-tools-version: 6.0\nimport PackageDescription\nlet package = Package(name: "Demo", targets: [.executableTarget(name: "Demo")])\n')
    a = f"{w}/pkg/DemoApp.app"
    write(f"{a}/Info.plist", plistlib.dumps({"CFBundleExecutable": "DemoApp"}))
    for src, dst in [("DemoApp", "DemoApp"), ("WrongApp", "Frameworks/Wrong.framework/Wrong"), ("SwiftApp", "Frameworks/libswift.dylib")]:
        write(f"{a}/{dst}", open(f"{FX}/{src}", "rb").read())
    os.makedirs(f"{a}/Frameworks/Empty.framework")
    with zipfile.ZipFile(f"{w}/pkg/DemoApp.ipa", "w") as z:
        for d, dirs, files in os.walk(a):
            for n in sorted(dirs + files):
                p = os.path.join(d, n)
                z.write(p, "Payload/" + os.path.relpath(p, f"{w}/pkg"))
    crash = open(f"{FX}/crash.ips").read()
    write(f"{w}/crashes/DemoApp-2026-12-01.ips", crash)
    write(f"{w}/crashes/DemoApp-2026-12-02.ips", open(f"{FX}/weird.ips").read())
    write(f"{w}/crashes/Other-2026-12-01.ips", crash.replace('"app_name": "DemoApp"', '"app_name": "Other"'))
    write(f"{w}/crashes-other/Other-2026-12-01.ips", crash.replace('"app_name": "DemoApp"', '"app_name": "Other"'))


def reset(w, env):
    """the project and caches as each case starts"""
    p = f"{w}/proj"
    for n in ("xtool", "pulled", "Sources") + tuple(x for x in os.listdir(p) if x.startswith("crash-")):
        devrig.remove(f"{p}/{n}")
    for f in ("xtool.yml", f"{w}/tunnel.pid"):
        if os.path.exists(os.path.join(p, f)):
            os.remove(os.path.join(p, f))
    if env.get("S_EMPTYBID") == "1":
        write(f"{p}/xtool.yml", "version: 1\nbundleID:\n")
    elif env.get("S_RMYML") != "1":
        write(f"{p}/xtool.yml", "version: 1\nbundleID: com.example.Demo\n")
    if env.get("S_ICON") == "1":
        write(f"{p}/Sources/Demo/Assets.xcassets/AppIcon.appiconset/Contents.json", '{"images":[]}\n')
    c = f"{w}/home/.cache/omarchy-apple-dev"
    devrig.remove(f"{c}/DeviceSupport")
    devrig.remove(f"{c}/lldb-ios")
    if env.get("S_NOSYM") != "1":
        write(f"{c}/DeviceSupport/27.0 (24A100)/Symbols/usr/lib/swift/libswiftCore.dylib", "")


def norm(text, w):
    """paths, temp names, ports and times made stable"""
    t = text.replace(w, "W").replace(devrig.ROOT, "ROOT")
    for pat, rep in [(r"/tmp/x86sim-device\.\d+(/[a-z.-]+)?", "TMP"), (r"/tmp/tmp\.\w+", "TMP"), (r"/tmp/x86sim-icon-\d+\.plist", "TMP/icon.plist"),
                     (r"--local-port\] \[\d+", "--local-port] [PORT"), (r"127\.0\.0\.1:\d+", "127.0.0.1:PORT"), (r"crash-\d{8}T\d{6}Z", "crash-TS")]:
        t = re.sub(pat, rep, t)
    # sudo's own bookkeeping lines (the env it passes, the tunnel's kill) vary with the host
    return [l for l in t.splitlines() if not re.match(r"^sudo \[-n\] \[env\] \[HOME=|^sudo \[pkill\]|^sudo \[-n\] \[kill\]", l)]


def tree(w):
    out = []
    for d, dirs, files in sorted(os.walk(f"{w}/proj")):
        dirs.sort()
        for n in sorted(files):
            out.append(re.sub(r"crash-\d{8}T\d{6}Z", "crash-TS", os.path.relpath(os.path.join(d, n), f"{w}/proj")))
    info = f"{w}/proj/xtool/Demo.app/Info.plist"
    if os.path.isfile(info):
        out.append(json.dumps(plistlib.load(open(info, "rb")), sort_keys=True))
    return out


def case(x, w, name, envs, args, base):
    env = {**base, "LOG": f"{w}/argv.log"}
    for k, v in re.findall(r"(\w+)=('[^']*'|\$'[^']*'|\S*)", envs.replace("$W", w)):
        env[k] = v[2:-1].encode().decode("unicode_escape") if v.startswith("$'") else v.strip("'")
    reset(w, env)
    write(env["LOG"], "")
    argv = [x, "dev", "device"] + [a.replace("$W", w) for a in args.split()]
    if env.get("S_INT"):
        # Ctrl-C after S_INT seconds: SIGINT to the run's process group, as a terminal sends it
        p = subprocess.Popen(argv, env=env, cwd=f"{w}/proj", stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        time.sleep(float(env["S_INT"]))
        os.killpg(p.pid, signal.SIGINT)
        try:
            rc = p.wait(30)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            rc = "stuck after Ctrl-C"
        out = ""
    else:
        rc, out = devrig.run(argv, env, cwd=f"{w}/proj", timeout=60, stall=60)
    # a stub left running (a tunnel, a console) is the run's bug, but must not outlive the case
    if os.path.exists(f"{w}/tunnel.pid"):
        try:
            os.kill(int(open(f"{w}/tunnel.pid").read()), signal.SIGKILL)
        except (ValueError, ProcessLookupError):
            pass
    # the symbolicated frames (--symbolicate)
    frames = [l for l in out.splitlines() if re.match(r"^  +\d+  ", l)]
    return {"rc": rc, "argv": norm(open(env["LOG"]).read(), w), "tree": tree(w), "frames": frames}, out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--only", default="")
    ap.add_argument("--record", action="store_true", help="rewrite expect.json from this run")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--x86sim", default=devrig.X86SIM)
    a = ap.parse_args()
    devrig.need(a.x86sim)
    guard = devrig.Guard()
    c = devrig.Checks()
    w = devrig.scratch("device_e2e-")
    world(w)
    base = devrig.private_env(f"{w}/home", path=f"{w}/pathbin:{w}/tc/usr/bin:/usr/bin:/bin", RIG=w, DDI_DIR=f"{w}/ddi", LLDB_PLAIN="1")
    expect = json.load(open(EXPECT)) if os.path.exists(EXPECT) else {}
    got = {}
    only = set(filter(None, a.only.split(",")))
    try:
        for line in open(f"{FX}/cases.txt"):
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            name, envs, args = line.split("|", 2)
            if only and name not in only:
                continue
            got[name], out = case(a.x86sim, w, name, envs, args, base)
            want = expect.get(name)
            if want is None:
                c.check(f"{name}: has an expectation (--record)", a.record, out[-300:])
                continue
            for k in ("rc", "argv", "tree", "frames"):
                c.check(f"{name}: {k}", got[name][k] == want[k], f"\n   want {want[k]}\n   got  {got[name][k]}\n   output: {out[-800:]}")
    finally:
        if a.record:
            json.dump({**expect, **got}, open(EXPECT, "w"), indent=1, sort_keys=True)
            open(EXPECT, "a").write("\n")
            print(f"recorded {len(got)} cases in {EXPECT}")
        if a.keep:
            print("work kept in", w)
        else:
            devrig.remove(w)
    c.finish(guard)


if __name__ == "__main__":
    main()
