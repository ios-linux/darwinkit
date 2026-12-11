"""Check three complete native accessibility series against a shared runner clock."""

import json
from pathlib import Path
from statistics import median
import struct
import sys


def require(valid, detail):
    if not valid:
        raise SystemExit(detail)


def oom_kills(path):
    events = dict(line.split() for line in path.read_text().splitlines())
    return int(events["oom_kill"])


def read_samples(root, device, start_unix):
    evidence = root / device
    samples = [json.loads(line) for line in (evidence / "uita-ios-idle-samples.jsonl").read_text().splitlines()]
    expected = list(range(30, 1801, 30))
    require([sample["scheduled_seconds"] for sample in samples] == expected,
            f"{device} did not record the complete 30-minute series")
    require(all(sample.get("native_count_1_visible") is True and "error_status" not in sample for sample in samples),
            f"{device} missed its original native UIKit state during the soak")
    require([sample["scheduled_unix"] for sample in samples] == [start_unix + tick for tick in expected],
            f"{device} diverged from the shared schedule")
    require(all(-0.2 <= sample["observation_started_unix"] - sample["scheduled_unix"] <= 10 for sample in samples),
            f"{device} observed outside the allowed schedule window")
    session = json.loads((evidence / "uita-x86sim-verification.json").read_text())
    require(session.get("device") == device and session.get("driver") == "ios_x86sim"
            and session.get("loopback_auth") == "verified", f"{device} did not confirm an authenticated native session")
    with (evidence / "uita-ios-idle-final.png").open("rb") as frame:
        header = frame.read(24)
    require(len(header) == 24 and header[:16] == b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR",
            f"{device} did not return a final PNG")
    width, height = struct.unpack(">II", header[16:24])
    require(width >= 300 and height >= 600, f"{device} reported an unexpected PNG size")
    return samples


def main():
    directory, start, *devices = sys.argv[1:]
    root = Path(directory)
    start_unix = int(start)
    require(len(devices) == len(set(devices)) == 3, "Expected three distinct device identities")
    exits = {name: int(code) for name, code in
             (line.split("\t") for line in (root / "native-session-exit.tsv").read_text().splitlines())}
    require(exits == dict.fromkeys(devices, 0), f"Not every native session passed: {exits}")
    samples = {device: read_samples(root, device, start_unix) for device in devices}
    ticks = list(zip(*samples.values()))
    max_start_spread = max(max(row["observation_started_unix"] for row in tick) -
                           min(row["observation_started_unix"] for row in tick) for tick in ticks)
    flat = [row for track in samples.values() for row in track]
    oom_delta = (oom_kills(root / "soak-finish-slice-memory-events.txt") -
                 oom_kills(root / "soak-start-slice-memory-events.txt"))
    require(oom_delta == 0, f"The device slice recorded {oom_delta} OOM kills during the trial")
    print(json.dumps({
        "devices": devices,
        "scheduled_seconds": 1800,
        "verified_native_observations": len(flat),
        "shared_ticks": len(ticks),
        "max_native_observation_start_spread_seconds": round(max_start_spread, 3),
        "median_native_observation_seconds_by_device": {
            device: median(row["observation_seconds"] for row in track) for device, track in samples.items()
        },
        "peak_device_slice_memory_bytes": max(row["device_slice_peak_bytes"] for row in flat),
        "peak_sampled_device_slice_swap_bytes": max(row["device_slice_swap_bytes"] for row in flat),
        "device_slice_oom_kills": oom_delta,
    }, indent=2))


if __name__ == "__main__":
    main()
