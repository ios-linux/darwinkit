#!/usr/bin/env python3
"""x86Sim: `x86sim dev ship` and `dev ship-mac` end to end on Linux, offline: no Apple account, no iPhone, no Mac.

Every App Store Connect call goes to tests/dev/fake_asc.py (a local fake: certificates from CSRs, CMS-signed profiles,
each ES256 token verified, every request logged); notarization goes to the rcodesign wrapper in
tests/dev/fixtures/ship (logged, answered locally); signing uses a throwaway TEST identity or a self-made Developer ID
certificate. Each run has its own private HOME; the Darwin SDK and xtool come from the user's install, read only.

  ios   tests/dev/samples/ship/ShipProbe (App Intents, App Shortcuts, a share extension, a library target, an icon
        with alpha): ship (TEST identity, offline validation), --xcarchive, --device TEAMID, --upload to the fake
  api   the API steps on the built app: identity, provision-dev + sign-dev, publish, upload without an app record,
        upload of a broken asset catalog (refused before any request)
  mac   tests/dev/samples/ship/MacProbe (AppKit app, share extension, two xibs: one ibtool refuses, an icon set):
        Developer ID, ad hoc, --notarize (accepted / rejected), provision against the fake; MacProbeMin ad hoc

Checked against tests/dev/fixtures/ship/expect.json: exit codes, the step lines (== ...), the fake's request
sequence (method, path, query) and the notary log; plus rcodesign verify of every signed executable and the tokens.
--record rewrites expect.json from this run (review the diff).

Usage: tests/dev/ship_e2e.py [--only ios,api,mac] [--ssu DIR] [--record] [--keep] [--x86sim PATH]
Needs `x86sim dev setup toolchain` + `sdk` done (Darwin SDK, xtool, rcodesign, ~/pymobile3-venv). Exit status: failed checks.
"""
import argparse
import base64
import glob
import json
import os
import plistlib
import re
import shutil
import subprocess
import sys
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import devrig  # noqa: E402
from devrig import REAL_HOME, write  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
SAMPLES = os.path.join(HERE, "samples/ship")
FX = os.path.join(devrig.FIXTURES, "ship")
EXPECT = os.path.join(FX, "expect.json")
RCODESIGN = os.path.join(REAL_HOME, ".local/bin/rcodesign")
BUNDLE = os.path.join(devrig.REAL["XDG_CONFIG_HOME"], "swiftpm/swift-sdks/darwin.artifactbundle")


class Ship:
    def __init__(self, a):
        self.x, self.record, self.ssu, self.work = a.x86sim, a.record, a.ssu, devrig.scratch("ship_e2e-")
        self.c = devrig.Checks()
        self.py = devrig.cryptography_python()
        self.expect = json.load(open(EXPECT)) if os.path.exists(EXPECT) else {}
        self.got = {}
        self.keys()

    def keys(self):
        """the .p8 API key (and its public half for the fake) and a self-made Developer ID Application identity"""
        k = self.work
        subprocess.run([self.py, "-c", """
import sys
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives import serialization as s
k = ec.generate_private_key(ec.SECP256R1())
open(sys.argv[1], "wb").write(k.private_bytes(s.Encoding.PEM, s.PrivateFormat.PKCS8, s.NoEncryption()))
open(sys.argv[2], "wb").write(k.public_key().public_bytes(s.Encoding.PEM, s.PublicFormat.SubjectPublicKeyInfo))
""", f"{k}/AuthKey_TESTKEY123.p8", f"{k}/p8.pub"], check=True)
        i = f"{k}/ident"
        os.makedirs(i)
        subj = "/UID=TESTTEAM01/CN=Developer ID Application: Test Team (TESTTEAM01)/OU=TESTTEAM01/O=Test Team/C=US"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{i}/key.pem", "-out", f"{i}/cert.pem", "-days", "3650", "-subj", subj],
                       check=True, capture_output=True)
        write(f"{i}/certificate-id", "CERT1\n")
        der = subprocess.run(["openssl", "x509", "-in", f"{i}/cert.pem", "-outform", "DER"], check=True, capture_output=True).stdout
        serial = subprocess.run(["openssl", "x509", "-in", f"{i}/cert.pem", "-noout", "-serial"], check=True, capture_output=True, text=True).stdout.split("=")[1].strip()
        self.devid_cert = {"id": "CERT1", "type": "DEVELOPER_ID_APPLICATION", "serial": serial, "der": base64.b64encode(der).decode()}

    def home(self, name, ident=False):
        """a private HOME: the rcodesign wrapper, xtool, the SDK bundle and xtool's SDK cache (links, read only)"""
        h = f"{self.work}/{name}/home"
        write(f"{h}/.local/bin/rcodesign", open(f"{FX}/rcodesign").read(), 0o755)
        for p in (".local/bin/xtool", ".cache/xtool/darwin-iPhoneOS27.2.xtoolsdk"):
            os.makedirs(os.path.dirname(f"{h}/{p}"), exist_ok=True)
            os.symlink(f"{REAL_HOME}/{p}", f"{h}/{p}")
        for v in glob.glob(f"{REAL_HOME}/.cache/xtool/darwin-*.xtoolsdk.version.plist") + glob.glob(f"{REAL_HOME}/.cache/xtool/darwin-*.xtoolsdk.SiriSSUKitModel"):
            os.symlink(v, f"{h}/.cache/xtool/{os.path.basename(v)}")
        os.makedirs(f"{h}/.config/swiftpm/swift-sdks")
        os.symlink(BUNDLE, f"{h}/.config/swiftpm/swift-sdks/darwin.artifactbundle")
        if ident:
            shutil.copytree(f"{self.work}/ident", f"{h}/.config/omarchy-apple-dev/developer-id")
        # actool: the SDK bundle's (ship-mac would build one into this HOME)
        return devrig.private_env(h, X86SIM_TEST_RCODESIGN=RCODESIGN, NOTARY_LOG=f"{self.work}/{name}/notary.log", X86SIM_ASC_POLL="0",
                                  ACTOOL=f"{BUNDLE}/Developer/Platforms/iPhoneOS.platform/Developer/usr/bin/actool")

    def fake(self, name, env, state):
        """starts the fake App Store Connect for run NAME, points ENV at it; returns its Popen"""
        d = f"{self.work}/{name}"
        write(f"{d}/state.json", json.dumps(state))
        p = subprocess.Popen([self.py, f"{HERE}/fake_asc.py", f"{d}/asc.log", f"{d}/state.json", f"{self.work}/p8.pub"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        port = p.stdout.readline().strip()
        if not port.isdigit():
            p.kill()
            sys.exit("the fake App Store Connect did not start")
        env.update({"X86SIM_ASC_API": f"http://127.0.0.1:{port}", "ASC_KEY_ID": "TESTKEY123", "ASC_ISSUER_ID": "issuer-uuid", "ASC_KEY_PATH": f"{self.work}/AuthKey_TESTKEY123.p8"})
        return p

    def requests(self, name):
        log = f"{self.work}/{name}/asc.log"
        return [json.loads(l) for l in open(log)] if os.path.exists(log) else []

    def run(self, name, cmd, env, cwd=None, timeout=600, state=None, rc=None):
        """CMD (after `x86sim`) for check NAME, the fake up when STATE is given; compares exit code, step lines,
        requests and notary log with expect.json"""
        os.makedirs(f"{self.work}/{name}", exist_ok=True)
        srv = self.fake(name, env, state) if state is not None else None
        try:
            with open(f"{self.work}/{name}/out.log", "w") as log:
                code, out = devrig.run([self.x, *cmd], env, cwd=cwd or f"{self.work}/{name}", timeout=timeout, log=log)
        finally:
            if srv:
                srv.kill()
                srv.wait()
        reqs = self.requests(name)
        notary = open(f"{self.work}/{name}/notary.log").read().splitlines() if os.path.exists(f"{self.work}/{name}/notary.log") else []
        got = {"rc": code, "steps": [l for l in out.splitlines() if l.startswith("== ")],
               "requests": [" ".join([r["method"], r["path"]] + [f"{k}={v}" for k, v in sorted((r.get("query") or {}).items())]) for r in reqs], "notary": notary}
        self.got[name] = got
        want = self.expect.get(name)
        if want is None:
            self.c.check(f"{name}: has an expectation (--record)", self.record, out[-400:])
        else:
            for k in got:
                self.c.check(f"{name}: {k}", got[k] == want.get(k), f"\n   want {want.get(k)}\n   got  {got[k]}\n   output: {out[-1500:]}")
        bad = [r["jwt"] for r in reqs if "jwt" in r and not r["jwt"].startswith("ok alg=ES256 kid=TESTKEY123 iss=issuer-uuid aud=appstoreconnect-v1 ttl=1200")]
        if reqs:
            self.c.check(f"{name}: every request carries a valid ES256 token", not bad, str(bad[:3]))
        return code, out

    def verify(self, name, root, env, adhoc=False):
        """rcodesign verify of every bundle's main executable under ROOT (ad hoc: a CodeDirectory with the ADHOC flag,
        which rcodesign verify cannot check: no CMS signature)"""
        exes = []
        for info in glob.glob(f"{root}/**/Info.plist", recursive=True):
            b = os.path.dirname(info)
            b = os.path.dirname(b) if b.endswith("/Contents") else b
            if not re.search(r"\.(app|appex)$", b):
                continue
            exe = plistlib.load(open(info, "rb")).get("CFBundleExecutable")
            exes += (glob.glob(f"{b}/Contents/MacOS/{exe}") + glob.glob(f"{b}/{exe}"))[:1]
        bad = []
        for e in sorted(exes):
            r = subprocess.run([RCODESIGN, "print-signature-info" if adhoc else "verify", e], capture_output=True, text=True, env=env)
            if r.returncode or (adhoc and "CodeSignatureFlags(ADHOC)" not in r.stdout):
                bad.append(f"{os.path.relpath(e, root)}: {(r.stderr or r.stdout).strip()[-200:]}")
        self.c.check(f"{name}: {'ad hoc signatures' if adhoc else 'rcodesign verify'} ({len(exes)} executables)", exes and not bad, "; ".join(bad))

    # --- iOS ----------------------------------------------------------------------------------------------------------

    def ios(self):
        w = f"{self.work}/ShipProbe"
        shutil.copytree(f"{SAMPLES}/ShipProbe", w)
        write(f"{w}/Sources/ShipProbe/Assets.xcassets/AppIcon.appiconset/icon.png", devrig.png(1024, alpha=True))
        base = {"BUILD_NUMBER": "7", "SOURCE_DATE_EPOCH": "1790000000"}
        # App Shortcuts need Apple's SiriSSUKitModel resources (from Xcode.xip: `dev setup sdk` keeps them beside the
        # SDK cache); without them the sample is shipped with its App Intent only
        ssu = self.ssu or os.environ.get("SSU_RESOURCES") or next(iter(glob.glob(f"{REAL_HOME}/.cache/xtool/darwin-*.xtoolsdk.SiriSSUKitModel")), None)
        if ssu:
            base["SSU_RESOURCES"] = ssu
        else:
            print("note: no SiriSSUKitModel resources (--ssu): ShipProbe without its App Shortcuts")
            app = f"{w}/Sources/ShipProbe/App.swift"
            write(app, re.sub(r"\nstruct ProbeShortcuts.*", "", open(app).read(), flags=re.S))
        env = self.home("ios-test")
        env.update(base)
        rc, out = self.run("ios-test", ["dev", "ship", w], env, cwd=w, timeout=1200)
        m = re.search(r"^(\d+)/(\d+) checks passed$", out, re.M)
        self.c.check("ios-test: every offline App Store check passed", rc == 0 and m and m[1] == m[2], m[0] if m else out[-600:])
        ipa = f"{w}/xtool/ShipProbe.ipa"
        if self.c.check("ios-test: ShipProbe.ipa", os.path.isfile(ipa)):
            x = f"{self.work}/ios-test/ipa"
            zipfile.ZipFile(ipa).extractall(x)
            self.verify("ios-test", x, env)
            app = f"{x}/Payload/ShipProbe.app"
            self.c.check("ios-test: App Intents metadata in the app", os.path.isfile(f"{app}/Metadata.appintents/extract.actionsdata"))
            self.c.check("ios-test: the share extension", os.path.isfile(f"{app}/PlugIns/ProbeShare.appex/embedded.mobileprovision"))
            self.app = f"{self.work}/ShipProbe.app"
            shutil.copytree(app, self.app, symlinks=True)

        env = self.home("ios-xcarchive")
        env.update(base)
        rc, out = self.run("ios-xcarchive", ["dev", "ship", w, "--xcarchive"], env, cwd=w, timeout=900)
        arch = f"{w}/xtool/ShipProbe.xcarchive"
        info = plistlib.load(open(f"{arch}/Info.plist", "rb")) if os.path.isfile(f"{arch}/Info.plist") else {}
        self.c.check("ios-xcarchive: the archive's app, dSYMs and Info.plist", os.path.isdir(f"{arch}/Products/Applications/ShipProbe.app") and glob.glob(f"{arch}/dSYMs/*.dSYM")
                     and info.get("ApplicationProperties", {}).get("CFBundleIdentifier") == "com.example.shipprobe", str(info)[:300])

        env = self.home("ios-device")
        env.update(base)
        rc, out = self.run("ios-device", ["dev", "ship", w, "--device", "TEAM123456"], env, cwd=w, timeout=900)
        info = f"{w}/xtool/ShipProbe.app/Info.plist"
        d = plistlib.load(open(info, "rb")) if os.path.isfile(info) else {}
        self.c.check("ios-device: team prefix filled", d.get("ProbeKeychainGroup") == "TEAM123456.com.example.shipprobe.shared" and d.get("ProbeTeamGroup") == ["TEAM123456.group"], str(d)[:300])

        env = self.home("ios-upload")
        env.update(base)
        rc, out = self.run("ios-upload", ["dev", "ship", w, "--upload"], env, cwd=w, timeout=1200, state={"apps": {"com.example.shipprobe": "APP1"}})
        self.c.check("ios-upload: the upload completed", "COMPLETE" in out and re.search(r"uploaded \d+ bytes in 2 part", out), out[-600:])
        self.ipa = ipa

    # --- the API steps on their own -----------------------------------------------------------------------------------

    def api(self):
        if not getattr(self, "app", None):
            self.c.check("api: needs the ios run's app", False)
            return
        app_state = {"apps": {"com.example.shipprobe": "APP1"}}
        n = "api-identity"
        env = self.home(n)
        a = f"{self.work}/{n}/ShipProbe.app"
        shutil.copytree(self.app, a, symlinks=True)
        self.run(n, ["dev", "ship", "identity", a, f"{self.work}/{n}/sign"], env, state={**app_state, "groups": []})
        self.c.check(f"{n}: embedded profiles", all(os.path.isfile(f"{b}/embedded.mobileprovision") for b in (a, f"{a}/PlugIns/ProbeShare.appex")))

        n = "api-provision-dev"
        env = self.home(n)
        st = {"devices": [{"id": "D1", "attributes": {"udid": "00008110-AAAA", "name": "Phone", "platform": "IOS", "status": "ENABLED"}}]}
        d = f"{self.work}/{n}"
        a = f"{d}/ShipProbe.app"
        shutil.copytree(self.app, a, symlinks=True)
        self.run(n, ["dev", "ship", "provision-dev", "--bundle-id", "com.example.shipprobe", "com.example.shipprobe.ProbeShare", "--out", f"{d}/dev"], env, state=st)
        rc, out = devrig.run([self.x, "dev", "ship", "sign-dev", a, f"{d}/dev.ipa", f"{d}/dev"], env, timeout=300)
        if self.c.check(f"{n}: sign-dev", rc == 0 and os.path.isfile(f"{d}/dev.ipa"), out[-600:]):
            zipfile.ZipFile(f"{d}/dev.ipa").extractall(f"{d}/x")
            self.verify(n, f"{d}/x", env)

        n = "api-publish"
        env = self.home(n)
        d = f"{self.work}/{n}"
        write(f"{d}/Fixture.app/Info.plist", plistlib.dumps({"CFBundleIdentifier": "com.example.shipprobe", "CFBundleShortVersionString": "1.2", "CFBundleVersion": "3"}))
        write(f"{d}/notes.json", json.dumps([{"language": "en-US", "text": "Fixes and gifts"}, {"language": "iw", "text": "עברית"}]))
        locs = [{"id": "L1", "attributes": {"locale": "en-US", "whatsNew": ""}}, {"id": "L2", "attributes": {"locale": "he"}}]
        self.run(n, ["dev", "ship", "publish", f"{d}/Fixture.app", f"{d}/notes.json"], env,
                 state={**app_state, "builds": [{"id": "B9", "attributes": {"version": "3", "processingState": "VALID"}}], "localizations": locs})

        n = "api-upload-no-app"
        self.run(n, ["dev", "ship", "upload", self.ipa], self.home(n), state={})

        n = "api-upload-bad-car"
        bad = f"{self.work}/{n}/bad.ipa"
        os.makedirs(os.path.dirname(bad))
        with zipfile.ZipFile(bad, "w") as z:
            z.writestr("Payload/A.app/Info.plist", plistlib.dumps({"CFBundleIdentifier": "com.example.a", "CFBundleShortVersionString": "1.0", "CFBundleVersion": "1"}))
            z.writestr("Payload/A.app/PlugIns/X.appex/Assets.car", open(f"{devrig.FIXTURES}/car/colors-assetkit-old.car", "rb").read())
        self.run(n, ["dev", "ship", "upload", bad], self.home(n), state=app_state)

    # --- macOS --------------------------------------------------------------------------------------------------------

    def mac(self):
        sizes = [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2), (512, 1), (512, 2)]
        src = f"{self.work}/MacProbe.src"
        shutil.copytree(f"{SAMPLES}/MacProbe", src)
        for s, sc in sizes:
            write(f"{src}/Sources/MacProbe/Assets.xcassets/AppIcon.appiconset/icon_{s}x{s}{'@2x' if sc == 2 else ''}.png", devrig.png(s * sc))
        shutil.copytree(f"{self.work}/ident", f"{self.work}/ident-keyfile")
        cases = [  # name, sample, Developer ID, ship-mac args, extra env, fake state, provision first
            ("mac-devid", "MacProbe", True, [], {}, None),
            ("mac-adhoc", "MacProbe", False, [], {}, None),
            ("mac-notarize", "MacProbe", True, ["--notarize"], {}, {}),
            ("mac-notarize-rejected", "MacProbe", True, ["--notarize"], {"FAKE_NOTARY_RC": "1"}, {}),
            ("mac-provision", "MacProbe", True, ["provision"], {}, {"certs": [self.devid_cert]}),
            ("mac-minimal", "MacProbeMin", False, [], {}, None),
        ]
        for name, sample, ident, args, extra, state in cases:
            w = f"{self.work}/{name}/{sample}"
            shutil.copytree(src if sample == "MacProbe" else f"{SAMPLES}/{sample}", w)
            env = self.home(name, ident)
            env.update({"BUILD_NUMBER": "202612010000", **extra})
            rc, out = self.run(name, ["dev", "ship-mac", w, *args], env, cwd=w, timeout=1200, state=state)
            if args == ["provision"]:
                profs = glob.glob(f"{w}/build/provision/*.provisionprofile")
                self.c.check(f"{name}: a profile per bundle id", len(profs) == 2, str(profs))
                continue
            if rc == 0:
                self.verify(name, f"{w}/build", env, adhoc=not ident)
                self.c.check(f"{name}: the zip", os.path.isfile(f"{w}/build/MacProbe.zip"))
            if sample == "MacProbe" and rc == 0:
                self.c.check(f"{name}: About.nib compiled, Stack.xib left out", glob.glob(f"{w}/build/MacProbe.app/Contents/Resources/Base.lproj/About.nib")
                             and "ibtool cannot compile Base.lproj/Stack.xib" in out, out[-800:])
                said = "certificate Developer ID Application: Test Team (TESTTEAM01)" if ident else "signing ad hoc"
                self.c.check(f"{name}: signed {'with the Developer ID' if ident else 'ad hoc'}", said in out, out[-600:])

    def done(self, keep):
        if self.record:
            json.dump({**self.expect, **self.got}, open(EXPECT, "w"), indent=1, ensure_ascii=False, sort_keys=True)
            open(EXPECT, "a").write("\n")
            print(f"recorded {len(self.got)} runs in {EXPECT}")
        if keep:
            print("work kept in", self.work)
        else:
            devrig.remove(self.work)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--only", default="ios,api,mac")
    ap.add_argument("--record", action="store_true", help="rewrite expect.json from this run")
    ap.add_argument("--keep", action="store_true", help="keep the work dir")
    ap.add_argument("--ssu", help="Xcode's SiriSSUKitModel resources (default: beside the SDK cache; none: no App Shortcuts)")
    ap.add_argument("--x86sim", default=devrig.X86SIM)
    a = ap.parse_args()
    devrig.need(a.x86sim, RCODESIGN, f"{REAL_HOME}/.local/bin/xtool", BUNDLE, "openssl", "zip")
    guard = devrig.Guard()
    s = Ship(a)
    try:
        for part in a.only.split(","):
            if part == "api" and "ios" not in a.only:
                sys.exit("api needs ios (it signs the app ios built)")
            getattr(s, part)()
    finally:
        s.done(a.keep)
    s.c.finish(guard)


if __name__ == "__main__":
    main()
