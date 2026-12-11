"""x86Sim XCTest parity suite: INVENTORY.md's status column, from the last reports (parity.py --inventory).

Each report writes results.json ({platform: {scenario: {"status", "differences", "tolerated", "artifacts"}}}). A
row's status comes from the newest result of each scenario its "scenarios" column names (ids, globs such as
demo-enum-*): covered (every one passes), tolerated (passes, with allowlist entries), differs (any fails; the
artifacts that differ are named), not run. A row whose scenarios column starts with gap / n/a keeps that status.
"""
import fnmatch
import glob
import json
import os
import re

ROW = re.compile(r"^\|(?P<id>[^|]*)\|(?P<feature>.*)\|(?P<scen>[^|]*)\|(?P<status>[^|]*)\|\s*$")


def latest(report_root):
    """{platform: {scenario: result}}: each scenario's newest result over every report"""
    out = {}
    for rj in sorted(glob.glob(os.path.join(report_root, "*", "results.json"))):
        try:
            data = json.load(open(rj))
        except (OSError, ValueError):
            continue
        for plat, scens in data.items():
            out.setdefault(plat, {}).update(scens)
    return out


def ids_of(col, known):
    col = col.strip()
    if col.lower().startswith(("gap", "n/a")):
        return None
    if col.startswith("every demo-/probe-"):
        return [s for s in known if s.startswith(("demo-", "probe-"))]
    ids = []
    for tok in re.findall(r"[a-z][a-z0-9*-]+(?:-[a-z0-9*]+)*", col):
        ids += [s for s in known if fnmatch.fnmatch(s, tok)]
    return list(dict.fromkeys(ids))


def status_of(ids, res):
    parts = []
    for plat in sorted(res):
        rs = [res[plat][s] for s in ids if s in res[plat]]
        if not rs:
            continue
        bad = [s for s in ids if s in res[plat] and res[plat][s]["status"] != "PASS"]
        if bad:
            arts = sorted({a for s in bad for a in res[plat][s].get("artifacts", [])})
            parts.append("%s: differs (%s)" % (plat, ", ".join(arts[:6]) + (", …" if len(arts) > 6 else "")))
        elif any(r.get("tolerated") for r in rs):
            parts.append("%s: tolerated" % plat)
        else:
            parts.append("%s: covered" % plat)
    return "; ".join(parts) if parts else "not run"


def update(path, report_root, known):
    res = latest(report_root)
    lines = open(path, encoding="utf-8").read().split("\n")
    out = []
    for ln in lines:
        m = ROW.match(ln)
        if not m or m.group("id").strip() in ("id", "----") or set(m.group("id").strip()) <= {"-"}:
            out.append(ln)
            continue
        scen = m.group("scen")
        ids = ids_of(scen, known)
        if ids is None:
            st = scen.strip().split(":")[0].strip().lower()
        elif not ids:
            st = m.group("status").strip()
        else:
            st = status_of(ids, res)
        out.append("|%s|%s|%s| %s |" % (m.group("id"), m.group("feature"), scen, st))
    open(path, "w", encoding="utf-8").write("\n".join(out))
