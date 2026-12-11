"""Verify a live room across the artifacts from two standard Ubuntu jobs."""

import json
from pathlib import Path
from statistics import median
import sys


def read(path):
    return json.loads(path.read_text())


def require(condition, detail):
    if not condition:
        raise SystemExit(detail)


def verify_png(path):
    with path.open("rb") as image:
        header = image.read(24)
    require(header.startswith(b"\x89PNG\r\n\x1a\n") and header[12:16] == b"IHDR",
            f"Missing native PNG header in {path}")


def main(root):
    runners = [root / f"x86sim-runtime-observations-{slot}" for slot in (1, 2)]
    server, peer = [runner / "overlay" for runner in runners]
    configuration = read(server / "ready.json")
    accepted = read(server / "host-order.json")
    require((server / "app-result.txt").read_text().strip() == "host passed rounds=15",
            "The host did not verify every expected frame")
    require(sorted(accepted) == list(range(1, 16)), "Wrong or duplicate rounds accepted by the host")
    require(all(read(folder / "distinct-standard-runners.json") is True for folder in (server, peer)),
            "The two jobs did not record distinct runner identities")
    verify_png(server / "host-device.png")

    names = {"qualification", "qualification-peer", "qualification-third"}
    containers = set()
    for runner in runners:
        prepare = runner / "three-colocated"
        running = read(prepare / "overlay-ready-limits.json")["usage"]["running"]
        require(set(running) == names, f"Unexpected simulator set {running}")
        paths = (prepare / "data-container-paths.sha256").read_text().splitlines()
        require(len(paths) == len(names) and not containers.intersection(paths),
                f"Runner app containers are not distinct in {runner}")
        containers.update(paths)
    require(len(containers) == 6, "Expected six isolated app containers")

    clients = [server / "qualification-peer", server / "qualification-third",
               peer / "qualification", peer / "qualification-peer", peer / "qualification-third"]
    starts, finishes, latencies = [], [], []
    for index, client in enumerate(clients):
        verify_png(client / "device.png")
        require((client / "app-result.txt").read_text().strip() == "join passed rounds=3",
                f"The client did not verify all three replies in {client}")
        samples = read(client / "exchanges.json")["samples"]
        first = index * 3 + 1
        require([sample["round"] for sample in samples] == list(range(first, first + 3)),
                f"The client returned the wrong round range in {client}")
        starts.append(samples[0]["started_unix_seconds"])
        finishes.append(samples[-1]["finished_unix_seconds"])
        latencies.extend(sample["connect_and_exchange_ms"] for sample in samples)
    overlap_ms = (min(finishes) - max(starts)) * 1000
    slot_switches = sum((left < 7) != (right < 7) for left, right in zip(accepted, accepted[1:]))
    require(overlap_ms > 0 and slot_switches >= 2,
            f"Expected concurrent exchanges across both host slots, observed {overlap_ms} ms and {slot_switches} switches")
    print(json.dumps({
        "transport": "TCP over a private WireGuard overlay between standard Ubuntu runners",
        "runners": 2,
        "devices": 6,
        "client_apps": 5,
        "native_screenshots": 6,
        "exact_round_trips": len(latencies),
        "isolated_app_containers": len(containers),
        "accepted_round_order": accepted,
        "host_slot_switches": slot_switches,
        "all_client_windows_overlap_ms": round(overlap_ms, 3),
        "connect_and_exchange_p50_ms": round(median(latencies), 3),
        "maximum_connect_and_exchange_ms": round(max(latencies), 3),
        "fixture_source_sha256": configuration["source_sha256"],
    }, indent=2))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
