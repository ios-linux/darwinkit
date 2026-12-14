#!/usr/bin/env python3
"""Measure active x86sim SIMFB frame cadence, latency percentiles, guest RAM, swap, and faults (Wave W5).

Runs inside the guest Linux environment (`darwinkit-runtime`) while driving continuous
UI animation against the booted iOS simulator device.
"""
from __future__ import annotations

import glob
import json
import mmap
import os
import re
import statistics
import struct
import subprocess
import sys
import time


WANT_AT = 48
SEQ_AT = 32
HDR_LEN = 4096


def _is_valid_ring(path: str) -> bool:
    try:
        if os.path.getsize(path) >= HDR_LEN:
            with open(path, "rb") as fp:
                return fp.read(4) == b"SFBR"
    except OSError:
        pass
    return False


def find_ring(dev: str) -> str:
    """Locate the device's SFBR simfb.ring in O(1) without ever walking /var/lib/darwinkit."""
    candidates: list[str] = []

    # 1. Exact path recorded by the launcher in sim.env (SIMFB_RING_LINUX or SIMFB_RING).
    sim_env = f"/var/lib/darwinkit/data/var/device-a64-{dev}/sim.env"
    if os.path.isfile(sim_env):
        try:
            with open(sim_env, "r", encoding="utf-8", errors="replace") as f:
                for line in f:
                    line = line.strip()
                    for prefix in ("SIMFB_RING_LINUX=", "SIMFB_RING="):
                        if line.startswith(prefix):
                            val = line[len(prefix):].strip().strip('"').strip("'")
                            if val.startswith("/Volumes/SystemRoot/"):
                                val = val[len("/Volumes/SystemRoot"):]
                            if val:
                                candidates.append(val)
        except OSError:
            pass

    # 2. Fast direct paths (shallow globs only — NEVER recursive over /var/lib/darwinkit).
    shallow_patterns = [
        f"/tmp/x86sim-*/x86sim-a64-{dev}-simfb.ring",
        f"/tmp/x86sim-a64-{dev}-simfb.ring",
        f"/dev/shm/x86sim-a64-{dev}-simfb.ring",
        f"/run/user/*/x86sim-a64-{dev}-simfb.ring",
        f"/run/user/*/x86sim-{dev}-simfb.ring",
        f"/tmp/x86sim-*/x86sim-{dev}-simfb.ring",
        f"/var/lib/darwinkit/data/var/run-a64-{dev}/*simfb*.ring",
        "/tmp/x86sim-*/*simfb*.ring",
        "/dev/shm/*simfb*.ring",
        "/run/user/*/*simfb*.ring",
    ]
    for pat in shallow_patterns:
        candidates.extend(sorted(glob.glob(pat)))

    seen: set[str] = set()
    for c in candidates:
        if c in seen:
            continue
        seen.add(c)
        if _is_valid_ring(c):
            return c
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


def count_mtlvk_faults(dev: str) -> int:
    """Count fatal Vulkan/mtlvk faults in the device's mtlvk.log."""
    log_path = f"/var/lib/darwinkit/data/var/run-a64-{dev}/mtlvk.log"
    if not os.path.isfile(log_path):
        return 0
    fault_re = re.compile(r"\b(?:VK_ERROR_DEVICE_LOST|fatal|panic|SIGSEGV|SIGABRT|segfault|page fault|gpu fault)\b", re.IGNORECASE)
    faults = 0
    try:
        with open(log_path, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                if fault_re.search(line):
                    faults += 1
    except OSError:
        return 0
    return faults


def main() -> int:
    secs = int(os.environ.get("BENCH_SECS", "150"))
    dev = os.environ.get("BENCH_DEV", "bench-1x")
    mode = os.environ.get("BENCH_MODE", "1x")

    ring = find_ring(dev)
    if not ring:
        print(f"ERROR: valid SFBR simfb.ring not found for {dev}", file=sys.stderr, flush=True)
        return 1

    print(f"Sampling ring={ring} for {secs}s (mode={mode})", flush=True)
    t_start = time.monotonic()
    t_end = t_start + secs
    last_seq = None
    stamps: list[tuple[float, int]] = []
    t_act = 0.0
    t_mem = 0.0
    t_stamp = 0.0
    step_idx = 0
    peak_anon_mb = 0
    peak_swap_mb = 0
    children: list[subprocess.Popen[bytes]] = []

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

                # Reap finished swipe subprocesses so no zombies accumulate.
                if children:
                    children = [p for p in children if p.poll() is None]

                # Drive continuous back-and-forth swipes every 450ms (380ms gesture) so SpringBoard renders continuously.
                if now - t_act >= 0.45 and len(children) < 2:
                    t_act = now
                    if step_idx % 2 == 0:
                        cmd = ["/usr/local/bin/x86sim", "--phone", dev, "swipe", "340", "430", "60", "430", "--ms", "380"]
                    else:
                        cmd = ["/usr/local/bin/x86sim", "--phone", dev, "swipe", "60", "430", "340", "430", "--ms", "380"]
                    step_idx += 1
                    children.append(
                        subprocess.Popen(
                            cmd,
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                        )
                    )

                if now - t_mem >= 1.0:
                    t_mem = now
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
            for p in children:
                try:
                    p.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    p.kill()

    elapsed = max(time.monotonic() - t_start, 1.0)
    total_frames = sum(d for _, d in stamps)
    dts = [(stamps[i][0] - stamps[i - 1][0]) * 1000.0 for i in range(1, len(stamps))]
    active_dts = [d for d in dts if d < 100.0]
    p50 = statistics.median(dts) if dts else 0.0
    p95 = sorted(dts)[int(len(dts) * 0.95)] if len(dts) > 1 else p50
    p99 = sorted(dts)[int(len(dts) * 0.99)] if len(dts) > 1 else p50
    hz = total_frames / elapsed
    active_hz = (1000.0 / statistics.mean(active_dts)) if active_dts else hz
    faults = count_mtlvk_faults(dev)

    summary = {
        "mode": mode,
        "seconds": secs,
        "total_frames": total_frames,
        "simfb_hz": round(hz, 2),
        "active_hz": round(active_hz, 2),
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "p99_ms": round(p99, 2),
        "peak_anon_mb": peak_anon_mb,
        "swap_used_mb": peak_swap_mb,
        "faults": faults,
    }
    print("BENCH_RESULT:" + json.dumps(summary), flush=True)
    if total_frames == 0:
        print("ERROR: zero SIMFB frames observed during benchmark window", file=sys.stderr, flush=True)
        return 1
    if peak_swap_mb > 0:
        print(f"ERROR: Swap used ({peak_swap_mb} MB) > 0", file=sys.stderr, flush=True)
        return 1
    if faults > 0:
        print(f"ERROR: mtlvk faults ({faults}) > 0", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
