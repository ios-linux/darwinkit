#!/usr/bin/env python3
"""x86Sim: end-to-end checks of everyday device tools through x86sim mcp:

  check      host_check (aot=false): ready, the host checks there (Darling, GPU for phones, runtimes) and the phone
             listed as running with SpringBoard answering
  documents  sim_documents add puts a file and a folder into the Files app's On My iPhone, list shows them (with the
             folder's file), Files shows the file and opens it (Quick Look shows its text), remove deletes it and Files
             no longer lists it
  text       labels in another Unicode normalization: Files labels a decomposed (NFD) name decomposed; tap / wait_for /
             expect with the composed (NFC) text find it (accents, and a Hangul + Japanese name)
  install    app_install of an archive holding the .app (a .tar.gz, as cloud builds hand out) and of an http URL of a
             .zip (served here; downloaded into ~/.cache/x86sim/downloads); each installed and uninstalled
  signin     Sign in with Apple (tests/apps/x86signin): the request brings up Apple's "Sign in to your Apple Account"
             alert (no account on the device), Close answers it (ASAuthorizationError 1000, as on Apple's simulator)
             instead of an immediate error 1000 with no alert
  siri       the Siri app (home screen icon) opens Siri (com.apple.campo in front: its orb and "New Conversation"), and
             the Siri button brings up Siri's overlay ("Listen"); before, assistantd crashed at every start (the device
             tree had no platform-name: MobileGestalt's HardwarePlatform was NULL) and neither did anything; a second
             press right after Siri went away brings it up again (a slim boot without corespeechd closed it at once)
  hung       SpringBoard stopped (SIGSTOP by its pid, SIGCONT after): phones_list reports the phone unresponsive (not
             running), a tool failing on it says so and names sim_restart; back to running once it answers

Usage: tests/ax/everyday_e2e.py --phone NAME [--mcp PATH] [--only check,documents,siri,...] [--out DIR]
  --phone: a running iPhone of yours. The apps: $X86SIM_SCRATCH/apps/{x86signin,x86forms}.app (tests/apps/build.sh).
Exit status: failed checks.
"""
import argparse
import http.server
import json
import os
import shutil
import signal
import socketserver
import sys
import tarfile
import threading
import time
import unicodedata
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_e2e import Mcp, els  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
APPS = os.path.join(os.environ.get("X86SIM_SCRATCH", os.path.expanduser("~/scratch/x86sim")), "apps")
FILES = "com.apple.DocumentsApp"
NFD = lambda s: unicodedata.normalize("NFD", s)
NFC = lambda s: unicodedata.normalize("NFC", s)


class Run:
    def __init__(self, m, out):
        self.m, self.out, self.fails = m, out, []

    def check(self, name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            self.fails.append(name)

    def phone(self):
        for p in json.loads(self.m.call("phones_list")[0])["phones"]:
            if p.get("name") == self.m.phone:
                return p
        return {}

    def labels(self):
        st, _ = self.m.snap()
        return [e.get("label") or "" for e in st["elements"]]

    def files_home(self):
        """Files open at On My iPhone (it comes back where it was left: a document open in Quick Look is closed)"""
        self.m.call("app_terminate", bundle_id=FILES)
        self.m.call("app_launch", bundle_id=FILES)
        self.m.call("wait_for", target="Browse", timeout=20)
        if any(e.get("id") == "QLOverlayDoneButtonAccessibilityIdentifier" for e in self.m.snap()[0]["elements"]):
            self.m.call("tap", target="id:QLOverlayDoneButtonAccessibilityIdentifier")
        self.m.call("tap", target="Browse")
        text, _, err, _ = self.m.call("tap", target="On My iPhone")
        return not err, text

    def springboard_pid(self):
        """SpringBoard's Linux pid on this phone: its process whose environment names the phone's device folder"""
        dev = "device-a64-" + self.m.phone
        for p in os.listdir("/proc"):
            if not p.isdigit():
                continue
            try:
                cmd = open("/proc/%s/cmdline" % p, "rb").read()
                if b"SpringBoard.app/SpringBoard" in cmd and dev.encode() + b"/" in open("/proc/%s/environ" % p, "rb").read():
                    return int(p)
            except OSError:
                pass
        return 0

    # -- check
    def check_host(self):
        text, st, err, dt = self.m.call("host_check", aot=False)
        st = st or {}
        names = [c["name"] for c in st.get("checks", [])]
        self.check("check: answers, ready", not err and st.get("ready") is True, "%.1f s" % dt)
        self.check("check: host, Darling, GPU and runtimes checked", all(any(n.startswith(w) for n in names) for w in ("Processor", "Memory", "Darling", "GPU for phones", "Runtime")), ", ".join(names))
        me = [p for p in st.get("phones", []) if p["name"] == self.m.phone]
        self.check("check: this phone running, SpringBoard answering", bool(me) and me[0]["state"] == "running" and me[0]["responsive"] is True, json.dumps(me)[:300])
        self.check("check: short text lines", "ready: a phone can boot here" in st.get("text", ""), st.get("text", "")[-200:])

    # -- documents
    def documents(self):
        # a clean storage: what earlier runs left would push the files out of view
        _, st, _, _ = self.m.call("sim_documents", action="list")
        for e in (st or {}).get("entries", []):
            if "/" not in e["path"]:
                self.m.call("sim_documents", action="remove", path=e["path"])
        src = os.path.join(self.out, "docsrc")
        shutil.rmtree(src, ignore_errors=True)
        os.makedirs(os.path.join(src, "Reports"))
        with open(os.path.join(src, "x86sim notes.txt"), "w") as f:
            f.write("documents check text\n")
        with open(os.path.join(src, "Reports", "q1.txt"), "w") as f:
            f.write("q1\n")
        for p in ("x86sim notes.txt", "Reports"):
            self.m.call("sim_documents", action="remove", path=p)
        text, st, err, _ = self.m.call("sim_documents", action="add", paths=[os.path.join(src, "x86sim notes.txt"), os.path.join(src, "Reports")])
        self.check("documents: added", not err and len((st or {}).get("added", [])) == 2, text[:200])
        _, st, err, _ = self.m.call("sim_documents", action="list")
        paths = [e["path"] for e in (st or {}).get("entries", [])]
        self.check("documents: listed with the folder's file", {"x86sim notes.txt", "Reports", "Reports/q1.txt"} <= set(paths), str(paths))
        ok, text = self.files_home()
        text, _, err, _ = self.m.call("wait_for", target="x86sim notes", timeout=15)
        self.check("documents: Files lists it", not err, text[:200])
        self.m.call("tap", target="x86sim notes")
        text, _, err, _ = self.m.call("wait_for", target="documents check text", timeout=15)
        self.check("documents: Files opens it", not err, text[:200])
        self.m.call("tap", target="id:QLOverlayDoneButtonAccessibilityIdentifier")
        text, st, err, _ = self.m.call("sim_documents", action="remove", path="x86sim notes.txt")
        self.check("documents: removed", not err, text[:200])
        _, st, _, _ = self.m.call("sim_documents", action="list")
        self.check("documents: gone from the list", "x86sim notes.txt" not in [e["path"] for e in (st or {}).get("entries", [])])
        text, _, err, _ = self.m.call("wait_for", target="x86sim notes", gone=True, timeout=15)
        self.check("documents: Files no longer lists it", not err, text[:200])
        self.m.call("sim_documents", action="remove", path="Reports")
        text, _, err, _ = self.m.call("sim_documents", action="remove", path="../etc")
        self.check("documents: a path outside refused", err, text[:200])

    # -- text
    def text(self):
        src = os.path.join(self.out, "textsrc")
        shutil.rmtree(src, ignore_errors=True)
        os.makedirs(src)
        names = [NFD("Café Über.txt"), NFD("한글 ガイド.txt")]
        for n in names:
            with open(os.path.join(src, n), "w") as f:
                f.write("text %s\n" % NFC(n))
            self.m.call("sim_documents", action="remove", path=n)
        self.m.call("sim_documents", action="add", paths=[os.path.join(src, n) for n in names])
        self.files_home()
        text, _, err, _ = self.m.call("wait_for", target=NFC("Café Über"), timeout=15)
        self.check("text: wait_for composed finds it", not err, text[:200])
        labels = [l for l in self.labels() if "ber" in l]
        self.check("text: Files labels it decomposed", any(l != NFC(l) for l in labels), repr(labels)[:200])
        text, _, err, _ = self.m.call("expect", target=NFC("Café Über"), exists=True)
        self.check("text: expect composed", not err, text[:200])
        text, _, err, _ = self.m.call("tap", target=NFC("한글 ガイド"))
        self.check("text: tap composed Hangul / kana", not err, text[:200])
        text, _, err, _ = self.m.call("wait_for", target=NFC("text 한글 ガイド"), timeout=15)
        self.check("text: and it opened", not err, text[:200])
        self.m.call("tap", target="id:QLOverlayDoneButtonAccessibilityIdentifier")
        for n in names:
            self.m.call("sim_documents", action="remove", path=n)
        self.m.call("app_terminate", bundle_id=FILES)

    # -- install
    def install(self):
        app = os.path.join(APPS, "x86forms.app")
        bid = "com.x86sim.test.x86forms"
        d = os.path.join(self.out, "archives")
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d)
        tgz = os.path.join(d, "build-artifact.tar.gz")
        with tarfile.open(tgz, "w:gz") as t:
            t.add(app, arcname="x86forms.app")
        zp = os.path.join(d, "ci-artifact.zip")
        with zipfile.ZipFile(zp, "w") as z:
            for r, _, fs in os.walk(app):
                for f in fs:
                    p = os.path.join(r, f)
                    z.write(p, os.path.join("Build/Products/Debug-iphonesimulator", os.path.relpath(p, os.path.dirname(app))))
        self.m.call("app_uninstall", bundle_id=bid)
        text, st, err, dt = self.m.call("app_install", path=tgz)
        self.check("install: a .tar.gz holding the app", not err and bid in text, "%.1f s %s" % (dt, text[:200]))
        self.m.call("app_uninstall", bundle_id=bid)

        class Q(http.server.SimpleHTTPRequestHandler):
            def __init__(s, *a, **k):
                super().__init__(*a, directory=d, **k)

            def log_message(s, *a):
                pass
        srv = socketserver.TCPServer(("127.0.0.1", 0), Q)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        url = "http://127.0.0.1:%d/ci-artifact.zip" % srv.server_address[1]
        try:
            text, st, err, dt = self.m.call("app_install", path=url)
            self.check("install: an http URL of a .zip (app a few folders down)", not err and bid in text, "%.1f s %s" % (dt, text[:200]))
            text, st, err, dt = self.m.call("app_install", path="http://127.0.0.1:%d/missing.zip" % srv.server_address[1])
            self.check("install: a URL that fails says so", err and "404" in text, text[:200])
        finally:
            srv.shutdown()
        cache = os.path.expanduser(os.path.join(os.environ.get("XDG_CACHE_HOME", "~/.cache"), "x86sim/downloads"))
        self.check("install: downloaded into the user's cache", any(f == "ci-artifact.zip" for _, _, fs in os.walk(cache) for f in fs), cache)
        self.m.call("app_uninstall", bundle_id=bid)

    # -- signin
    def signin(self):
        bid = "com.x86sim.test.x86signin"
        text, _, err, _ = self.m.call("app_install", path=os.path.join(APPS, "x86signin.app"))
        self.check("signin: installed", not err, text[:200])
        self.m.call("app_terminate", bundle_id=bid)
        self.m.call("app_launch", bundle_id=bid)
        text, _, err, dt = self.m.call("wait_for", target="Sign in to your Apple Account", timeout=20)
        self.check("signin: Apple's no-account alert", not err, "%.1f s %s" % (dt, text[:200]))
        self.m.call("tap", target="Close")
        text, _, err, _ = self.m.call("wait_for", target="after the alert", timeout=15)
        self.check("signin: Close answers the request (1000 after the alert, as Apple)", not err, text[:300])
        self.m.call("app_terminate", bundle_id=bid)
        self.m.call("app_uninstall", bundle_id=bid)

    # -- siri
    def siri(self):
        # the button first (twice: the second press right after Siri went away), then the app
        self.m.call("sim_button", name="home")
        time.sleep(3)  # (a press or tap right after Home is lost while SpringBoard settles)
        self.m.call("sim_button", name="siri", ms=1200)
        text, _, err, dt = self.m.call("wait_for", target="Listen", timeout=15)
        if err:
            # Apple's simulator too: the first press after a fresh boot only starts assistant_service (no Siri UI);
            # the next one brings Siri up in ~2 s (iPhone 17, iOS 27.2, Indigo HID 0xc/0xcf, 2026-11-29)
            self.m.call("sim_button", name="siri", ms=1200)
            text, _, err, dt2 = self.m.call("wait_for", target="Listen", timeout=30)
            dt += dt2
            text = "(a second press, as after a fresh boot on Apple's simulator) " + text
        self.check("siri: the Siri button brings up Siri", not err, "%.1f s %s" % (dt, text[:200]))
        # Siri listens (simaudio's input) until its end-of-speech timeout (~7 s) and goes; before, a slim boot had no
        # corespeechd: the recording failed at once and the overlay closed itself ~0.5 s after it came up, so a press
        # looked lost (often while the button was still held)
        self.m.call("sim_button", name="home")
        self.m.call("wait_for", target="Listen", gone=True, timeout=20)
        self.m.call("sim_button", name="siri", ms=1200)
        text, _, err, dt = self.m.call("wait_for", target="Listen", timeout=10)
        self.check("siri: a press right after Siri went away brings it up again (and it listens)", not err, "%.1f s %s" % (dt, text[:200]))
        self.m.call("wait_for", target="Listen", gone=True, timeout=20)
        time.sleep(3)
        st, _ = self.m.snap()
        icon = els(st, role="^icon$", label="^Siri$")
        self.check("siri: the Siri app's icon", bool(icon))
        if not icon:
            return
        self.m.call("tap", target="@" + icon[0]["ref"], after="none")
        text, _, err, dt = self.m.call("wait_for", target="id:newChatButton", timeout=30)
        self.check("siri: the Siri app opens (com.apple.campo)", not err and "com.apple.campo" in text, "%.1f s %s" % (dt, text[:200]))
        self.m.call("sim_button", name="home")

    # -- hung
    def hung(self):
        pid = self.springboard_pid()
        self.check("hung: SpringBoard's pid", bool(pid), str(pid))
        if not pid:
            return
        os.kill(pid, signal.SIGSTOP)
        try:
            state, t0 = "", time.monotonic()
            while time.monotonic() - t0 < 60:
                state = self.phone().get("state")
                if state == "unresponsive":
                    break
                time.sleep(3)
            self.check("hung: phones_list says unresponsive", state == "unresponsive", "after %.0f s" % (time.monotonic() - t0))
            text, _, err, _ = self.m.call("tap", target="Settings")
            self.check("hung: a tool failing on it says unresponsive and names sim_restart", err and "unresponsive" in text and "sim_restart" in text, text[-300:])
        finally:
            os.kill(pid, signal.SIGCONT)
        state, t0 = "", time.monotonic()
        while time.monotonic() - t0 < 30:
            state = self.phone().get("state")
            if state == "running":
                break
            time.sleep(3)
        self.check("hung: running again once it answers", state == "running", state)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-everyday"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    log = open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w")
    m = Mcp(a.mcp, a.phone, log)
    r = Run(m, a.out)
    only = set(filter(None, a.only.split(",")))
    try:
        for name, fn in [("check", r.check_host), ("documents", r.documents), ("text", r.text), ("install", r.install), ("signin", r.signin), ("siri", r.siri), ("hung", r.hung)]:
            if not only or name in only:
                fn()
    finally:
        m.close()
    print("%d failed: %s" % (len(r.fails), ", ".join(r.fails)))
    sys.exit(len(r.fails))


if __name__ == "__main__":
    main()
