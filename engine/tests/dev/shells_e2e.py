#!/usr/bin/env python3
"""x86Sim: cross-platform app shells built on Linux (x86sim dev build: the shell's own CLI writes the Xcode project,
Swift Build builds it), run on a phone and driven through x86sim mcp.

Each check copies the sample (tests/dev/samples/shells/<name>) to OUT/work/<name>, then dev_run installs its
packages, runs the shell's iOS step, builds the Xcode project with Swift Build, installs and launches the app; the
snapshot must show the app's UI and one tap must change it.

  capacitor  capacitor-hello: Capacitor 8 (Swift-package template). `npx cap add/sync ios` on Linux.
             "Capacitor on x86Sim" in the snapshot (WKWebView content); "Tap me" turns "Taps: 0" into "Taps: 1".
  ionic      ionic-hello: the Ionic React starter (Capacitor 8, Vite) with a counter. x86Sim adds
             @capacitor/ios (as `ionic capacitor add ios`), runs `npm run build` and `cap add ios`; Ionic's toolbar title
             "Ionic on x86Sim" in the snapshot; tapping the IonButton "Tap me" shows "Taps: 1".
  cordova    cordova-hello: Cordova (cordova-ios 8). `cordova prepare ios` on Linux. The page shows
             "Cordova 8.2.0 on ios" once cordova.js fired deviceready (the native bridge works); the same tap.
  godot      godot-hello: Godot 4.7 (2D, Compatibility renderer), exported for iOS on Linux by Godot's own editor
             (headless), built for iOS devices (the template's simulator library is x86_64
             only) and converted for the simulator at install. Godot draws its own UI: the snapshot reads "Godot on
             x86Sim" by OCR; tapping "Tap me" (found by OCR) turns "Taps: 0" into "Taps: 1".
  unity      unity-hello (only with --only unity: it needs the Unity editor for Linux with iOS Build
             Support and an activated license; UNITY_EDITOR / UNITY_HOME): exported by the Unity editor (IL2CPP,
             its build step made to run on Linux), built with Swift Build for the arm64 simulator. x86Sim's Unity
             reader lists the uGUI controls: "Unity on x86Sim" in the snapshot; tapping the button "Play" shows
             "Score: 1". (tests/ax/games_e2e.py's unity check drives the same game further: typing.)
  nativescript  nativescript-hello: NativeScript 9 (hello-world-ts template). `x86sim tool ns`
             prepares platforms/ios on Linux with its Linux-built metadata generator; native
             UIKit views: the action bar "NativeScript on x86Sim", tapping "TAP" turns "42 taps left" into "41 taps left".

Usage: tests/dev/shells_e2e.py --phone NAME [--start] [--mcp PATH] [--only capacitor,...] [--out DIR]
  --start boots the phone when it is off and stops it at the end. Needs `x86sim dev setup swiftbuild` and node / npm.
Exit status: failed checks.
"""
import argparse
import json
import os
import shutil
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests/ax"))
from mcp_e2e import Mcp  # noqa: E402

SAMPLE_DIR = os.path.join(ROOT, "tests/dev/samples/shells")

# name: (sample dir, text that shows the UI is up, what to tap, the text the tap brings, use OCR)
SAMPLES = {
    "capacitor": ("capacitor-hello", "Capacitor on x86Sim", "Tap me", "Taps: 1", False),
    "ionic": ("ionic-hello", "Ionic on x86Sim", "Tap me", "Taps: 1", False),
    "cordova": ("cordova-hello", "Cordova 8.2.0 on ios", "Tap me", "Taps: 1", False),
    "godot": ("godot-hello", "Godot on x86Sim", "Tap me", "Taps: 1", True),
    "unity": ("unity-hello", "Unity on x86Sim", "Play", "Score: 1", False),
    "nativescript": ("nativescript-hello", "NativeScript on x86Sim", "TAP", "41 taps left", False),
}
# what a copy of a sample leaves out (each run starts from the sources)
GENERATED = ("node_modules", "ios", "platforms", "plugins", "hooks", "build", "dist", ".godot", "package-lock.json")


class Run:
    def __init__(self, m, out):
        self.m, self.out, self.fails = m, out, []

    def check(self, name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            self.fails.append(name)
        return ok

    def phone_state(self):
        for p in json.loads(self.m.call("phones_list")[0])["phones"]:
            if p.get("name") == self.m.phone:
                return p
        return None

    def elements(self, ocr):
        text, st, err, _ = self.m.call("snapshot", json=True, ocr=ocr)
        return [] if err else (st or {}).get("elements", [])

    @staticmethod
    def label(e):
        return ((e.get("label") or "") + " " + (e.get("value") or "")).strip()

    def sample(self, name):
        rel, up, tap, after, ocr = SAMPLES[name]
        proj = os.path.join(self.out, "work", name)
        shutil.rmtree(proj, ignore_errors=True)
        shutil.copytree(os.path.join(SAMPLE_DIR, rel), proj, ignore=shutil.ignore_patterns(*GENERATED))
        t0 = time.monotonic()
        text, st, err, dt = self.m.call("dev_run", project=proj, start=True)
        if not self.check(f"{name}: built on Linux, installed and launched", not err, "%.0f s: %s" % (dt, text[-600:].replace("\n", " | "))):
            return
        self.m.call("wait_for", target=up, timeout=120)
        lab = [self.label(e) for e in self.elements(ocr)]
        seen = (lambda l: up.lower() in l.lower()) if ocr else (lambda l: up in l)
        self.check(f"{name}: the snapshot shows its UI", any(seen(l) for l in lab), "%r in %s" % (up, [l for l in lab if l][:12]))
        # a web view lists the page's elements before its touch handling is up (first launch after an install: the
        # first tap can go nowhere); give it a moment, and tap once more if the first did nothing (said)
        time.sleep(5)
        for attempt in (1, 2):
            # the element labelled exactly `tap` (web components such as Ionic's buttons may only be in the OCR text:
            # a label match would hit the region around them)
            els = self.elements(True)
            hit = next((e for e in els if self.label(e) == tap and e.get("ref")), None)
            target = "@" + hit["ref"] if hit else tap
            text, _, err, _ = self.m.call("tap", target=target)
            self.check(f"{name}: tap {tap!r} ({target})", not err, text[:200].replace("\n", " | "))
            # wait_for's OCR matching is fuzzy ("Taps: 1" matches "Taps: 0"): the snapshot must say it exactly
            ok = False
            t1 = time.monotonic()
            while not ok and time.monotonic() - t1 < 20:
                time.sleep(1)
                ok = any(after in self.label(e) for e in self.elements(True))
            if ok:
                break
            print(f"note {name}: the tap changed nothing; tapping again", flush=True)
        self.check(f"{name}: the tap changed the app ({after!r})", ok, "%.0f s total" % (time.monotonic() - t0))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--start", action="store_true", help="boot the phone if it is off, and stop it at the end")
    ap.add_argument("--only", default=",".join(n for n in SAMPLES if n != "unity"))
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/shells_e2e"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    m = Mcp(a.mcp, a.phone, open(os.path.join(a.out, "mcp.log"), "w"))
    r = Run(m, a.out)
    started = False
    if a.start and (r.phone_state() or {}).get("state") != "running":
        m.call("sim_start")
        started = True
        t0 = time.monotonic()
        while time.monotonic() - t0 < 900 and (r.phone_state() or {}).get("state") != "running":
            time.sleep(5)
        print("phone %s: %s after %.0f s" % (a.phone, (r.phone_state() or {}).get("state"), time.monotonic() - t0), flush=True)
    try:
        for n in a.only.split(","):
            if n not in SAMPLES:
                sys.exit(f"unknown check {n}: {', '.join(SAMPLES)}")
            r.sample(n)
    finally:
        if started:
            m.call("sim_stop")
        m.close()
    print("%d failed%s" % (len(r.fails), (": " + ", ".join(r.fails)) if r.fails else ""))
    sys.exit(len(r.fails))


if __name__ == "__main__":
    main()
