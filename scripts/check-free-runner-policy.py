#!/usr/bin/env python3
"""Verify that every workflow job in .github/workflows/ runs on a free GitHub-hosted Linux or Windows runner.

A job either names `runs-on` as a plain string in ALLOWED_RUNNERS (official free Linux/Windows x64 & ARM64
GitHub-hosted runners only — no expressions, label lists, macos-* runners, -xl/-large runners, self-hosted
runners, or runner groups) or calls a reusable workflow of this repository (`uses: ./.github/workflows/<file>.yml`),
whose own jobs are checked here too.
Reusable workflows from other repositories are refused: their runners are not visible to this check.
Nested `.github/` trees (engine/xtool/.github, qualification/.github) are imported provenance: GitHub never runs them.
"""
from pathlib import Path
import sys
import yaml

ALLOWED_RUNNERS = {"ubuntu-24.04", "ubuntu-24.04-arm", "windows-2025", "windows-11-arm"}


def main() -> int:
    wf_dir = Path(".github/workflows")
    if not wf_dir.is_dir():
        print("ERROR: .github/workflows directory not found", file=sys.stderr)
        return 1
    errors = []
    checked = 0
    files = sorted(wf_dir.glob("*.yml")) + sorted(wf_dir.glob("*.yaml"))
    local = {f"./{p.as_posix()}" for p in files}
    for path in files:
        data = yaml.safe_load(path.read_text(encoding="utf-8"))
        jobs = (data or {}).get("jobs") or {}
        if not jobs:
            errors.append(f"{path}: no jobs defined")
            continue
        for job_id, job in jobs.items():
            checked += 1
            if not isinstance(job, dict):
                errors.append(f"{path}: job '{job_id}' is not a mapping")
                continue
            uses = job.get("uses")
            if uses is not None:
                if "runs-on" in job:
                    errors.append(f"{path}: job '{job_id}' has both uses and runs-on")
                elif uses not in local:
                    errors.append(f"{path}: job '{job_id}' calls {uses!r}, not a reusable workflow of this repository")
                continue
            runner = job.get("runs-on")
            if not isinstance(runner, str) or runner not in ALLOWED_RUNNERS:
                errors.append(
                    f"{path}: job '{job_id}' uses disallowed runner {runner!r} "
                    f"(allowed: {sorted(ALLOWED_RUNNERS)})"
                )
    if errors:
        for err in errors:
            print(f"POLICY ERROR: {err}", file=sys.stderr)
        return 1
    print(f"Free-runner policy OK: {checked} jobs verified on {sorted(ALLOWED_RUNNERS)} (or local reusable workflows)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
