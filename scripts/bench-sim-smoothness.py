#!/usr/bin/env python3
"""Comprehensive iOS Simulator Smoothness & Hitch Profiler for GitHub Actions (ubuntu-24.04).

Measures on a single booted simulator (or full cold+warm lifecycle):
  - Cold boot time (daemon ready + home reached) & peak AnonPages / swap
  - Warm boot time (stop -> start -> home reached)
  - Idle CPU% (15s window) + top per-process CPU consumers (exposes noisy background daemons)
  - Touch-to-frame latency (p50 / p95 / max ms)
  - Cold Settings (com.apple.Preferences) launch + keyboard/search interaction latency & max stall
  - Sustained active 1x (402x874) & fast (2x Retina 804x1748) FPS, p50 / p95 / p99 / max_stall_ms,
    hitch counts (>50ms, >100ms, >250ms, >1000ms), peak AnonPages, swap, and mtlvk log stats.
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import json
import mmap
import os
import re
import shutil
import statistics
import struct
import subprocess
import sys
import time
from pathlib import Path

WANT_AT = 48
SEQ_AT = 32
WIDTH_AT = 16
HEIGHT_AT = 20
HDR_LEN = 4096


def collect_guest_crashes(dev: str) -> list[str]:
    """Collect guest CrashReporter/DiagnosticReports .ips and .crash files BEFORE device delete."""
    data_root = Path(_data_root())
    roots = [
        data_root / "var" / f"device-a64-{dev}",
        data_root / "var" / f"run-a64-{dev}",
    ]
    found: set[str] = set()
    for base in roots:
        if not base.is_dir():
            continue
        for dirpath, _dirnames, filenames in os.walk(base):
            norm = dirpath.replace("\\", "/")
            if "/Library/Logs/DiagnosticReports" not in norm and "/Library/Logs/CrashReporter" not in norm:
                continue
            for fn in filenames:
                if fn.endswith((".ips", ".crash")):
                    full = Path(dirpath) / fn
                    try:
                        found.add(str(full.relative_to(data_root)))
                    except ValueError:
                        found.add(str(full))
    return sorted(found)


def _data_root() -> str:
    return os.environ.get("X86SIM_DATA", "/mnt/darwinkit/x86sim/data").rstrip("/")


def _is_valid_ring(path: str) -> bool:
    try:
        if os.path.getsize(path) >= HDR_LEN:
            with open(path, "rb") as fp:
                return fp.read(4) == b"SFBR"
    except OSError:
        pass
    return False


def find_ring(dev: str) -> str:
    candidates: list[str] = []
    data_root = _data_root()
    sim_env = f"{data_root}/var/device-a64-{dev}/sim.env"
    if os.path.isfile(sim_env):
        try:
            for line in open(sim_env, "r", encoding="utf-8", errors="replace"):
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
    for pat in (
        f"/run/user/*/x86sim-a64-{dev}-simfb.ring",
        f"/tmp/x86sim-*/x86sim-a64-{dev}-simfb.ring",
        f"/tmp/x86sim-a64-{dev}-simfb.ring",
        f"/dev/shm/x86sim-a64-{dev}-simfb.ring",
        f"{data_root}/var/run-a64-{dev}/*simfb*.ring",
        "/run/user/*/*simfb*.ring",
        "/tmp/x86sim-*/*simfb*.ring",
    ):
        candidates.extend(sorted(glob.glob(pat)))
    seen: set[str] = set()
    for c in candidates:
        if c not in seen:
            seen.add(c)
            if _is_valid_ring(c):
                return c
    return ""


def read_cpu_info() -> dict[str, object]:
    model = "unknown"
    avx2 = False
    avx512f = False
    logical = os.cpu_count() or 0
    try:
        for line in open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace"):
            if line.startswith("model name") and model == "unknown":
                model = line.split(":", 1)[1].strip()
            elif line.startswith("flags"):
                fl = set(line.split(":", 1)[1].split())
                avx2 = "avx2" in fl
                avx512f = "avx512f" in fl
                break
    except OSError:
        pass
    return {"model": model, "logical_cpus": logical, "avx2": avx2, "avx512f": avx512f}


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


def _read_proc_stat_total() -> tuple[int, int]:
    with open("/proc/stat", "r", encoding="utf-8") as f:
        parts = [int(x) for x in f.readline().split()[1:]]
    idle = parts[3] + (parts[4] if len(parts) > 4 else 0)
    return sum(parts), idle


def _read_proc_cpu_ticks() -> dict[int, tuple[str, int]]:
    out: dict[int, tuple[str, int]] = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            stat = open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace").read()
            rparen = stat.rfind(")")
            comm = stat[stat.find("(") + 1 : rparen]
            fields = stat[rparen + 2 :].split()
            ticks = int(fields[11]) + int(fields[12])
            # Also try cmdline basename for arm64host processes so we see the guest daemon name!
            cmdline = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\x00")
            label = comm
            if cmdline and cmdline[0]:
                argv0 = os.path.basename(cmdline[0].decode("utf-8", errors="replace"))
                if argv0 in ("arm64host", "x86sim") and len(cmdline) > 1:
                    for arg in cmdline[1:]:
                        s = arg.decode("utf-8", errors="replace")
                        if s.startswith("/") and not s.startswith("/dev/"):
                            label = f"{comm}:{os.path.basename(s)}"
                            break
                elif argv0:
                    label = argv0
            out[pid] = (label, ticks)
        except OSError:
            continue
    return out


def snapshot_resources(stage: str) -> dict[str, object]:
    """Capture 5-state CI resource profile (processes, threads, open FDs, AnonPages/Swap, mtlvk RSS/FDs)."""
    anon_mb, swap_mb = read_meminfo_mb()
    sim_procs = 0
    sim_threads = 0
    sim_fds = 0
    sim_rss_kb = 0
    mtlvk_rss_mb = 0
    mtlvk_threads = 0
    mtlvk_fds = 0
    skip_pids = {os.getpid(), os.getppid()}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in skip_pids:
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as fp:
                cmd = fp.read()
            if not cmd:
                continue
            argv0 = os.path.basename(cmd.split(b"\x00", 1)[0].decode("utf-8", errors="replace"))
            exe_base = ""
            try:
                exe_base = os.path.basename(os.readlink(f"/proc/{pid}/exe"))
            except OSError:
                pass
            sim_names = ("arm64host", "darlingserver", "mtlvk", "x86sim", "mldr")
            if argv0 not in sim_names and exe_base not in sim_names:
                continue
            with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="replace") as fp:
                status = fp.read()
            rss_kb = 0
            threads = 0
            for line in status.splitlines():
                if line.startswith("VmRSS:"):
                    rss_kb = int(line.split()[1])
                elif line.startswith("Threads:"):
                    threads = int(line.split()[1])
            try:
                fds = len(os.listdir(f"/proc/{pid}/fd"))
            except OSError:
                fds = 0
            sim_procs += 1
            sim_threads += threads
            sim_fds += fds
            sim_rss_kb += rss_kb
            if argv0 == "mtlvk":
                mtlvk_rss_mb += rss_kb // 1024
                mtlvk_threads += threads
                mtlvk_fds += fds
        except (OSError, ValueError):
            continue
    return {
        "stage": stage,
        "anon_mb": anon_mb,
        "swap_mb": swap_mb,
        "sim_procs": sim_procs,
        "sim_rss_mb": sim_rss_kb // 1024,
        "sim_threads": sim_threads,
        "sim_fds": sim_fds,
        "mtlvk_rss_mb": mtlvk_rss_mb,
        "mtlvk_threads": mtlvk_threads,
        "mtlvk_fds": mtlvk_fds,
    }


def measure_idle_cpu(window_s: float = 15.0) -> dict[str, object]:
    clk = os.sysconf("SC_CLK_TCK")
    cpus = os.cpu_count() or 1
    tot0, idle0 = _read_proc_stat_total()
    p0 = _read_proc_cpu_ticks()
    t0 = time.monotonic()
    time.sleep(window_s)
    elapsed = max(time.monotonic() - t0, 0.1)
    tot1, idle1 = _read_proc_stat_total()
    p1 = _read_proc_cpu_ticks()

    dtot = max(tot1 - tot0, 1)
    didle = max(idle1 - idle0, 0)
    host_cpu_pct = round(100.0 * (dtot - didle) / dtot, 2)

    deltas: list[tuple[float, str, int]] = []
    for pid, (label, t_end) in p1.items():
        t_start = p0.get(pid, (label, t_end))[1] if pid in p0 else 0
        dt = max(0, t_end - t_start)
        if dt > 0:
            pct_one_core = 100.0 * (dt / clk) / elapsed
            deltas.append((pct_one_core, label, pid))
    deltas.sort(reverse=True)
    top = [
        {"proc": lbl, "pid": pid, "cpu_core_pct": round(pct, 2)}
        for pct, lbl, pid in deltas[:12]
    ]
    return {
        "window_s": round(elapsed, 2),
        "logical_cpus": cpus,
        "host_busy_pct_of_all_cores": host_cpu_pct,
        "top_processes": top,
    }


def parse_mtlvk_log(dev: str) -> dict[str, object]:
    run_dir = f"{_data_root()}/var/run-a64-{dev}"
    log_path = f"{run_dir}/mtlvk.log"
    res: dict[str, object] = {
        "faults": 0,
        "quad_fast_skipped": 0,
        "slow_cb_lines": 0,
        "pipeline_compile_lines": 0,
        "log_lines": 0,
        "log_head": [],
        "notable_lines": [],
    }
    if not os.path.isfile(log_path):
        return res
    fault_re = re.compile(
        r"\b(?:VK_ERROR_DEVICE_LOST|fatal|panic|SIGSEGV|SIGABRT|segfault|page fault|gpu fault)\b",
        re.IGNORECASE,
    )
    notable: list[str] = []
    head: list[str] = []
    faults = 0
    qf_skip = 0
    slow_cb = 0
    compiles = 0
    lines = 0
    try:
        with open(log_path, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                s = line.strip()
                if not s:
                    continue
                lines += 1
                if len(head) < 8:
                    head.append(s)
                if fault_re.search(s):
                    faults += 1
                    if len(notable) < 20:
                        notable.append(s)
                if "quad_fast" in s and "skip" in s.lower():
                    qf_skip += 1
                if "slow" in s.lower() or "stall" in s.lower() or "hang" in s.lower():
                    slow_cb += 1
                    if len(notable) < 20:
                        notable.append(s)
                if "compile" in s.lower() or "pipeline" in s.lower():
                    compiles += 1
    except OSError:
        pass
    res.update(
        {
            "faults": faults,
            "quad_fast_skipped": qf_skip,
            "slow_cb_lines": slow_cb,
            "pipeline_compile_lines": compiles,
            "log_lines": lines,
            "log_head": head,
            "notable_lines": notable,
        }
    )
    return res


def _summarize_dts(dts: list[float]) -> dict[str, object]:
    if not dts:
        return {
            "p50_ms": 0.0,
            "p95_ms": 0.0,
            "p99_ms": 0.0,
            "max_stall_ms": 0.0,
            "hitches_gt_50ms": 0,
            "hitches_gt_100ms": 0,
            "hitches_gt_250ms": 0,
            "hitches_gt_1000ms": 0,
        }
    s = sorted(dts)
    n = len(s)
    return {
        "p50_ms": round(statistics.median(s), 2),
        "p95_ms": round(s[min(n - 1, int(n * 0.95))], 2),
        "p99_ms": round(s[min(n - 1, int(n * 0.99))], 2),
        "max_stall_ms": round(s[-1], 2),
        "hitches_gt_50ms": sum(1 for d in s if d > 50.0),
        "hitches_gt_100ms": sum(1 for d in s if d > 100.0),
        "hitches_gt_250ms": sum(1 for d in s if d > 250.0),
        "hitches_gt_1000ms": sum(1 for d in s if d > 1000.0),
    }


def measure_touch_to_frame(x86sim_bin: str, dev: str, ring: str, trials: int = 8) -> dict[str, object]:
    latencies: list[float] = []
    with open(ring, "r+b") as f:
        mm = mmap.mmap(f.fileno(), HDR_LEN, access=mmap.ACCESS_WRITE)
        try:
            w = struct.unpack_from("<I", mm, WIDTH_AT)[0] or 402
            h = struct.unpack_from("<I", mm, HEIGHT_AT)[0] or 874
            x_r = str(int(w * 0.85))
            x_l = str(int(w * 0.15))
            y_m = str(int(h * 0.50))
            for i in range(trials):
                # Keep simfb awake
                struct.pack_into("<Q", mm, WANT_AT, time.time_ns() + 5_000_000_000)
                time.sleep(0.35)
                seq0 = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                cmd = (
                    [x86sim_bin, "--phone", dev, "swipe", x_r, y_m, x_l, y_m, "120"]
                    if i % 2 == 0
                    else [x86sim_bin, "--phone", dev, "swipe", x_l, y_m, x_r, y_m, "120"]
                )
                t0 = time.monotonic()
                proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                first_ms = None
                deadline = t0 + 5.0
                while time.monotonic() < deadline:
                    seq = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                    if seq > seq0:
                        first_ms = (time.monotonic() - t0) * 1000.0
                        break
                    time.sleep(0.001)
                proc.wait(timeout=10)
                if first_ms is not None:
                    latencies.append(first_ms)
        finally:
            mm.close()
    if not latencies:
        return {"trials": 0, "p50_ms": 0.0, "p95_ms": 0.0, "max_ms": 0.0}
    s = sorted(latencies)
    return {
        "trials": len(s),
        "p50_ms": round(statistics.median(s), 2),
        "p95_ms": round(s[min(len(s) - 1, int(len(s) * 0.95))], 2),
        "max_ms": round(s[-1], 2),
        "samples_ms": [round(x, 2) for x in latencies],
    }


def measure_settings_and_keyboard(x86sim_bin: str, dev: str, ring: str) -> dict[str, object]:
    """Measure cold Preferences launch + keyboard/search interaction with concurrent 4ms ring sampling."""
    stamps: list[tuple[float, int]] = []
    stop_flag = False
    import threading

    def sampler() -> None:
        with open(ring, "r+b") as f:
            mm = mmap.mmap(f.fileno(), HDR_LEN, access=mmap.ACCESS_WRITE)
            try:
                last_seq = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                t_stamp = 0.0
                while not stop_flag:
                    now = time.monotonic()
                    if now - t_stamp >= 0.3:
                        t_stamp = now
                        struct.pack_into("<Q", mm, WANT_AT, time.time_ns() + 3_000_000_000)
                    seq = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                    if seq > last_seq:
                        stamps.append((now, seq - last_seq))
                        last_seq = seq
                    time.sleep(0.004)
            finally:
                mm.close()

    th = threading.Thread(target=sampler, daemon=True)
    th.start()
    try:
        t0 = time.monotonic()
        r_launch = subprocess.run(
            [x86sim_bin, "--phone", dev, "launch", "com.apple.Preferences"],
            capture_output=True,
            text=True,
            timeout=60,
        )
        launch_s = round(time.monotonic() - t0, 3)
        time.sleep(2.5)

        t_snap = time.monotonic()
        r_snap = subprocess.run(
            [x86sim_bin, "--phone", dev, "snapshot"],
            capture_output=True,
            text=True,
            timeout=30,
        )
        snap_s = round(time.monotonic() - t_snap, 3)

        t_type = time.monotonic()
        r_type = subprocess.run(
            [x86sim_bin, "--phone", dev, "type", "--into", "Search", "General"],
            capture_output=True,
            text=True,
            timeout=30,
        )
        type_mode = "targeted_search"
        if r_type.returncode != 0:
            subprocess.run(
                [x86sim_bin, "--phone", dev, "key", "return"],
                capture_output=True,
                text=True,
                timeout=15,
            )
            type_mode = "fallback_key_return"
        type_s = round(time.monotonic() - t_type, 3)
        time.sleep(1.5)

        subprocess.run([x86sim_bin, "--phone", dev, "home"], capture_output=True, timeout=15)
        time.sleep(1.0)
    finally:
        stop_flag = True
        th.join(timeout=3)

    dts = [(stamps[i][0] - stamps[i - 1][0]) * 1000.0 for i in range(1, len(stamps))]
    # Only consider gaps < 2500ms as active transition stalls (avoid counting static idle pauses)
    active_dts = [d for d in dts if d < 2500.0]
    return {
        "launch_rc": r_launch.returncode,
        "launch_s": launch_s,
        "snapshot_rc": r_snap.returncode,
        "snapshot_s": snap_s,
        "type_mode": type_mode,
        "type_s": type_s,
        "frames_observed": sum(d for _, d in stamps),
        "frame_stats": _summarize_dts(active_dts),
    }


def measure_active_cadence(x86sim_bin: str, dev: str, mode: str, ring: str, secs: int) -> dict[str, object]:
    children: list[subprocess.Popen[bytes]] = []
    with open(ring, "r+b") as f:
        ring_size = os.fstat(f.fileno()).st_size
        mm = mmap.mmap(f.fileno(), ring_size, access=mmap.ACCESS_WRITE)
        try:
            nslots = min(struct.unpack_from("<I", mm, 8)[0], (HDR_LEN - 64) // 32)
            slot_bytes = struct.unpack_from("<I", mm, 12)[0]
            w = struct.unpack_from("<I", mm, WIDTH_AT)[0] or 402
            h = struct.unpack_from("<I", mm, HEIGHT_AT)[0] or 874
            x_right = str(int(w * 0.85))
            x_left = str(int(w * 0.15))
            y_mid = str(int(h * 0.50))

            swipe_ltr = [x86sim_bin, "--phone", dev, "swipe", x_right, y_mid, x_left, y_mid, "350"]
            swipe_rtl = [x86sim_bin, "--phone", dev, "swipe", x_left, y_mid, x_right, y_mid, "350"]

            probe = subprocess.run(swipe_ltr, capture_output=True, text=True, timeout=15)
            if probe.returncode != 0:
                raise RuntimeError(f"pre-flight swipe failed rc={probe.returncode}: {probe.stderr}")

            t_start = time.monotonic()
            t_end = t_start + secs
            last_seq = None
            stamps: list[tuple[float, int]] = []
            t_act = 0.0
            t_mem = 0.0
            t_stamp = 0.0
            step_idx = 1
            swipes_ok = 1
            swipes_err = 0
            peak_anon_mb = 0
            peak_swap_mb = 0
            recent_hashes: list[bytes] = []
            oscillation_events = 0
            frames_hashed = 0

            while time.monotonic() < t_end:
                now = time.monotonic()
                if now - t_stamp >= 0.4:
                    t_stamp = now
                    struct.pack_into("<Q", mm, WANT_AT, time.time_ns() + 3_000_000_000)

                if children:
                    still: list[subprocess.Popen[bytes]] = []
                    for p in children:
                        rc = p.poll()
                        if rc is None:
                            still.append(p)
                        elif rc == 0:
                            swipes_ok += 1
                        else:
                            swipes_err += 1
                    children = still

                if now - t_act >= 0.42 and len(children) < 2:
                    t_act = now
                    cmd = swipe_ltr if step_idx % 2 == 0 else swipe_rtl
                    step_idx += 1
                    children.append(
                        subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    )

                if now - t_mem >= 1.0:
                    t_mem = now
                    anon_mb, swap_mb = read_meminfo_mb()
                    peak_anon_mb = max(peak_anon_mb, anon_mb)
                    peak_swap_mb = max(peak_swap_mb, swap_mb)

                seq = struct.unpack_from("<Q", mm, SEQ_AT)[0]
                if last_seq is not None and seq > last_seq:
                    stamps.append((now, seq - last_seq))
                    # Fast sampled frame hash to detect A-B-A-B temporal flicker oscillations.
                    latest = struct.unpack_from("<I", mm, 40)[0]
                    if nslots > 0 and latest < nslots and slot_bytes >= 4096:
                        base = HDR_LEN + latest * slot_bytes
                        if base + slot_bytes <= ring_size:
                            step = max(4096, slot_bytes // 64)
                            h_obj = hashlib.blake2b(digest_size=8)
                            for off in range(base, base + slot_bytes - 64, step):
                                h_obj.update(mm[off : off + 64])
                            # Re-check seq so torn reads don't look like oscillations.
                            if struct.unpack_from("<Q", mm, SEQ_AT)[0] == seq:
                                dig = h_obj.digest()
                                frames_hashed += 1
                                recent_hashes.append(dig)
                                if len(recent_hashes) > 4:
                                    recent_hashes.pop(0)
                                if (
                                    len(recent_hashes) == 4
                                    and recent_hashes[0] == recent_hashes[2]
                                    and recent_hashes[1] == recent_hashes[3]
                                    and recent_hashes[0] != recent_hashes[1]
                                ):
                                    oscillation_events += 1
                last_seq = seq
                time.sleep(0.004)
        finally:
            mm.close()
            for p in children:
                try:
                    rc = p.wait(timeout=3)
                    if rc == 0:
                        swipes_ok += 1
                    else:
                        swipes_err += 1
                except subprocess.TimeoutExpired:
                    p.kill()
                    swipes_err += 1

    elapsed = max(time.monotonic() - t_start, 1.0)
    total_frames = sum(d for _, d in stamps)
    dts = [(stamps[i][0] - stamps[i - 1][0]) * 1000.0 for i in range(1, len(stamps))]
    active_dts = [d for d in dts if d < 100.0]
    hz = total_frames / elapsed
    active_hz = (1000.0 / statistics.mean(active_dts)) if active_dts else hz
    dt_summary = _summarize_dts(dts)
    mtlvk_stats = parse_mtlvk_log(dev)

    return {
        "mode": mode,
        "resolution": f"{w}x{h}",
        "seconds": secs,
        "total_frames": total_frames,
        "simfb_hz": round(hz, 2),
        "active_hz": round(active_hz, 2),
        **dt_summary,
        "swipes_ok": swipes_ok,
        "swipes_err": swipes_err,
        "peak_anon_mb": peak_anon_mb,
        "swap_used_mb": peak_swap_mb,
        "frames_hashed": frames_hashed,
        "oscillation_events": oscillation_events,
        "faults": mtlvk_stats["faults"],
        "mtlvk": mtlvk_stats,
    }


def _dump_boot_diagnostics(dev: str) -> None:
    """Dump launcher, mtlvk, darling, and guest logs on boot failure for root-cause analysis."""
    import glob

    data_root = os.environ.get("X86SIM_DATA") or os.path.expanduser("~/.local/share/x86sim")
    cache_root = os.environ.get("X86SIM_CACHE") or os.path.expanduser("~/.cache/x86sim")
    print(f"\n=== BOOT FAILURE DIAGNOSTICS ({dev}) ===", flush=True)
    for label, cmd in [
        ("ps aux", ["ps", "aux"]),
        ("ls /dev/shm", ["ls", "-la", "/dev/shm"]),
        ("ls run dir", ["ls", "-la", os.path.join(data_root, "var")]),
        ("ls cache dir", ["ls", "-la", cache_root]),
    ]:
        res = subprocess.run(cmd, capture_output=True, text=True)
        print(f"--- {label} (rc={res.returncode}) ---\n{(res.stdout + res.stderr)[-4000:]}", flush=True)

    patterns = [
        os.path.join(cache_root, "launcher-boot-*.log"),
        os.path.join(cache_root, "userns-*.log"),
        os.path.join(data_root, "var", "run-a64*", "lsim.out"),
        os.path.join(data_root, "var", "run-a64*", "mtlvk*.log"),
        os.path.join(data_root, "var", "run-a64*", "launchd.log"),
        os.path.join(data_root, "var", "run-a64*", "simhost.cmd"),
        os.path.join(data_root, "var", "run-a64*", "jetsam.log"),
        os.path.join(data_root, "var", "device-a64*", "sim.env"),
        os.path.join(cache_root, "a64prefix*", "private", "var", "tmp", "com.apple.CoreSimulator.SimDevice.*", "launchd.log"),
        os.path.join(cache_root, "a64prefix*", "private", "var", "tmp", "x86sim-a64", "*.log"),
    ]
    seen: set[str] = set()
    for pat in patterns:
        for path in sorted(glob.glob(pat))[:16]:
            if path in seen or not os.path.isfile(path):
                continue
            seen.add(path)
            try:
                text = Path(path).read_text(encoding="utf-8", errors="replace")
            except OSError as exc:
                text = f"<unreadable: {exc}>"
            if len(text) > 3000:
                text = text[:1000] + "\n...[truncated]...\n" + text[-2000:]
            print(f"--- FILE: {path} ---\n{text}", flush=True)
    print("=== END BOOT FAILURE DIAGNOSTICS ===\n", flush=True)


def _boot_device(x86sim_bin: str, dev: str) -> dict[str, object]:
    peak_anon = 0
    peak_swap = 0
    stop_mem = False
    import threading

    def mem_loop() -> None:
        nonlocal peak_anon, peak_swap
        while not stop_mem:
            a, s = read_meminfo_mb()
            peak_anon = max(peak_anon, a)
            peak_swap = max(peak_swap, s)
            time.sleep(1.0)

    th = threading.Thread(target=mem_loop, daemon=True)
    th.start()
    try:
        t0 = time.monotonic()
        subprocess.run([x86sim_bin, "start", dev, "--wait", "120"], check=True, timeout=300)
        t_start = round(time.monotonic() - t0, 3)
        subprocess.run([x86sim_bin, "--phone", dev, "wait", "home", "600"], check=True, timeout=660)
        t_home = round(time.monotonic() - t0, 3)
    except Exception:
        _dump_boot_diagnostics(dev)
        raise
    finally:
        stop_mem = True
        th.join(timeout=2)
    return {
        "start_daemon_s": t_start,
        "wait_home_s": t_home,
        "peak_anon_mb": peak_anon,
        "peak_swap_mb": peak_swap,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Smoothness & zero-hitch profiler for x86sim")
    ap.add_argument("--arm-label", required=True)
    ap.add_argument("--dev", default="smooth-dev")
    ap.add_argument("--ios-build", default="24B8117")
    ap.add_argument("--secs", type=int, default=60)
    ap.add_argument("--idle-secs", type=float, default=15.0)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    x86sim_bin = os.environ.get("X86SIM_BIN") or shutil.which("x86sim") or "/usr/local/bin/x86sim"
    cpu_info = read_cpu_info()
    print(f"=== Smoothness Profile [{args.arm_label}] CPU={json.dumps(cpu_info)} ===", flush=True)

    # Ensure clean device
    subprocess.run([x86sim_bin, "device", "delete", args.dev, "--stop"], capture_output=True)
    subprocess.run(
        [x86sim_bin, "device", "create", "--model", "iPhone 17 Pro", "--ios", args.ios_build, args.dev],
        check=True,
    )
    subprocess.run([x86sim_bin, "fidelity", args.dev, "1x"], check=True)

    resources_5state: list[dict[str, object]] = []

    print("[1/7] Cold boot (1x)...", flush=True)
    cold_boot = _boot_device(x86sim_bin, args.dev)
    print("  cold_boot:", json.dumps(cold_boot), flush=True)
    resources_5state.append(snapshot_resources("1_post_cold_boot"))

    ring = find_ring(args.dev)
    if not ring:
        print(f"ERROR: simfb.ring not found for {args.dev}", file=sys.stderr, flush=True)
        return 1

    print(f"[2/7] Idle CPU measurement ({args.idle_secs}s)...", flush=True)
    idle_cpu = measure_idle_cpu(args.idle_secs)
    print("  idle_cpu:", json.dumps(idle_cpu), flush=True)
    resources_5state.append(snapshot_resources("2_idle_home"))

    print("[3/7] Touch-to-frame latency (1x)...", flush=True)
    touch_1x = measure_touch_to_frame(x86sim_bin, args.dev, ring, trials=8)
    print("  touch_1x:", json.dumps(touch_1x), flush=True)

    print("[4/7] Cold Settings launch + keyboard interaction (1x)...", flush=True)
    settings_1x = measure_settings_and_keyboard(x86sim_bin, args.dev, ring)
    print("  settings_1x:", json.dumps(settings_1x), flush=True)
    resources_5state.append(snapshot_resources("3_settings_ui"))

    print(f"[5/7] Sustained active cadence 1x ({args.secs}s)...", flush=True)
    cadence_1x = measure_active_cadence(x86sim_bin, args.dev, "1x", ring, args.secs)
    print("  cadence_1x:", json.dumps(cadence_1x), flush=True)
    resources_5state.append(snapshot_resources("4_active_cadence_1x"))

    print("[6/7] Warm boot (fast / 2x Retina)...", flush=True)
    t_stop = time.monotonic()
    subprocess.run([x86sim_bin, "stop", args.dev], check=True, timeout=60)
    stop_s = round(time.monotonic() - t_stop, 3)
    subprocess.run([x86sim_bin, "fidelity", args.dev, "fast"], check=True)
    warm_boot = _boot_device(x86sim_bin, args.dev)
    warm_boot["stop_s"] = stop_s
    print("  warm_boot_fast:", json.dumps(warm_boot), flush=True)

    ring_fast = find_ring(args.dev)
    if not ring_fast:
        print(f"ERROR: simfb.ring not found for {args.dev} in fast mode", file=sys.stderr, flush=True)
        return 1

    print(f"[7/7] Sustained active cadence fast/2x ({args.secs}s)...", flush=True)
    cadence_fast = measure_active_cadence(x86sim_bin, args.dev, "fast", ring_fast, args.secs)
    print("  cadence_fast:", json.dumps(cadence_fast), flush=True)

    # Collect guest CrashReporter logs BEFORE deleting the device so ABBA 0-fault gate sees real crashes
    guest_crash_files = collect_guest_crashes(args.dev)
    if guest_crash_files:
        print(f"  guest_crashes ({len(guest_crash_files)}):", json.dumps(guest_crash_files), flush=True)

    # Clean shutdown & delete
    subprocess.run([x86sim_bin, "device", "delete", args.dev, "--stop"], capture_output=True, timeout=180)
    time.sleep(1.0)
    resources_5state.append(snapshot_resources("5_post_stop"))

    report = {
        "arm": args.arm_label,
        "cpu": cpu_info,
        "ios_build": args.ios_build,
        "cold_boot_1x": cold_boot,
        "warm_boot_fast": warm_boot,
        "idle_cpu_1x": idle_cpu,
        "touch_to_frame_1x": touch_1x,
        "settings_and_keyboard_1x": settings_1x,
        "cadence_1x": cadence_1x,
        "cadence_fast": cadence_fast,
        "guest_crashes": len(guest_crash_files),
        "guest_crash_files": guest_crash_files,
        "resources_5state": resources_5state,
    }
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("SMOOTHNESS_REPORT:" + json.dumps(report), flush=True)

    if cadence_1x["faults"] > 0 or cadence_fast["faults"] > 0:
        print("ERROR: mtlvk faults detected!", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
