"""Verify the exact hosted evidence cited in the graphics report and engineering handoff."""

import json
import os
from pathlib import Path
import re
import subprocess

repository = os.environ["GITHUB_REPOSITORY"]
action_link = re.compile(
    rf"https://github\.com/{re.escape(repository)}/actions/runs/(\d+)(?:/artifacts/(\d+))?"
)


def request(path):
    command = ["gh", "api", f"repos/{repository}/{path}"]
    return json.loads(subprocess.check_output(command, timeout=20))


uses = {}
for trail in (Path("HANDOFF.md"), Path("reports/performance/continuous-graphics.md")):
    if trail.is_file():
        for run, artifact in action_link.findall(trail.read_text()):
            required = uses.setdefault(run, set())
            if artifact:
                required.add(int(artifact))
if not uses:
    raise SystemExit("The published documents have no hosted evidence links")

for run, artifacts in sorted(uses.items()):
    result = request(f"actions/runs/{run}")
    if str(result["id"]) != run:
        raise SystemExit(f"The Actions API did not return run {run}")
    if artifacts:
        archive = request(f"actions/runs/{run}/artifacts?per_page=100")
        available = {item["id"] for item in archive["artifacts"] if not item["expired"]}
        missing = artifacts - available
        if missing:
            raise SystemExit(f"Run {run} has missing or expired artifacts: {sorted(missing)}")

print(f"Verified {len(uses)} runs and {sum(map(len, uses.values()))} live artifacts")
