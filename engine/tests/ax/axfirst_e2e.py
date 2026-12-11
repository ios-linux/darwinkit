#!/usr/bin/env python3
"""x86Sim: end-to-end timing of an agent's first snapshot (what every agent session pays first), through x86sim mcp,
on a phone of your own that is off. The phone is booted, left idle, and then:

  cold     the first snapshot of the boot is fast (under --cold-max s, default 1.5; was ~6.8 s: a suspended
           extension's foreground marker, MercuryPoster's, cost the whole 6 s answer timeout, and the settle-and-ask-
           again after accessibility turned on another ~0.7 s) and already complete: the home screen's icons have their
           labels, and the second snapshot has the same elements
  warm     later snapshots stay fast (under 0.3 s)
  app      an app launched afterwards (Settings, after=none: nothing looks at it first) answers its first snapshot
           fast (under --app-max s, default 0.5; was ~0.7 s: the host waited for bundles the app had loaded at launch)
  idle     after --idle-later s (default 0: skipped) of idling, a snapshot is still warm

Usage: tests/ax/axfirst_e2e.py --phone NAME [--mcp PATH] [--out DIR] [--idle S] [--idle-later S]. Stops the phone at
the end. Exit status: failed checks. Numbers on cov-iphone (iPhone 17 Pro, iOS 27.2, 2026-11-29): cold 0.69 s,
warm 0.02 s, app 0.02 s. Apple's simulator: docs/AGENT-TOOLS.md (First snapshot).
"""
import argparse
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_e2e import Mcp  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def labels(s):
    return sorted((e.get("role") or "", e.get("label") or "") for e in s["elements"])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-first"))
    ap.add_argument("--idle", type=float, default=30, help="idle time after the home screen, before the first snapshot")
    ap.add_argument("--idle-later", type=float, default=0, help="idle time before the last warm check (0: skipped)")
    ap.add_argument("--cold-max", type=float, default=1.5)
    ap.add_argument("--app-max", type=float, default=0.5)
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    fails = []

    def check(name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            fails.append(name)

    m = Mcp(a.mcp, a.phone, open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w"))
    try:
        def dev():
            return [p for p in json.loads(m.call("phones_list")[0])["phones"] if p.get("name") == a.phone]

        d = dev()
        if not d or d[0].get("state") != "off":
            check("the phone is off to begin with", False, json.dumps(d)[:200])
            return
        m.call("sim_start", phone=a.phone)
        t0 = time.monotonic()
        while time.monotonic() - t0 < 300 and not (dev() or [{}])[0].get("home"):
            time.sleep(2)
        check("boot: home screen", bool((dev() or [{}])[0].get("home")), "%.0f s" % (time.monotonic() - t0))
        # nothing may ask the phone's readers anything before the first snapshot (that is what is measured)
        time.sleep(a.idle)

        s1, t1 = m.snap()
        s2, t2 = m.snap()
        # (the home screen's icons: an unlabelled one, a widget's, is there in every snapshot)
        icons = [e for e in s1["elements"] if e.get("role") == "icon" and e.get("label")]
        check("cold: the first snapshot is fast", t1 < a.cold_max, "%.2f s" % t1)
        check("cold: no process named busy", not s1.get("busy"), json.dumps(s1.get("busy"))[:300])
        check("cold: the home screen's icons have labels", len(icons) >= 8, "%d: %s" % (len(icons), [e["label"] for e in icons][:6]))
        check("cold: complete at once (the second snapshot has the same elements)", labels(s1) == labels(s2),
              "%d vs %d elements" % (len(s1["elements"]), len(s2["elements"])))
        warm = [t2] + [m.snap()[1] for _ in range(3)]
        check("warm: later snapshots are fast", max(warm) < 0.3, " ".join("%.3f" % t for t in warm))

        text, _, err, _ = m.call("app_launch", bundle_id="com.apple.Preferences", after="none")
        check("app: Settings launched", not err, text[:200])
        # the launch returns once the process runs: give Settings time to come in front, without asking its reader
        time.sleep(5)
        sa, ta = m.snap()
        sb, _ = m.snap()
        check("app: the first snapshot in a just-launched app is fast", ta < a.app_max, "%.2f s" % ta)
        check("app: it lists Settings, complete at once", "com.apple.Preferences" in json.dumps(sa.get("front")) and labels(sa) == labels(sb),
              "front %s, %d vs %d elements" % (sa.get("front"), len(sa["elements"]), len(sb["elements"])))
        m.call("app_terminate", bundle_id="com.apple.Preferences", after="none")

        if a.idle_later > 0:
            time.sleep(a.idle_later)
            _, ti = m.snap()
            check("idle: still warm after %.0f s" % a.idle_later, ti < 0.3, "%.3f s" % ti)
    finally:
        m.call("sim_stop", phone=a.phone)
        m.close()
    print("%d failed: %s" % (len(fails), ", ".join(fails)))
    sys.exit(len(fails))


if __name__ == "__main__":
    main()
