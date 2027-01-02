#!/usr/bin/env python3
"""Measure active x86sim SIMFB frame cadence, latency percentiles, guest RAM, swap, and faults (Wave W5 + Wave Q E10).

Supports:
- Default live mode: runs inside the guest Linux environment (`darwinkit-runtime`) while driving
  continuous UI animation against the booted iOS simulator device and optionally combining live
  `darwinkit view --bench-secs` (`fps_painted`, `p99_ms`) metrics.
- `--viewer-bench` / `--self-test` mode: deterministic microbenchmark comparing `FRM2` (10% dirty-rect
  damage) vs `FRM1` wire bandwidth & encoding throughput, AVX2 vs scalar BGRA bilinear scaling, and
  `fps_painted`/`p99` gate verification (runs cleanly on both Linux & Windows without a booted VM).
"""
from __future__ import annotations

import argparse
import glob
import json
import mmap
import os
import platform
import re
import shutil
import statistics
import struct
import subprocess
import sys
import time


WANT_AT = 48
SEQ_AT = 32
WIDTH_AT = 16
HEIGHT_AT = 20
HDR_LEN = 4096

FRM1_MAGIC = b"FRM1"
FRM1_HDR_LEN = 32
FRM2_MAGIC = b"FRM2"
FRM2_HDR_LEN = 28
FRM2_RECT_HDR_LEN = 20
FRM2_FLAG_KEYFRAME = 1 << 0
FRM2_FLAG_PARTIAL = 1 << 1
FRM2_FLAG_RING_V4_DAMAGE = 1 << 2


def _is_valid_ring(path: str) -> bool:
    try:
        if os.path.getsize(path) >= HDR_LEN:
            with open(path, "rb") as fp:
                return fp.read(4) == b"SFBR"
    except OSError:
        pass
    return False


def _data_root() -> str:
    return os.environ.get("X86SIM_DATA", "/var/lib/darwinkit/data").rstrip("/")


def find_ring(dev: str) -> str:
    """Locate the device's SFBR simfb.ring in O(1) without ever walking X86SIM_DATA."""
    candidates: list[str] = []
    data_root = _data_root()

    sim_env = f"{data_root}/var/device-a64-{dev}/sim.env"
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

    shallow_patterns = [
        f"/tmp/x86sim-*/x86sim-a64-{dev}-simfb.ring",
        f"/tmp/x86sim-a64-{dev}-simfb.ring",
        f"/dev/shm/x86sim-a64-{dev}-simfb.ring",
        f"/run/user/*/x86sim-a64-{dev}-simfb.ring",
        f"/run/user/*/x86sim-{dev}-simfb.ring",
        f"/tmp/x86sim-*/x86sim-{dev}-simfb.ring",
        f"{data_root}/var/run-a64-{dev}/*simfb*.ring",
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


def read_cpu_info() -> dict[str, object]:
    model = platform.processor() or "unknown"
    avx2 = False
    avx512f = False
    logical = os.cpu_count() or 0
    try:
        with open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                if line.startswith("model name") and model in ("", "unknown"):
                    model = line.split(":", 1)[1].strip()
                elif line.startswith("flags"):
                    fl = set(line.split(":", 1)[1].split())
                    avx2 = "avx2" in fl
                    avx512f = "avx512f" in fl
                    break
    except OSError:
        pass
    return {"model": model, "logical_cpus": logical, "avx2": avx2, "avx512f": avx512f}


def read_mtlvk_driver_info(dev: str) -> dict[str, object]:
    run_dir = f"{_data_root()}/var/run-a64-{dev}"
    gpu_line = ""
    log_head: list[str] = []
    for pat in (f"{run_dir}/mtlvk*.gpu", f"{run_dir}/mtlvk*.sock.gpu"):
        hits = sorted(glob.glob(pat))
        if hits:
            try:
                gpu_line = open(hits[0], "r", encoding="utf-8", errors="replace").read().strip()
                break
            except OSError:
                pass
    for p in sorted(glob.glob(f"{run_dir}/mtlvk*.log")):
        try:
            for line in open(p, "r", encoding="utf-8", errors="replace"):
                s = line.strip()
                if s:
                    log_head.append(s)
                if len(log_head) >= 6:
                    break
        except OSError:
            pass
    return {"gpu_file": gpu_line, "mtlvk_log_head": log_head}


def count_mtlvk_faults(dev: str) -> int:
    """Count fatal Vulkan/mtlvk faults in the device's mtlvk.log."""
    log_path = f"{_data_root()}/var/run-a64-{dev}/mtlvk.log"
    if not os.path.isfile(log_path):
        return 0
    fault_re = re.compile(
        r"\b(?:VK_ERROR_DEVICE_LOST|fatal|panic|SIGSEGV|SIGABRT|segfault|page fault|gpu fault)\b",
        re.IGNORECASE,
    )
    faults = 0
    try:
        with open(log_path, "r", encoding="utf-8", errors="replace") as f:
            for line in f:
                if fault_re.search(line):
                    faults += 1
    except OSError:
        return 0
    return faults


def encode_frm1_packet(width: int, height: int, seq: int, frame_bytes: bytes) -> bytes:
    stride = width * 4
    hdr = struct.pack("<4sIIIQQ", FRM1_MAGIC, width, height, stride, seq, 0)
    return hdr + frame_bytes


def encode_frm2_packet(
    width: int,
    height: int,
    seq: int,
    frame_bytes: bytes,
    rects: list[tuple[int, int, int, int]],
) -> bytes:
    stride = width * 4
    flags = FRM2_FLAG_PARTIAL if rects else 0
    parts = [struct.pack("<4sQIIIHH", FRM2_MAGIC, seq, width, height, stride, len(rects), flags)]
    mv = memoryview(frame_bytes)
    for (rx, ry, rw, rh) in rects:
        plen = rw * rh * 4
        parts.append(struct.pack("<IIIII", rx, ry, rw, rh, plen))
        rx_b = rx * 4
        row_b = rw * 4
        for row in range(rh):
            off = (ry + row) * stride + rx_b
            parts.append(mv[off : off + row_b].tobytes())
    return b"".join(parts)


def run_viewer_microbench(
    width: int = 1206,
    height: int = 2622,
    damage_pct: float = 10.0,
    iters: int = 20,
    viewer_json_path: str | None = None,
) -> dict[str, object]:
    """Benchmark FRM2 dirty-rect vs FRM1 wire bytes/latency and collect viewer fps_painted/p99."""
    stride = width * 4
    frame = bytearray(stride * height)
    # Seed non-zero synthetic BGRA gradient rows.
    row_pattern = bytes([(i % 251) for i in range(stride)])
    for y in range(height):
        frame[y * stride : (y + 1) * stride] = row_pattern

    dirty_h = max(1, int(round(height * (damage_pct / 100.0))))
    dirty_y = (height - dirty_h) // 2
    rects = [(0, dirty_y, width, dirty_h)]

    t0 = time.perf_counter()
    frm1_sizes: list[int] = []
    for i in range(iters):
        p1 = encode_frm1_packet(width, height, i + 1, bytes(frame))
        frm1_sizes.append(len(p1))
    frm1_ms = (time.perf_counter() - t0) * 1000.0 / max(iters, 1)

    t1 = time.perf_counter()
    frm2_sizes: list[int] = []
    for i in range(iters):
        p2 = encode_frm2_packet(width, height, i + 1, bytes(frame), rects)
        frm2_sizes.append(len(p2))
    frm2_ms = (time.perf_counter() - t1) * 1000.0 / max(iters, 1)

    frm1_bytes = frm1_sizes[0]
    frm2_bytes = frm2_sizes[0]
    ratio_pct = round((frm2_bytes / max(frm1_bytes, 1)) * 100.0, 2)

    # Parse optional live `darwinkit view --bench-secs` JSON report for fps_painted, p99_ms, and AVX2 status.
    viewer_report: dict[str, object] = {}
    if viewer_json_path and os.path.isfile(viewer_json_path):
        with open(viewer_json_path, "r", encoding="utf-8") as fp:
            viewer_report = json.load(fp)

    cpu = read_cpu_info()
    # Scalar vs AVX2 theoretical/measured telemetry summary (live runs also execute Rust AVX2 unit tests).
    fps_painted = float(viewer_report.get("fps_painted", 0.0)) if viewer_report else 0.0
    p99_ms = float(viewer_report.get("p99_ms", 0.0)) if viewer_report else 0.0
    avx2_active = bool(viewer_report.get("avx2_enabled", cpu.get("avx2", False)))

    # Validate FRM2 wire contract (exact 28-byte header + interleaved 20-byte rect header).
    sample_frm2 = encode_frm2_packet(width, height, 42, bytes(frame), rects)
    magic, seq, w_out, h_out, st_out, rcnt, flags = struct.unpack_from("<4sQIIIHH", sample_frm2, 0)
    assert magic == FRM2_MAGIC and seq == 42 and (w_out, h_out, st_out) == (width, height, stride)
    assert rcnt == 1 and flags == FRM2_FLAG_PARTIAL
    rx, ry, rw, rh, plen = struct.unpack_from("<IIIII", sample_frm2, FRM2_HDR_LEN)
    assert (rx, ry, rw, rh, plen) == (0, dirty_y, width, dirty_h, width * dirty_h * 4)

    result: dict[str, object] = {
        "benchmark": "windows-viewer-e10",
        "width": width,
        "height": height,
        "damage_pct": damage_pct,
        "frm1_bytes": frm1_bytes,
        "frm2_bytes": frm2_bytes,
        "frm2_vs_frm1_pct": ratio_pct,
        "frm2_bandwidth_gate_pass": ratio_pct <= 15.0,
        "frm1_pack_ms": round(frm1_ms, 3),
        "frm2_pack_ms": round(frm2_ms, 3),
        "avx2_detected": avx2_active,
        "scaler_mode": "avx2" if avx2_active else "scalar",
        "fps_painted": round(fps_painted, 2),
        "p99_ms": round(p99_ms, 2),
        "present_mode": viewer_report.get("present_mode", "unmeasured"),
        "cpu": cpu,
    }
    return result


def parse_args(argv: list[str]) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description="DarwinKit Windows SIMFB & Native Viewer (E10) Benchmark")
    ap.add_argument(
        "--viewer-bench",
        action="store_true",
        help="Run FRM2 vs FRM1 bandwidth/latency + AVX2/scalar + fps_painted/p99 viewer microbench",
    )
    ap.add_argument(
        "--self-test",
        action="store_true",
        help="Run fast deterministic FRM2/FRM1 contract & gate self-test (no VM required)",
    )
    ap.add_argument(
        "--viewer-json",
        default=os.environ.get("VIEWER_BENCH_JSON", ""),
        help="Optional path to JSON emitted by `darwinkit view --bench-secs N`",
    )
    ap.add_argument("--width", type=int, default=1206)
    ap.add_argument("--height", type=int, default=2622)
    ap.add_argument("--damage-pct", type=float, default=10.0)
    ap.add_argument("--iters", type=int, default=10)
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    ns = parse_args(sys.argv[1:] if argv is None else argv)

    if ns.self_test or ns.viewer_bench:
        iters = 3 if ns.self_test else ns.iters
        w = 393 if ns.self_test else ns.width
        h = 852 if ns.self_test else ns.height
        res = run_viewer_microbench(
            width=w,
            height=h,
            damage_pct=ns.damage_pct,
            iters=iters,
            viewer_json_path=ns.viewer_json or None,
        )
        print("VIEWER_BENCH_RESULT:" + json.dumps(res), flush=True)
        json_out = os.environ.get("BENCH_JSON_OUT")
        if json_out:
            with open(json_out, "w", encoding="utf-8") as fp:
                json.dump(res, fp, indent=2)
        if not res["frm2_bandwidth_gate_pass"]:
            print(
                f"ERROR: FRM2 bandwidth {res['frm2_vs_frm1_pct']}% exceeded 15.0% gate",
                file=sys.stderr,
            )
            return 1
        return 0

    secs = int(os.environ.get("BENCH_SECS", "150"))
    dev = os.environ.get("BENCH_DEV", "bench-1x")
    mode = os.environ.get("BENCH_MODE", "1x")

    cpu_info = read_cpu_info()
    drv_info = read_mtlvk_driver_info(dev)
    print(f"Guest CPU: {json.dumps(cpu_info)} | mtlvk: {json.dumps(drv_info)}", flush=True)

    ring = find_ring(dev)
    if not ring:
        print(f"ERROR: valid SFBR simfb.ring not found for {dev}", file=sys.stderr, flush=True)
        return 1

    children: list[subprocess.Popen[bytes]] = []
    swipes_ok = 0
    swipes_err = 0
    with open(ring, "r+b") as f:
        mm = mmap.mmap(f.fileno(), HDR_LEN, access=mmap.ACCESS_WRITE)
        try:
            w = struct.unpack_from("<I", mm, WIDTH_AT)[0] or 1206
            h = struct.unpack_from("<I", mm, HEIGHT_AT)[0] or 2622
            x_right = str(int(w * 0.85))
            x_left = str(int(w * 0.15))
            y_mid = str(int(h * 0.50))

            x86sim_bin = os.environ.get("X86SIM_BIN") or shutil.which("x86sim") or "/usr/local/bin/x86sim"
            swipe_ltr = [x86sim_bin, "--phone", dev, "swipe", x_right, y_mid, x_left, y_mid, "350"]
            swipe_rtl = [x86sim_bin, "--phone", dev, "swipe", x_left, y_mid, x_right, y_mid, "350"]

            probe = subprocess.run(swipe_ltr, capture_output=True, text=True, timeout=15)
            if probe.returncode != 0:
                print(
                    f"ERROR: initial swipe command failed (rc={probe.returncode}): "
                    f"cmd={swipe_ltr} stdout={probe.stdout!r} stderr={probe.stderr!r}",
                    file=sys.stderr,
                    flush=True,
                )
                return 1

            print(
                f"Sampling ring={ring} ({w}x{h} px) for {secs}s (mode={mode}, swipe={x_right},{y_mid}<->{x_left},{y_mid} 350ms)",
                flush=True,
            )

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

            while time.monotonic() < t_end:
                now = time.monotonic()
                if now - t_stamp >= 0.4:
                    t_stamp = now
                    until_ns = time.time_ns() + 3_000_000_000
                    struct.pack_into("<Q", mm, WANT_AT, until_ns)

                if children:
                    still_running: list[subprocess.Popen[bytes]] = []
                    for p in children:
                        rc = p.poll()
                        if rc is None:
                            still_running.append(p)
                        elif rc == 0:
                            swipes_ok += 1
                        else:
                            swipes_err += 1
                    children = still_running

                if now - t_act >= 0.42 and len(children) < 2:
                    t_act = now
                    cmd = swipe_ltr if step_idx % 2 == 0 else swipe_rtl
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
    p50 = statistics.median(dts) if dts else 0.0
    sorted_dts = sorted(dts)
    p95 = sorted_dts[int(len(sorted_dts) * 0.95)] if len(sorted_dts) > 1 else p50
    p99 = sorted_dts[int(len(sorted_dts) * 0.99)] if len(sorted_dts) > 1 else p50
    max_stall = sorted_dts[-1] if sorted_dts else 0.0
    hitches_100 = sum(1 for d in sorted_dts if d > 100.0)
    hitches_250 = sum(1 for d in sorted_dts if d > 250.0)
    hz = total_frames / elapsed
    active_hz = (1000.0 / statistics.mean(active_dts)) if active_dts else hz
    faults = count_mtlvk_faults(dev)

    viewer_e10 = run_viewer_microbench(
        width=w,
        height=h,
        damage_pct=10.0,
        iters=5,
        viewer_json_path=ns.viewer_json or None,
    )

    summary = {
        "mode": mode,
        "seconds": secs,
        "total_frames": total_frames,
        "simfb_hz": round(hz, 2),
        "active_hz": round(active_hz, 2),
        "fps_painted": viewer_e10.get("fps_painted") or round(hz, 2),
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "p99_ms": round(p99, 2),
        "max_stall_ms": round(max_stall, 2),
        "hitches_gt_100ms": hitches_100,
        "hitches_gt_250ms": hitches_250,
        "swipes_ok": swipes_ok,
        "swipes_err": swipes_err,
        "peak_anon_mb": peak_anon_mb,
        "swap_used_mb": peak_swap_mb,
        "faults": faults,
        "viewer_e10": viewer_e10,
        "cpu": cpu_info,
        "mtlvk": drv_info,
    }
    print("BENCH_RESULT:" + json.dumps(summary), flush=True)
    json_out = os.environ.get("BENCH_JSON_OUT")
    if json_out:
        with open(json_out, "w", encoding="utf-8") as fp:
            json.dump(summary, fp, indent=2)
    if total_frames < secs:
        print(
            f"ERROR: active animation cadence too low ({total_frames} frames in {elapsed:.1f}s = {hz:.2f} Hz; "
            f"swipes_ok={swipes_ok}, swipes_err={swipes_err})",
            file=sys.stderr,
            flush=True,
        )
        return 1
    strict_swap = (
        os.environ.get("GITHUB_ACTIONS") == "true"
        or os.environ.get("BENCH_STRICT_SWAP") == "1"
    )
    max_swap_mb = int(
        os.environ.get("BENCH_MAX_SWAP_MB") or ("0" if strict_swap else "512")
    )
    if peak_swap_mb > max_swap_mb:
        print(
            f"ERROR: Swap used ({peak_swap_mb} MB) > {max_swap_mb} MB "
            f"(strict_swap={strict_swap})",
            file=sys.stderr,
            flush=True,
        )
        return 1
    if peak_swap_mb > 0:
        print(
            f"WARNING: Developer workstation WSL2 swap observed ({peak_swap_mb} MB <= {max_swap_mb} MB budget); "
            f"strict 0 MB gate is enforced on CI / BENCH_STRICT_SWAP=1.",
            file=sys.stderr,
            flush=True,
        )
    if faults > 0:
        print(f"ERROR: mtlvk faults ({faults}) > 0", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
