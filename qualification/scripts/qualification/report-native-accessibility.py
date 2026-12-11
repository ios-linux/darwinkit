"""Score fixture-defined UIKit controls in captured standard-runner evidence."""

from collections import Counter
import csv
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


APP = "org.ioslinuxqualification.reference"
COHORTS = (
    ("ubuntu-background", 47401253278, 15878906717, "x86sim-runtime-observations"),
    ("macos-background", 47406371300, 15880406858, "macos-xcode-27-matched"),
    ("ubuntu-iphone", 47417637366, 15886655772, "x86sim-runtime-observations"),
    ("ubuntu-ipad", 47415294006, 15885387916, "x86sim-runtime-observations"),
)
BOUNDS = ("x", "y", "width", "height")


def read(path):
    return json.loads(path.read_text())


def normalize(snapshot):
    if "elements" in snapshot:
        if snapshot["schema"] != 1 or snapshot["front"][0] != APP:
            raise ValueError("Unexpected raw x86Sim snapshot contract")
        nodes = [{
            "owner_app": node.get("app"), "accessibility_id": node.get("id"),
            "role": node["role"], "label": node.get("label"),
            "bounds": dict(zip(BOUNDS, node["frame"])),
            "visible": not (node.get("covered") or node.get("offscreen")),
            "enabled": node.get("enabled", True),
        } for node in snapshot["elements"] if not node.get("ocr")]
        return "x86sim native snapshot", snapshot["screen"][0], nodes
    if snapshot["ok"] is not True:
        raise ValueError("Unsuccessful authenticated native snapshot")
    result = snapshot["result"]
    engine = result["performance"]["engine"]
    if engine not in {"x86sim_ax", "axe_oneshot"} or result.get("truncated"):
        raise ValueError(f"Unexpected authenticated native snapshot contract: {engine}")
    app_widths = {
        node["bounds"]["width"] for node in result["nodes"]
        if node.get("owner_app") == APP and node["role"] == "application"
    }
    return engine, next(iter(app_widths)) if len(app_widths) == 1 else None, result["nodes"]


def measure(path, count, background):
    engine, viewport_width, nodes = normalize(read(path))
    expected = {
        "qualification-count": ("text", f"Qualification count: {count}", (28, 120, 280, 56)),
        "qualification-increment": ("button", "Increment", (24, 200, 190, 60)),
    }
    if background:
        expected["qualification-background"] = (
            "text", "Background work resumed", (28, 308, viewport_width - 56, 48),
        )
    owned = [node for node in nodes if node.get("owner_app") == APP]
    identified = [node for node in owned if node.get("accessibility_id")]
    counts = Counter(node["accessibility_id"] for node in identified)
    exact = set()
    per_id = {}
    for identifier, (role, label, bounds) in expected.items():
        matches = [node for node in identified if node["accessibility_id"] == identifier]
        if len(matches) != 1:
            continue
        node, = matches
        measurements = dict(
            role=node["role"] == role,
            label=node.get("label") == label,
            bounds=tuple(node["bounds"][key] for key in BOUNDS) == bounds,
            visible=node.get("visible") is True,
            enabled=node.get("enabled", True) is True,
        )
        if all(measurements.values()):
            exact.add(identifier)
        per_id[identifier] = measurements
    return {
        "native_engine": engine, "native_nodes": len(nodes), "app_owned_nodes": len(owned),
        "expected_identified_nodes": len(expected), "observed_identified_nodes": len(identified),
        "exact_nodes": len(exact), "missing_ids": sorted(expected.keys() - counts.keys()),
        "duplicate_ids": sorted(identifier for identifier, amount in counts.items() if amount > 1),
        "unexpected_ids": sorted(counts.keys() - expected.keys()), "per_id_exactness": per_id,
        "visible_enabled_identified_buttons": sum(
            node["role"] == "button" and node.get("visible") is True and node.get("enabled", True) is True
            for node in identified
        ),
        "precision": len(exact) / len(identified) if identified else 0,
        "recall": len(exact) / len(expected),
    }


def main():
    evidence = Path(sys.argv[1])
    evidence.mkdir(parents=True, exist_ok=True)
    repository = os.environ["GITHUB_REPOSITORY"]
    observations = []
    with TemporaryDirectory(prefix="native-ui-accuracy-") as workspace:
        for name, run, artifact, artifact_name in COHORTS:
            folder = Path(workspace) / name
            subprocess.run(["gh", "run", "download", str(run), "-R", repository, "-n", artifact_name,
                            "--dir", str(folder)], check=True)
            background = name.endswith("-background")
            stages = (("resumed", "background/foreground-tree.json", 0),) if background else (
                ("before-tap", "uita-ios-before.json", 0), ("after-tap", "uita-ios-after.json", 1),
            )
            for stage, snapshot, count in stages:
                observations.append({"configuration": name, "stage": stage,
                                     "source_artifact": f"https://github.com/{repository}/actions/runs/{run}/artifacts/{artifact}",
                                     **measure(folder / snapshot, count, background)})
    summary = {
        "scope": "Exact fixture identifiers, roles, labels, visible/enabled state and logical bounds",
        "excluded_from_precision_and_recall": "Unidentified wrapper and child nodes, other apps and OCR",
        "samples": observations,
    }
    (evidence / "native-uikit-accessibility.json").write_text(json.dumps(summary, indent=2) + "\n")
    columns = ("configuration", "stage", "native_engine", "native_nodes", "app_owned_nodes",
               "expected_identified_nodes", "observed_identified_nodes", "exact_nodes",
               "visible_enabled_identified_buttons", "precision", "recall", "source_artifact")
    with (evidence / "native-uikit-accessibility.csv").open("w", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=columns, extrasaction="ignore")
        writer.writeheader()
        writer.writerows(observations)
    if any(sample["precision"] != 1 or sample["recall"] != 1 for sample in observations):
        raise SystemExit("One or more snapshots did not exactly match the expected identified UIKit controls")


if __name__ == "__main__":
    main()
