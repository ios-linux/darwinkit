#!/usr/bin/env python3
"""Dump concise x86sim guest daemon logs, mtlvk.log, and thread wchan/syscall state on boot stall."""
from __future__ import annotations

import glob
import os
import subprocess
import sys


def main() -> int:
    dev = sys.argv[1] if len(sys.argv) > 1 else "ci-dev"
    logdir = f"/var/lib/darwinkit/data/var/device-a64-{dev}/data/var/log"
    mtlvk_log = f"/var/lib/darwinkit/data/var/run-a64-{dev}/mtlvk.log"
    keys = (
        "backboard",
        "SpringBoard",
        "metal",
        "iosurface",
        "indigo",
        "simfb",
        "CoreSimulator",
        "Poster",
        "launchd",
    )
    print(f"=== GUEST JOB LOGS ({logdir}) ===")
    for p in sorted(glob.glob(os.path.join(logdir, "*"))):
        bn = os.path.basename(p)
        if not any(k in bn for k in keys):
            continue
        try:
            data = open(p, "r", errors="replace").read()
        except OSError as e:
            data = f"<read error: {e}>"
        print(f"\n--- {bn} ({len(data)} bytes) ---")
        print(data[-3000:])

    print(f"\n=== MTLVK LOG ({mtlvk_log}) ===")
    if os.path.exists(mtlvk_log):
        print(open(mtlvk_log, "r", errors="replace").read()[-2500:])
    else:
        print("<missing>")

    print("\n=== THREAD WCHAN / SYSCALL ===")
    for pat in ("backboardd", "SpringBoard", "metalhostd", "iosurfaced", "mtlvk", "darlingserver"):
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
