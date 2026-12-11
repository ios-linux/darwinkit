"""Measure fresh native observations through the same authenticated API."""

import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
from statistics import median
from time import monotonic, perf_counter_ns, sleep, time

from agent import ClientError


def label_present(record, label):
    if isinstance(record, dict):
        return any(label_present(value, label) for value in record.values())
    if isinstance(record, list):
        return any(label_present(item, label) for item in record)
    return record == label


def benchmark_loaded_label(observation, label):
    nodes = observation["result"]["nodes"]
    samples = []
    for _ in range(100):
        started = perf_counter_ns()
        target = next(node for node in nodes if node.get("label") == label)
        samples.append(perf_counter_ns() - started)
        if not target.get("bounds"):
            raise RuntimeError(f"The native record for {label!r} had no bounds")
    return {
        "loaded_tree_lookup": "Exact label scan in the native tree already returned to the client",
        "loaded_tree_lookup_node_count": len(nodes),
        "loaded_tree_lookup_samples": len(samples),
        "loaded_tree_lookup_p50_ms": round(median(samples) / 1_000_000, 6),
    }


def benchmark_observations(ui, expected_label):
    samples = []
    x86sim_stages = []
    wall_start = monotonic()
    for _ in range(15):
        request_start = monotonic()
        observed = ui.inspect(force_refresh=True)
        samples.append(monotonic() - request_start)
        if not label_present(observed, expected_label):
            raise RuntimeError(f"A fresh native observation missed {expected_label!r}")
        performance = observed.get("result", {}).get("performance", {})
        if performance.get("engine") == "x86sim_ax":
            x86sim_stages.append({
                "api_roundtrip_ms": round(samples[-1] * 1000, 2),
                "backend_total_ms": performance.get("total_ms"),
                "cli_and_parse_ms": performance.get("x86sim_cli_and_parse_ms"),
                "x86sim_reported_ms": performance.get("x86sim_reported_ms"),
            })
    elapsed = monotonic() - wall_start
    result = {
        "forced_observation_seconds": [round(sample, 4) for sample in samples],
        "median_forced_observation_seconds": round(median(samples), 4),
        "slowest_forced_observation_seconds": round(max(samples), 4),
        "verified_observations_per_second": round(len(samples) / elapsed, 3),
    }
    if x86sim_stages:
        result["x86sim_snapshot_stage_ms"] = x86sim_stages
    return result


def wait_for_concurrent_session(directory, marker):
    deadline = monotonic() + 300
    while monotonic() < deadline:
        if (directory / marker).is_file():
            return
        sleep(0.25)
    raise RuntimeError(f"The other native session never reached {marker}")


def require_app_owned_label(observation, bundle, label):
    if not any(node.get("owner_app") == bundle and node.get("label") == label and node.get("visible")
               for node in observation["result"]["nodes"]):
        raise RuntimeError(f"The expected app-owned native label {label!r} was absent")


def benchmark_screenshots(ui, evidence):
    with (evidence / "ui-test-actions-screenshot-timings.jsonl").open("w") as samples:
        for sample in range(1, 16):
            started = monotonic()
            capture = ui.action("screenshot.capture", {"bind_snapshot": False, "wait_stable_ms": 0})["result"]
            captured = monotonic()
            png = ui.client.fetch("/v2/screenshot/latest")
            transferred = monotonic()
            if len(png) < 24 or not png.startswith(b"\x89PNG\r\n\x1a\n"):
                raise RuntimeError("The screenshot transfer did not return a PNG")
            width, height = struct.unpack(">II", png[16:24])
            if ([width, height] != capture["viewport"] or len(png) != capture["bytes"]
                    or hashlib.sha256(png).hexdigest() != capture["sha256"]
                    or capture["frames_sampled"] != 1 or capture["timed_out"]):
                raise RuntimeError("The transferred screenshot did not match its capture metadata")
            samples.write(json.dumps({
                "sample": sample,
                "capture_server_ms": capture["elapsed_ms"],
                "capture_roundtrip_ms": round((captured - started) * 1000, 3),
                "png_transfer_roundtrip_ms": round((transferred - captured) * 1000, 3),
                "png_bytes": capture["bytes"],
                "png_sha256": capture["sha256"],
                "viewport": capture["viewport"],
            }) + "\n")
            samples.flush()
    (evidence / "ui-test-actions-screenshot-timing.png").write_bytes(png)


def verify_compose_counter(ui, bundle, evidence):
    def check_state(count, stage):
        expected = f"Compose reference {count}"
        deadline = monotonic() + 45
        while monotonic() < deadline:
            try:
                observation = ui.inspect(force_refresh=True)
            except ClientError as error:
                if error.status not in (503, 504):
                    raise
            else:
                result = observation.get("result") or {}
                if any(node.get("owner_app") == bundle and node.get("label") == expected and node.get("visible")
                       for node in result.get("nodes", [])):
                    (evidence / f"compose-{stage}.json").write_text(json.dumps(observation, indent=2) + "\n")
                    break
            sleep(0.5)
        else:
            raise RuntimeError(f"No visible native node named {expected!r} in {bundle}")

        screenshot = evidence / f"compose-{stage}.png"
        screenshot.write_bytes(ui.screenshot())
        result = subprocess.run([sys.executable, "scripts/qualification/compose-frame-check.py", str(screenshot), stage],
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        (evidence / f"compose-{stage}-pixels.txt").write_text(result.stdout)
        result.check_returncode()

    check_state(42, "before")
    started = monotonic()
    ui.click(selector={"label": "Compose reference 42"}, settle="off")
    response = monotonic()
    check_state(43, "after")
    checked = monotonic()
    timings = benchmark_observations(ui, "Compose reference 43")
    (evidence / "compose-pipeline-verification.json").write_text(json.dumps({
        "native_counter": [42, 43],
        "pixel_checks": ["before", "after"],
        "tap_response_seconds": round(response - started, 4),
        "tap_to_verified_tree_and_frame_seconds": round(checked - started, 4),
        **timings,
    }, indent=2) + "\n")


def native_counter_visible(observation, bundle):
    return any(node.get("owner_app") == bundle and node.get("label") == "Qualification count: 1"
               and node.get("visible") for node in observation["nodes"])


def wait_for_stable_native_state(bundle, evidence, observe):
    started = monotonic()
    deadline = started + 900
    earliest_start = started + 300
    maximum_observation_seconds = 5
    consecutive = 0
    with (evidence / "uita-ios-idle-preflight.jsonl").open("w") as samples:
        while monotonic() < deadline:
            observation_started = monotonic()
            record = {"matched": False}
            try:
                response = observe()
                result = response.get("result") if isinstance(response, dict) else None
                if isinstance(result, dict) and isinstance(result.get("nodes"), list):
                    record["matched"] = native_counter_visible(result, bundle)
                else:
                    record["error_code"] = "missing-native-node-list"
            except ClientError as error:
                record.update(error_code=error.code, error_status=error.status)
            now = monotonic()
            duration = now - observation_started
            load = os.getloadavg()[0]
            consecutive = consecutive + 1 if record["matched"] and duration <= maximum_observation_seconds else 0
            record.update(elapsed_seconds=round(now - started, 3),
                          observation_seconds=round(duration, 3),
                          host_load_1m=load, consecutive=consecutive,
                          maximum_observation_seconds=maximum_observation_seconds)
            samples.write(json.dumps(record) + "\n")
            samples.flush()
            if record.get("error_status") == 410:
                raise RuntimeError("The authenticated session ended during native stabilization")
            if consecutive >= 3 and earliest_start <= now <= deadline:
                return
            sleep(max(0, min(deadline, observation_started + 20) - now))
    raise RuntimeError("Three consecutive native counter observations did not stabilize within 900 seconds")


def benchmark_idle_state(ui, bundle, duration, evidence, observe, *, complete_series=False,
                         start_unix=None, cgroup=None):
    started = monotonic()
    if start_unix is not None:
        remaining = start_unix - time()
        if remaining <= 0:
            raise RuntimeError("The authenticated guest missed the common idle start")
        started += remaining
    failed = 0
    meminfo = Path("/proc/meminfo")
    with (evidence / "uita-ios-idle-samples.jsonl").open("w") as samples:
        for scheduled in range(30, duration + 1, 30):
            sleep(max(0, started + scheduled - monotonic()))
            observation_started = monotonic()
            measurement = {"scheduled_seconds": scheduled}
            if start_unix is not None:
                measurement["scheduled_unix"] = start_unix + scheduled
                measurement["observation_started_unix"] = time()
            if cgroup is not None:
                events = dict(line.split() for line in (cgroup / "memory.events").read_text().splitlines())
                cpu = dict(line.split() for line in (cgroup / "cpu.stat").read_text().splitlines())
                measurement.update(
                    device_slice_memory_bytes=int((cgroup / "memory.current").read_text()),
                    device_slice_peak_bytes=int((cgroup / "memory.peak").read_text()),
                    device_slice_swap_bytes=int((cgroup / "memory.swap.current").read_text()),
                    device_slice_oom_kills=int(events["oom_kill"]),
                    device_slice_cpu_usage_usec=int(cpu["usage_usec"]),
                )
            try:
                response = observe()
                observation = response.get("result") if isinstance(response, dict) else None
                if not isinstance(observation, dict) or not isinstance(observation.get("nodes"), list):
                    raise ClientError("Native observation returned no node list", status=200, payload=response)
            except ClientError as error:
                samples.write(json.dumps({
                    **measurement,
                    "elapsed_seconds": round(monotonic() - started, 3),
                    "observation_seconds": round(monotonic() - observation_started, 3),
                    "error_status": error.status,
                    "error_code": error.code or "missing-native-node-list",
                    "host_load_1m": os.getloadavg()[0],
                }) + "\n")
                samples.flush()
                if not complete_series:
                    raise
                failed += 1
                continue
            observed = native_counter_visible(observation, bundle)
            stages = observation.get("performance", {})
            memory = {}
            if meminfo.is_file():
                for line in meminfo.read_text().splitlines():
                    field, _, value = line.partition(":")
                    if field in ("MemAvailable", "SwapFree"):
                        memory[field] = int(value.split()[0])
            samples.write(json.dumps({
                **measurement,
                "elapsed_seconds": round(monotonic() - started, 3),
                "observation_seconds": round(monotonic() - observation_started, 3),
                "backend_total_ms": stages.get("total_ms"),
                "cli_and_parse_ms": stages.get("x86sim_cli_and_parse_ms"),
                "x86sim_reported_ms": stages.get("x86sim_reported_ms"),
                "native_count_1_visible": observed,
                "host_memory_available_kib": memory.get("MemAvailable"),
                "host_swap_free_kib": memory.get("SwapFree"),
                "host_load_1m": os.getloadavg()[0],
            }) + "\n")
            samples.flush()
            if not observed:
                (evidence / "uita-ios-idle-failure-tree.json").write_text(json.dumps(observation, indent=2) + "\n")
                if not complete_series:
                    raise AssertionError("The original native count did not persist during idle sampling")
                failed += 1
    if failed:
        raise AssertionError(f"{failed} scheduled native observations failed during idle sampling")
    (evidence / "uita-ios-idle-final.png").write_bytes(ui.screenshot())


def benchmark_taps(ui, observation, wait_for_count, output):
    nodes = observation["result"]["nodes"]
    centers = set()
    for node in nodes:
        if node.get("accessibility_id") == "qualification-increment" and node.get("visible"):
            bounds = node["bounds"]
            centers.add((round(bounds["x"] + bounds["width"] / 2),
                         round(bounds["y"] + bounds["height"] / 2)))
    (x, y), = centers
    point = {"x": x, "y": y}
    samples = []
    count = 1
    for _ in range(5):
        for method in ("selector", "coordinates"):
            started = monotonic()
            if method == "selector":
                response = ui.action("element.click", {"selector": {"label": "Increment"}, "settle": "off"})
                source = response["result"].get("source")
            else:
                ui.action("pointer.click", {**point, "settle": "off"})
                source = None
            responded = monotonic()
            count += 1
            wait_for_count(ui, count)
            samples.append({
                "method": method,
                "action_source": source,
                "observed_count": count,
                "response_seconds": round(responded - started, 6),
                "observed_state_seconds": round(monotonic() - started, 6),
            })
            output.write_text(json.dumps(samples, indent=2) + "\n")


def benchmark_warm_launches(ui, app, wait_for_count, output):
    samples = []
    for attempt in range(1, 6):
        before = ui.action("app.status", app)["result"]
        if not before["running"]:
            raise RuntimeError("The application stopped before the warm launch trial")
        ui.action("app.terminate", app, timeout=45)
        stopped_deadline = monotonic() + 10
        while ui.action("app.status", app)["result"]["running"]:
            if monotonic() >= stopped_deadline:
                raise RuntimeError("The application did not terminate")
            sleep(0.25)

        started = monotonic()
        ui.action("app.launch", app, timeout=45)
        returned = monotonic()
        wait_for_count(ui, 0)
        ready = monotonic()
        after = ui.action("app.status", app)["result"]
        previous_pids = set(before.get("process_ids") or [before.get("pid")]) - {None}
        current_pids = set(after.get("process_ids") or [after.get("pid")]) - {None}
        if not after["running"] or not previous_pids or not current_pids or previous_pids & current_pids:
            raise RuntimeError("The warm launch did not report a new application process")
        ui.click(selector={"label": "Increment"}, settle="off")
        wait_for_count(ui, 1)
        samples.append({
            "attempt": attempt,
            "previous_process_ids": sorted(previous_pids),
            "process_ids": sorted(current_pids),
            "launch_response_seconds": round(returned - started, 6),
            "native_ready_seconds": round(ready - started, 6),
            "verified_tap_seconds_from_launch": round(monotonic() - started, 6),
        })
        output.write_text(json.dumps(samples, indent=2) + "\n")
