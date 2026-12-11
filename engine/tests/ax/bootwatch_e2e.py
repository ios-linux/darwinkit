#!/usr/bin/env python3
"""x86Sim: end-to-end check of the boot watchdog (tools/launcher/core/src/bootwatch.rs, run by every boot)
through x86sim mcp, on a phone of your own that is off:

  restart  booted with A64_STALL_TEST=1 (home never counts) and a short idle limit, the phone counts as stalled once
           it idles: <state>/bootwatch.log says why and that it restarts it, a stall-<time>/ folder has the
           diagnostics, the device's .stall-restart records it, and the phone comes up again; that boot stalls "again"
           and is left as it is (once per cooldown), still running

Usage: tests/ax/bootwatch_e2e.py --phone NAME [--mcp PATH] [--out DIR]. Stops the phone at the end.
Exit status: failed checks.
"""
import argparse
import glob
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_e2e import Mcp  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-bootwatch"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    fails = []

    def check(name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            fails.append(name)

    # the boots this MCP server starts (and the watchdog's restart, through its own server) inherit these
    os.environ.update({"A64_STALL_TEST": "1", "A64_STALL_IDLE": "10", "A64_STALL_IDLE_CPU": "60"})
    m = Mcp(a.mcp, a.phone, open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w"))
    try:
        dev = [p for p in json.loads(m.call("phones_list")[0])["phones"] if p.get("name") == a.phone]
        if not dev or dev[0].get("state") != "off":
            check("restart: the phone is off to begin with", False, json.dumps(dev)[:200])
            return
        ddir = os.path.join(ROOT, "var", dev[0]["id"])
        mark = os.path.join(ddir, ".stall-restart")
        if os.path.exists(mark):
            os.remove(mark)
        m.call("sim_start", phone=a.phone)
        state = os.environ.get("A64_STATE") or os.path.join(ROOT, "var", "run-a64-" + a.phone)
        log = os.path.join(state, "bootwatch.log")
        n0 = len(open(log).read().splitlines()) if os.path.exists(log) else 0
        lines = []
        t0 = time.monotonic()
        while time.monotonic() - t0 < 420:
            lines = open(log).read().splitlines()[n0:] if os.path.exists(log) else []
            if any("left as it is" in l for l in lines):
                break
            time.sleep(5)
        first = [l for l in lines if "restarting it once" in l]
        check("restart: the stall is logged with why, and the phone restarted once", len(first) == 1 and "no CPU for" in first[0], " | ".join(lines)[:400])
        check("restart: diagnostics saved", bool(glob.glob(os.path.join(state, "stall-*/threads.txt"))))
        check("restart: recorded in the device's .stall-restart", os.path.exists(mark) and "no CPU" in open(mark).read())
        check("restart: a second stall within the cooldown is left as it is", any("stalled again" in l and "left as it is" in l for l in lines), " | ".join(lines)[-300:])
        boot = open(os.path.expanduser("~/scratch/x86sim/launcher-boot-%s.log" % dev[0]["id"])).read() if os.path.exists(os.path.expanduser("~/scratch/x86sim/launcher-boot-%s.log" % dev[0]["id"])) else ""
        check("restart: the new boot's log says it restarts a stalled one", "this boot restarts one that stalled" in boot)
        p = [x for x in json.loads(m.call("phones_list")[0])["phones"] if x.get("name") == a.phone]
        check("restart: the phone is up after it", p and p[0].get("state") == "running", json.dumps(p)[:200])
    finally:
        m.call("sim_stop", phone=a.phone)
        m.close()
    print("%d failed: %s" % (len(fails), ", ".join(fails)))
    sys.exit(len(fails))


if __name__ == "__main__":
    main()
