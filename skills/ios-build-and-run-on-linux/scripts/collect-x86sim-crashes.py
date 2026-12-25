#!/usr/bin/env python3
"""Cross-platform x86sim crash report collector (Linux + Windows SimBackend).

Usage:
  collect-x86sim-crashes.py --since MARKER --bundle-id ID --out DIR [--data DIR] [--fail-on-app-crash]

Mirrors skills/ios-build-and-run-on-linux/scripts/collect-x86sim-crashes.sh on Linux and
automatically queries the guest `darwinkit-runtime` filesystem when invoked on Windows.
"""
import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def find_wsl_exe() -> str:
    for cand in (r"C:\Program Files\WSL\wsl.exe", r"C:\Windows\System32\wsl.exe"):
        if Path(cand).is_file():
            return cand
    raise FileNotFoundError("wsl.exe not found (checked C:\\Program Files\\WSL\\wsl.exe and System32)")


def collect_via_wsl(args) -> int:
    """Collect crash reports from inside the isolated WSL2 darwinkit-runtime distro."""
    wsl = find_wsl_exe()
    distro = os.environ.get("DARWINKIT_WSL_DISTRO", "darwinkit-runtime")
    data_dir = args.data or "/var/lib/darwinkit/data"
    # Use relative age in seconds rather than raw host epoch timestamps so host<->WSL2 clock skew
    # never drops real crashes or attributes pre-launch crashes to this run.
    marker_mtime = Path(args.since).stat().st_mtime
    marker_age = max(0.0, time.time() - marker_mtime)
    reports = Path(args.out) / "crash-reports"
    reports.mkdir(parents=True, exist_ok=True)
    summary = reports / "summary.tsv"

    # Gather bundled fixture hashes + candidate crash files newer than cutoff in one guest Python call.
    # Prune large read-only runtime/SDK trees (`runtimes`, `applesim`, `downloads`, `cache`) so traversal finishes in <1s.
    guest_py = (
        "import hashlib, json, os, pathlib, sys, time\n"
        "data = pathlib.Path(sys.argv[1])\n"
        "cutoff = time.time() - float(sys.argv[2])\n"
        "PRUNE = {'runtimes', 'applesim', 'downloads', 'cache'}\n"
        "bundled = set()\n"
        "appdir = pathlib.Path('/opt/darwinkit')\n"
        "if appdir.is_dir():\n"
        "    for root, dirs, files in os.walk(appdir, followlinks=False):\n"
        "        for fn in files:\n"
        "            if fn.endswith(('.ips', '.crash')):\n"
        "                p = pathlib.Path(root) / fn\n"
        "                try: bundled.add(hashlib.sha256(p.read_bytes()).hexdigest())\n"
        "                except OSError: pass\n"
        "found = []\n"
        "skipped = 0\n"
        "if data.is_dir():\n"
        "    for root, dirs, files in os.walk(data, followlinks=False):\n"
        "        if pathlib.Path(root) == data:\n"
        "            dirs[:] = [d for d in dirs if d not in PRUNE]\n"
        "        for fn in files:\n"
        "            if not fn.endswith(('.ips', '.crash')): continue\n"
        "            p = pathlib.Path(root) / fn\n"
        "            try:\n"
        "                st = p.stat()\n"
        "                if st.st_mtime < cutoff: continue\n"
        "                raw = p.read_bytes()\n"
        "            except OSError: continue\n"
        "            h = hashlib.sha256(raw).hexdigest()\n"
        "            if h in bundled:\n"
        "                skipped += 1\n"
        "                continue\n"
        "            rel = str(p.relative_to(data))\n"
        "            found.append({'rel': rel, 'content': raw.decode('utf-8', errors='replace')})\n"
        "print(json.dumps({'skipped': skipped, 'found': found}))\n"
    )
    proc = subprocess.run(
        [wsl, "-d", distro, "-u", "darwinkit", "--", "python3", "-c", guest_py, data_dir, f"{marker_age:.6f}"],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    import json
    payload = json.loads(proc.stdout)
    return _write_summary(payload["found"], payload["skipped"], args.bundle_id, reports, summary, args.fail_on_app_crash)


def collect_local(args) -> int:
    data = Path(args.data or os.environ.get("X86SIM_DATA", ""))
    if not str(data):
        sys.exit("collect-x86sim-crashes.py: --data or X86SIM_DATA is required")
    since = Path(args.since).stat().st_mtime
    reports = Path(args.out) / "crash-reports"
    reports.mkdir(parents=True, exist_ok=True)
    summary = reports / "summary.tsv"

    bundled = set()
    appdir = os.environ.get("X86SIM_APPIMAGE_DIR", "")
    if appdir and Path(appdir).is_dir():
        for p in Path(appdir).rglob("*"):
            if p.is_file() and p.suffix in (".ips", ".crash"):
                try:
                    bundled.add(sha256_bytes(p.read_bytes()))
                except OSError:
                    pass

    found = []
    skipped = 0
    prune = {"runtimes", "applesim", "downloads", "cache"}
    if data.is_dir():
        for root, dirs, files in os.walk(data, followlinks=False):
            if Path(root) == data:
                dirs[:] = [d for d in dirs if d not in prune]
            for fn in files:
                if not fn.endswith((".ips", ".crash")):
                    continue
                p = Path(root) / fn
                try:
                    if p.stat().st_mtime < since:
                        continue
                    raw = p.read_bytes()
                except OSError:
                    continue
                if sha256_bytes(raw) in bundled:
                    skipped += 1
                    continue
                found.append({
                    "rel": str(p.relative_to(data)).replace("\\", "/"),
                    "content": raw.decode("utf-8", errors="replace"),
                })
    return _write_summary(found, skipped, args.bundle_id, reports, summary, args.fail_on_app_crash)


def _write_summary(found: list, skipped: int, bundle_id: str, reports: Path, summary: Path, fail_on_app_crash: bool) -> int:
    escaped = re.escape(bundle_id)
    header_re = re.compile(rf'"bundleID"\s*:\s*"{escaped}"|^Identifier:\s+{escaped}\s*$', re.MULTILINE)
    app = 0
    other = 0
    rows = ["kind\tsource\tcopied_as\n"]
    for item in found:
        rel = item["rel"]
        copied = rel.replace("/", "__")
        content = item["content"]
        (reports / copied).write_text(content, encoding="utf-8")
        head = "\n".join(content.splitlines()[:60])
        if header_re.search(head):
            kind = "app"
            app += 1
        else:
            kind = "other"
            other += 1
        rows.append(f"{kind}\t{rel}\t{copied}\n")
    summary.write_text("".join(rows), encoding="utf-8")
    print(
        f"collect-x86sim-crashes: {app} report(s) from {bundle_id}, {other} from other processes, "
        f"{skipped} bundled fixture(s) ignored -> {reports}",
        flush=True,
    )
    if fail_on_app_crash and app > 0:
        print(f"::error::{bundle_id} crashed: {app} crash report(s) in {reports} (see summary.tsv)", file=sys.stderr)
        return 1
    return 0


def main() -> int:
    p = argparse.ArgumentParser(description="Collect x86sim crash reports (Linux + Windows)")
    p.add_argument("--since", required=True, help="Marker file created right before app launch")
    p.add_argument("--bundle-id", required=True, help="Target app CFBundleIdentifier")
    p.add_argument("--out", required=True, help="Output evidence directory")
    p.add_argument("--data", default="", help="Override X86SIM_DATA directory")
    p.add_argument("--fail-on-app-crash", action="store_true", help="Exit 1 if the app produced a crash report")
    args = p.parse_args()
    if not Path(args.since).exists():
        print(f"collect-x86sim-crashes: marker {args.since} does not exist", file=sys.stderr)
        return 2
    if os.name == "nt" and not (args.data and Path(args.data).is_dir()):
        return collect_via_wsl(args)
    return collect_local(args)


if __name__ == "__main__":
    sys.exit(main())
