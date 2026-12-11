#!/usr/bin/env python3
"""x86Sim: the jetsam stand-in's app guards (x86sim ctl jetsam, core services/jetsam.rs), on a fake device (no phone
needed): sweeps over a recorded scenario (`x86sim ctl jetsam --simulate`: the processes, RunningBoard marks and
openurl answers given, the rest read for real). Issue #60 and its audit:
  - a background app is reclaimed after X86SIM_JETSAM_APP s (the normal case still works)
  - while a UI test's runner (<Target>-Runner.app, or any app with PlugIns/*.xctest) is alive, no app is reclaimed
  - an app LLDB attached to (its debug socket newer than the process) is not reclaimed
  - an app with the audio background mode is not reclaimed while it streams output (simaudio-out/<pid>)
  - without a fresh openurl answer right before the kill, RunningBoard's old view alone kills nothing
  - openurl's "dump" lines are parsed per pid (`x86sim ctl jetsam --front`)
    tests/cli/jetsam-guards.py"""
import json, os, plistlib, re, shutil, subprocess, sys, tempfile, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
X86SIM = os.path.join(ROOT, "tools", "launcher", "target", "release", "x86sim")
T = tempfile.mkdtemp(prefix="jetsam-guards.", dir=os.path.expanduser("~/scratch") if os.path.isdir(os.path.expanduser("~/scratch")) else None)
DEV, PREFIX, STATE, DBG = (os.path.join(T, x) for x in ("device", "prefix", "state", "dbg"))
for d in (DEV + "/data/tmp", PREFIX, STATE + "/simaudio-out", DBG):
    os.makedirs(d)
open(os.path.join(DEV, "sim.env"), "w").write("SIMULATOR_UDID=UDID1\nX86SIM_A64_DEBUG_DIR=%s\n" % DBG)
ENV = dict(os.environ, X86SIM_ROOT=ROOT, X86SIM_DEVICE=DEV, X86SIM_DPREFIX=PREFIX, X86SIM_STATE=STATE,
           X86SIM_JETSAM_APP="10", X86SIM_JETSAM_LAST="10", X86SIM_JETSAM_WARN="0", X86SIM_A64_SLIM_PARK="")
ENV.pop("X86SIM_JETSAM", None)


def app(name, bid, modes=(), xctest=False):
    d = os.path.join(T, "apps", name + ".app")
    os.makedirs(d)
    info = {"CFBundleIdentifier": bid}
    if modes:
        info["UIBackgroundModes"] = list(modes)
    plistlib.dump(info, open(os.path.join(d, "Info.plist"), "wb"))
    if xctest:
        os.makedirs(os.path.join(d, "PlugIns", name.replace("-Runner", "") + ".xctest"))
    return os.path.join(d, name)


UNDER_TEST = app("Demo", "com.example.demo")
PLAYER = app("Player", "com.example.player", modes=("audio",))
RUNNER = app("DemoUITests-Runner", "com.example.demo.xctrunner", xctest=True)
HOSTED = app("HostedTests", "com.example.hosted", xctest=True)   # a runner by its .xctest plug-in alone
START = time.time() - 600
BG = (1, 4, 0)   # visible endowment, running, no visible scene: what #60's app read


def sweeps(procs, answers, fresh=True, n=2, gap=11):
    """n sweeps gap s apart over these processes ({dpid: (lpid, exe)}) and openurl answers ({dpid: (visible, task,
    scenes)}); returns the Linux pids killed"""
    front = {"front": None, "layout": None, "pids": {str(d): list(a) for d, a in answers.items()}, "dumps": {}}
    base = time.time()
    sc = {"sweeps": [{"now": base + i * gap, "procs": [[d, l, exe, START, 0.0] for d, (l, exe) in procs.items()],
                      "susp": [], "jetsam": [], "front": front, "fresh": front if fresh else None} for i in range(n)]}
    path = os.path.join(T, "scenario.json")
    json.dump(sc, open(path, "w"))
    r = subprocess.run([X86SIM, "ctl", "jetsam", "--simulate", path], env=ENV, capture_output=True, text=True, timeout=30)
    if r.returncode:
        print(r.stdout + r.stderr)
    return {int(x) for x in re.findall(r"^sweep \d+ killed: \[(.*)\]$", r.stdout, re.M) for x in x.split(", ") if x}


fail = 0


def check(what, ok):
    global fail
    print("%-4s %s" % ("ok" if ok else "FAIL", what))
    fail += not ok


def reset():
    for d in (DBG, STATE + "/simaudio-out"):
        for x in os.listdir(d):
            os.unlink(os.path.join(d, x))


# 1. the normal case: an app with no visible scene for longer than APP is reclaimed
reset()
check("background app reclaimed", sweeps({101: (5101, UNDER_TEST)}, {101: BG}) == {5101})
# 2. #60: the same app while a UI test runner is alive: kept
check("UI test running: app under test and runner kept",
      sweeps({101: (5101, UNDER_TEST), 102: (5102, RUNNER)}, {101: BG, 102: (0, 3, 0)}) == set())
check("runner detected by its .xctest plug-in",
      sweeps({101: (5101, UNDER_TEST), 103: (5103, HOSTED)}, {101: BG, 103: (0, 3, 0)}) == set())
# 3. LLDB attached: kept; a debug socket older than the process (a killed one's, pid reused): not a guard
sock = os.path.join(DBG, "x86sim-dbg-UDID1-101.sock")
open(sock, "w").close()
check("debugged app kept", sweeps({101: (5101, UNDER_TEST)}, {101: BG}) == set())
os.utime(sock, (START - 100, START - 100))
check("stale debug socket does not keep it", sweeps({101: (5101, UNDER_TEST)}, {101: BG}) == {5101})
# 4. background audio: kept while it streams, reclaimed once it stops; no audio mode: no guard
reset()
open(os.path.join(STATE, "simaudio-out", "5103"), "w").close()
check("background-audio app playing kept", sweeps({103: (5103, PLAYER)}, {103: (0, 3, 0)}) == set())
os.unlink(os.path.join(STATE, "simaudio-out", "5103"))
check("background-audio app reclaimed once silent", sweeps({103: (5103, PLAYER)}, {103: (0, 3, 0)}) == {5103})
open(os.path.join(STATE, "simaudio-out", "5101"), "w").close()
check("app without the audio mode not kept by a stream", sweeps({101: (5101, UNDER_TEST)}, {101: BG}) == {5101})
# 5. no fresh answer right before the kill: the old view alone kills nothing
reset()
check("no fresh openurl answer: not killed on the old view", sweeps({101: (5101, UNDER_TEST)}, {101: BG}, fresh=False) == set())
# 6. openurl's dump lines
open(os.path.join(DEV, "data/tmp/x86sim-frontmost"), "w").write(
    "\npid 7 1 4 0\ndump 7 state <RBSProcessState| task:running\n  endowments: x>\ndump 7 bks 8 (null)\npid 8 0 3 0\n")
r = subprocess.run([X86SIM, "ctl", "jetsam", "--front"], env=ENV, capture_output=True, text=True, timeout=30)
fresh = json.loads(r.stdout or "null")
dumps, pids = (fresh or {}).get("dumps", {}), (fresh or {}).get("pids", {})
check("dump lines parsed per pid", fresh is not None and dumps.get("7", [""])[0].startswith("dump 7 state")
      and len(dumps["7"]) == 3 and pids.get("8") == [0, 3, 0])
shutil.rmtree(T, ignore_errors=True)
print("jetsam guards: %s" % ("all passed" if not fail else "%d failed" % fail))
sys.exit(1 if fail else 0)
