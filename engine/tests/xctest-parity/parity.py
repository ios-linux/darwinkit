#!/usr/bin/env python3
"""x86Sim XCTest parity suite: every XCTest / XCUITest / Swift Testing / xcodebuild / xcresult behaviour a project or
CI script can observe, compared with Apple's simulator, field by field.

    tests/xctest-parity/parity.py [--quick] [--platform ios,tvos,...] [--only GLOB] [--keep-phone]
    tests/xctest-parity/parity.py --refresh-apple [--quick] [--platform ...] [--only GLOB]
    tests/xctest-parity/parity.py --renormalize        goldens again from the cached Apple raw outputs
    tests/xctest-parity/parity.py --list               the scenarios

--refresh-apple runs each scenario TWICE with Apple's xcodebuild on the comparison Mac ($X86SIM_MAC), on Apple's
simulator, from the same fixture sources (built there with xcodebuild: the comparison side), reads both bundles with
Apple's xcresulttool (collect.py), normalizes them (normalize.py) and stores the first as the golden
(golden/<platform>/<scenario>/*) and what differed between the two runs as volatile.json: a field Apple itself does not
repeat is not compared. Only text derived from Apple's tools on our own fixtures is stored, never Apple binaries.

The default run does the same scenarios here: the fixture built once per platform with the xcodebuild stand-in
(cached by source hash), one x86Sim phone per platform (booted by the stand-in if off, stopped at the end unless
--keep-phone), our bundles copied to the Mac in one rsync and read by Apple's xcresulttool in one ssh, the same
normalizer, then a strict diff against the goldens. A difference passes only when the field is volatile on Apple or
an allowlist entry (allowlist.py) names it, each entry tied to a docs/TESTING.md "Differences from Xcode" item.
Report: ~/scratch/xctparity/report/<time>/ (report.txt: each differing field per scenario; <plat>-<scenario>.diff).
"""
import argparse
import difflib
import fnmatch
import glob
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
import normalize as N  # noqa: E402
from scenarios import SCENARIOS  # noqa: E402
import allowlist as AL  # noqa: E402
import store as ST  # noqa: E402

MAC = os.environ.get("X86SIM_MAC") or "bobby@192.168.1.217"
# shared by every worktree: Apple's raw outputs (apple-raw/) and the reference store (store/); a worktree's own runs
# (its builds, run/, report/) under ws-<hash of its root>, so that two branches' runs never mix
SCR_BASE = os.path.expanduser(os.environ.get("XCTPARITY_SCRATCH") or "~/scratch/xctparity")
SCR = os.environ.get("XCTPARITY_RUNS") or os.path.join(SCR_BASE, "ws-" + hashlib.sha1(ROOT.encode()).hexdigest()[:8])
# the Linux side's devices: <prefix>-iphone, ... (XCTPARITY_DEVICE_PREFIX, default xctp: each branch its own phones);
# named as the goldens' (xctp-*) when normalized
DEVICE_PREFIX = os.environ.get("XCTPARITY_DEVICE_PREFIX") or "xctp"
MAC_BASE = "x86sim-parity"   # in the Mac user's home
GOLDEN = os.path.join(HERE, "golden")

PLATFORMS = {
    "ios": dict(sdk="iphonesimulator", dest="iOS Simulator", device="xctp-iphone", model="iPhone 18 Pro",
                mac_type="com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro",
                mac_runtime="com.apple.CoreSimulator.SimRuntime.iOS-27-2"),
    "tvos": dict(sdk="appletvsimulator", dest="tvOS Simulator", device="xctp-tv", model="Apple TV 4K (3rd generation)",
                 mac_type="com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K-3rd-generation-4K",
                 mac_runtime="com.apple.CoreSimulator.SimRuntime.tvOS-27-2"),
    "watchos": dict(sdk="watchsimulator", dest="watchOS Simulator", device="xctp-watch",
                    model="Apple Watch Series 11 (46mm)",
                    mac_type="com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-11-46mm",
                    mac_runtime="com.apple.CoreSimulator.SimRuntime.watchOS-27-2"),
    "xros": dict(sdk="xrsimulator", dest="visionOS Simulator", device="xctp-vision", model="Apple Vision Pro",
                 mac_type="com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro-4K",
                 mac_runtime="com.apple.CoreSimulator.SimRuntime.xrOS-27-2"),
}

FIXTURES = {
    "demo": dict(dir="tests/apps/XCTestDemo", kind="project", container=["-project", "XCTestDemo.xcodeproj"],
                 scheme="XCTestDemo", exclude=("spm", "spm-multi", "build.sh", "run.sh")),
    "multi": dict(dir="tests/apps/XCTestDemo/spm-multi", kind="package", container=[], scheme="Multi",
                  exclude=("check.sh", ".build", ".swiftpm")),
    "probe": dict(dir="tests/xctest-parity/fixtures/Probe", kind="project", container=["-project", "Probe.xcodeproj"],
                  scheme="Probe", exclude=()),
    # the real-world corpus: open-source projects at a pinned commit, fetched by each side at run time (never vendored),
    # run the way their own CI runs them (scenarios.py "corpus-*")
    "nimble": dict(git="https://github.com/Quick/Nimble.git", commit="727f75d91a0f7501d08d938966d17e6728b76a2a",
                   kind="project", container=["-project", "Nimble.xcodeproj"], scheme="Nimble"),
    "snapshot": dict(git="https://github.com/pointfreeco/swift-snapshot-testing.git",
                     commit="0c6380dd46cd45e00f2bf87cf6002f3478e84452", kind="package", container=[],
                     scheme="swift-snapshot-testing-Package"),
    # (its directory has SwiftyJSON.xcodeproj next to Package.swift: xcodebuild takes the project)
    "swiftyjson": dict(git="https://github.com/SwiftyJSON/SwiftyJSON.git", commit="3d2544101a03f22b2217d464dc7d359eeb86e159",
                       kind="project", container=[], scheme="SwiftyJSON iOS"),
}

# artifacts compared, in report order; console ones are line lists
ARTIFACTS = ("exit", "stdout", "build_tasks", "stderr", "products", "bundle", "summary", "tests", "test_details", "activities", "insights", "metrics",
             "build_results", "log_build", "log_action", "log_console", "content_availability",
             "attachments_manifest", "attachments_files", "diagnostics", "coverage", "info_plist", "bundle_files", "legacy")
CONSOLE = ("stdout", "stderr")


def say(*a):
    print(*a, file=sys.stderr, flush=True)


def ssh(cmd, inp=None, check=True, stream=False):
    args = ["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", MAC, cmd]
    if stream:
        r = subprocess.run(args, input=inp)
        out = b""
    else:
        r = subprocess.run(args, input=inp, capture_output=True)
        out = r.stdout
    if check and r.returncode:
        raise SystemExit("ssh %s: exit %d\n%s" % (cmd[:200], r.returncode, (r.stderr or b"").decode()[-2000:]))
    return out


# ---------------------------------------------------------------------------------------------------------------------
# fixtures, builds, plans

def fixture_files(fx):
    f = FIXTURES[fx]
    if f.get("git"):
        return None, []
    base = os.path.join(ROOT, f["dir"])
    out = []
    for dp, dns, fns in os.walk(base):
        rel = os.path.relpath(dp, base)
        dns[:] = sorted(d for d in dns if (d if rel == "." else os.path.join(rel, d)) not in f["exclude"]
                        and d not in (".build", ".swiftpm", "xcuserdata"))
        for fn in sorted(fns):
            r = fn if rel == "." else os.path.join(rel, fn)
            if r not in f["exclude"] and fn != ".DS_Store":
                out.append(r)
    return base, out


def fixture_hash(fx):
    if FIXTURES[fx].get("git"):
        return FIXTURES[fx]["commit"][:12]
    base, files = fixture_files(fx)
    h = hashlib.sha256()
    for r in files:
        h.update(r.encode() + b"\0" + open(os.path.join(base, r), "rb").read() + b"\0")
    return h.hexdigest()[:12]


def fixture_tar(fx, dest):
    base, files = fixture_files(fx)
    with tarfile.open(dest, "w") as t:
        for r in files:
            t.add(os.path.join(base, r), arcname=r)


def stand_in_rev():
    """the stand-in's build-relevant sources (core dev/xcodebuild/, dev/xcrun.rs), by content (uncommitted edits
    included): products are rebuilt when they change"""
    h = hashlib.sha256()
    src = os.path.join(ROOT, "tools/launcher/core/src/dev")
    for p in sorted(glob.glob(os.path.join(src, "xcodebuild", "*"))) + [os.path.join(src, "xcrun.rs")]:
        try:
            h.update(open(p, "rb").read())
        except OSError:
            pass
    return h.hexdigest()[:10]


def stand_in_bin():
    """a dir with the stand-in's wrappers (xcodebuild, xcrun, ...) for ROOT's x86sim, as setup writes them"""
    d = os.path.join(SCR, "bin")
    subprocess.run([os.path.join(ROOT, "tools/launcher/target/release/x86sim"), "tool", "--wrappers", d], check=True,
                   env=dict(os.environ, X86SIM_ROOT=ROOT))
    return d


def destination(plat, lane="", side="apple"):
    p = PLATFORMS[plat]
    return "platform=%s,name=%s%s" % (p["dest"], p["device"] if side == "apple" else linux_device(plat), lane)


# x86Sim's scenario limits (budgets()): each run measured (durations.json, updated by every Linux run), 3x the slowest
# of its last runs, the build part apart from the test part; what was never measured gets the defaults
DURATIONS = os.path.join(HERE, "durations.json")
BOOT = 300          # a phone's start to its home screen (stand-in: the phone off before a build); measured ~40-120 s
TEST_FLOOR, BUILD_FLOOR = 300, 300   # (a loaded host runs 2-4x slower; the stall check catches a real hang)
LIMIT_FLOOR = 600
TEST_DEFAULT, BUILD_DEFAULT = 900, 1800


def durations():
    try:
        return json.load(open(DURATIONS))
    except (OSError, ValueError):
        return {}


def budgets(plat, s, builds, boots):
    """(the scenario's whole limit, x86sim test's limit per test target): 3x its slowest recent run"""
    d = durations().get(plat, {}).get(s["id"]) or {}
    total = max(d.get("recent") or [0]) or None
    build = d.get("build") or 0
    test = max(TEST_FLOOR, 3 * (total - build)) if total else TEST_DEFAULT
    bud = (max(BUILD_FLOOR, 3 * build) if build else BUILD_DEFAULT if total is None else 0) if builds else 0
    return s["timeout"] or max(LIMIT_FLOOR, int(test + bud + (BOOT if boots else 0))), int(test)


def record_durations(plat, works):
    """each finished scenario's time (its run dir's `time`, the build's from its build log) into durations.json: only
    a run that ended as Apple's did (its exit code) with no target stopped at x86sim test's limit, so that a run cut
    short (a build that failed early, a limit) does not shrink the next limits"""
    data = durations()
    mine = data.setdefault(plat, {})
    for sid, w in works:
        try:
            ex = open(os.path.join(w, "exit")).read().strip()
            t = float(open(os.path.join(w, "time")).read())
        except (OSError, ValueError):
            continue
        try:
            apple = str(json.load(open(os.path.join(HERE, "golden", plat, sid, "exit.json"))))
        except (OSError, ValueError):
            apple = None
        if ex == "timeout" or (apple is not None and apple != ex):
            continue
        try:
            res = json.load(open(os.path.join(w, "R.xcresult.x86sim", "results.json")))
            if any(tg.get("timed_out") for tg in res.get("targets") or []):
                continue
        except (OSError, ValueError):
            pass
        e = mine.setdefault(sid, {})
        e["recent"] = (e.get("recent") or [])[-2:] + [int(round(t))]
        try:
            log = json.load(open(os.path.join(w, "R.xcresult.x86sim", "build-log.json"))).get("log") or {}
            if log.get("duration"):
                e["build"] = max(1, int(round(log["duration"])))
        except (OSError, ValueError):
            pass
    with open(DURATIONS, "w") as f:
        json.dump(data, f, indent=1, sort_keys=True)
        f.write("\n")


def plan_for(side, plat, scenarios, base, lane=""):
    """the runner's plan for one platform: base = that side's root dir (absolute); lane: a second Apple simulator
    ("-b": the device <name>-b, its own derived data) so that Apple's two runs go at once"""
    builds, scens, keys, seen_dd = [], [], {}, set()
    side_key = lane if side == "apple" else "-oad" + stand_in_rev()
    for s in scenarios:
        f = FIXTURES[s["fixture"]]
        h = fixture_hash(s["fixture"])
        src = os.path.join(base, "src", "%s-%s" % (s["fixture"], h))
        bkind = s["build"]
        if bkind == "fresh":
            dd = "{W}/dd"
        elif f["kind"] == "package":
            dd = os.path.join(base, "dd", plat, "%s-%s%s" % (s["fixture"], h, side_key))
        else:
            dd = os.path.join(base, "dd", plat, "%s-%s-%s%s" % (s["fixture"], h, bkind, side_key))
        need = None
        # a package's derived data: emptied before the run's first scenario on it, as Apple's run starts (its golden
        # is a first build; a build there since would make this run's an incremental one, a later scenario's too)
        fresh_dd = f["kind"] == "package" and bkind != "fresh" and dd not in seen_dd
        seen_dd.add(dd)
        if bkind in ("default", "cov") and f["kind"] == "project":
            key = (s["fixture"], bkind)
            if key not in keys:
                argv = ["xcodebuild", "build-for-testing"] + f["container"] + [
                    "-scheme", f["scheme"], "-destination", destination(plat, lane, side), "-derivedDataPath", dd]
                if bkind == "cov":
                    argv += ["-enableCodeCoverage", "YES"]
                keys[key] = "%s-%s" % key
                builds.append(dict(key=keys[key], cwd=src, argv=argv, marker=os.path.join(dd, ".parity-built")))
            need = keys[key]
        acts = s["action"].split() if s["action"] else []
        # (the actions where the command line has them: first, or after the options as a project's CI writes them)
        argv = ["xcodebuild"] + ([] if s.get("actions_last") else acts) + f["container"] + ["-scheme", f["scheme"]]
        if s["dest"]:
            argv += ["-destination", destination(plat, lane, side)]
        if s["action"]:
            argv += ["-derivedDataPath", dd]
        if s["bundle"] and s["action"]:
            argv += ["-resultBundlePath", "{W}/R.xcresult"]
        argv += s["args"] + (acts if s.get("actions_last") else [])
        w = os.path.join(base, "run", plat, s["id"])
        scens.append(dict(id=s["id"], cwd=src, argv=argv, env=s["env"], work=w, needs=need, write=s["write"],
                          timeout=s["timeout"], products=s.get("products", False),
                          # (a copy per run where the run writes into its sources: mutations, package builds, a
                          # third-party project's tests, which may write files such as recorded snapshots)
                          copy_src=src if s["mutate"] or bkind == "fresh" and (f["kind"] == "package" or f.get("git"))
                          else None,
                          mutate=s["mutate"], fresh_dd=dd if fresh_dd else None))
        builds_here = bkind == "fresh" or f["kind"] == "package"
        if side == "linux":
            if builds_here:
                # (the action builds: the phone goes off first, the stand-in boots it again for the tests; this host
                # does not take a build and a phone at once)
                scens[-1]["phone_stop"] = stop_phone_argv(plat)
            limit, per_target = budgets(plat, s, builds_here, builds_here)
            scens[-1].update(timeout=limit, stall=s["stall"], env=dict(s["env"], X86SIM_TEST_TIMEOUT=str(per_target),
                                                                      X86SIM_XCODEBUILD_NOTES="{W}/notes.txt"))
        else:
            scens[-1]["timeout"] = s["timeout"] or 1800   # (Apple's Mac is shared and loaded: no measured limits)
    out = {"builds": builds, "scenarios": scens}
    if side == "linux":
        out["phone_start"] = start_phone_argv(plat)
    return out


def select(args, plat):
    out = []
    for s in SCENARIOS:
        if plat not in s["plats"]:
            continue
        if args.quick and s["tier"] != "quick":
            continue
        if args.only and not any(fnmatch.fnmatch(s["id"], g) for g in args.only.split(",")):
            continue
        out.append(s)
    return out


# ---------------------------------------------------------------------------------------------------------------------
# the Mac

def mac_home():
    return ssh("echo $HOME").decode().strip()


def mac_sync_tools_and_sources(fixtures):
    """the runner, the collector and each fixture's sources (once per hash) to ~/x86sim-parity on the Mac"""
    os.makedirs(SCR, exist_ok=True)
    tmp = os.path.join(SCR, "mac-sync.tar")
    have = set(ssh("mkdir -p %s/src %s/tools && ls %s/src" % (MAC_BASE, MAC_BASE, MAC_BASE)).decode().split())
    with tarfile.open(tmp, "w") as t:
        t.add(os.path.join(HERE, "runner.py"), arcname="tools/runner.py")
        t.add(os.path.join(HERE, "collect.py"), arcname="tools/collect.py")
        for fx in sorted(fixtures):
            name = "%s-%s" % (fx, fixture_hash(fx))
            if name in have:
                if FIXTURES[fx].get("git"):   # (as committed: a run that wrote into it, a test re-recording its
                    ssh("cd %s/src/%s && git checkout -q -- . && git clean -fdq" % (MAC_BASE, name))   # references)
                continue
            if FIXTURES[fx].get("git"):
                f = FIXTURES[fx]
                ssh("cd %s/src && rm -rf %s.tmp && git clone -q --filter=blob:none %s %s.tmp && git -C %s.tmp checkout -q %s "
                    "&& mv %s.tmp %s" % (MAC_BASE, name, shlex.quote(f["git"]), name, name, f["commit"], name, name))
                continue
            base, files = fixture_files(fx)
            for r in files:
                t.add(os.path.join(base, r), arcname="src/%s/%s" % (name, r))
    ssh("cd %s && tar xf -" % MAC_BASE, inp=open(tmp, "rb").read())


def mac_versions(plat):
    """what produced the goldens: Xcode, the simulator runtime, macOS, xcresulttool"""
    out = ssh("xcodebuild -version | tr '\\n' ' '; echo; xcrun simctl list runtimes -j; echo @@@; sw_vers -productVersion; "
              "sw_vers -buildVersion; xcrun xcresulttool version").decode()
    head, rest = out.split("\n", 1)
    rts, tail = rest.split("@@@", 1)
    tail = tail.split()
    p = PLATFORMS[plat]
    rt = next((r for r in json.loads(rts).get("runtimes", []) if r.get("identifier") == p["mac_runtime"]), {})
    return {"xcode": " ".join(head.split()), "runtime": "%s %s (%s)" % (p["dest"].replace(" Simulator", ""),
                                                                       rt.get("version"), rt.get("buildversion")),
            "device_type": p["model"], "macos": "%s (%s)" % (tail[0], tail[1]) if len(tail) > 1 else "",
            "xcresulttool": " ".join(tail[2:])}


def normalizer_hash():
    return hashlib.sha256(open(os.path.join(HERE, "normalize.py"), "rb").read()).hexdigest()[:12]


def mac_ensure_device(plat, lane=""):
    p = PLATFORMS[plat]
    n = p["device"] + lane
    ssh("xcrun simctl list devices | grep -q ' %s (' || xcrun simctl create %s %s %s >/dev/null"
        % (n, n, p["mac_type"], p["mac_runtime"]))


def fetch_dirs(remote_dirs, local_base, remote_base, exclude=("R.xcresult", "src", "dd")):
    """tar the remote work dirs (without bundles / sources) back into local_base"""
    rels = [os.path.relpath(d, remote_base) for d in remote_dirs]
    ex = " ".join("--exclude %s" % shlex.quote(e) for e in exclude)
    data = ssh("cd %s && tar cf - %s %s 2>/dev/null; true" % (shlex.quote(remote_base), ex,
                                                              " ".join(shlex.quote(r) for r in rels)))
    os.makedirs(local_base, exist_ok=True)
    p = subprocess.run(["tar", "xf", "-", "-C", local_base], input=data)
    if p.returncode:
        raise SystemExit("tar x failed")


# ---------------------------------------------------------------------------------------------------------------------
# reading a side's run

# CI's formatters over xcodebuild's stdout (as `xcodebuild ... | xcpretty` / `| xcbeautify` read it), each with its
# JUnit report: run here on both sides' raw stdout (the same program on the same text: nothing on the Mac). Found in
# $XCTPARITY_TOOLS (xcpretty, xcbeautify) or on PATH; a missing one is not compared.
TOOLS_DIR = os.environ.get("XCTPARITY_TOOLS") or os.path.join(SCR_BASE, "tools")


def formatter_cmds(out_dir):
    xp = shutil.which("xcpretty") or next(iter(glob.glob(os.path.expanduser("~/.local/share/gem/ruby/*/bin/xcpretty"))), None)
    xb = shutil.which("xcbeautify") or (os.path.join(TOOLS_DIR, "xcb", "xcbeautify")
                                        if os.path.exists(os.path.join(TOOLS_DIR, "xcb", "xcbeautify")) else None)
    out = {}
    if xp:
        out["xcpretty"] = ([xp, "--no-color", "--no-utf", "--report", "junit", "--output",
                            os.path.join(out_dir, "xcpretty.junit.xml")], "xcpretty.junit.xml")
    if xb:
        out["xcbeautify"] = ([xb, "--disable-colored-output", "--disable-logging", "--report", "junit", "--report-path",
                              out_dir, "--junit-report-filename", "xcbeautify.junit.xml"], "xcbeautify.junit.xml")
    return out


def canonical_swt_order(text):
    """the console with each block of Swift Testing's lines (they run in parallel: their order varies on Apple too)
    in one order (by the line without its numbers), so that a formatter fed it gives comparable output"""
    out, block = [], []
    for ln in text.split("\n") + [None]:
        if ln is not None and N.SWT_LINE.match(ln):
            block.append(ln)
            continue
        out += sorted(block, key=lambda x: re.sub(r"[\d.]+", "", x.replace("\u200b", "")))
        block = []
        if ln is not None:
            out.append(ln)
    return "\n".join(out)


def formatted(stdout):
    """{"fmt-<tool>": its output, "junit-<tool>": its JUnit report} for one console"""
    import tempfile
    res = {}
    if not stdout:
        return res
    stdout = canonical_swt_order(stdout)
    with tempfile.TemporaryDirectory(dir=SCR_BASE) as tmp:
        for name, (cmd, junit) in formatter_cmds(tmp).items():
            try:
                r = subprocess.run(cmd, input=stdout.encode(), capture_output=True, timeout=120, cwd=tmp)
            except (OSError, subprocess.SubprocessError):
                continue
            res["fmt-" + name] = r.stdout.decode("utf-8", "replace")
            jp = os.path.join(tmp, junit)
            res["junit-" + name] = open(jp, encoding="utf-8", errors="replace").read() if os.path.exists(jp) else ""
    return res


def read_raw(w, scen):
    def rd(n):
        try:
            return open(os.path.join(w, n), encoding="utf-8", errors="replace").read()
        except OSError:
            return None
    ex = (rd("exit") or "").strip()
    raw = {"exit": int(ex) if ex.lstrip("-").isdigit() else ex, "stdout": rd("stdout.txt"), "stderr": rd("stderr.txt"),
           "files": {n: rd(n) for n in scen["files"]}}
    if scen.get("action"):
        for k, v in formatted(raw["stdout"]).items():
            raw["files"][k] = v
    c = rd("collected.json") if scen["bundle"] and scen["action"] else None   # (no bundle: nothing collected counts)
    pj = rd("products.json")
    if pj:
        raw["products"] = json.loads(pj)
    raw["collected"] = json.loads(c) if c else ({"_no_bundle": True} if scen["bundle"] and scen["action"] else None)
    return raw


def side_ctx(side, w, home, base, scen=None, renames=None):
    """each side's own roots, from what the runner recorded (argv.json): work dir, source dir, derived data"""
    try:
        a = json.load(open(os.path.join(w, "argv.json")))
    except (OSError, ValueError):
        a = {"argv": [], "cwd": None, "work": None}
    argv = a.get("argv") or []
    dd = argv[argv.index("-derivedDataPath") + 1] if "-derivedDataPath" in argv else None
    paths = {"<W>": a.get("work"), "<SRC>": a.get("cwd"), "<DD>": dd, "<HOME>": home, "<BASE>": base}
    if side != "apple":
        paths["<ROOT>"] = ROOT
    extra = {}
    for k, v in paths.items():
        if v and v.startswith(("/tmp/", "/var/")):
            extra[k + "r"] = "/private" + v
        if v and side != "apple" and os.path.realpath(v) != v:
            extra[k + "r"] = os.path.realpath(v)
    paths.update(extra)
    # the run's own simulator (a second Apple lane's before it is renamed): what -showdestinations keeps
    plat = os.path.basename(os.path.dirname(a.get("work") or w))
    dev = next(iter(renames)) if renames else PLATFORMS.get(plat, {}).get("device", "")
    return {"paths": paths, "filters": (scen or {}).get("filters", []), "renames": renames or {}, "device": dev}


# ---------------------------------------------------------------------------------------------------------------------
# goldens

def golden_dir(plat, sid):
    return os.path.join(GOLDEN, plat, sid)


def golden_meta(plat, s, versions):
    """what a golden came from: the tools, the fixture's source hash (a changed fixture makes it stale), the command
    line (as the runner runs it, its paths as tokens), the normalizer"""
    plan = plan_for("apple", plat, [s], "<BASE>")["scenarios"][0]
    argv = [a.replace("<BASE>/run/%s/%s" % (plat, s["id"]), "<W>").replace("{W}", "<W>") for a in plan["argv"]]
    return dict(versions, scenario=s["id"], platform=plat, fixture=s["fixture"], fixture_hash=fixture_hash(s["fixture"]),
                argv=argv, env=s["env"], normalizer=normalizer_hash(), refreshed=time.strftime("%Y-%m-%d"))


def write_golden(plat, sid, norm, volatile, meta=None):
    d = golden_dir(plat, sid)
    old_meta = None
    try:
        old_meta = json.load(open(os.path.join(d, "meta.json")))
    except (OSError, ValueError):
        pass
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    meta = meta or old_meta
    if meta:
        meta = dict(meta, normalizer=normalizer_hash())
        with open(os.path.join(d, "meta.json"), "w", encoding="utf-8") as f:
            json.dump(meta, f, indent=1, sort_keys=True, ensure_ascii=False)
            f.write("\n")
    for k, v in norm.items():
        name = k.replace(":", "_").replace("/", "_")
        if isinstance(v, list) and all(isinstance(x, str) for x in v) and (k in CONSOLE or k.startswith("file:")):
            with open(os.path.join(d, name + ".txt"), "w", encoding="utf-8") as f:
                f.write("\n".join(v))
        else:
            with open(os.path.join(d, name + ".json"), "w", encoding="utf-8") as f:
                json.dump(v, f, sort_keys=True, ensure_ascii=False, separators=(",", ":"))  # compact: goldens are data, not for reading
                f.write("\n")
    with open(os.path.join(d, "volatile.json"), "w", encoding="utf-8") as f:
        json.dump(volatile, f, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
        f.write("\n")


def read_golden(plat, sid):
    d = golden_dir(plat, sid)
    if not os.path.isdir(d):
        return None, None
    norm = {}
    for n in sorted(os.listdir(d)):
        if n in ("volatile.json", "meta.json"):
            continue
        p = os.path.join(d, n)
        key, ext = os.path.splitext(n)
        if key.startswith("file_"):
            key = "file:" + key[5:]
        if ext == ".txt":
            norm[key] = open(p, encoding="utf-8").read().split("\n")
        else:
            norm[key] = json.load(open(p, encoding="utf-8"))
    vol = json.load(open(os.path.join(d, "volatile.json"), encoding="utf-8"))
    try:
        vol["_meta"] = json.load(open(os.path.join(d, "meta.json"), encoding="utf-8"))
    except (OSError, ValueError):
        vol["_meta"] = {}
    return norm, vol


# ---------------------------------------------------------------------------------------------------------------------
# comparing

def flat(v):
    return N.flatten(v) if not isinstance(v, (int, str)) or isinstance(v, bool) else [("", json.dumps(v))]


def diff_artifact(name, a, b):
    """differences between Apple's (a) and ours (b): [(field, apple, ours)]"""
    if a is None and b is None:
        return []
    if name in CONSOLE or name.startswith("file:"):
        a, b = a or [], b or []
        out = []
        sm = difflib.SequenceMatcher(None, a, b, autojunk=False)
        for op, i1, i2, j1, j2 in sm.get_opcodes():
            if op == "equal":
                continue
            out.append(("line %d" % (i1 + 1), "\n".join(a[i1:i2]), "\n".join(b[j1:j2])))
        return out
    fa, fb = dict(flat(a) if a is not None else []), dict(flat(b) if b is not None else [])
    out = []
    for k in list(fa) + [k for k in fb if k not in fa]:
        if fa.get(k) != fb.get(k):
            out.append((k, fa.get(k, "<missing>"), fb.get(k, "<missing>")))
    return out


def volatile_of(n1, n2):
    """what differs between two Apple runs of a scenario: {artifact: [fields]}, console: [line texts of either run]"""
    vol = {}
    for k in sorted(set(n1) | set(n2)):
        d = diff_artifact(k, n1.get(k), n2.get(k))
        if not d:
            continue
        if k in CONSOLE or k.startswith("file:"):
            texts = set()
            for _, x, y in d:
                texts.update(t for t in (x + "\n" + y).split("\n") if t)
            vol[k] = sorted(texts)
        else:
            vol[k] = sorted(f for f, _, _ in d)
    return vol


def tolerated(plat, sid, art, field, apple, ours, vol):
    """None (a real difference) or why it is let through"""
    v = vol.get(art)
    if v is not None:
        if art in CONSOLE or art.startswith("file:"):
            if all(t in v for t in (apple + "\n" + ours).split("\n") if t):
                return "volatile on Apple"
        elif v == ["*"] or field in v:
            return "volatile on Apple"
    e = AL.match(plat, sid, art, field, apple, ours)
    if e:
        return "allowlist: " + e["id"]
    return None


# ---------------------------------------------------------------------------------------------------------------------
# sides

def run_apple(args, plat, scens):
    """Apple's two runs at once, each on its own simulator (the second: <device>-b, renamed back when normalized) and
    derived data; read by collect.py, fetched, normalized; the first is the golden, their differences volatile"""
    import threading
    home = mac_home()
    base = "%s/%s" % (home, MAC_BASE)
    lanes = {1: "", 2: "-b"}
    for lane in lanes.values():
        mac_ensure_device(plat, lane)
    versions = mac_versions(plat)
    results = {}

    def one(rep):
        b = "%s/r%d" % (base, rep)
        plan = plan_for("apple", plat, scens, base, lanes[rep])
        for s in plan["scenarios"]:
            s["work"] = s["work"].replace(base + "/run/", b + "/run/")
        pf = "tools/plan-%s-%d.json" % (plat, rep)
        ssh("cat > %s/%s" % (MAC_BASE, pf), inp=json.dumps(plan).encode())
        say("apple run %d (%s): %d scenarios" % (rep, plat, len(scens)))
        log = os.path.join(SCR, "apple-run-%s-%d.log" % (plat, rep))
        with open(log, "wb") as f:
            subprocess.run(["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=30", MAC,
                            "cd %s && python3 tools/runner.py %s" % (MAC_BASE, pf)], stdout=f, stderr=subprocess.STDOUT)
        works = [s["work"] for s in plan["scenarios"]]
        with_bundles = [w for w, s in zip(works, scens) if s["bundle"] and s["action"]]
        if with_bundles:
            ssh("cd %s && python3 tools/collect.py %s" % (MAC_BASE, " ".join(shlex.quote(w) for w in with_bundles)))
        local = os.path.join(SCR_BASE, "apple-raw", "r%d" % rep)
        for w in works:
            shutil.rmtree(os.path.join(local, os.path.relpath(w, b)), ignore_errors=True)
        fetch_dirs(works, local, b)
        results[rep] = (local, b)
        say("apple run %d (%s) done (log %s)" % (rep, plat, log))

    ts = [threading.Thread(target=one, args=(rep,)) for rep in lanes]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    json.dump({"home": home, "base": [results[r][1] for r in sorted(results)], "lanes": lanes},
              open(os.path.join(SCR_BASE, "apple-raw", "ctx-%s.json" % plat), "w"))
    build_store(plat, scens, home, results[1][1], results[1][0])

    for s in scens:
        norms = []
        for rep in sorted(results):
            local, b = results[rep]
            w = os.path.join(local, "run", plat, s["id"])
            norms.append(N.normalize(read_raw(w, s), side_ctx("apple", w, home, b, s, lane_rename(plat, lanes[rep]))))
        if len(norms) < 2:
            say("golden %s/%s: an Apple run is missing, not written" % (plat, s["id"]))
            continue
        write_golden(plat, s["id"], norms[0], volatile_of(norms[0], norms[1]), golden_meta(plat, s, versions))
        say("golden %s/%s" % (plat, s["id"]))


def build_store(plat, scens, home, b1, local1):
    """Apple's own bundles of the goldens' run (lane 1, on the Mac) into the reference store (store.py)"""
    sids = [s["id"] for s in scens if s["bundle"] and s["action"]]
    fetched = sids
    # (the store holds every scenario whose bundle a refresh fetched, not only this refresh's)
    have = os.path.join(local1, "run", plat)
    sids = sorted(set(sids) | {d for d in (os.listdir(have) if os.path.isdir(have) else [])
                               if os.path.isdir(os.path.join(have, d, "R.xcresult"))
                               and os.path.isdir(os.path.join(GOLDEN, plat, d))})
    for sid in fetched:
        dst = os.path.join(local1, "run", plat, sid)
        os.makedirs(dst, exist_ok=True)
        subprocess.run(["rsync", "-a", "--delete", "--exclude", "database.sqlite3*",
                        "%s:%s/run/%s/%s/R.xcresult" % (MAC, b1, plat, sid), dst + "/"], check=False)
    info = ST.build(local1, plat, sids, os.path.join(SCR_BASE, "store"), os.path.join(GOLDEN, plat), {"home": home, "base": b1})
    say("reference store: %s (%.1f MB; publish it: gh release upload store -R x86sim/xctparity-store <it>)"
        % (info["file"], info["size"] / 1e6))


def lane_rename(plat, lane):
    return {PLATFORMS[plat]["device"] + lane: PLATFORMS[plat]["device"]} if lane else {}


def renormalize(args, plat, scens):
    c = json.load(open(os.path.join(SCR_BASE, "apple-raw", "ctx-%s.json" % plat)))
    for s in scens:
        norms = []
        for rep, b in zip((1, 2), c["base"]):
            w = os.path.join(SCR_BASE, "apple-raw", "r%d" % rep, "run", plat, s["id"])
            if not os.path.isdir(w):
                break
            lane = (c.get("lanes") or {}).get(str(rep), "")
            norms.append(N.normalize(read_raw(w, s), side_ctx("apple", w, c["home"], b, s, lane_rename(plat, lane))))
        if len(norms) == 2:
            write_golden(plat, s["id"], norms[0], volatile_of(norms[0], norms[1]))


def linux_device(plat):
    return PLATFORMS[plat]["device"].replace("xctp-", DEVICE_PREFIX + "-", 1)


def ensure_phone(plat):
    p = dict(PLATFORMS[plat], device=linux_device(plat))
    r = subprocess.run([os.path.join(ROOT, "cli/x86sim"), "device", "list"], capture_output=True, text=True)
    if (" " + p["device"]) not in r.stdout and not any(ln.endswith(p["device"]) for ln in r.stdout.splitlines()):
        say("creating device %s (%s)" % (p["device"], p["model"]))
        subprocess.run([os.path.join(ROOT, "cli/x86sim"), "device", "create", "--model", p["model"], p["device"]],
                       stdout=subprocess.DEVNULL)


def phone_running(plat):
    import urllib.request
    try:
        d = json.load(urllib.request.urlopen("http://127.0.0.1:7380/api/phones", timeout=5))
    except Exception:
        return None
    for ph in d.get("phones", []):
        if ph.get("name") == linux_device(plat):
            return ph.get("state") == "running"
    return None


def stop_phone_argv(plat):
    dev = os.path.join(ROOT, "var", "device-a64-" + linux_device(plat))
    return [os.path.join(ROOT, "tools/launcher/target/release/x86sim"), "aot", "--device", dev, "sim", "stop"]


def start_phone_argv(plat):
    """the phone up and at its home screen (runner.py runs it before the scenarios and after one that stopped it)"""
    dev = os.path.join(ROOT, "var", "device-a64-" + linux_device(plat))
    # (sim start of a phone already up boots it again: the launcher does not check, the boot stops the old one,
    # and wait home could answer from the old boot's state while the new one starts: a running phone is left alone)
    return ["sh", "-c", '"$0" aot --device "$1" sim status 2>/dev/null | grep -q "^$3 .* running " || '
            '"$0" aot --device "$1" sim start >/dev/null 2>&1; "$2" --phone "$1" wait home %d >/dev/null' % BOOT,
            os.path.join(ROOT, "tools/launcher/target/release/x86sim"), dev, os.path.join(ROOT, "cli/x86sim"),
            linux_device(plat)]


def start_phone(plat):
    """the phone up (xcresulttool runs in it), as the stand-in boots it: started, then its home screen"""
    if phone_running(plat):
        return
    say("starting %s" % linux_device(plat))
    if subprocess.run(start_phone_argv(plat)).returncode:
        raise SystemExit("%s did not reach its home screen in %d s" % (linux_device(plat), BOOT))


def stop_phone(plat):
    subprocess.run(stop_phone_argv(plat), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def run_linux(args, plat, scens):
    base = SCR
    for d in ("src",):
        os.makedirs(os.path.join(base, d), exist_ok=True)
    for fx in sorted({s["fixture"] for s in scens}):
        dst = os.path.join(base, "src", "%s-%s" % (fx, fixture_hash(fx)))
        if os.path.isdir(dst) and FIXTURES[fx].get("git"):
            # (as committed: a run that wrote into it, a test that re-recorded its references, would change the next)
            subprocess.run(["git", "-C", dst, "checkout", "-q", "--", "."], check=True)
            subprocess.run(["git", "-C", dst, "clean", "-fdq"], check=True)
        if not os.path.isdir(dst) and FIXTURES[fx].get("git"):
            f = FIXTURES[fx]
            tmp = dst + ".tmp"
            shutil.rmtree(tmp, ignore_errors=True)
            subprocess.run(["git", "clone", "-q", "--filter=blob:none", f["git"], tmp], check=True)
            subprocess.run(["git", "-C", tmp, "checkout", "-q", f["commit"]], check=True)
            os.rename(tmp, dst)
        if not os.path.isdir(dst):
            tmp = dst + ".tmp"
            shutil.rmtree(tmp, ignore_errors=True)
            os.makedirs(tmp)
            t = os.path.join(base, "fx.tar")
            fixture_tar(fx, t)
            subprocess.run(["tar", "xf", t, "-C", tmp], check=True)
            os.rename(tmp, dst)
    plan = plan_for("linux", plat, scens, base)
    pf = os.path.join(base, "plan-%s.json" % plat)
    json.dump(plan, open(pf, "w"))
    env = dict(os.environ, X86SIM_ROOT=ROOT,
               PATH=stand_in_bin() + os.pathsep + os.environ["PATH"])
    if args.builds_only:   # (the fixtures' shared builds, no phone: a host that cannot take a build and a phone at once)
        subprocess.run([sys.executable, os.path.join(HERE, "runner.py"), pf], env=dict(env, XCTPARITY_BUILDS_ONLY="1"))
        return None
    ensure_phone(plat)
    was_running = phone_running(plat)
    t0 = time.time()
    works = [s["work"] for s in plan["scenarios"]]
    try:
        if args.rewrite_bundles:
            rewrite_bundles(plan["scenarios"], env)
        elif not args.collect_only:
            subprocess.run([sys.executable, os.path.join(HERE, "runner.py"), pf], env=env)
            say("linux runs: %.0f s" % (time.time() - t0))
        if not args.rewrite_bundles and not args.collect_only:
            record_durations(plat, [(s["id"], w) for w, s in zip(works, scens)])
        for w, s in zip(works, scens):
            try:
                say("TIMEOUT %s: %s" % (s["id"], open(os.path.join(w, "timeout.txt")).read().strip()))
            except OSError:
                pass
        for w, s in zip(works, scens):   # (a writer that failed: say so here, not as thousands of differences)
            if s["bundle"] and s["action"] and not os.path.isdir(os.path.join(w, "R.xcresult")) and \
                    os.path.isdir(os.path.join(w, "R.xcresult.x86sim")):
                err = [ln for ln in open(os.path.join(w, "stderr.txt"), errors="replace").read().splitlines() if ln.strip()]
                say("NO BUNDLE %s: %s" % (s["id"], err[-1] if err else "?"))
        bundles = [w for w, s in zip(works, scens) if s["bundle"] and s["action"] and os.path.isdir(os.path.join(w, "R.xcresult"))]
        for w in works:
            try:
                os.unlink(os.path.join(w, "collected.json"))
            except OSError:
                pass
        if bundles:
            # Apple's xcresulttool, from the user's Xcode.xip, in the phone (x86sim ctl xcrt): no Mac
            t1 = time.time()
            import collect
            start_phone(plat)   # (a scenario that builds leaves it off when the build failed)
            dev = Xcrt(linux_device(plat))
            collect.write(collect.collect_all(bundles, dev.many, None, tmpdir=SCR))
            say("xcresulttool in the device: %.0f s for %d bundles" % (time.time() - t1, len(bundles)))
            if not args.no_self_check:
                SELF_CHECK[plat] = self_check(plat, scens, dev)
            if args.mac:
                mac_cross_check(bundles, base)
    finally:
        if not was_running and not args.keep_phone:
            say("stopping %s" % linux_device(plat))
            stop_phone(plat)
    return base


X86SIM = os.path.join(ROOT, "tools/launcher/target/release/x86sim")


class Xcrt:
    """Apple's xcresulttool in a device (x86sim ctl xcrt _batch): many(argument lists) -> [(rc, stdout, stderr)]"""

    def __init__(self, phone, jobs=6):
        self.env = dict(os.environ, X86SIM_XCRT_PHONE=phone, XCRT_JOBS=str(jobs), X86SIM_ROOT=ROOT)

    def many(self, cmds):
        if not cmds:
            return []
        r = subprocess.run([X86SIM, "ctl", "xcrt", "_batch"], input=json.dumps(cmds), capture_output=True, text=True, env=self.env,
                           timeout=max(300, 3 * len(cmds)) + 120)
        try:
            return [tuple(x) for x in json.loads(r.stdout)]
        except ValueError:
            return [(125, "", "xcrt: %s" % (r.stderr.strip()[-300:] or "no answer"))] * len(cmds)


def rewrite_bundles(scens, env):
    """each scenario's R.xcresult again from its x86sim test results (R.xcresult.x86sim/results.json, the products
    of its derived data), as x86sim test writes it"""
    for s in scens:
        w = s["work"]
        rj = os.path.join(w, "R.xcresult.x86sim", "results.json")
        if not os.path.exists(rj):
            continue
        shutil.rmtree(os.path.join(w, "R.xcresult"), ignore_errors=True)
        argv = s["argv"]
        dd = argv[argv.index("-derivedDataPath") + 1].replace("{W}", w) if "-derivedDataPath" in argv else None
        prod = os.path.join(dd, "Build", "Products") if dd else None
        r = subprocess.run([X86SIM, "ctl", "xcresult", rj, os.path.join(w, "R.xcresult")]
                           + (["--products", prod] if prod and os.path.isdir(prod) else []),
                           capture_output=True, text=True, env=env)
        if r.returncode:
            say("rewrite %s: %s" % (s["id"], (r.stderr.strip().splitlines() or ["rc %d" % r.returncode])[-1]))


SELF_CHECK = {}


def self_check(plat, scens, dev):
    """Apple's own stored bundles read here (xcresulttool in the device) against the goldens (the Mac's reading of
    them): [(scenario, artifact, field)] that differ; None without the reference store"""
    import collect
    root, info = ST.ensure(os.path.join(GOLDEN, plat), os.path.join(SCR_BASE, "store"))
    if not root:
        say("self-check: no reference store (golden/%s/store.json; not here nor fetched): skipped" % plat)
        return None
    want = [s for s in scens if os.path.isdir(os.path.join(root, s["id"], "R.xcresult"))]
    if args_quick_limit[0]:
        want = want[:args_quick_limit[0]]
    t0 = time.time()
    dirs = [os.path.join(root, s["id"]) for s in want]
    for d in dirs:
        try:
            os.unlink(os.path.join(d, "collected.json"))
        except OSError:
            pass
    collect.write(collect.collect_all(dirs, dev.many, None, tmpdir=SCR))
    bad = []
    for s, d in zip(want, dirs):
        gold, vol = read_golden(plat, s["id"])
        if gold is None:
            continue
        raw = read_raw(d, s)
        # (a stored bundle has no console of its own: compare what xcresulttool reads)
        mctx = json.load(open(os.path.join(root, "_ctx.json"))) if os.path.exists(os.path.join(root, "_ctx.json")) else {}
        mine = N.normalize(dict(raw, exit=None, stdout="", stderr="", files={}),
                           side_ctx("apple", d, mctx.get("home", ""), mctx.get("base", ""), s, {}))
        # (the work dir Apple's run wrote to: argv.json's, as the golden's <W>)
        skip = set(ST.EXPORT_VIEWS) if s["id"] in (info.get("stripped") or {}) else set()
        for art in collect_artifacts():
            if art in skip or art not in gold:
                continue
            for field, a, b in diff_artifact(art, gold.get(art), mine.get(art)):
                bad.append((s["id"], art, field, a, b))
    say("self-check: Apple's %d stored bundles read here: %s (%.0f s)" % (
        len(want), "equal to the goldens" if not bad else "%d fields differ" % len(bad), time.time() - t0))
    return bad


args_quick_limit = [0]


def collect_artifacts():
    return ("summary", "tests", "test_details", "activities", "insights", "metrics", "build_results", "log_build",
            "log_action", "log_console", "content_availability", "attachments_manifest", "attachments_files",
            "diagnostics", "info_plist", "legacy")


def mac_cross_check(bundles, base):
    """--mac: the same bundles read by the Mac's xcresulttool (and xccov): the two readers must agree; the Mac's
    coverage report is kept (xccov does not run on Linux)"""
    home = mac_home()
    rbase = "%s/%s/linux" % (home, MAC_BASE)
    rels = [os.path.relpath(w, base) for w in bundles]
    t1 = time.time()
    ssh("rm -rf %s && mkdir -p %s" % (rbase, rbase))
    subprocess.run(["rsync", "-a", "--relative", "--exclude", "database.sqlite3"] +
                   ["%s/./%s/R.xcresult" % (base, r) for r in rels] + ["%s:%s/" % (MAC, rbase)], check=True)
    ssh("cd %s && python3 tools/collect.py %s" % (MAC_BASE, " ".join(shlex.quote("%s/%s" % (rbase, r)) for r in rels)))
    data = ssh("cd %s && tar cf - %s" % (rbase, " ".join(shlex.quote(r + "/collected.json") for r in rels)))
    tmp = os.path.join(SCR, "mac-collected")
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    subprocess.run(["tar", "xf", "-", "-C", tmp], input=data, check=True)
    bad = 0
    for r in rels:
        mine = json.load(open(os.path.join(base, r, "collected.json")))
        mac = json.load(open(os.path.join(tmp, r, "collected.json")))
        if "coverage" in mac:
            mine["coverage"] = mac["coverage"]
            with open(os.path.join(base, r, "collected.json"), "w") as f:
                json.dump(mine, f, sort_keys=True)
        # (paths differ: the Mac read its copy; compare after the bundle path)
        a = json.dumps({k: v for k, v in mine.items() if k != "coverage"}, sort_keys=True).replace(base, "<B>")
        b = json.dumps({k: v for k, v in mac.items() if k != "coverage"}, sort_keys=True).replace(rbase, "<B>")
        if a != b:
            bad += 1
            say("--mac: the readers differ on %s (see %s)" % (r, os.path.join(tmp, r)))
    say("--mac: xcresulttool on the Mac, %d bundles, %d differ from the device's reading (%.0f s)"
        % (len(rels), bad, time.time() - t1))


def compare(args, plat, scens, base, report):
    home = os.path.expanduser("~")
    results = []
    for s in scens:
        gold, vol = read_golden(plat, s["id"])
        if gold is None:
            results.append((s["id"], "NO-GOLDEN", [], []))
            continue
        meta = vol.pop("_meta", {})
        if meta.get("fixture_hash") and meta["fixture_hash"] != fixture_hash(s["fixture"]):
            results.append((s["id"], "STALE", [("golden", "fixture %s" % s["fixture"], meta["fixture_hash"],
                                                 fixture_hash(s["fixture"]), None)], []))
            continue
        w = os.path.join(base, "run", plat, s["id"])
        ren = {linux_device(plat): PLATFORMS[plat]["device"]} if DEVICE_PREFIX != "xctp" else {}
        ours = N.normalize(read_raw(w, s), side_ctx("linux", w, home, base, s, ren))
        real, tol = [], []
        skipped = set()
        if "coverage" in gold and "coverage" not in ours and "bundle" not in ours:
            skipped.add("coverage")   # (xccov's report: only with --mac, xccov needs Xcode's IDE frameworks)
        for art in sorted(set(gold) | set(ours), key=lambda k: (ARTIFACTS.index(k) if k in ARTIFACTS else 99, k)):
            if art in skipped:
                tol.append((art, "(not compared)", "", "", "xccov's report needs --mac"))
                continue
            for field, a, b in diff_artifact(art, gold.get(art), ours.get(art)):
                why = tolerated(plat, s["id"], art, field, a, b, vol)
                (tol if why else real).append((art, field, a, b, why))
        results.append((s["id"], "PASS" if not real else "FAIL", real, tol))
        with open(os.path.join(report, "%s-%s.diff" % (plat, s["id"])), "w", encoding="utf-8") as f:
            for art, field, a, b, why in real + tol:
                f.write("%s %s :: %s%s\n  apple: %s\n  ours:  %s\n" % ("TOL " if why else "DIFF", art, field,
                                                                      " (%s)" % why if why else "", a, b))
    return results


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--refresh-apple", action="store_true")
    ap.add_argument("--renormalize", action="store_true")
    ap.add_argument("--build-store", action="store_true", help="the reference store from the last refresh's bundles")
    ap.add_argument("--compare-only", action="store_true", help="compare the last Linux run again (no new run)")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--platform", default="ios")
    ap.add_argument("--only")
    ap.add_argument("--keep-phone", action="store_true")
    ap.add_argument("--mac", action="store_true", help="also read the bundles with the live Mac's tools (cross-check; "
                    "coverage reports need it: xccov does not run on Linux)")
    ap.add_argument("--collect-only", action="store_true", help="read the last run's bundles again (no new run)")
    ap.add_argument("--no-self-check", action="store_true", help="skip re-reading Apple's stored bundles here")
    ap.add_argument("--self-check-only", action="store_true", help="only re-read Apple's stored bundles (the reader's check)")
    ap.add_argument("--max-lines", type=int, default=12, help="differences shown per scenario in the report")
    ap.add_argument("--inventory", action="store_true", help="INVENTORY.md's status column from the last reports")
    ap.add_argument("--builds-only", action="store_true", help="only the fixtures' shared builds (no phone, no scenario)")
    ap.add_argument("--rewrite-bundles", action="store_true",
                    help="write the last run's result bundles again from x86sim test's results (a writer change, "
                         "no new run), then read and compare them")
    args = ap.parse_args()
    if args.quick:
        args_quick_limit[0] = 4   # (the self-check reads a few of Apple's bundles then)
    plats = list(PLATFORMS) if args.platform == "all" else args.platform.split(",")
    if args.list:
        for s in SCENARIOS:
            print("%-28s %-6s %-6s %s" % (s["id"], s["tier"], s["fixture"], ",".join(s["plats"])))
        return 0
    AL.check_docs(os.path.join(ROOT, "docs/TESTING.md"))
    if args.inventory:
        import inventory
        inventory.update(os.path.join(HERE, "INVENTORY.md"), os.path.join(SCR, "report"), [s["id"] for s in SCENARIOS])
        print("INVENTORY.md: statuses from %s" % os.path.join(SCR, "report"))
        return 0
    if args.refresh_apple or args.renormalize or args.build_store:
        for plat in plats:
            scens = select(args, plat)
            if not scens:
                continue
            if args.build_store:
                c = json.load(open(os.path.join(SCR_BASE, "apple-raw", "ctx-%s.json" % plat)))
                build_store(plat, scens, c["home"], c["base"][0], os.path.join(SCR_BASE, "apple-raw", "r1"))
            elif args.renormalize:
                renormalize(args, plat, scens)
            else:
                mac_sync_tools_and_sources({s["fixture"] for s in scens})
                run_apple(args, plat, scens)
        return 0
    report = os.path.join(SCR, "report", time.strftime("%Y%m%d-%H%M%S"))
    os.makedirs(report)
    t0 = time.time()
    lines, nfail, ntol = [], 0, 0
    results = {}
    for plat in plats:
        scens = select(args, plat)
        if not scens:
            continue
        if args.self_check_only:
            SELF_CHECK[plat] = self_check(plat, scens, Xcrt(linux_device(plat)))
            continue
        if args.compare_only:
            base = SCR
        else:
            if args.mac:
                mac_sync_tools_and_sources({s["fixture"] for s in scens})
            base = run_linux(args, plat, scens)
            if args.builds_only:
                continue
        for sid, st, real, tol in compare(args, plat, scens, base, report):
            results.setdefault(plat, {})[sid] = {"status": st, "differences": len(real), "tolerated": len(tol),
                                                 "artifacts": sorted({r[0] for r in real})}
            nfail += st != "PASS"
            ntol += len(tol)
            lines.append("%-4s %-8s %-28s %s%s" % (st, plat, sid, "%d differences" % len(real) if real else "",
                                                  ("  (%d tolerated)" % len(tol)) if tol else ""))
            if st == "STALE":
                lines.append("        golden stale: fixture %s changed since Apple's run: re-run --refresh-apple" % s_fixture(sid))
                continue
            for art, field, a, b, _ in real[:args.max_lines]:
                lines.append("        %s :: %s\n            apple: %s\n            ours:  %s"
                             % (art, field, _short(a), _short(b)))
            if len(real) > args.max_lines:
                lines.append("        ... %d more in %s/%s-%s.diff" % (len(real) - args.max_lines, report, plat, sid))
    for plat, bad in SELF_CHECK.items():
        with open(os.path.join(report, "%s-self-check.diff" % plat), "w", encoding="utf-8") as f:
            for sid, art, field, a, b in bad or []:
                f.write("DIFF %s %s :: %s\n  mac:   %s\n  linux: %s\n" % (sid, art, field, a, b))
        if bad is None:
            lines.append("self-check %s: skipped (no reference store)" % plat)
        elif bad:
            nfail += 1
            lines.append("SELF-CHECK FAILED %s: the Linux reader differs from the Mac's on Apple's bundles:" % plat)
            for sid, art, field, a, b in bad[:args.max_lines]:
                lines.append("        %s %s :: %s\n            mac:   %s\n            linux: %s" % (sid, art, field, _short(a), _short(b)))
        else:
            lines.append("self-check %s: Apple's stored bundles read on Linux = the Mac's reading" % plat)
    unused = AL.unused()
    lines.append("")
    lines.append("%d scenario(s) differ, %d tolerated difference(s), %.0f s; report %s"
                 % (nfail, ntol, time.time() - t0, report))
    if unused:
        lines.append("allowlist entries that matched nothing (stale?): " + ", ".join(unused))
    text = "\n".join(lines)
    open(os.path.join(report, "report.txt"), "w", encoding="utf-8").write(text + "\n")
    with open(os.path.join(report, "results.json"), "w") as f:
        json.dump(results, f, indent=1, sort_keys=True)
    print(text)
    return 1 if nfail else 0


def s_fixture(sid):
    return next((s["fixture"] for s in SCENARIOS if s["id"] == sid), "?")


def _short(v, n=220):
    v = (v or "").replace("\n", "\\n")
    return v if len(v) <= n else v[:n] + "..."


if __name__ == "__main__":
    sys.exit(main())
