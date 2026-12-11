#!/usr/bin/env python3
"""x86Sim: `x86sim dev setup` in a fully private home, so setup can be tried without touching the user's installs.

HOME, XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_CACHE_HOME and X86SIM_DEV_HOME all point into the rig's home; the rig refuses
to run when one of them resolves to the real home, into the real XDG dirs or into an install (the SDK bundle,
~/.local/bin, the dev toolchain's data), when the home holds a link into those, or when setup would get -h / --help.
A guard compares every entry of the real installs before and after: any change fails the run.

  step STEP [ARGS]  `x86sim dev setup STEP ARGS` (repair too). --seed first copies (reflinks, never links) what
                    setup would otherwise download or build: the SDK cache, xtool's sources and build, OpenAppleMacros'
                    sources, objc4, the pymobiledevice3 venv, and xtool / rcodesign / ipsw
  sysroot [--full]  the no-Xcode sysroot (mode no-xcode) from link stubs cut out of the Darwin SDK's .tbd files
                    (SDKFREE_TBD_DIR, no iPhone or IPSW download) and the SDK's actool (SDKFREE_ACTOOL): `dev setup
                    repair` builds the sysroot; --full runs `dev setup toolchain --mode no-xcode` (the Swift standard
                    library and overlays from source too, about 10 minutes). Checks the stubs, headers and wrappers.
  upgrade           an install made by omarchy-apple-dev (commit 3de456a, fetched from GitHub into the home: its
                    tool files pointing into that checkout), the checkout then removed, and `x86sim dev setup repair`
                    run without network (unshare -rn): every tool file must be this x86sim's after, none may name the
                    checkout, `dev status` must show no stale tools, and the SDK's ibtool must compile a xib (about 3
                    minutes: OpenAppleMacros' copied build is partly rebuilt at the new path)

Usage: tests/dev/setup_rig.py [--home DIR] [--keep] [--x86sim PATH] step STEP [ARGS...] | sysroot [--full] | upgrade
The home defaults to a new dir under $X86SIM_TEST_TMP or /var/tmp; removed at the end unless --keep.
Exit status: failed checks (setup's own exit status for `step`).
"""
import argparse
import glob
import json
import os
import shutil
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import devrig  # noqa: E402
from devrig import REAL_HOME, write  # noqa: E402

BUNDLE = os.path.join(devrig.REAL["XDG_CONFIG_HOME"], "swiftpm/swift-sdks/darwin.artifactbundle")
IOS = "Developer/Platforms/iPhoneOS.platform/Developer"
FORK = "https://github.com/x86sim/omarchy-apple-dev.git"
FORK_COMMIT = "3de456a9051f96bc77766532ebcd90080238d61e"


def copy(src, dst):
    """a reflink copy (links dereferenced at the top: never a link into the real installs)"""
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    subprocess.run(["cp", "-a", "--reflink=auto", os.path.realpath(src), dst], check=True)


def seed(h):
    """what setup would download or build, copied from the user's caches"""
    cache = devrig.REAL["XDG_CACHE_HOME"]
    for p in glob.glob(f"{cache}/xtool/darwin-*.xtoolsdk*"):
        copy(p, f"{h}/.cache/xtool/{os.path.basename(p)}")
    for p in glob.glob(f"{cache}/omarchy-apple-dev/xtool-*") + glob.glob(f"{cache}/omarchy-apple-dev/oam-*") + glob.glob(f"{cache}/omarchy-apple-dev/objc4-*"):
        copy(p, f"{h}/.cache/omarchy-apple-dev/{os.path.basename(p)}")
    # clang's module caches name the path they were built at: a copy rebuilds them (offline)
    for m in glob.glob(f"{h}/.cache/omarchy-apple-dev/*/.build/*/*/ModuleCache"):
        shutil.rmtree(m)
    for p in glob.glob(f"{REAL_HOME}/.local/lib/omarchy-apple-dev/xtool-*"):
        copy(p, f"{h}/.local/lib/omarchy-apple-dev/{os.path.basename(p)}")
    for b in ("xtool", "rcodesign", "ipsw"):
        if os.path.exists(f"{REAL_HOME}/.local/bin/{b}"):
            copy(f"{REAL_HOME}/.local/bin/{b}", f"{h}/.local/bin/{b}")
    if os.path.isdir(f"{REAL_HOME}/pymobile3-venv"):
        copy(f"{REAL_HOME}/pymobile3-venv", f"{h}/pymobile3-venv")


class Rig:
    def __init__(self, a):
        self.a, self.c = a, devrig.Checks()
        self.h = os.path.abspath(a.home) if a.home else os.path.join(devrig.scratch("setup_rig-"), "home")
        self.env = devrig.private_env(self.h)  # refuses before it makes the dir

    def safe(self):
        bad = devrig.links_into_real(self.h)
        if bad:
            sys.exit("refusing: links into the real installs:\n  " + "\n  ".join(bad[:10]))

    def setup(self, *args, net=True, timeout=1800, env=None):
        if any(x in ("-h", "--help", "help") for x in args):
            sys.exit("refusing: setup takes no --help here (read tools/launcher/core/src/dev/setup instead)")
        self.safe()
        cmd = [self.a.x86sim, "dev", "setup", *args]
        if not net:
            cmd = ["unshare", "-rn", *cmd]
        print("$ " + " ".join(cmd), flush=True)
        return devrig.run(cmd, {**self.env, **(env or {})}, cwd=self.h, timeout=timeout, stall=300, log=sys.stdout)

    def status(self):
        rc, out = devrig.run([self.a.x86sim, "dev", "status", "--json"], self.env, timeout=60)
        try:
            return {p["id"]: p for p in json.loads(out)["pieces"]}
        except (ValueError, KeyError):
            return {"error": out[-500:]}

    # --- sysroot ------------------------------------------------------------------------------------------------------

    def sysroot(self, full):
        sdk = f"{BUNDLE}/{IOS}/SDKs/iPhoneOS.sdk"
        devrig.need(sdk)
        seed(self.h)
        # link stubs as a phone's shared cache gives them: the SDK's own .tbd files, renamed as setup expects
        tbd = f"{self.h}/tbd"
        os.makedirs(tbd)
        for l in ("libSystem.B", "libobjc.A", "libc++.1", "libc++abi"):
            shutil.copy(f"{sdk}/usr/lib/{l}.tbd", f"{tbd}/{l}.dylib.tbd")
        for f in "UIKit UIKitCore Foundation CoreFoundation CoreGraphics QuartzCore SwiftUI SwiftUICore Combine CoreTransferable DeveloperToolsSupport".split():
            t = f"{sdk}/System/Library/Frameworks/{f}.framework/{f}.tbd"
            if os.path.isfile(t):
                shutil.copy(t, f"{tbd}/{f}.tbd")
        for t in glob.glob(f"{sdk}/usr/lib/swift/libswift*.tbd"):
            shutil.copy(t, f"{tbd}/{os.path.basename(t)[:-4]}.dylib.tbd")
        write(f"{self.h}/.config/omarchy-apple-dev/mode", "no-xcode\n")
        env = {"SDKFREE_TBD_DIR": tbd, "SDKFREE_ACTOOL": f"{BUNDLE}/{IOS}/usr/bin/actool"}
        rc, out = self.setup(*(["toolchain", "--mode", "no-xcode"] if full else ["repair"]), env=env, timeout=2400 if full else 900)
        self.c.check("setup exit 0", rc == 0, out[-1500:])
        sr = f"{self.h}/.local/share/omarchy-apple-dev/sdk-free"
        for rel in ("iPhoneOS.sdk/usr/lib/libSystem.tbd", "iPhoneOS.sdk/System/Library/Frameworks/UIKit.framework/UIKit.tbd", "iPhoneOS.sdk/usr/include/objc/runtime.h",
                    "iPhoneOS.sdk/usr/lib/swift/libswiftCore.tbd", "bin/actool", "cc.sh", "shims"):
            self.c.check(f"sysroot has {rel}", os.path.exists(f"{sr}/{rel}"))
        self.c.check("the stubs take arm64", "arm64-ios" in open(f"{sr}/iPhoneOS.sdk/usr/lib/libSystem.tbd").read())
        piece = self.status().get("sysroot", {})
        self.c.check("dev status: the sysroot", piece.get("state") == ("ok" if full else "warn"), json.dumps(piece))

    # --- upgrade from an omarchy-apple-dev install ----------------------------------------------------------------------

    def upgrade(self):
        devrig.need(BUNDLE, "git", "unshare")
        seed(self.h)
        h, oad = self.h, f"{self.h}/omarchy-apple-dev"
        rc, out = devrig.run(["sh", "-c", f'git init -q "{oad}" && cd "{oad}" && git fetch -q --depth 1 "{FORK}" {FORK_COMMIT} && git checkout -q FETCH_HEAD'], self.env, timeout=300, stall=120)
        if not self.c.check(f"omarchy-apple-dev {FORK_COMMIT[:7]} fetched", rc == 0, out[-500:]):
            return
        # the old install: its SDK registration, then its installers' tool files (install_darwin_tools, install_oam,
        # swiftbuild/install.sh's links, cocoapods' wrapper) as they were written; the builds they ran are copies
        b = f"{h}/.config/swiftpm/swift-sdks/darwin.artifactbundle"
        sdkc = glob.glob(f"{h}/.cache/xtool/darwin-*.xtoolsdk")
        if not self.c.check("an SDK cache to register", sdkc, "none in ~/.cache/xtool (x86sim dev setup sdk --xip)"):
            return
        rc, out = devrig.run([f"{h}/.local/bin/xtool", "sdk", "install", sdkc[0]], self.env, timeout=900, stall=300)
        if not self.c.check("old install: xtool sdk install", rc == 0 and os.path.isdir(b), out[-800:]):
            return
        write(f"{oad}/tools/darwin-tools/.build/release/actool", open(f"{BUNDLE}/{IOS}/usr/bin/actool", "rb").read(), 0o755)
        script = f"""set -e
export REPO_DIR="{oad}" DARWIN_SDK_BUNDLE="{b}"
swift() {{ :; }}   # the builds: their outputs are in place
eval "$(sed -n '/^install_darwin_tools() {{/,/^}}/p' "{oad}/install-toolchain.sh")"
install_darwin_tools
plugins="$DARWIN_SDK_BUNDLE/{IOS}/usr/lib/swift/host/plugins"; mkdir -p "$plugins"
install -m755 "{BUNDLE}/OpenAppleMacrosServer" "$DARWIN_SDK_BUNDLE/OpenAppleMacrosServer"
: > "$plugins/libSwiftDataMacros.so"; : > "$plugins/libFoundationMacros.so"
mkdir -p "$DARWIN_SDK_BUNDLE/Developer/usr/bin"
for t in xcodebuild xcode-select; do ln -sfn "{oad}/linux-bin/$t" "$DARWIN_SDK_BUNDLE/Developer/usr/bin/$t"; done
"""
        rc, out = devrig.run(["bash", "-c", script], self.env, timeout=300)
        if not self.c.check("old install: omarchy-apple-dev's tool files", rc == 0, out[-800:]):
            return
        tools = [f"{b}/{IOS}/usr/bin/{t}" for t in ("ibtool", "momc", "xcstringstool")] + [f"{b}/Developer/usr/bin/xcodebuild"]
        old = [p for p in tools if os.path.lexists(p) and (os.path.islink(p) or " tool " not in open(p, errors="replace").read(4096))]
        self.c.check("the old install's tool files are its own (copies, links into its checkout)", old == tools, str(old))
        stale = self.status().get("tools", {})
        self.c.check("dev status: the old tools are stale", stale.get("state") not in (None, "ok"), json.dumps(stale))
        # the fork goes away (x86Sim has no submodule any more); the upgrade must need neither it nor the network
        shutil.rmtree(oad)
        rc, out = self.setup("repair", net=False, timeout=600)
        self.c.check("dev setup repair without network: exit 0", rc == 0, out[-1500:])
        left = []
        for p in glob.glob(f"{b}/**/*", recursive=True):
            if os.path.islink(p) and oad in os.readlink(p):
                left.append(p)
            elif os.path.isfile(p) and os.path.getsize(p) < 65536 and not os.path.islink(p) and oad in open(p, "rb").read().decode(errors="replace"):
                left.append(p)
        self.c.check("no SDK file names the old checkout", not left, "\n  " + "\n  ".join(left[:20]))
        piece = self.status().get("tools")
        self.c.check("dev status: no stale tools", piece is None or piece.get("state") == "ok", json.dumps(piece))
        xib = f"{devrig.FIXTURES}/ibtool/src-mac/AboutWindowController.xib"
        rc, out = devrig.run([f"{b}/Developer/Platforms/MacOSX.platform/Developer/usr/bin/ibtool", "--compile", f"{h}/About.nib", xib], self.env, timeout=60)
        self.c.check("the SDK's ibtool (now this x86sim's) compiles a xib", rc == 0 and os.path.exists(f"{h}/About.nib"), out[-500:])

    def done(self):
        if self.a.keep:
            print("home kept:", self.h)
        else:
            devrig.remove(os.path.dirname(self.h) if not self.a.home else self.h)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--home", help="the private home (default: a new dir under /var/tmp)")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--x86sim", default=devrig.X86SIM)
    sub = ap.add_subparsers(dest="cmd", required=True)
    st = sub.add_parser("step")
    st.add_argument("--seed", action="store_true", help="copy the user's caches into the home first")
    st.add_argument("args", nargs=argparse.REMAINDER)
    sub.add_parser("sysroot").add_argument("--full", action="store_true")
    sub.add_parser("upgrade")
    a = ap.parse_args()
    devrig.need(a.x86sim)
    guard = devrig.Guard()
    r = Rig(a)
    try:
        if a.cmd == "step":
            if not a.args:
                sys.exit("step: which setup step?")
            if a.seed:
                seed(r.h)
            rc, _ = r.setup(*a.args)
            r.c.check(f"dev setup {' '.join(a.args)}: exit 0", rc == 0)
        elif a.cmd == "sysroot":
            r.sysroot(a.full)
        else:
            r.upgrade()
    finally:
        r.done()
    r.c.finish(guard)


if __name__ == "__main__":
    main()
