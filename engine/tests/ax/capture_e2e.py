#!/usr/bin/env python3
"""x86Sim: end-to-end check of capture bundles and the frame keeper (core capture.rs) through x86sim mcp's
sim_capture, on a running phone of your own:

  keeper    ring_start keeps frames while the screen changes (Settings opened and scrolled): ring_status counts them
  bundle    capture with bundle_id: screen.png, video.mp4 (a playable MP4, a few seconds), ax.txt naming Settings,
            app.log, state.json with the app running, capture.json without errors, summary.md, index.html
  no ring   after ring_stop, a capture still has the screen and snapshot, and names the missing video in its errors

Usage: tests/ax/capture_e2e.py --phone NAME [--mcp PATH] [--out DIR]. Exit status: failed checks.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_e2e import Mcp  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
SETTINGS = "com.apple.Preferences"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-capture"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    fails = []

    def check(name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            fails.append(name)

    m = Mcp(a.mcp, a.phone, open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w"))
    try:
        _, st, err, _ = m.call("sim_capture", action="ring_start", secs=10)
        check("keeper: ring_start", not err and st and st.get("running") is True, json.dumps(st)[:200])
        m.call("app_launch", bundle_id=SETTINGS)
        m.call("wait_for", target="General", timeout=20)
        for d in ("down", "up", "down"):
            m.call("scroll", direction=d)
        _, st, _, _ = m.call("sim_capture", action="ring_status")
        check("keeper: frames kept", ((st or {}).get("keeper") or {}).get("frames", 0) >= 3, json.dumps(st)[:200])

        d1 = os.path.join(a.out, "bundle")
        shutil.rmtree(d1, ignore_errors=True)
        text, st, err, dt = m.call("sim_capture", out=d1, bundle_id=SETTINGS, label="capture_e2e", note="a note")
        check("bundle: answered", not err and st and st.get("dir") == d1, text[:300])
        have = set(os.listdir(d1)) if os.path.isdir(d1) else set()
        want = {"screen.png", "video.mp4", "ax.txt", "ax.json", "app.log", "state.json", "capture.json", "summary.md", "index.html"}
        check("bundle: files", want <= have, "missing %s" % sorted(want - have))
        cap = json.load(open(os.path.join(d1, "capture.json"))) if "capture.json" in have else {}
        check("bundle: no errors", not cap.get("errors"), json.dumps(cap.get("errors"))[:300])
        if "video.mp4" in have:
            r = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0",
                                os.path.join(d1, "video.mp4")], capture_output=True, text=True)
            dur = float(r.stdout.strip() or 0)
            check("bundle: video plays, a few seconds", 1.0 <= dur <= 12.5, "%.1f s" % dur)
        ax = open(os.path.join(d1, "ax.txt")).read() if "ax.txt" in have else ""
        check("bundle: snapshot of Settings", SETTINGS in ax and "General" in ax, ax[:120])
        stj = json.load(open(os.path.join(d1, "state.json"))) if "state.json" in have else {}
        check("bundle: app running in state", any(x.get("running") for x in stj.get("apps") or []), json.dumps(stj)[:200])
        check("bundle: took under 30 s", dt < 30, "%.1f s" % dt)

        _, st, _, _ = m.call("sim_capture", action="ring_stop")
        check("no ring: stopped", (st or {}).get("stopped") is True, json.dumps(st)[:200])
        time.sleep(1)
        d2 = os.path.join(a.out, "bundle-noring")
        shutil.rmtree(d2, ignore_errors=True)
        _, st, err, _ = m.call("sim_capture", out=d2)
        errs = ((st or {}).get("capture") or {}).get("errors") or {}
        check("no ring: screen and snapshot, video named missing",
              not err and os.path.exists(os.path.join(d2, "screen.png")) and os.path.exists(os.path.join(d2, "ax.txt"))
              and "video" in errs and "frame keeper" in errs["video"], json.dumps(errs)[:300])
    finally:
        m.call("sim_capture", action="ring_stop")
        m.close()
    print("%d failed" % len(fails))
    sys.exit(len(fails))


if __name__ == "__main__":
    main()
