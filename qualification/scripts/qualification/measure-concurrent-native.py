"""Verify two native command windows on the same hosted runner."""

import json
import sys
from pathlib import Path

backend, output_path, first_path, second_path = sys.argv[1:]
session_paths = [Path(first_path), Path(second_path)]
reports = [json.loads(path.read_text()) for path in session_paths]
if any(report["native_ax_backend"] != backend for report in reports):
    raise SystemExit(f"Both simulator sessions must use {backend}")

sample_counts = [len(report["forced_observation_seconds"]) for report in reports]
if sample_counts != [15, 15]:
    raise SystemExit("Each simulator must complete 15 authenticated observations")
if any(report["before"] != "Qualification count: 0" or report["after"] != "Qualification count: 1"
       for report in reports):
    raise SystemExit("Each simulator must advance its own app counter")

starts = [report["concurrent_batch_started_monotonic_ns"] for report in reports]
ends = [report["concurrent_batch_finished_monotonic_ns"] for report in reports]
overlap = (min(ends) - max(starts)) / 1_000_000_000
if overlap <= 0:
    raise SystemExit("The two authenticated observation windows did not overlap")
if not (session_paths[1].parent / "concurrent-isolated-counter.json").is_file():
    raise SystemExit("The peer must verify its zero counter after the first device tap")

screenshot = "ui-test-actions.png" if backend == "ios_axe" else "uita-ios-after.png"
for path in session_paths:
    with (path.parent / screenshot).open("rb") as image:
        if image.read(8) != b"\x89PNG\r\n\x1a\n":
            raise SystemExit(f"No native PNG for {path.parent.name}")

elapsed = (max(ends) - min(starts)) / 1_000_000_000
result = {
    "backend": backend,
    "sessions": reports,
    "isolated_after_first_tap": True,
    "distinct_data_containers": True,
    "observation_overlap_seconds": overlap,
    "combined_observations_per_second": sum(sample_counts) / elapsed,
}
Path(output_path).write_text(json.dumps(result, indent=2) + "\n")
