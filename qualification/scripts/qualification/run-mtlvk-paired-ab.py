#!/usr/bin/env python3
"""Run paired, unrecorded Compose graphics legs on one GitHub-hosted Ubuntu runner."""

import argparse
from collections import Counter
import csv
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import signal
import statistics
import struct
import subprocess
import time

from PIL import Image, ImageStat

from graphics_metrics import summary as cadence_summary


DEVICE = "mtlvk-paired"
BUNDLE = "org.ioslinuxqualification.compose"
RUNTIME_BUILD = "24B8117"
CLOCK_CSV = "graphics-compose-clock.csv"
NANOSECONDS = 1_000_000_000
BASELINE_OPTIONAL_COUNTERS = (
    "over_copies_imported_in", "over_copy_bytes_imported_in",
    "over_copies_imported_out", "over_copy_bytes_imported_out",
    "over_copy_in_elided", "stamp_query_calls", "stamp_pairs_attempted",
    "stamp_read_round_nanos",
)
COUNTERS = (
    "over_copies", "over_copy_bytes",
    "over_copies_imported", "over_copy_bytes_imported",
    *BASELINE_OPTIONAL_COUNTERS, "stamps_not_available", "gpu_end_to_handler_nanos",
)
OPTIONAL_DIAGNOSTIC_COUNTERS = (
    "pass_start_barriers", "blit_barriers", "other_barriers",
    "intra_cb_render_passes", "disjoint_intra_cb_render_passes",
)
ALL_COUNTERS = COUNTERS + OPTIONAL_DIAGNOSTIC_COUNTERS
MIN_LAUNCH_WARMUP_SECONDS = 25
RESOURCE_METRICS = (
    "host_busy_core_pct", "tracked_core_pct", "residual_core_pct",
    "compose_cpu_pct", "compose_rss_mib", "mtlvk_cpu_pct", "mtlvk_rss_mib", "host_cpu_busy_pct",
)
ACTIVE_METRICS = (
    "compose_clock_hz", "simfb_hz",
    "compose_frame_p50_ms", "compose_frame_p95_ms", "compose_frame_p99_ms",
    "unique_frames_sampled", "simfb_publications_observed", "simfb_unobserved_sequences",
    "bad_simfb_frames", "black_simfb_frames", "corrupt_simfb_frames",
    "dmesg_renderer_faults", "renderer_log_faults", "guest_crash_reports",
    *(f"{key}_{stat}" for key in RESOURCE_METRICS for stat in ("median", "peak")),
)
DERIVED_METRICS = (
    "imported_copy_in_bytes_per_simfb_frame",
    "stamp_query_calls_per_eligible_pair",
    "disjoint_intra_cb_render_pass_ratio",
)
KERNEL_FAULT = re.compile(
    r"segfault|out of memory|oom.kill|killed process|general protection|vk_error_device_lost|"
    r"(?:mtlvk|metalhostd|llvmpipe|lavapipe|vulkan|gpu|drm).{0,100}"
    r"(?:fault|hang|reset|timed out|device lost|trap|error|failed)", re.I,
)
RENDERER_FAULT = re.compile(
    r"panicked at|VK_ERROR_DEVICE_LOST|DEVICE LOST|vulkan driver fault|"
    r"mtlvk hang: .*?FAILED|mtlvk: no Vulkan device|segmentation fault", re.I,
)
# Colors of the alternating bars in ComposeGraphicsProbe.kt, stored in SIMFB's BGR order
# (both full brightness and dimmed behind the modal Filter sheet scrim).
CANVAS_PALETTES = (
    ((163, 81, 36), (155, 182, 48)),
    ((111, 55, 25), (105, 124, 33)),
)
# Complete list of per-leg benchmark/renderer environment knobs scrubbed before every Arm A/B leg
# so runner environment contamination can never leak across arms (Wave O2/P BUG-CI-1).
SCRUBBED_ENV_VARS = (
    "GITHUB_PATH",
    "LP_NUM_THREADS",
    "LP_NATIVE_VECTOR_WIDTH",
    "MTLVK_VRAM_TARGETS",
    "MTLVK_VRAM_MIN_PIXELS",
    "MTLVK_TIMING",
    "MTLVK_DRAW_STATS",
    "MTLVK_LOG_PASSES",
    "MTLVK_QUAD_DIAG",
    "SIMFB_RING",
    "SIMFB_RING_LINUX",
    "SIMFB_FILE_WRITE",
    "X86SIM_METAL",
    "X86SIM_OS_LOG",
    "X86SIM_DIRECT_VKMTL",
    "X86SIM_A64_PERFMAP",
    "X86SIM_VKMTL_PROBE_CAPS",
)


def scrub_leg_env(env: dict[str, str]) -> dict[str, str]:
    """Remove all per-leg benchmark/renderer overrides from `env` in place and return it."""
    for key in SCRUBBED_ENV_VARS:
        env.pop(key, None)
    return env


def check_direct_vkmtl_activation(direct_spec: str, peers: dict[str, dict]) -> list[str]:
    """Verify `X86SIM_DIRECT_VKMTL` activated on EVERY requested target process with >0 committed CBs.

    When `direct_spec` is e.g. `"backboardd,Qualification"` (AGENTS.md Rule 5 standard), BOTH
    `backboardd` AND `Qualification` must appear in `peers` with `cbs > 0`; activating only
    `backboardd` while `Qualification` silently fell back through `metalhostd` MUST fail loudly.
    """
    spec = (direct_spec or "none").strip()
    if spec in ("", "none", "0"):
        return []
    active_direct = [p for p in peers.values() if p.get("peer") != "metalhostd" and int(p.get("cbs", 0)) > 0]
    if spec == "all":
        if not active_direct:
            return [f"X86SIM_DIRECT_VKMTL=all never activated (peers={peers})"]
        return []
    required = [tok.strip() for tok in spec.split(",") if tok.strip()]
    if not required:
        return []
    active_names = {str(p.get("peer", "")) for p in active_direct}
    missing = [
        name for name in required
        if not any(peer == name or peer.endswith(f"/{name}") for peer in active_names)
    ]
    if missing:
        return [
            f"X86SIM_DIRECT_VKMTL={spec} missing active direct peer(s) {missing} with cbs>0 (peers={peers})"
        ]
    return []


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def command(args, *, timeout=60, env=None, log=None):
    result = subprocess.run(args, env=env, timeout=timeout, text=True, errors="replace",
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if log is not None:
        log.write_text(result.stdout)
        log.with_suffix(log.suffix + ".stderr").write_text(result.stderr)
    result.check_returncode()
    return result.stdout.strip()


def kernel_faults():
    return [line for line in command(["sudo", "-n", "dmesg"]).splitlines() if KERNEL_FAULT.search(line)]


def pids_by_comm(names):
    found = {}
    for comm in Path("/proc").glob("[0-9]*/comm"):
        try:
            name = comm.read_text().strip()
            if name in names:
                pid = int(comm.parent.name)
                if proc_fields(pid)[0] != "Z":
                    found.setdefault(name, []).append(pid)
        except (FileNotFoundError, ProcessLookupError, ValueError):
            continue
    return found


def start_perf_capture(folder, pids, seconds):
    perf_bin = shutil.which("perf")
    if not perf_bin:
        (folder / "perf-stderr.txt").write_text("perf binary not installed on runner\n")
        return None
    extra = pids_by_comm({"backboardd", "darlingserver", "iosurfaced", "metalhostd", "InputUI", "kbd", "runningboardd"})
    target_pids = sorted({
        pids["mtlvk"],
        pids["compose"],
        *(pid for group in extra.values() for pid in group),
    })
    capture_s = min(45, max(15, seconds - 10))
    perf_data = folder / "perf.data"
    stderr_path = folder / "perf-stderr.txt"
    cmd = [
        "sudo", "-n", perf_bin, "record",
        "-e", "cpu-clock", "-F", "99", "-g",
        "-p", ",".join(str(p) for p in target_pids),
        "-o", str(perf_data),
        "--", "sleep", str(capture_s),
    ]
    handle = stderr_path.open("w")
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=handle, text=True)
    except OSError as exc:
        handle.write(f"failed to start perf: {exc}\n")
        handle.close()
        return None
    return proc, handle, perf_bin, perf_data, target_pids


def finish_perf_capture(capture, folder):
    if capture is None:
        return
    proc, handle, perf_bin, perf_data, target_pids = capture
    try:
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
    finally:
        handle.close()
    if not perf_data.is_file() or perf_data.stat().st_size == 0:
        if perf_data.exists():
            try:
                perf_data.unlink()
            except OSError:
                subprocess.run(["sudo", "-n", "rm", "-f", "--", str(perf_data)], check=False, timeout=15)
        return
    try:
        report = subprocess.run(
            [
                "sudo", "-n", perf_bin, "report", "--stdio",
                "--no-children", "--percent-limit", "0.1",
                "-s", "comm,dso,symbol", "-i", str(perf_data),
            ],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, errors="replace", timeout=45, check=False,
        )
        header = f"# perf report (cpu-clock 99Hz) pids={target_pids} rc={report.returncode}\n"
        (folder / "perf-report.txt").write_text(header + report.stdout)
        if report.stderr:
            with (folder / "perf-stderr.txt").open("a") as err:
                err.write("\n--- perf report stderr ---\n" + report.stderr)
    except Exception as exc:
        with (folder / "perf-stderr.txt").open("a") as err:
            err.write(f"\nperf report failed: {exc}\n")
    finally:
        try:
            perf_data.unlink()
        except OSError:
            subprocess.run(["sudo", "-n", "rm", "-f", "--", str(perf_data)], check=False, timeout=15)


def renderer_pids():
    pids = []
    for comm in Path("/proc").glob("[0-9]*/comm"):
        try:
            if comm.read_text().strip() == "mtlvk" and proc_fields(int(comm.parent.name))[0] != "Z":
                pids.append(int(comm.parent.name))
        except (FileNotFoundError, ProcessLookupError):
            continue
    return pids


def proc_fields(pid):
    return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()


def process_sample(pid):
    stat = proc_fields(pid)
    if stat[0] == "Z":
        raise ValueError(f"Process {pid} became a zombie")
    return int(stat[19]), int(stat[11]) + int(stat[12]), int(stat[21])


def host_cpu_ticks():
    with Path("/proc/stat").open() as handle:
        fields = list(map(int, handle.readline().split()[1:9]))
    return sum(fields), fields[3] + fields[4]


def cpu_snapshot():
    # One stat read per thread group, including the observer and runner services.
    host = host_cpu_ticks()
    stamp = time.monotonic_ns()
    processes = {}
    skipped = 0
    for path in Path("/proc").iterdir():
        if not path.name.isdecimal():
            continue
        try:
            raw = (path / "stat").read_bytes()
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            skipped += 1
            continue
        prefix, _, fields = raw.rpartition(b")")
        comm = prefix.partition(b"(")[2].decode(errors="replace")
        fields = fields.split()
        processes[int(path.name)] = (int(fields[19]), int(fields[11]) + int(fields[12]),
                                     int(fields[21]), comm, fields[0])
    return host, stamp, processes, skipped


def cpu_interval(previous, current, pids, identities, hz, page_mib):
    (total0, idle0), start, before, _ = previous
    (total1, idle1), end, after, skipped = current
    elapsed_ns = end - start
    scale = (100 * NANOSECONDS / (hz * elapsed_ns)) if elapsed_ns > 0 and hz > 0 else 0.0
    total_delta = total1 - total0
    busy = total_delta - (idle1 - idle0)
    host_cpu_busy_pct = (100 * busy / total_delta) if total_delta > 0 else 0.0
    sample = {"host_cpu_busy_pct": host_cpu_busy_pct,
              "host_busy_core_pct": busy * scale, "interval_ns": elapsed_ns,
              "end_monotonic_ns": end, "unreadable_or_vanished": skipped}
    ranked = []
    tracked = 0
    for pid, (identity, ticks, _, comm, _) in after.items():
        old = before.get(pid)
        if old is None or old[0] != identity:
            continue
        delta = ticks - old[1]
        tracked += delta
        if delta:
            ranked.append((delta, pid, identity, comm))
    sample["tracked_core_pct"] = tracked * scale
    sample["residual_core_pct"] = (busy - tracked) * scale
    sample["top_processes"] = [
        {"pid": pid, "comm": comm, "start_ticks": identity, "cpu_pct": delta * scale}
        for delta, pid, identity, comm in sorted(ranked, reverse=True)[:20]
    ]
    for name, pid in pids.items():
        old, new = before.get(pid), after.get(pid)
        if (old is None or new is None or old[0] != identities[name] or new[0] != identities[name]
                or new[4] == b"Z" or new[1] < old[1]):
            raise ValueError(f"{name} process identity changed")
        sample[f"{name}_cpu_pct"] = (new[1] - old[1]) * scale
        sample[f"{name}_rss_mib"] = new[2] * page_mib
    return sample


def renderer_log(pid):
    # mtlvk's launcher sends both descriptor 1 and descriptor 2 to the per-device log.
    log = Path(os.readlink(f"/proc/{pid}/fd/2"))
    if not log.is_file() or not log.match("mtlvk*.log"):
        raise ValueError(f"mtlvk PID {pid} has no renderer log at {log}")
    return log


def request_counters(pid, log):
    offset = log.stat().st_size
    requested_at = time.monotonic_ns()
    os.kill(pid, signal.SIGUSR1)
    return offset, requested_at


def read_counters(log, request, evidence):
    # Each active connection prints the same device-wide cumulative counters.
    # Use the first complete dump after the signal and do not sum connection dumps.
    offset, requested_at = request
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        with log.open("rb") as handle:
            handle.seek(offset)
            lines = handle.read().decode(errors="replace").split("\n")[:-1]
        for line in lines:
            if "mtlvk metrics:" not in line:
                continue
            raw = line.partition("mtlvk metrics:")[2]
            values = {key: int(value) for key, value in re.findall(
                r'\b([a-z][a-z0-9_]*)"?\s*[:=]\s*([0-9]+)(?=\s*[,}]|\s*$|\s+[a-z_])', raw
            )}
            counters = {name: values.get(name) for name in ALL_COUNTERS}
            write_json(evidence, {"requested_monotonic_ns": requested_at,
                                  "observed_monotonic_ns": time.monotonic_ns(), "values": counters,
                                  "log_line": line})
            return counters
        time.sleep(.025)
    raise TimeoutError("No mtlvk metrics dump after SIGUSR1")


def screenshot(phone, folder, label):
    png = folder / f"{label}.png"
    phone("screenshot", str(png), timeout=25, log=folder / f"{label}-screenshot.log")
    with Image.open(png) as image:
        if image.format != "PNG":
            raise ValueError(f"{label} screenshot is not PNG")
        width, height = image.size
        crop = image.convert("RGB").crop((width // 20, height // 10, width * 19 // 20, height * 9 // 10))
        stat = ImageStat.Stat(crop.resize((96, 160)))
        if max(stat.stddev) < 3:
            raise ValueError(f"{label} screenshot content is nearly uniform")
        return {"width": width, "height": height, "rgb_stddev": stat.stddev}


def sampled_pixels(ring, base, width, height, stride, columns, rows, x_percent, y_percent):
    # Sample native pixels without copying multi-megabyte frames.
    xs = [4 * (width * (x_percent[0] * columns + (x_percent[1] - x_percent[0]) * i)
               // (100 * columns)) for i in range(columns)]
    for j in range(rows):
        y = height * (y_percent[0] * rows + (y_percent[1] - y_percent[0]) * j) // (100 * rows)
        offset = base + y * stride
        yield [ring[offset + x:offset + x + 3] for x in xs]


def canvas_signature(grid):
    # A row crossing the upper edge of the fixture's canvas contains regularly
    # alternating blue and green bars across the viewport (bright or sheet-dimmed).
    candidates = []
    for palette in CANVAS_PALETTES:
        for row_index, row in enumerate(grid):
            samples = [[], []]
            mask = set()
            for x, pixel in enumerate(row):
                for color_index, color in enumerate(palette):
                    if max(abs(value - target) for value, target in zip(pixel, color)) <= 24:
                        samples[color_index].append(pixel)
                        mask.add(x)
            if all(len(group) >= 16 for group in samples) and max(mask) - min(mask) >= .75 * len(row):
                candidates.append((len(mask), row_index, min(mask), max(mask), samples))
    if not candidates:
        return None
    _, y, left, right, samples = max(candidates, key=lambda candidate: candidate[0])
    return {"top_row_pct": 5 + 42 * y / len(grid),
            "left_pct": 100 * left / len(grid[0]), "right_pct": 100 * right / len(grid[0]),
            "bgr": [[statistics.median(values) for values in zip(*group)] for group in samples]}


def measure_active(ring_path, folder, seconds, pids, pid_identity, log):
    host_hz = os.sysconf("SC_CLK_TCK")
    page_mib = os.sysconf("SC_PAGE_SIZE") / (1024 * 1024)
    frames, witnesses, resources = [], [], []
    fingerprints = set()
    last_good_fingerprint, adjacent_transitions = None, 0
    dimensions = None
    with ring_path.open("r+b") as f, mmap.mmap(f.fileno(), 0) as ring, \
            (folder / "compositor-ring.csv").open("w") as output:
        magic, version, slots, slot_bytes = struct.unpack_from("<4sIII", ring)
        if magic != b"SFBR" or version != 3 or not 1 <= slots <= 4 or not slot_bytes:
            raise ValueError("Expected a SIMFB v3 ring")
        if len(ring) < 4096 + slots * slot_bytes:
            raise ValueError("Truncated SIMFB ring")
        inode = os.fstat(f.fileno()).st_ino
        writer = csv.writer(output)
        writer.writerow(("sequence", "publish_realtime_ns", "pixel_sha256", "pixel_fault"))
        baseline_sequence = previous_sequence = struct.unpack_from("<Q", ring, 32)[0]
        start_wall = time.time_ns()
        start_guest = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
        start = time.monotonic_ns()
        duration = seconds * NANOSECONDS
        end = start + duration
        previous = cpu_snapshot()
        next_stamp = next_canvas = start
        next_resources = start + NANOSECONDS
        last_schedule = start
        while (now := time.monotonic_ns()) < end:
            if now >= next_stamp:
                if ring_path.stat().st_ino != inode:
                    raise ValueError("SIMFB publisher replaced the frame ring")
                struct.pack_into("<Q", ring, 48, time.time_ns() + 3 * NANOSECONDS)
                next_stamp = now + NANOSECONDS
            published = struct.unpack_from("<Q", ring, 32)[0]
            if published < previous_sequence:
                raise ValueError("SIMFB sequence regressed")
            if published > previous_sequence:
                records = [(struct.unpack_from("<QQIIII", ring, 64 + index * 32), index)
                           for index in range(slots)]
                for record, index in sorted(records):
                    seq, wall, width, height, stride, _ = record
                    if not previous_sequence < seq <= published or wall >= start_wall + duration:
                        continue
                    if wall < start_wall:
                        baseline_sequence = previous_sequence = seq
                        continue
                    base = 4096 + index * slot_bytes
                    fault, fingerprint, signature = "", "", None
                    shape = width, height, stride
                    if not (width >= 160 and height >= 160 and stride >= 4 * width and
                            stride * height <= slot_bytes and (dimensions is None or dimensions == shape)):
                        fault = "invalid or changing frame dimensions"
                    else:
                        grid = sampled_pixels(ring, base, width, height, stride, 48, 24, (5, 95), (10, 90))
                        pixels = b"".join(pixel for row in grid for pixel in row)
                        fingerprint = hashlib.sha256(pixels).hexdigest()
                        peak = max(pixels)
                        if peak <= 16:
                            fault = "black"
                        elif all(max(channel) - min(channel) < 8 for channel in
                                 (pixels[offset::3] for offset in range(3))):
                            fault = "nearly uniform"
                        elif now >= next_canvas:
                            signature = canvas_signature(list(sampled_pixels(
                                ring, base, width, height, stride, 192, 48, (0, 100), (5, 47)
                            )))
                    if struct.unpack_from("<QQIIII", ring, 64 + index * 32) != record:
                        continue  # This slot was reused while being read.
                    previous_sequence = seq
                    if not fault:
                        dimensions = shape
                        fingerprints.add(fingerprint)
                        if fingerprint != last_good_fingerprint:
                            adjacent_transitions += 1
                            last_good_fingerprint = fingerprint
                        if signature:
                            witnesses.append(signature)
                        if now >= next_canvas:
                            next_canvas = now + NANOSECONDS // 2
                    frames.append((seq, wall, fault))
                    writer.writerow((seq, wall, fingerprint, fault))

            if now >= next_resources:
                current = cpu_snapshot()
                sample = cpu_interval(previous, current, pids, pid_identity, host_hz, page_mib)
                sample["elapsed_s"] = (current[1] - start) / NANOSECONDS
                resources.append(sample)
                previous = current
                next_resources += NANOSECONDS

            last_schedule += 3_000_000
            if last_schedule < now:
                last_schedule = now
            time.sleep(max(0, (min(last_schedule, end) - time.monotonic_ns()) / NANOSECONDS))
        if ring_path.stat().st_ino != inode:
            raise ValueError("SIMFB publisher replaced the frame ring")
        end_request = request_counters(pids["mtlvk"], log)
        final_sequence = struct.unpack_from("<Q", ring, 32)[0]
    write_json(folder / "resource-samples.json", resources)
    write_json(folder / "canvas-witnesses.json", witnesses)
    if not frames or len(resources) < seconds - 2:
        raise ValueError("SIMFB frames missing or insufficient process samples in the active window")
    # A tail publication after the deadline can enter the header before it is read.
    # Use the last in-window sequence to count publications and disclose observer gaps.
    published_count = frames[-1][0] - baseline_sequence
    if final_sequence < frames[-1][0]:
        raise ValueError("Final SIMFB sequence predates the active samples")
    faults = Counter(fault for _, _, fault in frames if fault)
    metrics = {"simfb_hz": published_count / seconds, "simfb_publications_observed": len(frames),
               "simfb_unobserved_sequences": published_count - len(frames),
               "unique_frames_sampled": len(fingerprints),
               "adjacent_visible_frames": adjacent_transitions,
               "adjacent_visible_fps": adjacent_transitions / seconds,
               "bad_simfb_frames": sum(faults.values()),
               "black_simfb_frames": faults["black"],
               "corrupt_simfb_frames": sum(faults.values()) - faults["black"]}
    for name in RESOURCE_METRICS:
        values = [sample[name] for sample in resources]
        metrics[f"{name}_median"] = statistics.median(values)
        metrics[f"{name}_peak"] = max(values)
    return metrics, {"width_height_stride": dimensions, "witnesses": len(witnesses),
                     "first_canvas_row_pct": min((w["top_row_pct"] for w in witnesses), default=None),
                     "left_pct": statistics.median([w["left_pct"] for w in witnesses]) if witnesses else None,
                     "right_pct": statistics.median([w["right_pct"] for w in witnesses]) if witnesses else None,
                     "bgr": [[statistics.median(w["bgr"][i][c] for w in witnesses) for c in range(3)]
                             for i in range(2)] if witnesses else None}, start_guest, end_request


def compose_clock(documents, folder, start, seconds):
    # The fixture flushes every 10 seconds. Wait for a batch covering the active
    # endpoint, then use only frame-clock samples inside the host boot-time window.
    end = start + seconds * NANOSECONDS
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        source = documents / f"{CLOCK_CSV}.partial"
        if not source.is_file():
            source = documents / CLOCK_CSV
        if not source.is_file():
            time.sleep(.25)
            continue
        data = source.read_text().splitlines(keepends=True)
        complete = [line for line in data if line.endswith("\n")]
        stamps = [int(row["frame_clock_ns"]) for row in csv.DictReader(complete)]
        if stamps and stamps[-1] >= end:
            (folder / CLOCK_CSV).write_text("".join(complete))
            if stamps[0] > start or any(b < a for a, b in zip(stamps, stamps[1:])):
                raise ValueError("Compose frame clock failed to cover the active window monotonically")
            within = [(t - start) / NANOSECONDS for t in stamps if start <= t < end]
            stats = cadence_summary(within)
            return {"compose_clock_hz": stats["average_events_per_second"],
                    **{f"compose_frame_p{p}_ms": stats[f"p{p}_ms"] for p in (50, 95, 99)}}
        time.sleep(.25)
    raise TimeoutError("Compose frame-clock batches did not cover the active endpoint")


def check_app(phone, folder, label):
    result = json.loads(phone("app-state", BUNDLE, "--json", timeout=25, log=folder / f"{label}-app-state.json"))
    app, = result["apps"]
    processes = app.get("processes", [])
    if not app["running"] or not processes or any(p.get("state") in {"background", "suspended"} for p in processes):
        raise ValueError(f"Compose did not remain running in the foreground ({label})")
    pid, = {int(process["host_pid"]) for process in processes if process.get("host_pid")}
    return pid


def preserve_diagnostics(folder, device_dir, cache, log, kernel_before, leg):
    logs = sorted(cache.glob(f"*{DEVICE}*.log"))
    for path in logs:
        if path.is_file():
            shutil.copyfile(path, folder / path.name)
    faults = []
    if log is not None and log.is_file():
        raw = log.read_text(errors="replace")
        (folder / "mtlvk.log").write_text(raw)
        (folder / "mtlvk-vulkan.txt").write_text("".join(
            line + "\n" for line in raw.splitlines() if re.search(r"mtlvk: (?:device |Vulkan driver )", line)
        ))
        faults = [line for line in raw.splitlines() if RENDERER_FAULT.search(line)]
        (folder / "mtlvk-faults.txt").write_text("\n".join(faults) + "\n")
    kernel = Counter(kernel_faults()) - Counter(kernel_before)
    (folder / "dmesg-faults.txt").write_text("".join(f"{line}\n" for line in kernel.elements()))

    reports = []
    direct_dirs = []
    if log is not None:
        direct_dirs.append(log.parent)
    if cache is not None and cache.is_dir():
        direct_dirs.extend(sorted(cache.glob("a64prefix-*/private/tmp")))
    if device_dir is not None:
        direct_dirs.extend([device_dir / "data/tmp", device_dir / "data/private/tmp", device_dir / "tmp"])
    for tmp_dir in direct_dirs:
        if tmp_dir.is_dir():
            for path in sorted(tmp_dir.glob("vkmtl-direct-*.log")):
                if path.is_file():
                    shutil.copyfile(path, folder / path.name)
    a64_dirs = []
    if cache is not None and cache.is_dir():
        a64_dirs.extend(sorted(cache.glob("a64prefix-*/private/var/tmp/x86sim-a64")))
    if device_dir is not None:
        a64_dirs.extend([
            device_dir / "a64prefix/private/var/tmp/x86sim-a64",
            device_dir / "data/private/var/tmp/x86sim-a64",
        ])
    for a64_dir in a64_dirs:
        if a64_dir.is_dir():
            for path in sorted(a64_dir.glob("Qualification.*.log")):
                if path.is_file():
                    data = path.read_bytes()
                    if len(data) > 2 * 1024 * 1024:
                        data = data[-2 * 1024 * 1024:]
                    (folder / f"a64-{path.name}").write_bytes(data)
    if device_dir is not None:
        for location in (device_dir / "data/Library/Logs", device_dir / "data/var/mobile/Library/Logs"):
            for name in ("CrashReporter", "DiagnosticReports"):
                for path in (location / name).rglob("*"):
                    if path.is_file() and path.suffix in (".ips", ".crash"):
                        reports.append(str(path.relative_to(device_dir)))
        (folder / "guest-crash-reports.txt").write_text("".join(f"{report}\n" for report in reports))
    counts = {"dmesg_renderer_faults": sum(kernel.values()), "renderer_log_faults": len(faults),
              "guest_crash_reports": len(reports)}
    leg["metrics"].update(counts)
    for name, count in counts.items():
        if count:
            leg["errors"].append(f"{name}: {count}")


def run_leg(args, fixture, image, folder, work, leg):
    data, cache, install = (work / name for name in ("data", "cache", "ci"))
    data.mkdir(parents=True)
    shared_runtimes = Path(os.environ["X86SIM_DATA"]) / "runtimes"
    (data / "runtimes").symlink_to(os.path.relpath(shared_runtimes, data), target_is_directory=True)
    env = dict(os.environ, X86SIM_DATA=str(data), X86SIM_CACHE=str(cache),
               X86SIM_CI_DIR=str(install), X86SIM_MAX_DEVICES="1", X86SIM_OCR="0",
               X86SIM_NO_AUTO_AOT="1", A64_BOOTWATCH="0",
               MESA_SHADER_CACHE_DIR=str(cache / "mesa"))
    scrub_leg_env(env)

    def sim(*argv, **options):
        return command([str(install / "bin/x86sim"), *argv], env=env, **options)

    def phone(*argv, **options):
        return sim("--phone", DEVICE, *argv, **options)

    if renderer_pids():
        raise ValueError("An mtlvk process was already running before the leg")
    kernel_before = kernel_faults()
    device_dir = data / "var" / f"device-a64-{DEVICE}"
    runtime_dir = Path(os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}"))
    ring_path = runtime_dir / f"x86sim-a64-{DEVICE}-simfb.ring"
    if ring_path.exists():
        raise ValueError("A stale SIMFB ring exists before the leg")
    log = None
    create_attempted = False
    try:
        command(["bash", str(args.installer), "install", str(image)], timeout=300, env=env,
                log=folder / "appimage-install.log")
        driver = leg["mesa_driver"]
        manifests = list((install / "appimage").rglob("lavapipe/lvp_icd.json") if driver == "bundled"
                         else Path("/usr/share/vulkan/icd.d").glob("lvp_icd*.json"))
        if len(manifests) != 1 or not manifests[0].is_file():
            raise ValueError(f"Expected one {driver} lavapipe manifest, found {manifests}")
        for key in ("VK_ICD_FILENAMES", "VK_ADD_DRIVER_FILES", "MESA_SHADER_CACHE_DISABLE",
                    "MESA_GLSL_CACHE_DISABLE", "MTLVK_LAVAPIPE_ICD"):
            env.pop(key, None)
        simfb_file_write = leg.get("simfb_file_write", "default")
        if simfb_file_write in ("0", "1"):
            env["SIMFB_FILE_WRITE"] = simfb_file_write
        lp_num_threads = leg.get("lp_num_threads", "default")
        if lp_num_threads in ("1", "2", "3", "4"):
            env["LP_NUM_THREADS"] = lp_num_threads
        lp_native_vector_width = leg.get("lp_native_vector_width", "default")
        if lp_native_vector_width in ("256", "512"):
            env["LP_NATIVE_VECTOR_WIDTH"] = lp_native_vector_width
        mtlvk_vram_targets = leg.get("mtlvk_vram_targets", "default")
        if mtlvk_vram_targets in ("0", "1"):
            env["MTLVK_VRAM_TARGETS"] = mtlvk_vram_targets
        mtlvk_vram_min_pixels = leg.get("mtlvk_vram_min_pixels", "default")
        if mtlvk_vram_min_pixels != "default":
            env["MTLVK_VRAM_MIN_PIXELS"] = mtlvk_vram_min_pixels
        mtlvk_diag = leg.get("mtlvk_diag", "none")
        if mtlvk_diag in ("draw-stats", "log-passes"):
            env["MTLVK_DRAW_STATS"] = "1"
        if mtlvk_diag == "log-passes":
            env["MTLVK_LOG_PASSES"] = "1"
        if mtlvk_diag == "quad-diag":
            env["MTLVK_QUAD_DIAG"] = "1"
        x86sim_metal = leg.get("x86sim_metal", "default")
        if x86sim_metal != "default":
            env["X86SIM_METAL"] = x86sim_metal
        x86sim_os_log = leg.get("x86sim_os_log", "default")
        if x86sim_os_log != "default":
            env["X86SIM_OS_LOG"] = x86sim_os_log
        direct_vkmtl = leg.get("direct_vkmtl", "none")
        if direct_vkmtl != "none":
            env["X86SIM_DIRECT_VKMTL"] = direct_vkmtl
        if args.perf_profile == "1":
            env["X86SIM_A64_PERFMAP"] = "1"
            if direct_vkmtl != "none":
                env["X86SIM_VKMTL_PROBE_CAPS"] = "1"
        system_aot_only = leg.get("system_aot_only", "none")
        features_preset = leg.get("features_preset", "default")
        fidelity = leg.get("fidelity", "fast")
        env["VK_DRIVER_FILES"] = str(manifests[0])
        env["MTLVK_PIPELINE_CACHE"] = str(cache / "mtlvk-pipelines")
        keys = ("VK_DRIVER_FILES", "MESA_SHADER_CACHE_DIR", "MTLVK_PIPELINE_CACHE")
        for key in keys[1:]:
            Path(env[key]).mkdir(parents=True, exist_ok=True)
        (folder / "mesa-selection.txt").write_text(
            f"mesa_driver={driver}\nboot_mode={args.boot_mode}\napp_aot={leg['app_aot']}\n"
            f"simfb_file_write={simfb_file_write}\nlp_num_threads={lp_num_threads}\n"
            f"lp_native_vector_width={lp_native_vector_width}\nmtlvk_vram_targets={mtlvk_vram_targets}\n"
            f"mtlvk_vram_min_pixels={mtlvk_vram_min_pixels}\n"
            f"x86sim_metal={x86sim_metal}\nsystem_aot_only={system_aot_only}\n"
            f"features_preset={features_preset}\nfidelity={fidelity}\n"
            f"MESA_SHADER_CACHE_DISABLE=unset\n"
            + "".join(f"{key}={env[key]}\n" for key in keys))
        create_attempted = True
        sim("device", "create", "--model", "iPhone 17 Pro", "--ios", RUNTIME_BUILD, DEVICE,
            timeout=180, log=folder / "create.log")
        if Path(sim("device", "path", DEVICE)).resolve() != device_dir.resolve():
            raise ValueError("Device state escaped the leg data directory")
        if args.perf_profile == "1":
            try:
                phone(
                    "translator", "set", "--program", "Qualification",
                    "PROFILE=1", "MSG_STATS=1", "DYLD_API_STATS=1", "DUMP_ARC_PROLOGUE=1",
                    "THUNK_HIST=mach_msg,kevent,psynch,ulock,objc,malloc,mmap,madvise,stat,open",
                    timeout=30, log=folder / "translator-conf.log",
                )
            except Exception as exc:
                (folder / "translator-conf-error.txt").write_text(f"{exc}\n")
        sim("fidelity", DEVICE, fidelity, log=folder / "fidelity.log")
        if features_preset in ("lean", "minimal"):
            sim("aot", "features", "preset", features_preset, "--device", str(device_dir),
                timeout=60, log=folder / "features-preset.log")
        if system_aot_only == "top16":
            top16 = (
                "UIKitCore,QuartzCore,CoreFoundation,Foundation,CoreGraphics,CoreText,"
                "Metal,MTLSimDriver,libobjc,libsystem_c,libsystem_malloc,libsystem_pthread,"
                "libdispatch,libswiftCore,backboardd"
            )
            aot_started = time.monotonic()
            aot_env = dict(env)
            aot_env.pop("X86SIM_NO_AUTO_AOT", None)
            command(
                [str(install / "bin/x86sim"), "aot", "--device", str(device_dir),
                 "build", "--workers", "4", "--only", top16],
                timeout=420, env=aot_env, log=folder / "system-aot-build.log",
            )
            leg["system_aot_seconds"] = round(time.monotonic() - aot_started, 3)
        sim("start", DEVICE, "--wait", "120", timeout=300, log=folder / "boot.log")
        phone("wait", "home", "600", timeout=620, log=folder / "home.log")
        limits = json.loads(sim("limits", "--json", log=folder / "limits.json"))
        if limits["usage"]["running"] != [DEVICE]:
            raise ValueError("Expected only the paired benchmark device to be running")
        app_aot = leg["app_aot"]
        install_env = dict(env, X86SIM_APP_AOT=app_aot)
        if app_aot == "1":
            install_env.pop("X86SIM_NO_AUTO_AOT", None)
        install_started = time.monotonic()
        command([str(install / "bin/x86sim"), "--phone", DEVICE, "install", str(fixture)],
                timeout=420 if app_aot == "1" else 180, env=install_env, log=folder / "fixture-install.log")
        leg["install_seconds"] = round(time.monotonic() - install_started, 3)

        if args.boot_mode == "warm":
            container = Path(phone("get_app_container", BUNDLE, "data")).resolve(strict=True)
            sim("stop", DEVICE, timeout=120, log=folder / "warm-stop.log")
            sim("start", DEVICE, "--wait", "120", timeout=300, log=folder / "warm-boot.log")
            phone("wait", "home", "600", timeout=620, log=folder / "warm-home.log")
            if Path(phone("get_app_container", BUNDLE, "data")).resolve(strict=True) != container:
                raise ValueError("Compose data container changed on warm boot")
            leg["warm_container_preserved"] = True

        launch_started = time.monotonic()
        phone("launch", "--terminate-running-process", "--env", "QUALIFICATION_GRAPHICS_MODE=compose",
              "--env", f"QUALIFICATION_GRAPHICS_SECONDS={args.seconds + 180}", BUNDLE,
              timeout=85, log=folder / "launch.log")
        documents = Path(phone("get_app_container", BUNDLE, "data")).resolve() / "Documents"
        if not documents.is_relative_to(device_dir.resolve()):
            raise ValueError("Compose container escaped the fresh device")
        warmup_end = time.monotonic() + 90
        clock = documents / f"{CLOCK_CSV}.partial"
        while not clock.is_file() or clock.stat().st_size < 50:
            if time.monotonic() >= warmup_end:
                raise TimeoutError("Initial Compose clock batch did not arrive")
            time.sleep(.25)
        # Ensure faster-booting arms settle past iOS's one-time ~15-20s kbd/InputUI/MTLCompilerServ
        # boot burst before t=0 so steady-state FPS comparisons are phase-aligned across arms.
        remaining_warmup = (launch_started + MIN_LAUNCH_WARMUP_SECONDS) - time.monotonic()
        if remaining_warmup > 0:
            time.sleep(remaining_warmup)
        app_pid = check_app(phone, folder, "start")
        renderer_pid, = renderer_pids()
        log = renderer_log(renderer_pid)
        banner = [line for line in log.read_text(errors="replace").splitlines()
                  if line.startswith("mtlvk: Vulkan driver ")]
        if not banner:
            raise ValueError("Missing loaded Vulkan driver banner")
        leg["loaded_driver"] = banner[-1]
        maps = Path(f"/proc/{renderer_pid}/maps").read_text(errors="replace").splitlines()
        libs = {Path(parts[5]).resolve() for line in maps if len(parts := line.split(None, 5)) == 6
                and Path(parts[5]).name.startswith("libvulkan_lvp.so")}
        with (folder / "mesa-selection.txt").open("a") as evidence:
            print(banner[-1], file=evidence)
            for lib in sorted(libs):
                print(f"mapped_driver={lib}", file=evidence)
        selected = Path(json.loads(manifests[0].read_text())["ICD"]["library_path"])
        if len(libs) != 1:
            raise ValueError(f"Expected one mapped lavapipe library, found {libs}")
        loaded, = libs
        if driver == "bundled" or selected.is_absolute():
            matches = loaded == (manifests[0].parent / selected).resolve()
        else:
            matches = loaded.is_relative_to(Path("/usr/lib")) and loaded.name == selected.name
        if not matches:
            raise ValueError(f"Mapped driver {loaded} differs from {manifests[0]} selection")
        pids = {"compose": app_pid, "mtlvk": renderer_pid}
        identities = {name: process_sample(pid)[0] for name, pid in pids.items()}
        leg["host_pids"] = pids
        leg["screenshots"]["start"] = screenshot(phone, folder, "start")
        before = read_counters(log, request_counters(renderer_pid, log), folder / "mtlvk-start.json")
        perf_capture = start_perf_capture(folder, pids, args.seconds) if args.perf_profile == "1" else None
        a64_profile_proc = None
        a64_profile_err = None
        if args.perf_profile == "1":
            try:
                a64_profile_err = (folder / "x86sim-profile-stderr.txt").open("w")
                a64_profile_proc = subprocess.Popen(
                    [
                        str(install / "bin/x86sim"), "profile", "--phone", DEVICE, BUNDLE,
                        "--secs", str(args.seconds), "--period-us", "1000",
                        "--format", "gecko", "--top", "60",
                        "--out", str(folder / "x86sim-profile-Qualification.gecko.json"),
                    ],
                    env=env, stdout=a64_profile_err, stderr=subprocess.STDOUT,
                )
            except Exception as exc:
                if a64_profile_err is not None:
                    a64_profile_err.write(f"x86sim profile spawn failed: {exc}\n")
                    a64_profile_err.close()
                    a64_profile_err = None
        try:
            metrics, geometry, start, end_request = measure_active(
                ring_path, folder, args.seconds, pids, identities, log
            )
        finally:
            if a64_profile_proc is not None:
                try:
                    a64_profile_proc.wait(timeout=75)
                except subprocess.TimeoutExpired:
                    a64_profile_proc.terminate()
                    try:
                        a64_profile_proc.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        a64_profile_proc.kill()
                        a64_profile_proc.wait(timeout=5)
                finally:
                    if a64_profile_err is not None:
                        a64_profile_err.close()
            finish_perf_capture(perf_capture, folder)
        leg["metrics"].update(metrics)
        leg["pixel_geometry"] = geometry
        for failed, message in (
            (metrics["bad_simfb_frames"], "Blank or malformed SIMFB frame observed"),
            (metrics["unique_frames_sampled"] < 10, "Fewer than 10 distinct sampled SIMFB frames"),
            (not geometry["witnesses"], "No Compose canvas-palette and geometry witness"),
        ):
            if failed:
                leg["errors"].append(message)
        leg["screenshots"]["end"] = screenshot(phone, folder, "end")
        after = read_counters(log, end_request, folder / "mtlvk-end.json")
        for key in COUNTERS:
            if (leg["arm"] == "A" and key in BASELINE_OPTIONAL_COUNTERS
                    and before[key] is None and after[key] is None):
                continue
            if before[key] is None or after[key] is None:
                leg["errors"].append(f"Missing mtlvk counter {key}")
            elif after[key] < before[key]:
                leg["errors"].append(f"mtlvk counter {key} regressed")
            else:
                leg["metrics"][key] = after[key] - before[key]
        for key in OPTIONAL_DIAGNOSTIC_COUNTERS:
            if before[key] is not None and after[key] is not None and after[key] >= before[key]:
                leg["metrics"][key] = after[key] - before[key]
        intra_passes = leg["metrics"].get("intra_cb_render_passes")
        disjoint_passes = leg["metrics"].get("disjoint_intra_cb_render_passes")
        if intra_passes and disjoint_passes is not None:
            leg["metrics"]["disjoint_intra_cb_render_pass_ratio"] = disjoint_passes / intra_passes
        copy_bytes = leg["metrics"].get("over_copy_bytes_imported_in")
        if copy_bytes is not None:
            leg["metrics"]["imported_copy_in_bytes_per_simfb_frame"] = copy_bytes / (metrics["simfb_hz"] * args.seconds)
        pairs = leg["metrics"].get("stamp_pairs_attempted")
        calls = leg["metrics"].get("stamp_query_calls")
        if pairs and calls is not None:
            leg["metrics"]["stamp_query_calls_per_eligible_pair"] = calls / pairs
        leg["metrics"].update(compose_clock(documents, folder, start, args.seconds))
        after_app = check_app(phone, folder, "survival")
        if (after_app != app_pid or renderer_pids() != [renderer_pid] or
                any(process_sample(pid)[0] != identities[name] for name, pid in pids.items())):
            leg["errors"].append("Compose or mtlvk restarted during the leg")
        peers = {}
        for line in log.read_text(errors="replace").splitlines():
            m = re.match(r"mtlvk stats: conn(\d+) pid (\d+) (\S+): (\d+) command buffers committed", line)
            if m:
                peers[f"conn{m.group(1)}"] = {"pid": int(m.group(2)), "peer": m.group(3), "cbs": int(m.group(4))}
        leg["mtlvk_peers"] = peers
        direct_spec = leg.get("direct_vkmtl") or "none"
        leg["errors"].extend(check_direct_vkmtl_activation(direct_spec, peers))
    except Exception as exc:
        leg["errors"].append(f"{type(exc).__name__}: {exc}")
    finally:
        try:
            if log is None:
                pids = renderer_pids()
                if len(pids) == 1:
                    log = renderer_log(pids[0])
        except (OSError, ValueError):
            pass  # Startup could have failed before the renderer opened its log.
        try:
            preserve_diagnostics(folder, device_dir if create_attempted else None, cache, log, kernel_before, leg)
        except Exception as exc:
            leg["errors"].append(f"Diagnostic capture: {exc}")
        try:
            if create_attempted and device_dir.exists():
                try:
                    sim("stop", DEVICE, timeout=90, log=folder / "stop.log")
                except (OSError, subprocess.SubprocessError) as exc:
                    print(f"Stop before delete reported {exc}", flush=True)
                try:
                    sim("device", "delete", DEVICE, "--stop", "--json", timeout=120, log=folder / "delete.json")
                except subprocess.CalledProcessError as exc:
                    # Exit 3 is expected when Darling's root-owned overlayfs .workdir remains; remove via sudo below.
                    if exc.returncode != 3 or device_dir.exists():
                        raise
            if device_dir.exists() or ring_path.exists() or renderer_pids():
                raise RuntimeError("Previous guest or renderer still exists")
            try:
                shutil.rmtree(work)
            except OSError:
                subprocess.run(["sudo", "-n", "rm", "-rf", "--one-file-system", "--", str(work)], check=True, timeout=60)
            if work.exists():
                raise RuntimeError(f"Leg workspace still exists after cleanup: {work}")
            leg["cleanup_passed"] = True
        except Exception as exc:
            leg["errors"].append(f"Guest cleanup: {exc}")


def compare_pixels(legs):
    pairs = []
    for a in (leg for leg in legs if leg["arm"] == "A"):
        for b in (leg for leg in legs if leg["arm"] == "B"):
            first, second = a.get("pixel_geometry", {}), b.get("pixel_geometry", {})
            errors = []
            same_fidelity = a.get("fidelity", "fast") == b.get("fidelity", "fast")
            if set(a["screenshots"]) != {"start", "end"} or set(b["screenshots"]) != {"start", "end"}:
                errors.append("Start or end screenshot unavailable")
            elif same_fidelity:
                sizes = {(s["width"], s["height"]) for leg in (a, b) for s in leg["screenshots"].values()}
                if len(sizes) != 1:
                    errors.append("Screenshot dimensions differ")
            else:
                for leg in (a, b):
                    sizes = {(s["width"], s["height"]) for s in leg["screenshots"].values()}
                    if len(sizes) != 1:
                        errors.append(f"Screenshot dimensions changed within leg {leg['index']}")
            if not first.get("witnesses") or not second.get("witnesses"):
                errors.append("Canvas geometry or color witness unavailable")
            else:
                if same_fidelity and first["width_height_stride"][:2] != second["width_height_stride"][:2]:
                    errors.append("SIMFB dimensions differ")
                for key, tolerance in (("first_canvas_row_pct", 8), ("left_pct", 5), ("right_pct", 5)):
                    if abs(first[key] - second[key]) > tolerance:
                        errors.append(f"Canvas {key} differs by more than {tolerance} percentage points")
                for left, right in zip(first["bgr"], second["bgr"]):
                    if max(abs(x - y) for x, y in zip(left, right)) > 20:
                        errors.append("Canvas palette differs by more than 20 RGB levels")
            pairs.append({"a_leg": a["index"], "b_leg": b["index"], "errors": errors})
    return pairs


def comparison(legs, order):
    comparisons = {}
    for key in DERIVED_METRICS + ACTIVE_METRICS + ALL_COUNTERS:
        means = {}
        for arm in "AB":
            values = [leg["metrics"].get(key) for leg in legs if leg["arm"] == arm]
            means[arm] = statistics.mean(values) if (
                len(values) == order.count(arm) and all(value is not None for value in values)
            ) else None
        a, b = means["A"], means["B"]
        comparisons[key] = {"arm_a": a, "arm_b": b, "b_minus_a": None if a is None or b is None else b - a}
    change = comparisons["imported_copy_in_bytes_per_simfb_frame"]["b_minus_a"]
    return comparisons, None if change is None else -change


def render_report(report, evidence):
    def fmt(value):
        return "—" if value is None else f"{value:,}" if isinstance(value, int) else f"{value:,.3f}"

    lines = ["### Paired mtlvk graphics benchmark", "",
             f"**{report['status'].upper()}** · {report['order']} · {report['seconds']} s per leg · {report['boot_mode']} boot",
             "", "| Metric | Arm A | Arm B | B − A |", "| --- | ---: | ---: | ---: |"]
    if host := report.get("host"):
        models = ", ".join(host["cpu_models"])
        lines[3:3] = ["", f"Runner CPU · {models} · {host['logical_cores']} logical CPUs."]
    for key, values in report["comparison"].items():
        lines.append(f"| `{key}` | {fmt(values['arm_a'])} | {fmt(values['arm_b'])} | {fmt(values['b_minus_a'])} |")
    lines.extend(["", f"**Imported copy-in bytes saved per SIMFB publication (A − B)** "
                       f"{fmt(report['imported_copy_in_bytes_saved_per_simfb_frame'])}.",
                  "", "Arm values are arithmetic means of equal-duration legs. Process CPU is percent of one "
                      "logical core. Unique frames are distinct sparse RGB fingerprints of observed publications. "
                      "Pixel checks cover the captured screenshots and observed SIMFB samples.",
                  "", "| Leg | Arm | Mesa | Pixels sampled / not observed | Canvas witnesses | Cleanup |",
                  "| ---: | --- | --- | ---: | ---: | --- |"])
    for leg in report["legs"]:
        m = leg["metrics"]
        lines.append(f"| {leg['index']} | {leg['arm']} | {leg['mesa_driver']} | {fmt(m.get('simfb_publications_observed'))} / "
                     f"{fmt(m.get('simfb_unobserved_sequences'))} | "
                     f"{fmt(leg.get('pixel_geometry', {}).get('witnesses'))} | "
                     f"{'Passed' if leg['cleanup_passed'] else 'Failed'} |")
    for arm, meta in report["arms"].items():
        lines.extend(["", f"Arm {arm} resolved to `{meta['resolved_ref']}`.", "",
                      f"AppImage SHA-256 `{meta['appimage_sha256']}`."])
    errors = report["errors"] + [f"Leg {leg['index']} ({leg['arm']}) · {error}"
                                 for leg in report["legs"] for error in leg["errors"]]
    if errors:
        lines.extend(["", "#### Findings", ""])
        lines.extend(f"- {error}" for error in errors)
    markdown = "\n".join(lines) + "\n"
    write_json(evidence / "paired-ab-summary.json", report)
    (evidence / "paired-ab-summary.md").write_text(markdown)
    if step_summary := os.getenv("GITHUB_STEP_SUMMARY"):
        with Path(step_summary).open("a") as handle:
            handle.write(markdown)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", required=True, type=Path)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--installer", required=True, type=Path)
    parser.add_argument("--seconds", required=True, type=int)
    parser.add_argument("--order", required=True, choices=("ABBA", "AB", "BA"))
    parser.add_argument("--mesa-driver", choices=("bundled", "system"), default="bundled")
    parser.add_argument("--arm-b-mesa-driver", choices=("same", "bundled", "system"), default="same")
    parser.add_argument("--boot-mode", choices=("cold", "warm"), default="cold")
    parser.add_argument("--app-aot", choices=("0", "1"), default="0")
    parser.add_argument("--arm-b-app-aot", choices=("same", "0", "1"), default="same")
    parser.add_argument("--simfb-file-write", choices=("default", "0", "1"), default="default")
    parser.add_argument("--arm-b-simfb-file-write", choices=("same", "default", "0", "1"), default="same")
    parser.add_argument("--lp-num-threads", choices=("default", "1", "2", "3", "4"), default="default")
    parser.add_argument("--arm-b-lp-num-threads", choices=("same", "default", "1", "2", "3", "4"), default="same")
    parser.add_argument("--lp-native-vector-width", choices=("default", "256", "512"), default="default")
    parser.add_argument("--arm-b-lp-native-vector-width", choices=("same", "default", "256", "512"), default="same")
    parser.add_argument("--mtlvk-vram-targets", choices=("default", "0", "1"), default="default")
    parser.add_argument("--arm-b-mtlvk-vram-targets", choices=("same", "default", "0", "1"), default="same")
    parser.add_argument("--mtlvk-vram-min-pixels", choices=("default", "200000"), default="default")
    parser.add_argument("--arm-b-mtlvk-vram-min-pixels", choices=("same", "default", "200000"), default="same")
    parser.add_argument("--x86sim-metal", choices=("default", "Qualification"), default="default")
    parser.add_argument("--arm-b-x86sim-metal", choices=("same", "default", "Qualification"), default="same")
    parser.add_argument("--system-aot-only", choices=("none", "top16"), default="none")
    parser.add_argument("--arm-b-system-aot-only", choices=("same", "none", "top16"), default="same")
    parser.add_argument("--features-preset", choices=("default", "lean", "minimal"), default="default")
    parser.add_argument("--arm-b-features-preset", choices=("same", "default", "lean", "minimal"), default="same")
    parser.add_argument("--fidelity", choices=("1x", "fast", "high"), default="fast")
    parser.add_argument("--arm-b-fidelity", choices=("same", "1x", "fast", "high"), default="same")
    parser.add_argument("--perf-profile", choices=("0", "1"), default="0")
    parser.add_argument("--mtlvk-diag", choices=("none", "draw-stats", "log-passes", "quad-diag"), default="none")
    parser.add_argument("--x86sim-os-log", choices=("default", "off", "none"), default="default")
    parser.add_argument("--arm-b-x86sim-os-log", choices=("same", "default", "off", "none"), default="same")
    parser.add_argument(
        "--arm-b-direct-vkmtl",
        choices=("none", "Qualification", "backboardd,Qualification", "all"),
        default="none",
    )
    args = parser.parse_args()
    if os.getenv("GITHUB_ACTIONS") != "true":
        parser.error("Run this entry point in GitHub Actions")
    if not 30 <= args.seconds <= 600 or (args.order == "ABBA" and args.seconds > 150):
        parser.error("Use 30–600 seconds for AB or BA, or 30–150 seconds for ABBA")

    evidence = args.evidence
    report = {"order": args.order, "seconds": args.seconds, "runtime_build": RUNTIME_BUILD,
              "boot_mode": args.boot_mode, "arms": {}, "legs": [], "errors": []}
    try:
        report["host"] = {
            "cpu_models": (evidence / "cpu-model.txt").read_text().splitlines(),
            "logical_cores": int((evidence / "logical-cores.txt").read_text()),
            "uname": (evidence / "uname.txt").read_text().strip(),
            "mesa": (evidence / "mesa.txt").read_text().strip(),
            "vulkan_summary": (evidence / "vulkan-summary.txt").read_text().strip(),
        }
        images = {}
        for arm in "AB":
            meta = report["arms"][arm] = json.loads((evidence / f"arm-{arm.lower()}.json").read_text())
            images[arm] = Path(os.environ["RUNNER_TEMP"]) / f"arm-{arm.lower()}" / meta["filename"]
        with (evidence / "fixture-sha256-check.txt").open("w") as checked:
            subprocess.run(["sha256sum", "--check", "app.sha256"], cwd=args.fixture, check=True,
                           timeout=60, stdout=checked, stderr=subprocess.STDOUT)
        subprocess.run(["tar", "-xf", "ComposeQualification.tar"], cwd=args.fixture, check=True, timeout=60)
        for name in ("app.sha256", "graphics-build-provenance.txt"):
            source = args.fixture / name
            if source.is_file():
                shutil.copyfile(source, evidence / name)
        fixture = args.fixture.resolve() / "Qualification.app"
        if not os.access(fixture / "Qualification", os.X_OK):
            raise ValueError("Compose qualification fixture executable is missing")
        for index, arm in enumerate(args.order, start=1):
            print(f"Running leg {index}/{len(args.order)} ({arm}) for {args.seconds}s", flush=True)
            folder = evidence / f"leg-{index:02d}-{arm}"
            folder.mkdir()
            work = Path(os.environ["X86SIM_DATA"]).parent / f"leg-{index:02d}"
            leg = {"index": index, "arm": arm, "metrics": {}, "screenshots": {},
                   "errors": [], "cleanup_passed": False}
            leg["mesa_driver"] = (args.arm_b_mesa_driver if arm == "B" and args.arm_b_mesa_driver != "same"
                                  else args.mesa_driver)
            leg["app_aot"] = (args.arm_b_app_aot if arm == "B" and args.arm_b_app_aot != "same"
                              else args.app_aot)
            leg["simfb_file_write"] = (
                args.arm_b_simfb_file_write
                if arm == "B" and args.arm_b_simfb_file_write != "same"
                else args.simfb_file_write
            )
            leg["lp_num_threads"] = (
                args.arm_b_lp_num_threads
                if arm == "B" and args.arm_b_lp_num_threads != "same"
                else args.lp_num_threads
            )
            leg["lp_native_vector_width"] = (
                args.arm_b_lp_native_vector_width
                if arm == "B" and args.arm_b_lp_native_vector_width != "same"
                else args.lp_native_vector_width
            )
            leg["mtlvk_vram_targets"] = (
                args.arm_b_mtlvk_vram_targets
                if arm == "B" and args.arm_b_mtlvk_vram_targets != "same"
                else args.mtlvk_vram_targets
            )
            leg["mtlvk_vram_min_pixels"] = (
                args.arm_b_mtlvk_vram_min_pixels
                if arm == "B" and args.arm_b_mtlvk_vram_min_pixels != "same"
                else args.mtlvk_vram_min_pixels
            )
            leg["x86sim_metal"] = (
                args.arm_b_x86sim_metal
                if arm == "B" and args.arm_b_x86sim_metal != "same"
                else args.x86sim_metal
            )
            leg["system_aot_only"] = (
                args.arm_b_system_aot_only
                if arm == "B" and args.arm_b_system_aot_only != "same"
                else args.system_aot_only
            )
            leg["features_preset"] = (
                args.arm_b_features_preset
                if arm == "B" and args.arm_b_features_preset != "same"
                else args.features_preset
            )
            leg["fidelity"] = (
                args.arm_b_fidelity
                if arm == "B" and args.arm_b_fidelity != "same"
                else args.fidelity
            )
            leg["mtlvk_diag"] = args.mtlvk_diag if arm == "B" else "none"
            leg["x86sim_os_log"] = (
                args.arm_b_x86sim_os_log
                if arm == "B" and args.arm_b_x86sim_os_log != "same"
                else args.x86sim_os_log
            )
            leg["direct_vkmtl"] = args.arm_b_direct_vkmtl if arm == "B" else "none"
            report["legs"].append(leg)
            run_leg(args, fixture, images[arm], folder, work, leg)
            write_json(folder / "leg-summary.json", leg)
            if not leg["cleanup_passed"]:
                report["errors"].append("Further legs were skipped because guest cleanup failed")
                break
    except Exception as exc:
        report["errors"].append(f"{type(exc).__name__}: {exc}")
    finally:
        report["pixel_comparisons"] = compare_pixels(report["legs"])
        for pair in report["pixel_comparisons"]:
            report["errors"].extend(f"Pixel comparison, legs {pair['a_leg']} and {pair['b_leg']} · {error}"
                                    for error in pair["errors"])
        report["comparison"], report["imported_copy_in_bytes_saved_per_simfb_frame"] = comparison(
            report["legs"], args.order
        )
        complete = len(report["legs"]) == len(args.order)
        report["status"] = "passed" if complete and not report["errors"] and all(
            not leg["errors"] and leg["cleanup_passed"] for leg in report["legs"]
        ) else "failed"
        render_report(report, evidence)
    return int(report["status"] != "passed")


def cancel(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, cancel)
    signal.signal(signal.SIGINT, cancel)
    raise SystemExit(main())
