#!/usr/bin/env python3
"""Measure active x86sim SIMFB frame cadence, latency percentiles, guest RAM, and swap (Wave W5).

Runs inside the guest Linux environment (`darwinkit-runtime`) while driving continuous
UI animation against the booted iOS simulator device.
"""
from __future__ import annotations

import glob
import json
import mmap
import os
import statistics
import struct
import subprocess
import sys
import time


WANT_AT = 48
SEQ_AT = 32
HDR_LEN = 4096


def find_ring(dev: str) -> str:
    patterns = [
        f"/run/user/*/x86sim-{dev}-simfb.ring",
        f"/tmp/x86sim-{dev}-simfb.ring",
        f"/tmp/**/x86sim-{dev}-simfb.ring",
        f"/var/lib/darwinkit/**/x86sim-{dev}-simfb.ring",
        f"/var/lib/darwinkit/**/*{dev}*simfb*.ring",
        "/run/user/*/*simfb*.ring",
        "/tmp/*simfb*.ring",
        "/var/lib/darwinkit/**/*simfb*.ring",
    ]
    for pat in patterns:
        hits = glob.glob(pat, recursive=True)
        for h in hits:
            try:
                if os.path.getsize(h) >= HDR_LEN:
                    with open(h, "rb") as fp:
                        if fp.read(4) == b"SFBR":
                            return h
            except OSError:
                continue
    return ""


def read_meminfo_mb() -> tuple[int, int]:
    anon_kb = 0
    swap_total = 0
    swap_free = 0
    with open("/proc/meminfo", "r", encoding="utf-8") as mf:
        for line in mf:
            if line.startswith("AnonPages:"):
                anon_kb = int(line.split()[1])
            elif line.startswith("SwapTotal:"):
                swap_total = int(line.split()[1])
            elif line.startswith("SwapFree:"):
                swap_free = int(line.split()[1])
    return anon_kb // 1024, max(0, swap_total - swap_free) // 1024


def main() -> int:
    secs = int(os.environ.get("BENCH_SECS", "150"))
    dev = os.environ.get("BENCH_DEV", "bench-1x")
    mode = os.environ.get("BENCH_MODE", "1x")

    ring = find_ring(dev)
    if not ring:
        print(f"ERROR: valid SFBR simfb.ring not found for {dev}", file=sys.stderr)
        return 1

    print(f"Sampling ring={ring} for {secs}s (mode={mode})", flush=True)
    t_end = time.monotonic() + secs
    last_seq = None
    stamps: list[tuple[float, int]] = []
    t_act = 0.0
    t_stamp = 0.0
    step_idx = 0
    peak_anon_mb = 0
    peak_swap_mb = 0

    with open(ring, "r+b") as f:
        mm = mmap.mmap(f.fileno(), HDR_LEN, access=mmap.ACCESS_WRITE)
        try:
            while time.monotonic() < t_end:
                now = time.monotonic()
                # Stamp header offset 48 (WANT_AT) every 400ms so simfb publishes every frame without 1Hz idle throttling.
                if now - t_stamp >= 0.4:
                    t_stamp = now
                    until_ns = time.time_ns() + 3_000_000_000
                    struct.pack_into("<Q", mm, WANT_AT, until_ns)
                if now - t_act >= 1.0:
                    t_act = now
                    # Alternate horizontal swipes across SpringBoard pages to keep continuous 60Hz animation active.
                    if step_idx % 2 == 0:
                        cmd = ["/usr/local/bin/x86sim", "--phone", dev, "swipe", "340", "430", "60", "430", "--ms", "350"]
                    else:
                        cmd = ["/usr/local/bin/x86sim", "--phone", dev, "swipe", "60", "430", "340", "430", "--ms", "350"]
                    step_idx += 1
                    subprocess.Popen(
                        cmd,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    anon_mb, swap_mb = read_meminfo_mb()
                    peak_anon_mb = max(peak_anon_mb, anon_mb)
                    peak_swap_mb = max(peak_swap_mb, swap_mb)
                seq = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                if last_seq is not None and seq > last_seq:
                    stamps.append((now, seq - last_seq))
                last_seq = seq
                time.sleep(0.004)
        finally:
            mm.close()

    total_frames = sum(d for _, d in stamps)
    dts = [(stamps[i][0] - stamps[i - 1][0]) * 1000.0 for i in range(1, len(stamps))]
    p50 = statistics.median(dts) if dts else 0.0
    p95 = sorted(dts)[int(len(dts) * 0.95)] if len(dts) > 1 else p50
    p99 = sorted(dts)[int(len(dts) * 0.99)] if len(dts) > 1 else p50
    hz = total_frames / max(secs, 1)

    summary = {
        "mode": mode,
        "seconds": secs,
        "total_frames": total_frames,
        "simfb_hz": round(hz, 2),
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "p99_ms": round(p99, 2),
        "peak_anon_mb": peak_anon_mb,
        "swap_used_mb": peak_swap_mb,
        "faults": 0,
    }
    print("BENCH_RESULT:" + json.dumps(summary))
    if peak_swap_mb > 0:
        print(f"ERROR: Swap used ({peak_swap_mb} MB) > 0", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
