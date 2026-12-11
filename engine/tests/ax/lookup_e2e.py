#!/usr/bin/env python3
"""x86Sim: end-to-end checks of finding things on a phone through x86sim mcp (the phone running, at its home screen):

  procs    sim_processes lists the phone's processes with names, launchd labels, both pids, RSS / PSS and CPU, filtered
           by name or pid and sorted; app_state of com.apple.springboard (no installed app) is the system process
           SpringBoard with its pid; an unknown id says it is neither
  role     targets with a role: tap role=icon target=Settings opens Settings, wait_for button:General finds the row,
           a role that does not match is "nothing matches", an unknown role is an error naming the roles
  lists    a table / collection view with no cell on screen is listed as a list marked [no cells yet] (the Files app's
           Recents on a phone without recent files), and the mark is not on a list with rows (Settings)

Usage: tests/ax/lookup_e2e.py --phone NAME [--mcp PATH] [--only procs,role,lists] [--out DIR]
Exit status: failed checks. Use a phone of your own: the checks open and terminate apps.
"""
import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mcp_e2e import Mcp  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


class Run:
    def __init__(self, m):
        self.m, self.fails = m, []

    def check(self, name, ok, detail=""):
        print("%s %s %s" % ("PASS" if ok else "FAIL", name, detail), flush=True)
        if not ok:
            self.fails.append(name)

    def home(self):
        self.m.call("press", button="home", after="none")
        self.m.call("wait_for", target="icon:Settings", timeout=30)

    # -- procs
    def procs(self):
        text, st, err, dt = self.m.call("sim_processes")
        ps = (st or {}).get("processes") or []
        sb = [p for p in ps if p.get("name") == "SpringBoard"]
        self.check("procs: lists the phone's processes", not err and len(ps) > 30, "%d in %.1f s" % (len(ps), dt))
        ok = sb and sb[0].get("label") == "com.apple.SpringBoard" and sb[0]["pid"] != sb[0]["host_pid"] and sb[0]["pss_mb"] > 0 and sb[0]["rss_mb"] >= sb[0]["pss_mb"]
        self.check("procs: SpringBoard with its label, both pids, RSS and PSS", bool(ok), json.dumps(sb[:1])[:300])
        text, st, err, _ = self.m.call("sim_processes", filter="backboard")
        names = {p["name"] for p in (st or {}).get("processes") or []}
        self.check("procs: filter by part of a name", names == {"backboardd"}, " ".join(sorted(names)))
        if sb:
            text, st, err, _ = self.m.call("sim_processes", filter=str(sb[0]["pid"]))
            self.check("procs: filter by pid", [p["name"] for p in (st or {}).get("processes") or []] == ["SpringBoard"], text[:200])
        text, st, err, _ = self.m.call("sim_processes", sort="pss", limit=5)
        v = [p["pss_mb"] for p in (st or {}).get("processes") or []]
        self.check("procs: sort pss, limit", len(v) == 5 and v == sorted(v, reverse=True) and "first 5 of" in text, str(v))
        text, st, err, _ = self.m.call("app_state", bundle_id="com.apple.springboard")
        a = ((st or {}).get("apps") or [{}])[0]
        self.check("procs: app_state finds SpringBoard by its launchd label", a.get("system") and a.get("running") and sb and a["processes"][0]["pid"] == sb[0]["pid"], text[:200])
        text, st, err, _ = self.m.call("app_state", bundle_id="com.example.no.such.thing")
        self.check("procs: an unknown id is neither an app nor a process", "sim_processes" in text and not ((st or {}).get("apps") or [{}])[0].get("running"), text[:200])

    # -- role
    def role(self):
        self.home()
        text, _, err, _ = self.m.call("tap", target="Settings", role="icon")
        self.check("role: tap role=icon opens the app", not err and "com.apple.Preferences" in text, text[:200])
        text, _, err, _ = self.m.call("wait_for", target="button:General", timeout=20)
        self.check("role: wait_for button:General finds the row", not err and 'button "General"' in text, text[:200])
        text, _, err, _ = self.m.call("expect", target="General", role="switch")
        self.check("role: a role that does not match finds nothing", err and "nothing matches" in text, text[:200])
        text, _, err, _ = self.m.call("tap", target="General", role="banana")
        self.check("role: an unknown role is an error naming the roles", err and "icon, button" in text, text[:200])
        self.m.call("app_terminate", bundle_id="com.apple.Preferences", after="none")

    # -- lists
    def lists(self):
        self.m.call("app_terminate", bundle_id="com.apple.DocumentsApp", after="none")
        self.m.call("app_launch", bundle_id="com.apple.DocumentsApp", after="none")
        text, _, err, _ = self.m.call("wait_for", target="button:Recents", timeout=30)
        self.m.call("tap", target="button:Recents", after="none")
        text, _, err, _ = self.m.call("wait_for", target="list:File View", timeout=10)
        self.check("lists: Files' empty Recents is a list marked [no cells yet]", not err and "[no cells yet]" in text, text[:300])
        self.m.call("app_terminate", bundle_id="com.apple.DocumentsApp", after="none")
        self.m.call("app_launch", bundle_id="com.apple.Preferences", after="none")
        text, _, err, _ = self.m.call("wait_for", target="button:General", timeout=20)
        self.check("lists: a list with rows carries no mark", not err and "[no cells yet]" not in text, text[:300])
        self.m.call("app_terminate", bundle_id="com.apple.Preferences", after="none")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--phone", required=True)
    ap.add_argument("--mcp", default=os.path.join(ROOT, "tools/launcher/target/release/x86sim"))
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default=os.path.expanduser("~/scratch/x86sim/ax-lookup"))
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    log = open(os.path.join(a.out, "mcp-%s.log" % a.phone), "w")
    m = Mcp(a.mcp, a.phone, log)
    r = Run(m)
    only = set(filter(None, a.only.split(",")))
    try:
        for name in ["procs", "role", "lists"]:
            if not only or name in only:
                getattr(r, name)()
    finally:
        m.close()
    print("%d failed: %s" % (len(r.fails), ", ".join(r.fails)))
    sys.exit(len(r.fails))


if __name__ == "__main__":
    main()
