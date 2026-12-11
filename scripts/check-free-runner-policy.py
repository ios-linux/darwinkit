#!/usr/bin/env python3
"""Verify that every workflow job in .github/workflows/ uses free GitHub-hosted Ubuntu runners."""
from pathlib import Path
import sys
import yaml

ALLOWED_RUNNERS = {"ubuntu-24.04", "ubuntu-24.04-arm", "ubuntu-latest"}


def main() -> int:
    wf_dir = Path(".github/workflows")
    if not wf_dir.is_dir():
        print("ERROR: .github/workflows directory not found", file=sys.stderr)
        return 1
    errors = []
    checked = 0
    for path in sorted(wf_dir.glob("*.yml")) + sorted(wf_dir.glob("*.yaml")):
        data = yaml.safe_load(path.read_text(encoding="utf-8"))
        jobs = (data or {}).get("jobs") or {}
        if not jobs:
            errors.append(f"{path}: no jobs defined")
            continue
        for job_id, job in jobs.items():
            checked += 1
            runner = job.get("runs-on")
            if runner not in ALLOWED_RUNNERS:
                errors.append(
                    f"{path}: job '{job_id}' uses disallowed runner {runner!r} "
                    f"(allowed: {sorted(ALLOWED_RUNNERS)})"
                )
    if errors:
        for err in errors:
            print(f"POLICY ERROR: {err}", file=sys.stderr)
        return 1
    print(f"Free-runner policy OK: {checked} jobs verified on {sorted(ALLOWED_RUNNERS)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
