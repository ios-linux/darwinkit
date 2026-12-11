#!/usr/bin/env python3
"""x86Sim XCTest parity suite: read result bundles with Apple's own xcresulttool, the same way for Apple's bundles and
x86Sim's. Two ways to run Apple's tool, one reader:
  - on the comparison Mac (parity.py ships this file there; `python3 collect.py DIR...`): xcrun xcresulttool
  - on Linux (parity.py imports it; x86sim ctl xcrt): Xcode's own xcresulttool, from the user's Xcode.xip, run inside an
    x86Sim device (its output is byte for byte the Mac's)

    collect.py DIR...      each DIR holds R.xcresult; writes DIR/collected.json

What is read (raw: normalize.py normalizes): get test-results summary / tests / insights / metrics, test-details +
activities of every test (by its identifier URL), get build-results, get log --type build / action / console, get
content-availability, the legacy object graph (get object --legacy, every typed reference inlined but
the logs), export attachments (manifest, each file's size, small text files' text), export diagnostics (files), the
bundle's Info.plist and files (Data/ by count); xccov view --report --json when the bundle has coverage and xccov runs
(the Mac only: Xcode's xccov needs its IDE frameworks).

Calls go in phases (each phase's calls at once, for every bundle): the first call on a bundle makes xcresulttool's
database in it, and calls in parallel before that race ("database.sqlite3 couldn't be moved").
"""
import concurrent.futures as cf
import hashlib
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile

TEXT_MAX = 64 * 1024


def text_of(path):
    try:
        if os.path.getsize(path) > TEXT_MAX:
            return None
        b = open(path, "rb").read()
        if b"\0" in b:
            return None
        return b.decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return None


def tree(root):
    out = {}
    for dp, dns, fns in os.walk(root):
        dns.sort()
        for fn in sorted(fns):
            p = os.path.join(dp, fn)
            rel = os.path.relpath(p, root)
            ent = {"size": os.path.getsize(p)}
            t = text_of(p)
            if t is not None:
                ent["text"] = t
            else:
                ent["sha256"] = hashlib.sha256(open(p, "rb").read()).hexdigest()
            out[rel] = ent
    return out


def as_json(r):
    rc, out, err = r
    if rc != 0:
        return {"_error": rc, "_stderr": (err or "").strip()[-400:]}
    try:
        return json.loads(out)
    except ValueError:
        return {"_text": (out or "")[:TEXT_MAX]}


def test_urls(tests):
    urls = []

    def walk(n):
        if n.get("nodeType") == "Test Case" and n.get("nodeIdentifierURL"):
            urls.append(n["nodeIdentifierURL"])
        for c in n.get("children", []):
            walk(c)
    for n in tests.get("testNodes", []) if isinstance(tests, dict) else []:
        walk(n)
    return sorted(set(urls))


def legacy_refs(o, acc):
    if isinstance(o, dict):
        if o.get("_type", {}).get("_name") == "Reference" and "id" in o:
            tt = (o.get("targetType") or {}).get("name", {}).get("_value")
            if tt and tt not in ("ActivityLogSection",):
                acc.append(o["id"]["_value"])
            return
        for v in o.values():
            legacy_refs(v, acc)
    elif isinstance(o, list):
        for v in o:
            legacy_refs(v, acc)


def inline(o, seen, depth=0):
    if isinstance(o, dict):
        if o.get("_type", {}).get("_name") == "Reference" and "id" in o:
            i = o["id"]["_value"]
            tt = (o.get("targetType") or {}).get("name", {}).get("_value")
            if i in seen and depth < 40:
                return {"_ref": tt, "_object": inline(seen[i], seen, depth + 1)}
            return {"_ref": tt or "raw"}
        return {k: inline(v, seen, depth) for k, v in o.items()}
    if isinstance(o, list):
        return [inline(v, seen, depth) for v in o]
    return o


def files_of(b):
    files, ndata = [], 0
    for dp, dns, fns in os.walk(b):
        for fn in fns:
            rel = os.path.relpath(os.path.join(dp, fn), b)
            if rel.startswith("Data/"):
                ndata += 1
            else:
                files.append(rel)
    return {"files": sorted(files), "data_objects": ndata}


VIEWS = (("tests", ["get", "test-results", "tests"]),
         ("insights", ["get", "test-results", "insights"]), ("metrics", ["get", "test-results", "metrics"]),
         ("build_results", ["get", "build-results"]), ("log_build", ["get", "log", "--type", "build"]),
         ("log_action", ["get", "log", "--type", "action"]), ("log_console", ["get", "log", "--type", "console"]))


def collect_all(dirs, many, xccov=None, tmpdir=None):
    """dirs: work dirs holding R.xcresult; many(list of xcresulttool argument lists) -> [(rc, stdout, stderr)];
    xccov(bundle) -> (rc, stdout, stderr) or None. Returns {dir: collected}"""
    res = {d: {} for d in dirs}
    live = []
    for d in dirs:
        b = os.path.join(d, "R.xcresult")
        if not os.path.isdir(b):
            res[d]["_no_bundle"] = True
            continue
        res[d]["bundle_files"] = files_of(b)   # (before xcresulttool adds its database)
        live.append((d, b))
    if not live:
        return res
    # (the test-results database: made by the first test-results call; content-availability does not make it)
    for (d, b), r in zip(live, many([["get", "test-results", "summary", "--path", b] for d, b in live])):
        res[d]["summary"] = as_json(r)
    for (d, b), r in zip(live, many([["get", "content-availability", "--path", b] for d, b in live])):
        res[d]["content_availability"] = as_json(r)
    tmp = tempfile.mkdtemp(prefix="xctp-", dir=tmpdir)
    try:
        cmds, keys = [], []
        for i, (d, b) in enumerate(live):
            for k, a in VIEWS:
                cmds.append(a + ["--path", b])
                keys.append((d, k))
            cmds.append(["get", "object", "--legacy", "--format", "json", "--path", b])
            keys.append((d, "_legacy_root"))
            for what in ("attachments", "diagnostics"):
                out = os.path.join(tmp, "%d-%s" % (i, what))
                cmds.append(["export", what, "--path", b, "--output-path", out])
                keys.append((d, "_export_" + what, out))
        for key, r in zip(keys, many(cmds)):
            d, k = key[0], key[1]
            if k.startswith("_export_"):
                out = key[2]
                what = k[len("_export_"):]
                if r[0] != 0:
                    res[d]["attachments_manifest" if what == "attachments" else "diagnostics"] = \
                        {"_error": r[0], "_stderr": (r[2] or "").strip()[-400:]}
                    continue
                if what == "attachments":
                    try:
                        res[d]["attachments_manifest"] = json.load(open(os.path.join(out, "manifest.json")))
                    except (OSError, ValueError):
                        res[d]["attachments_manifest"] = None
                    t = tree(out)
                    t.pop("manifest.json", None)
                    res[d]["attachments_files"] = t
                else:
                    res[d]["diagnostics"] = tree(out)
            elif k == "_legacy_root":
                res[d]["_legacy_root"] = as_json(r)
            else:
                res[d][k] = as_json(r)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    # each test's details and activities; the legacy graph level by level
    cmds, keys = [], []
    seen = {d: {} for d, _ in live}
    todo = {}
    for d, b in live:
        urls = test_urls(res[d].get("tests") or {})
        res[d]["test_details"], res[d]["activities"] = {}, {}
        for u in urls:
            cmds.append(["get", "test-results", "test-details", "--path", b, "--test-id", u])
            keys.append((d, "test_details", u))
            cmds.append(["get", "test-results", "activities", "--path", b, "--test-id", u])
            keys.append((d, "activities", u))
        acc = []
        legacy_refs(res[d]["_legacy_root"], acc)
        todo[d] = list(dict.fromkeys(acc))
    paths = dict(live)
    while cmds or any(todo.values()):
        for d, ids in todo.items():
            for i in ids:
                if i not in seen[d]:
                    cmds.append(["get", "object", "--legacy", "--format", "json", "--path", paths[d], "--id", i])
                    keys.append((d, "_legacy", i))
        todo = {d: [] for d in todo}
        if not cmds:
            break
        for (d, k, x), r in zip(keys, many(cmds)):
            if k == "_legacy":
                obj = as_json(r)
                seen[d][x] = obj
                acc = []
                legacy_refs(obj, acc)
                todo[d] += [i for i in dict.fromkeys(acc) if i not in seen[d]]
            else:
                res[d][k][x] = as_json(r)
        cmds, keys = [], []
    # (not read: xcresulttool metadata get crashes on the Mac, SIGTRAP / exit 133, for every bundle, Xcode 27.2)
    for d, b in live:
        res[d]["legacy"] = inline(res[d].pop("_legacy_root"), seen[d])
        ca = res[d].get("content_availability") or {}
        if isinstance(ca, dict) and ca.get("hasCoverage") and xccov:
            r = xccov(b)
            if r is not None:
                res[d]["coverage"] = json.loads(r[1]) if r[0] == 0 and r[1].strip().startswith("{") else {"_error": r[0]}
        try:
            with open(os.path.join(b, "Info.plist"), "rb") as f:
                res[d]["info_plist"] = json.loads(json.dumps(plistlib.load(f), default=str))
        except (OSError, ValueError, plistlib.InvalidFileException):
            res[d]["info_plist"] = None
    return res


# ---------------------------------------------------------------------------------------------------------------------
# on the Mac: xcrun

def mac_many(cmds, jobs=8):
    def one(a):
        try:
            p = subprocess.run(["xcrun", "xcresulttool"] + a, capture_output=True, timeout=600)
        except subprocess.TimeoutExpired:
            return 124, "", "timeout"
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
    with cf.ThreadPoolExecutor(jobs) as pool:
        return list(pool.map(one, cmds))


def mac_xccov(b):
    p = subprocess.run(["xcrun", "xccov", "view", "--report", "--json", b], capture_output=True)
    return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")


def write(res):
    for d, r in res.items():
        with open(os.path.join(d, "collected.json"), "w") as f:
            json.dump(r, f, sort_keys=True)


def main():
    dirs = sys.argv[1:]
    write(collect_all(dirs, mac_many, mac_xccov))
    for d in dirs:
        print("collected", d, flush=True)


if __name__ == "__main__":
    main()
