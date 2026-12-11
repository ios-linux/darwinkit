"""Validate unpacked Actions artifacts for a complete Parlor qualification matrix."""
import argparse
import json
from pathlib import Path
import re
import runpy

from parlor_transport import MC_INTERFACE, PROTOCOL_ID, WG_INTERFACE

SUITE = runpy.run_path(str(Path(__file__).with_name("parlor-uita-suite.py")))
RANGES = SUITE["RANGES"]
TOPOLOGIES = ("same-runner", "cross-runner-wireguard")
COUNTS = (2, 3, 4, 6)


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def positive(value):
    return type(value) is int and value > 0


def validate_game(row, game, topology, count, binding):
    low, high = RANGES[game]
    check(row["roster"] == [low, high], "Incorrect roster declaration")
    if not low <= count <= high:
        check(row["status"] == "unsupported-roster" and row["runs"] == [], "Invalid roster exclusion")
        return
    check(row["status"] == "passed" and len(row["runs"]) == 2, "Missing two completed matches")
    for i, record in enumerate(row["runs"], 1):
        check(record["status"] == "passed" and record["session"] == i and record["game"] == game
              and record["topology"] == topology and record["devices"] == count
              and record["binding"] == binding, "Match identity or provenance mismatch")
        check(all(record.get(key) is True for key in (
            "away_marker_cleared", "peer_rejoined", "terminal_state_verified")), "Missing reconnect or outcome")
        check(record["admitted_seats"] == record["synchronized_seats"] == count, "Incomplete seat coverage")
        check(i == 1 or record.get("fresh_room_verified") is True, "Missing fresh second room")
        transport = record["transport"]
        cross = topology == TOPOLOGIES[1]
        check(transport["interface"] == (MC_INTERFACE if cross else "lo"), "Incorrect capture interface")
        check(transport.get("protocol") == PROTOCOL_ID, "Unexpected peer transport protocol")
        check(transport.get("handshake_v2_verified") is True, "Missing verified Noise-XX v2 handshake")
        fields = ["noise_v2_rx", "noise_v2_tx"]
        if cross:
            check(transport.get("wg_interface") == WG_INTERFACE, "Incorrect WireGuard interface")
            fields.extend(["wg_handshake", "wg_rx_bytes", "wg_tx_bytes"])
        check(all(positive(transport.get(key)) for key in fields), "Missing encrypted peer traffic")


def read(path):
    return json.loads(path.read_text())


def validate_journey(journey, topology, count, binding, game="all"):
    expected = set(RANGES) if game == "all" else {game}
    check(journey["topology"] == topology and journey["devices"] == journey["ready_seats"] == count
          and journey["source"] == SUITE["SOURCE"] and journey["uita"] == SUITE["UI_ACTIONS_PIN"]
          and set(journey["games"]) == expected, "Incomplete journey matrix")
    for name, row in journey["games"].items():
        validate_game(row, name, topology, count, binding)


def validate_cell(root, topology, count, common, sha):
    cell = root / f"{topology}-{count}"
    run = read(cell / "run.json")
    check(run["head_sha"] == sha and run["head_branch"] == "main"
          and run["path"] == ".github/workflows/parlor-multiplayer-qualify.yml"
          and run["event"] == "workflow_dispatch" and run["conclusion"] == "success",
          "Unexpected qualification workflow, revision or conclusion")
    binding = dict(common, github_sha=sha, github_run_id=str(run["id"]),
                   github_run_attempt=str(run["run_attempt"]))
    roles = ["solo"] if topology == TOPOLOGIES[0] else ["host", "peer"]
    for role in roles:
        directory = cell / f"parlor-{topology}-{count}-{role}-{run['run_attempt']}"
        report = read(directory / "runner.json")
        check(report["binding"] == binding and report["role"] == role and report["game"] == "all"
              and report["devices"] == count and report["topology"] == topology
              and report["status"] == "passed", "Runner identity or provenance mismatch")
        if role != "solo":
            check(report.get("separate_runner_verified") is True, "Missing runner separation")
        if role == "host":
            check(report.get("wireguard_control_recovered") is True, "Missing control recovery")
        if role != "peer":
            journey = read(directory / "journeys/report.json")
    validate_journey(journey, topology, count, binding)
    return {"status": "passed", "binding": binding, "games": journey["games"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("root", "expected", "out"):
        parser.add_argument(arg, type=Path)
    parser.add_argument("sha")
    args = parser.parse_args()
    expected = read(args.expected)
    patterns = {"producer_sha": "[0-9a-f]{40}", "producer_run_id": "[1-9][0-9]*",
                "parlor_app_sha256": "[0-9a-f]{64}", "appimage_sha256": "[0-9a-f]{64}",
                "ci_image": "ghcr[.]io/ios-linux/qualification-x86sim-ci@sha256:[0-9a-f]{64}"}
    cells = {}
    for topology in TOPOLOGIES:
        for count in COUNTS:
            key = f"{topology}-{count}"
            try:
                check(set(expected) == set(patterns) and all(re.fullmatch(p, expected[k])
                      for k, p in patterns.items()), "Invalid provenance pins")
                cells[key] = validate_cell(args.root, topology, count, expected, args.sha)
            except (ValueError, OSError, KeyError, TypeError) as error:
                cells[key] = {"status": "failed", "reason": str(error)}
    passed = all(cell["status"] == "passed" for cell in cells.values())
    args.out.write_text(json.dumps({"passed": passed, "cells": cells}, indent=2) + "\n")
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
