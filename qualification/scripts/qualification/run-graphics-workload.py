"""Run matching synthetic graphics sessions on hosted Apple and x86Sim guests."""

import argparse
import csv
import ctypes
import json
import os
from pathlib import Path
import re
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import threading
import time

from graphics_metrics import assess_video, read_series, sample_ring, summary

BUNDLE = "org.ioslinuxqualification.compose"
MODES = ("compose", "swiftui", "uikit")


def call(command, **kwargs):
    return subprocess.check_output(command, text=True, timeout=kwargs.pop("timeout", 60), **kwargs).strip()


def stamp(log, event, **fields):
    log.write(json.dumps({"event": event, "host_monotonic_ns": time.monotonic_ns(), **fields}) + "\n")
    log.flush()


def host_cpu_clock():
    if sys.platform == "linux":
        def linux_ticks():
            with open("/proc/stat") as f:
                # user, nice, system, idle, iowait, irq, softirq, steal.
                # Guest counters are already included in user and nice.
                ticks = [int(v) for v in f.readline().split()[1:9]]
            return sum(ticks), ticks[3] + ticks[4]
        return linux_ticks

    library = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    library.mach_host_self.restype = ctypes.c_uint
    library.host_statistics.argtypes = [
        ctypes.c_uint, ctypes.c_int, ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_uint)]
    library.host_statistics.restype = ctypes.c_int
    host = library.mach_host_self()

    def apple_ticks():
        # HOST_CPU_LOAD_INFO returns user, system, idle and nice.
        ticks = (ctypes.c_uint * 4)()
        size = ctypes.c_uint(len(ticks))
        status = library.host_statistics(host, 3, ctypes.cast(ticks, ctypes.POINTER(ctypes.c_int)), ctypes.byref(size))
        if status != 0 or size.value != 4:
            raise OSError(f"host_statistics HOST_CPU_LOAD_INFO: {status}, size {size.value}")
        return sum(ticks), ticks[2]
    return apple_ticks


def sample_resources(dest, stop):
    with dest.open("w") as out:
        w = csv.writer(out)
        w.writerow(["host_monotonic_ns", "load_1m", "cpu_pct_reported_sum", "rss_kib_sum", "matching_processes",
                    "host_cpu_busy_pct", "x86sim_slice_memory_kib"])
        cpu = host_cpu_clock()
        previous = cpu()
        uid = os.getuid()
        slice_memory = Path(f"/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/x86sim.slice/memory.current")
        while not stop.is_set():
            try:
                entries = call(["ps", "-A", "-o", "pcpu=,rss=,comm="], timeout=8)
            except subprocess.TimeoutExpired:
                entries = None
            processes = []
            for line in (entries or "").splitlines():
                fields = line.split(None, 2)
                if len(fields) == 3 and re.search(r"Qualification|backboardd|mtlvk|ffmpeg|simctl|darling|Simulator", fields[2]):
                    try:
                        processes.append((float(fields[0]), int(fields[1])))
                    except ValueError:
                        continue
            current = cpu()
            total = current[0] - previous[0]
            idle = current[1] - previous[1]
            host_busy = 100 * (1 - idle / total) if total > 0 and 0 <= idle <= total else ""
            previous = current
            process_values = (sum(p[0] for p in processes), sum(p[1] for p in processes), len(processes)) if entries is not None else ("", "", "")
            memory_kib = ""
            if slice_memory.is_file():
                memory_kib = int(slice_memory.read_text()) / 1024
            w.writerow([time.monotonic_ns(), os.getloadavg()[0], *process_values, host_busy, memory_kib])
            out.flush()
            stop.wait(2)


def trial(args, mode, recorded, encode_rate=60):
    name = "baseline" if not recorded else "video" if encode_rate == 60 else "video-30"
    folder = args.evidence / f"{mode}-{name}"
    folder.mkdir(exist_ok=True)
    linux = args.host == "ubuntu"
    sim = ["x86sim", "--phone", args.device] if linux else ["xcrun", "simctl"]
    file_command = sim + (["get_app_container", BUNDLE, "data"] if linux else
                          ["get_app_container", args.device, BUNDLE, "data"])
    data = Path(call(file_command)) / "Documents"
    data.mkdir(exist_ok=True)
    for old in data.glob("graphics-*.csv"):
        old.unlink()
    stop = threading.Event()
    threads = [threading.Thread(target=sample_resources, args=(folder / "host-samples.csv", stop), daemon=True)]
    if linux:
        threads.append(threading.Thread(target=sample_ring, args=(args.ring, folder / "compositor-ring.csv", stop), daemon=True))
    for t in threads:
        t.start()

    recorder = None
    record_log = None
    missing = []
    try:
        with (folder / "events.jsonl").open("w") as events:
            if recorded:
                video = str(folder / "usage.mp4")
                record_cmd = (["x86sim", "ctl", "simctl", "io", "recordVideo", "--codec", "h264",
                               "--secs", "205", "--fps", str(encode_rate), video] if linux else
                              sim + ["io", args.device, "recordVideo", "--codec=h264", video])
                env = dict(os.environ)
                if linux:
                    env["SIMFB_RING_LINUX"] = str(args.ring)
                    if os.environ.get("QUALIFICATION_RECORDER_PATH"):
                        env["PATH"] = os.environ["QUALIFICATION_RECORDER_PATH"]
                record_log = (folder / "recorder.log").open("w")
                recorder = subprocess.Popen(record_cmd, env=env, stdout=record_log,
                                            stderr=subprocess.STDOUT, start_new_session=True)
                stamp(events, "recorder-started")
                time.sleep(3)
                if recorder.poll() is not None:
                    raise RuntimeError("Recorder exited before the workload")
            child_env = dict(os.environ, SIMCTL_CHILD_QUALIFICATION_GRAPHICS_MODE=mode)
            cmd = sim + (["launch", "--terminate-running-process", "--env", f"QUALIFICATION_GRAPHICS_MODE={mode}", BUNDLE] if linux
                         else ["launch", "--terminate-running-process", args.device, BUNDLE])
            stamp(events, "launch-request")
            (folder / "launch.log").write_text(call(cmd, timeout=40, env=child_env) + "\n")
            stamp(events, "launch-returned")
            required = {"graphics-display-link.csv"}
            if mode == "compose":
                required.update(("graphics-compose-clock.csv", "graphics-compose-animations.csv"))
            deadline = time.monotonic() + 185
            while time.monotonic() < deadline and not all((data / name).is_file() for name in required):
                if recorder and recorder.poll() is not None:
                    raise RuntimeError("Recorder exited before the app exported its timings")
                time.sleep(.5)
            for name in sorted(required):
                if (data / name).is_file():
                    shutil.copyfile(data / name, folder / name)
                else:
                    missing.append(name)
            stamp(events, "app-timings-collected")
    finally:
        stop.set()
        for t in threads:
            t.join(12)
        if recorder and recorder.poll() is None:
            try:
                os.killpg(recorder.pid, signal.SIGINT)
                recorder.wait(timeout=18)
            except subprocess.TimeoutExpired:
                os.killpg(recorder.pid, signal.SIGTERM)
                recorder.wait(timeout=8)
        if record_log:
            record_log.close()

    measurements = {"mode": mode, "recorded": recorded, "host": args.host, "missing_app_exports": missing}
    if "graphics-display-link.csv" not in missing:
        measurements["display_link_callback_cadence"] = summary(
            read_series(folder / "graphics-display-link.csv", "callback_uptime_s"), callback_reference=True)
    for key in ("cpu_pct_reported_sum", "rss_kib_sum", "load_1m", "host_cpu_busy_pct", "x86sim_slice_memory_kib"):
        resources = read_series(folder / "host-samples.csv", key)
        if resources:
            measurements.setdefault("host_process_samples", {})[key] = {
                "count": len(resources), "median": statistics.median(resources), "max": max(resources)}
    with (folder / "events.jsonl").open() as events:
        wall = {r["event"]: r["host_monotonic_ns"] for r in map(json.loads, events)}
    measurements["host_launch_request_to_metric_export_seconds"] = (
        wall["app-timings-collected"] - wall["launch-request"]) / 1e9
    if mode == "compose" and "graphics-compose-clock.csv" not in missing:
        measurements["compose_frame_clock"] = summary(read_series(folder / "graphics-compose-clock.csv", "frame_clock_ns", 1e9))
    if mode == "compose" and "graphics-compose-animations.csv" not in missing:
        anim_by_target = {}
        with (folder / "graphics-compose-animations.csv").open() as f:
            for row in csv.DictReader(f):
                try:
                    target_ms = int(float(row.get("requested_ms") or row["intended_ms"]))
                    actual_ms = float(row.get("elapsed_ms") or row["actual_ms"])
                except (KeyError, TypeError, ValueError):
                    continue
                anim_by_target.setdefault(target_ms, []).append(actual_ms)
        if anim_by_target:
            anim_summary = {}
            for target_ms, values in sorted(anim_by_target.items()):
                ordered = sorted(values)
                anim_summary[str(target_ms)] = {
                    "count": len(ordered),
                    "median_ms": statistics.median(ordered),
                    "min_ms": ordered[0],
                    "max_ms": ordered[-1],
                    "p95_ms": ordered[max(0, int(0.95 * len(ordered) + 0.999999) - 1)],
                    "median_error_ms": round(statistics.median(ordered) - target_ms, 2),
                }
            measurements["compose_animations"] = anim_summary
    if linux:
        with (folder / "compositor-ring.csv").open() as f:
            ring = list(csv.DictReader(f))
        measurements["compositor_ring_observed_count"] = len(ring)
        try:
            measurements["compositor_ring_publications"] = summary([int(row["publish_realtime_ns"]) / 1e9 for row in ring])
        except ValueError as error:
            measurements["compositor_timing_error"] = str(error)
        if ring:
            measurements["ring_sequences_missed_by_observer"] = sum(
                max(0, int(b["sequence"]) - int(a["sequence"]) - 1) for a, b in zip(ring, ring[1:]))
            measurements["compositor_count_deltas"] = {
                key: int(ring[-1][key]) - int(ring[0][key]) for key in ("submits", "superseded", "watchdog_copies", "copied")}
    destination = folder / "summary.json"
    if recorded:
        video = folder / "usage.mp4"
        try:
            if linux or all(shutil.which(binary) for binary in ("ffmpeg", "ffprobe")):
                measurements["video"] = assess_video(video, folder)
            elif video.stat().st_size > 0:
                measurements["video_assessment_pending"] = "Run the hosted Ubuntu video verifier."
            else:
                raise RuntimeError("Native recording produced an empty movie")
        except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
            measurements["video_error"] = str(error)
            destination.write_text(json.dumps(measurements, indent=2) + "\n")
            raise
    destination.write_text(json.dumps(measurements, indent=2) + "\n")
    if missing:
        raise RuntimeError(f"The app did not export: {', '.join(missing)}")
    print(f"{mode} {name}: {measurements['display_link_callback_cadence']['samples']} display-link callbacks", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("host", choices=["ubuntu", "macos"])
    parser.add_argument("device")
    parser.add_argument("evidence", type=Path)
    parser.add_argument("--ring", type=Path)
    parser.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    parser.add_argument("--recording", choices=["both", "off", "only"], default="both")
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=True)
    if args.host == "ubuntu":
        with args.ring.open("rb") as f:
            magic, version, slots = struct.unpack("<4sII", f.read(12))
        (args.evidence / "compositor-protocol.json").write_text(json.dumps({
            "magic": magic.decode("ascii", errors="replace"), "version": version, "slots": slots
        }, indent=2) + "\n")
        if magic != b"SFBR" or version != 3 or not 1 <= slots <= 4:
            raise RuntimeError(f"Unsupported SIMFB header {magic!r}, version {version}, {slots} slots")
    errors = []
    retries = []
    recording_modes = (False,) if args.recording == "off" else (True,) if args.recording == "only" else (True, False)
    for mode in args.modes:
        for recorded in recording_modes:
            try:
                trial(args, mode, recorded)
            except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
                print(f"{mode} recorded={recorded}: {error}", flush=True)
                if args.host == "ubuntu" and recorded:
                    retries.append(f"{mode} 60 fps setting failed: {error}")
                    try:
                        trial(args, mode, True, encode_rate=30)
                        continue
                    except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as retry_error:
                        print(f"{mode} 30 fps fallback: {retry_error}", flush=True)
                        errors.append(f"{mode} 30 fps fallback: {retry_error}")
                errors.append(f"{mode} recorded={recorded}: {error}")
    (args.evidence / "recording-retries.json").write_text(json.dumps(retries, indent=2) + "\n")
    (args.evidence / "errors.json").write_text(json.dumps(errors, indent=2) + "\n")
    if errors:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
