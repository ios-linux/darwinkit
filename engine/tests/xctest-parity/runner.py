#!/usr/bin/env python3
"""x86Sim XCTest parity suite: run a plan's builds and scenarios. The same script runs on both sides: on the comparison
Mac with Apple's xcodebuild (parity.py --refresh-apple ships it there with the plan) and here with the xcodebuild
stand-in first on PATH. Only plain xcodebuild command lines: what differs between the sides is which xcodebuild runs.

    runner.py PLAN.json

PLAN: {"builds": [{"key", "cwd", "argv", "marker"}], "scenarios": [{"id", "cwd", "argv", "env", "work", "copy_src",
       "mutate", "timeout"}]}
A build runs when its marker file is missing (products cached by source hash); a scenario's work dir is made anew
and gets exit / stdout.txt / stderr.txt / time.
"""
import json
import re
import os
import shutil
import subprocess
import sys
import time

# source changes a scenario makes to its copy of the fixture (both sides alike): (file, old, new)
MUTATIONS = {
    # a type error and an unknown identifier in the app's sources: the test build fails
    "break-build": [("XCTestDemo/App.swift", "public static func add(_ a: Int, _ b: Int) -> Int { a + b }",
                     "public static func add(_ a: Int, _ b: Int) -> Int { a + b + \"x\" }\n"
                     "    public static func gone() -> Int { noSuchThing }")],
}


def say(*a):
    print("runner:", *a, file=sys.stderr, flush=True)


def run_build(b):
    if os.path.exists(b["marker"]):
        return True
    os.makedirs(os.path.dirname(b["marker"]), exist_ok=True)
    say("build", b["key"])
    t = time.time()
    log = b["marker"] + ".log"
    with open(log, "w") as f:
        r = subprocess.run(b["argv"], cwd=b["cwd"], stdout=f, stderr=subprocess.STDOUT,
                           env=dict(os.environ, **b.get("env", {})))
    if r.returncode != 0:
        say("build FAILED (%d), see %s" % (r.returncode, log))
        with open(log) as f:
            sys.stderr.write("".join(f.readlines()[-30:]))
        return False
    with open(b["marker"], "w") as f:
        f.write("%.1f\n" % (time.time() - t))
    say("built %s in %.0f s" % (b["key"], time.time() - t))
    return True


STALL = 90          # no progress at all for this long ends a run (a scenario may set its own: S(stall=))
BOOTING = 300       # ... while the stand-in boots the phone (its "booting <phone>" line last)
LAUNCHING = 240     # ... after a test target's end ("Executed N tests"): the next target's process is launched
WRITING = 300       # ... after the bundle's path, while the result bundle is written (a failed run's diagnostics are
                    # gathered in memory for up to 120 s: simctl diagnose's files, the device's logs)
POLL = 5


def progress(w):
    """what changes while a run makes progress: the sizes of its console files, and the newest file of its work dir
    (a build's derived data, the result bundle and its diagnostics as they are written)"""
    sig, newest = [], 0.0
    for n in ("stdout.txt", "stderr.txt"):
        try:
            sig.append(os.path.getsize(os.path.join(w, n)))
        except OSError:
            sig.append(-1)
    for root, dns, fns in os.walk(w):
        for n in fns:
            try:
                newest = max(newest, os.lstat(os.path.join(root, n)).st_mtime)
            except OSError:
                pass
    return tuple(sig), newest


def last_line(w):
    best = ("", 0.0)
    for n in ("stdout.txt", "stderr.txt", "notes.txt"):
        path = os.path.join(w, n)
        try:
            with open(path, "rb") as f:
                f.seek(max(0, os.path.getsize(path) - 4096))
                ls = [x for x in f.read().decode(errors="replace").splitlines() if x.strip()]
            if ls and os.path.getmtime(path) >= best[1]:
                best = (ls[-1].strip(), os.path.getmtime(path))
        except OSError:
            pass
    return best[0]


def watch(p, w, limit, stall, t0):
    """wait for the run; None when it ended, else why it is to be ended: past its limit, or no progress for its
    stall time (longer while the stand-in boots the phone)"""
    stall = stall or STALL
    last, since = None, time.time()
    while True:
        try:
            p.wait(timeout=POLL)
            return None
        except subprocess.TimeoutExpired:
            pass
        now = time.time()
        if now - t0 > limit:
            return "past its limit of %d s, at: %s" % (limit, last_line(w)[:200])
        sig = progress(w)
        if sig != last:
            last, since = sig, now
            continue
        line = last_line(w)
        quiet = BOOTING if re.search(r"\bbooting \S", line) else \
            max(stall, WRITING) if re.search(r"\.xcresult/?$|^Test session results", line) else \
            max(stall, LAUNCHING) if re.search(r"^\s*Executed \d+ tests?,", line) else stall
        if now - since > quiet:
            return "stalled %d s at: %s" % (now - since, line[:200])


def run_scenario(s):
    if s.get("phone_stop"):
        subprocess.run(s["phone_stop"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    w = s["work"]
    shutil.rmtree(w, ignore_errors=True)
    os.makedirs(w)
    cwd = s["cwd"]
    if s.get("fresh_dd"):   # (a package's derived data at the run's first scenario on it: emptied, as Apple's)
        shutil.rmtree(s["fresh_dd"], ignore_errors=True)
    if s.get("copy_src"):
        cwd = os.path.join(w, "src")
        shutil.copytree(s["copy_src"], cwd, symlinks=True, ignore=shutil.ignore_patterns(".build", ".swiftpm"))
        for rel, old, new in MUTATIONS.get(s.get("mutate") or "", []):
            p = os.path.join(cwd, rel)
            text = open(p, encoding="utf-8").read()
            if old not in text:
                raise SystemExit("mutation %s: %r not in %s" % (s["mutate"], old, rel))
            with open(p, "w", encoding="utf-8") as f:
                f.write(text.replace(old, new))
    for name, text in (s.get("write") or {}).items():
        with open(os.path.join(w, name), "w") as f:
            f.write(text)
    say("scenario", s["id"])
    t = time.time()
    env = dict(os.environ, **{k: v.replace("{W}", w) for k, v in s.get("env", {}).items()})
    argv = [a.replace("{W}", w).replace("{SRC}", cwd) for a in s["argv"]]
    with open(os.path.join(w, "stdout.txt"), "wb") as o, open(os.path.join(w, "stderr.txt"), "wb") as e:
        # its own process group: past the scenario's time limit, or when it stalls, the whole run it started is ended
        # (that group's id, never a name pattern)
        p = subprocess.Popen(argv, cwd=cwd, stdout=o, stderr=e, env=env, start_new_session=True)
        why = watch(p, w, s.get("timeout") or 1800, s.get("stall"), t)
        if why:
            import signal
            try:
                os.killpg(p.pid, signal.SIGTERM)
                p.wait(timeout=30)
            except (OSError, subprocess.TimeoutExpired):
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()
            rc = "timeout"
            with open(os.path.join(w, "timeout.txt"), "w") as f:
                f.write(why + "\n")
            say("  timeout (%s)" % why)
        else:
            rc = p.returncode
    with open(os.path.join(w, "exit"), "w") as f:
        f.write("%s\n" % rc)
    with open(os.path.join(w, "time"), "w") as f:
        f.write("%.1f\n" % (time.time() - t))
    with open(os.path.join(w, "argv.json"), "w") as f:
        json.dump({"argv": argv, "cwd": cwd, "work": w}, f)
    if s.get("products"):
        record_products(argv, w)
    say("  exit %s in %.0f s" % (rc, time.time() - t))


def record_products(argv, w):
    """what build-for-testing left in the products dir (names, and every .xctestrun's content: CI passes it on)"""
    import plistlib
    if "-derivedDataPath" not in argv:
        return
    prod = os.path.join(argv[argv.index("-derivedDataPath") + 1], "Build", "Products")
    out = {"files": sorted(os.listdir(prod)) if os.path.isdir(prod) else None, "xctestrun": {}}
    for n in out["files"] or []:
        if n.endswith(".xctestrun"):
            try:
                out["xctestrun"][n] = plistlib.load(open(os.path.join(prod, n), "rb"))
            except Exception as e:
                out["xctestrun"][n] = {"_error": str(e)}
    # the derived data dir's layout as tools see it: its top level, and what is in Logs/, TestResults/, Build/Products/
    dd = os.path.dirname(os.path.dirname(prod))
    tree = []
    for dp, dns, fns in os.walk(dd):
        rel = os.path.relpath(dp, dd)
        parts = [] if rel == "." else rel.split(os.sep)
        if parts and (parts[0] not in ("Logs", "TestResults", "Build") or parts[:2] == ["Build", "Intermediates.noindex"]
                      or len(parts) > 3):
            dns[:] = []
            continue
        if parts[:2] == ["Build", "Products"] and len(parts) > 2:
            dns[:] = []
        for n in sorted(dns):
            tree.append(os.path.join(rel, n) + "/" if parts else n + "/")
        for n in sorted(fns):
            if not n.startswith(".parity-built"):
                tree.append(os.path.join(rel, n) if parts else n)
    out["derived_data"] = sorted(tree)
    with open(os.path.join(w, "products.json"), "w") as f:
        json.dump(out, f, sort_keys=True, default=str)


def main():
    plan = json.load(open(sys.argv[1]))
    failed = set()
    for b in plan.get("builds", []):
        if not run_build(b):
            failed.add(b["key"])
    if os.environ.get("XCTPARITY_BUILDS_ONLY"):
        return
    phone_off = True   # (x86Sim: the shared builds ran with the phone off; it starts before the scenarios that need it)
    for s in plan.get("scenarios", []):
        if plan.get("phone_start") and phone_off and not s.get("phone_stop"):
            t = time.time()
            r = subprocess.run(plan["phone_start"])
            say("phone up in %.0f s%s" % (time.time() - t, "" if not r.returncode else ": it did not reach its home screen"))
            phone_off = False
        if s.get("phone_stop"):
            phone_off = True
        if s.get("needs") in failed:
            say("scenario %s skipped: build %s failed" % (s["id"], s["needs"]))
            os.makedirs(s["work"], exist_ok=True)
            with open(os.path.join(s["work"], "exit"), "w") as f:
                f.write("build-failed\n")
            continue
        run_scenario(s)


if __name__ == "__main__":
    main()
