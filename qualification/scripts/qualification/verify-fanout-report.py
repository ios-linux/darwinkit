"""Verify the native screenshots and timed actions from a completed fanout run."""

from datetime import datetime, timedelta
from hashlib import sha256
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys


source, destination = map(Path, sys.argv[1:])
repository = os.environ["GITHUB_REPOSITORY"]
source_run = os.environ["SOURCE_RUN"]
count = int(os.environ["DEVICE_COUNT"])


def api(suffix):
    endpoint = f"repos/{repository}/actions/runs/{source_run}{suffix}"
    return json.loads(subprocess.check_output(["gh", "api", endpoint], text=True))


def read_json(path):
    return json.loads(path.read_text())


def verify_counter(path, expected):
    snapshot = read_json(path)["result"]
    assert snapshot["performance"]["engine"] == "x86sim_ax", path
    assert any(node["owner_app"] == "org.ioslinuxqualification.reference" and node["visible"]
               and node["label"] == f"Qualification count: {expected}" for node in snapshot["nodes"]), path


workflow = api("")
assert workflow["path"] == ".github/workflows/linux-x86sim-runtime.yml" and workflow["conclusion"] == "success"
jobs = {job["name"]: job for job in api("/jobs?per_page=100")["jobs"]}
artifacts = {item["name"]: item for item in api("/artifacts?per_page=100")["artifacts"] if not item["expired"]}
records = []
release_times = set()
starts, tap_ends, ends, readiness = [], [], [], []

for slot in range(1, count + 1):
    ready_name = f"x86sim-fanout-ready-{slot}"
    runtime_name = f"x86sim-runtime-observations-{slot}"
    ready = read_json(source / ready_name / "fanout-ready.json")
    data = source / runtime_name
    job = jobs[f"runtime (runner {slot})"]
    assert job["conclusion"] == "success" and job["labels"] == ["ubuntu-24.04"], job["name"]
    assert ready["fixture_state"] == "native-ready" and ready["slot"] == slot, ready
    assert ready["runner_hash"] == sha256(str(job["runner_id"]).encode()).hexdigest(), ready
    verify_counter(data / "uita-ios-before.json", 0)
    verify_counter(data / "uita-ios-after.json", 1)
    assertion = read_json(data / "uita-x86sim-verification.json")
    assert assertion["loopback_auth"] == "verified" and assertion["outside_bundle"] == "denied", assertion

    screenshot = (data / "uita-ios-after.png").read_bytes()
    assert screenshot[:8] == b"\x89PNG\r\n\x1a\n" and screenshot[12:16] == b"IHDR", runtime_name
    width, height = struct.unpack(">II", screenshot[16:24])
    assert width > 0 and height > 0

    interval = read_json(data / "uita-fanout-interval.json")
    released = datetime.fromisoformat(interval["earliest_start_utc"])
    started = datetime.fromisoformat(interval["started_utc"])
    tap_end = started + timedelta(seconds=interval["tap_seconds"])
    finished = datetime.fromisoformat(interval["finished_utc"])
    assert released <= started < tap_end < finished, interval
    release_times.add(released)
    starts.append(started)
    tap_ends.append(tap_end)
    ends.append(finished)
    readiness.append(datetime.fromisoformat(ready["guest_ready_at"]))

    duration = (datetime.fromisoformat(job["completed_at"]) - datetime.fromisoformat(job["started_at"])).total_seconds()
    records.append({
        **ready,
        "job": job["html_url"],
        "job_occupancy_seconds": int(duration),
        "rounded_job_minutes": math.ceil(duration / 60),
        "readiness_artifact": f"{workflow['html_url']}/artifacts/{artifacts[ready_name]['id']}",
        "runtime_artifact": f"{workflow['html_url']}/artifacts/{artifacts[runtime_name]['id']}",
        "native_assertion": assertion,
        "screenshot": {"bytes": len(screenshot), "viewport": [width, height], "sha256": sha256(screenshot).hexdigest()},
        "interval": interval,
        "relaunch_attempts": read_json(data / "uita-fanout-recovery.json")
        if (data / "uita-fanout-recovery.json").is_file() else [],
    })

assert len({record["runner_hash"] for record in records}) == count
assert len({record["source_hash"] for record in records}) == 1
assert len(release_times) == 1
assert max(readiness) < min(release_times)
common_tap = (min(tap_ends) - max(starts)).total_seconds()
common_interaction = (min(ends) - max(starts)).total_seconds()
assert common_tap > 0 and common_interaction > 0
report = {
    "run": workflow["html_url"],
    "analysis_run": os.environ["GITHUB_RUN_ID"],
    "configuration": "Standard Ubuntu x86-64 with x86Sim software compositing and one iOS guest per runner",
    "qualification": "verified",
    "authenticated_native_interactions": count,
    "simultaneous_release_utc": min(release_times).isoformat(),
    "ready_spread_seconds": int((max(readiness) - min(readiness)).total_seconds()),
    "elapsed_to_last_job_completion_seconds": int((datetime.fromisoformat(max(
        job["completed_at"] for name, job in jobs.items() if name.startswith("runtime (runner ")
    )) - datetime.fromisoformat(workflow["created_at"])).total_seconds()),
    "runner_occupancy_seconds": sum(record["job_occupancy_seconds"] for record in records),
    "rounded_runner_minutes": sum(record["rounded_job_minutes"] for record in records),
    "common_tap_to_state_ms": round(common_tap * 1000, 3),
    "common_tap_and_screenshot_ms": round(common_interaction * 1000, 3),
    "samples": records,
}
destination.mkdir(parents=True, exist_ok=True)
(destination / "verified-fanout.json").write_text(json.dumps(report, indent=2) + "\n")
shutil.copyfile(source / f"x86sim-runtime-observations-{count}" / "uita-ios-after.png", destination / "last-slot.png")
print(json.dumps({name: value for name, value in report.items() if name != "samples"}, indent=2))
