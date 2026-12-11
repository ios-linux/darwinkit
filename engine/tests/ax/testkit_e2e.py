#!/usr/bin/env python3
"""x86Sim: end-to-end check of the test setup tools through x86sim mcp, on a running phone of your own:

  sim_env         dark appearance, a language, a fixed status bar time and a photos grant in one call: every step ok;
                  sim_ui reads dark back; the clock is refused (it cannot be set)
  screen_compare  record_missing saves a baseline; the same screen passes; after light appearance it fails with a diff
                  image; a mask over the whole screen passes again
  sim_saved       list answers (a save needs the phone off: checked by the CLI round in docs/TESTING.md)

The phone keeps light appearance at the end. Usage: tests/ax/testkit_e2e.py --phone NAME [--mcp PATH] [--out DIR].
Exit status: failed checks.
"""
import argparse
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
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-testkit"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    fails = []

    def check(name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            fails.append(name)

    m = Mcp(a.mcp, a.phone, open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w"))
    try:
        text, st, err, dt = m.call("sim_env", appearance="dark", languages=["en"], status_bar={"time": "9:41", "batteryLevel": 100},
                                   privacy=[{"action": "grant", "service": "photos", "bundle_id": "com.apple.mobileslideshow"}])
        steps = (st or {}).get("steps", [])
        check("env: every step", not err and st and st.get("ok") and len(steps) == 4, text[:400])
        _, st, _, _ = m.call("sim_ui", setting="appearance")
        check("env: dark read back", "dark" in json.dumps(st), json.dumps(st)[:200])
        _, st, _, _ = m.call("sim_env", dry_run=True, timezone="Europe/Paris")
        check("env: dry run", (st or {}).get("steps", [{}])[0].get("command") == "x86sim timezone Europe/Paris", json.dumps(st)[:200])

        base, diff = os.path.join(a.out, "base.png"), os.path.join(a.out, "diff.png")
        for f in (base, diff):
            if os.path.exists(f):
                os.unlink(f)
        time.sleep(2)
        _, st, err, _ = m.call("screen_compare", baseline=base, record_missing=True)
        check("compare: recorded", not err and (st or {}).get("recorded") and os.path.exists(base), json.dumps(st)[:200])
        _, st, err, _ = m.call("screen_compare", baseline=base)
        check("compare: same screen passes", not err and (st or {}).get("pass"), json.dumps(st)[:300])
        m.call("sim_ui", setting="appearance", value="light")
        time.sleep(3)
        _, st, err, _ = m.call("screen_compare", baseline=base, diff=diff, threshold="0.5%")
        check("compare: light fails", not err and st and st.get("pass") is False and st.get("changed", 0) > 1000 and os.path.exists(diff), json.dumps(st)[:300])
        w, h = (st or {}).get("width", 0), (st or {}).get("height", 0)
        _, st, err, _ = m.call("screen_compare", baseline=base, masks=[[0, 0, w, h]])
        check("compare: masked passes", not err and (st or {}).get("pass") and st.get("compared") == 0, json.dumps(st)[:300])
        _, st, err, _ = m.call("screen_compare", baseline="relative.png")
        check("compare: relative path refused", err, json.dumps(st)[:200])

        _, st, err, _ = m.call("sim_saved", action="list")
        check("saved: list", not err and isinstance((st or {}).get("saved"), list), json.dumps(st)[:300])
    finally:
        m.close()
    print("%d failed" % len(fails))
    return len(fails)


if __name__ == "__main__":
    sys.exit(main())
