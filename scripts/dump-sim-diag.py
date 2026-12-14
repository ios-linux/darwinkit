#!/usr/bin/env python3
"""Dump comprehensive x86sim guest daemon logs, boot logs, launchd logs, ps, and thread state on boot stall."""
from __future__ import annotations

import glob
import os
import subprocess
import sys


def dump_file(label: str, path: str, tail: int = 2500) -> None:
    print(f"\n--- {label} ({path}) ---")
    if not os.path.exists(path):
        print("<missing>")
        return
    try:
        data = open(path, "r", errors="replace").read()
    except OSError as e:
        print(f"<read error: {e}>")
        return
    print(f"({len(data)} bytes)")
    print(data[-tail:])


def main() -> int:
    dev = sys.argv[1] if len(sys.argv) > 1 else "ci-dev"
    dev_dir = f"/var/lib/darwinkit/data/var/device-a64-{dev}"
    run_dir = f"/var/lib/darwinkit/data/var/run-a64-{dev}"
    prefix = f"/var/lib/darwinkit/cache/a64prefix-{dev}"
    logdir = f"{dev_dir}/data/var/log"

    print("=== PROCESS LIST (ps -ef) ===")
    ps = subprocess.run(["ps", "-ef"], capture_output=True, text=True)
    print(ps.stdout)

    print("=== RUN / TMP / SHM LISTING ===")
    ls = subprocess.run(
        ["sh", "-c", f"ls -la /tmp/x86sim-* /dev/shm '{run_dir}' '{dev_dir}/data' 2>&1 || true"],
        capture_output=True,
        text=True,
    )
    print(ls.stdout)

    dump_file("sim.env", f"{dev_dir}/sim.env", 3000)
    dump_file("launcher-boot.log", f"/var/lib/darwinkit/cache/launcher-boot-device-a64-{dev}.log", 6000)
    for p in sorted(glob.glob(f"{run_dir}/*.log") + [f"{run_dir}/lsim.out", f"{run_dir}/simhost.cmd"]):
        dump_file(os.path.basename(p), p, 2500)
    for p in sorted(glob.glob("/var/lib/darwinkit/cache/userns-*.log")):
        dump_file(os.path.basename(p), p, 2500)
    for p in sorted(glob.glob(f"{prefix}/private/var/tmp/com.apple.CoreSimulator.SimDevice.*/launchd.log")):
        dump_file("launchd.log", p, 4000)
        try:
            lines = open(p, "r", errors="replace").read().splitlines()
            interesting = [
                ln for ln in lines
                if any(k in ln for k in ("backboardd", "SpringBoard", "lsd", "runningboardd", "Error", "exited", "crash", "abort", "failed lookup", "Indigo"))
            ]
            print(f"\n--- launchd.log filtered ({len(interesting)} lines, last 80) ---")
            print("\n".join(interesting[-80:]))
        except OSError:
            pass
    for p in sorted(glob.glob(f"{prefix}/private/var/run/x86sim-unsupported.log")):
        dump_file("x86sim-unsupported.log", p, 2000)

    print(f"\n=== ALL GUEST JOB LOGS IN {logdir} ===")
    all_logs = sorted(glob.glob(os.path.join(logdir, "*")))
    for p in all_logs:
        try:
            sz = os.path.getsize(p)
        except OSError:
            sz = -1
        print(f"  {sz:8d}  {os.path.basename(p)}")

    priority = ("com.apple.backboardd.log", "com.apple.SpringBoard.log", "com.apple.lsd.log", "com.apple.runningboardd.log")
    for p in all_logs:
        try:
            if not os.path.isfile(p) or os.path.getsize(p) == 0:
                continue
            data = open(p, "r", errors="replace").read()
        except OSError:
            continue
        bn = os.path.basename(p)
        limit = 12000 if bn in priority else 800
        print(f"\n--- {bn} ({len(data)} bytes) ---")
        print(data[-limit:])

    print("\n=== DIAGNOSTIC REPORTS (.ips) ===")
    ips = sorted(glob.glob(f"{dev_dir}/data/Library/Logs/DiagnosticReports/*"))
    for p in ips[:20]:
        print("  ", p)

    print("\n=== THREAD WCHAN / SYSCALL ===")
    for pat in ("launchd_sim", "simhost", "runningboardd", "lsd", "containermanagerd", "cfprefsd", "backboardd", "SpringBoard", "darlingserver"):
        res = subprocess.run(["pgrep", "-f", pat], capture_output=True, text=True)
        for pid in res.stdout.split()[:2]:
            print(f"--- {pat} pid={pid} ---")
            for t in sorted(glob.glob(f"/proc/{pid}/task/*")):
                if not os.path.isdir(t):
                    continue
                try:
                    comm = open(f"{t}/comm").read().strip()
                    wchan = open(f"{t}/wchan").read().strip()
                    sc = " ".join(open(f"{t}/syscall").read().split()[:3])
                    print(f"  tid={os.path.basename(t)} comm={comm} wchan={wchan} sc={sc}")
                except OSError:
                    pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
