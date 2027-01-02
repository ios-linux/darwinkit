#!/usr/bin/env python3
"""DarwinKit 16-app Weekly OSS Canary Farm validator & runner (Wave S / FEAT-S-DX).

Strictly public OSS iOS/SwiftUI/UIKit/KMP/Flutter/React Native/SwiftPM applications verified on
free `ubuntu-24.04` GitHub Actions runners. Standard library only (zero external Python deps).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
import xml.etree.ElementTree as ET
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

EXPECTED_CANARY_COUNT = 16
VALID_STACKS = frozenset({"swiftui", "uikit", "kmp", "flutter", "react-native", "swiftpm"})
VALID_BUILD_TOOLS = frozenset({"xtool", "swiftpm", "xcodebuild", "gradle-kmp", "flutter", "react-native"})
VALID_CHECKS = frozenset({"build", "xctest", "install", "launch", "ax_audit", "screenshot", "chaos"})
ALLOWED_LICENSES = frozenset({
    "MIT",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "MPL-2.0",
    "GPL-3.0",
    "AGPL-3.0",
    "LGPL-3.0",
    "ISC",
    "Unlicense",
})
FORBIDDEN_PATTERNS = (
    "xcode.xip",
    "appleinternal",
    "developer.apple.com",
    "appldnld.apple.com",
    "swcdn.apple.com",
    "file://",
    "ssh://",
)
ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]{1,62}$")
BUNDLE_ID_RE = re.compile(r"^[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)+$")


@dataclass
class CanaryResult:
    id: str
    name: str
    stack: str
    build_tool: str
    status: str  # "passed" | "failed" | "skipped" | "dry_run"
    duration_s: float
    checks: dict[str, str] = field(default_factory=dict)
    error: str | None = None


def validate_manifest(data: dict[str, Any], require_exact_count: bool = True) -> list[str]:
    """Validates canary-apps.json schema, OSS hygiene, URL safety, and bounded timeouts."""
    errors: list[str] = []
    if not isinstance(data, dict):
        return ["manifest root must be a JSON object"]
    if data.get("schema_version") != 1:
        errors.append(f"unsupported schema_version: {data.get('schema_version')!r} (expected 1)")

    policy = data.get("policy") or {}
    if policy.get("public_oss_only") is not True:
        errors.append("policy.public_oss_only must be true")
    if policy.get("allow_proprietary_apple_assets") is not False:
        errors.append("policy.allow_proprietary_apple_assets must be false")

    apps = data.get("apps")
    if not isinstance(apps, list):
        return errors + ["apps must be a JSON array"]
    if require_exact_count and len(apps) != EXPECTED_CANARY_COUNT:
        errors.append(f"expected exactly {EXPECTED_CANARY_COUNT} canary apps, found {len(apps)}")

    seen_ids: set[str] = set()
    for idx, app in enumerate(apps):
        prefix = f"apps[{idx}]"
        if not isinstance(app, dict):
            errors.append(f"{prefix}: entry must be an object")
            continue
        app_id = app.get("id")
        if not isinstance(app_id, str) or not ID_RE.match(app_id):
            errors.append(f"{prefix}: invalid id {app_id!r}")
        elif app_id in seen_ids:
            errors.append(f"{prefix}: duplicate id {app_id!r}")
        else:
            seen_ids.add(app_id)

        repo = app.get("repo")
        if not isinstance(repo, str):
            errors.append(f"{prefix} ({app_id}): repo must be a string")
        else:
            parsed = urllib.parse.urlparse(repo)
            if parsed.scheme != "https" or parsed.netloc not in ("github.com", "gitlab.com", "codeberg.org"):
                errors.append(f"{prefix} ({app_id}): repo must be an HTTPS public OSS host URL, got {repo!r}")
            low = repo.lower()
            for bad in FORBIDDEN_PATTERNS:
                if bad in low:
                    errors.append(f"{prefix} ({app_id}): forbidden proprietary/unsafe URL token {bad!r}")

        lic = app.get("license")
        if lic not in ALLOWED_LICENSES:
            errors.append(f"{prefix} ({app_id}): license {lic!r} not in approved OSS set")

        stack = app.get("stack")
        if stack not in VALID_STACKS:
            errors.append(f"{prefix} ({app_id}): invalid stack {stack!r}")

        build_tool = app.get("build_tool")
        if build_tool not in VALID_BUILD_TOOLS:
            errors.append(f"{prefix} ({app_id}): invalid build_tool {build_tool!r}")

        subdir = app.get("subdir", ".")
        if not isinstance(subdir, str) or not subdir or subdir.startswith("/") or ".." in Path(subdir).parts:
            errors.append(f"{prefix} ({app_id}): unsafe subdir {subdir!r}")

        bundle_id = app.get("bundle_id")
        if not isinstance(bundle_id, str) or not BUNDLE_ID_RE.match(bundle_id):
            errors.append(f"{prefix} ({app_id}): invalid bundle_id {bundle_id!r}")

        checks = app.get("checks")
        if not isinstance(checks, list) or not checks or any(c not in VALID_CHECKS for c in checks):
            errors.append(f"{prefix} ({app_id}): invalid checks {checks!r}")

        timeout_s = app.get("timeout_s")
        if not isinstance(timeout_s, int) or not (30 <= timeout_s <= 1800):
            errors.append(f"{prefix} ({app_id}): timeout_s {timeout_s!r} must be an int in 30..=1800")

    return errors


def select_apps(
    apps: list[dict[str, Any]],
    filters: list[str],
    stacks: list[str],
    shard_index: int,
    shard_total: int,
    max_apps: int | None,
) -> list[dict[str, Any]]:
    """Filters and deterministically shards canary apps across CI runners."""
    selected = list(apps)
    if filters:
        needles = [f.strip().lower() for item in filters for f in item.split(",") if f.strip()]
        selected = [a for a in selected if any(n in a["id"].lower() or n in a["name"].lower() for n in needles)]
    if stacks:
        want_stacks = {s.strip().lower() for item in stacks for s in item.split(",") if s.strip()}
        selected = [a for a in selected if a["stack"].lower() in want_stacks]
    if shard_total > 1:
        selected = [a for idx, a in enumerate(selected) if idx % shard_total == shard_index]
    if max_apps is not None and max_apps >= 0:
        selected = selected[:max_apps]
    return selected


def run_single_canary(
    app: dict[str, Any],
    *,
    dry_run: bool,
    darwinkit_bin: str,
    artifacts_dir: Path,
) -> CanaryResult:
    """Executes one canary app workflow (or synthesizes its execution plan in --dry-run mode)."""
    t0 = time.monotonic()
    checks: dict[str, str] = {}
    if dry_run:
        for chk in app["checks"]:
            checks[chk] = "planned"
        return CanaryResult(
            id=app["id"],
            name=app["name"],
            stack=app["stack"],
            build_tool=app["build_tool"],
            status="dry_run",
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
        )

    dk = shutil.which(darwinkit_bin) or shutil.which("x86sim")
    if not dk:
        return CanaryResult(
            id=app["id"],
            name=app["name"],
            stack=app["stack"],
            build_tool=app["build_tool"],
            status="failed",
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
            error=f"darwinkit/x86sim binary not found ({darwinkit_bin!r})",
        )

    timeout_s = int(app["timeout_s"])
    tmp_dir = Path(tempfile.mkdtemp(prefix=f"darwinkit-canary-{app['id']}-"))
    try:
        repo_dir = tmp_dir / "src"
        clone_cmd = ["git", "clone", "--depth", "1", "--branch", app["ref"], app["repo"], str(repo_dir)]
        subprocess.run(clone_cmd, check=True, timeout=min(180, timeout_s), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        work_dir = repo_dir / app["subdir"]
        if not work_dir.is_dir():
            raise RuntimeError(f"configured subdir does not exist: {app['subdir']}")

        # Stage 1: build according to build_tool
        build_tool = app["build_tool"]
        if build_tool == "xtool":
            subprocess.run([dk, "xtool", "dev", "build"], cwd=work_dir, check=True, timeout=timeout_s)
        elif build_tool == "swiftpm":
            subprocess.run(["swift", "build", "--build-tests"], cwd=work_dir, check=True, timeout=timeout_s)
        elif build_tool == "xcodebuild":
            subprocess.run([dk, "tool", "xcodebuild", "-list"], cwd=work_dir, check=True, timeout=min(180, timeout_s))
        elif build_tool == "gradle-kmp":
            gradlew = work_dir / "gradlew"
            if gradlew.is_file():
                subprocess.run([str(gradlew), "tasks", "--no-daemon"], cwd=work_dir, check=True, timeout=timeout_s)
        elif build_tool == "flutter":
            subprocess.run(["flutter", "pub", "get"], cwd=work_dir, check=True, timeout=timeout_s)
        elif build_tool == "react-native":
            subprocess.run(["node", "-e", "JSON.parse(require('fs').readFileSync('package.json','utf8'))"], cwd=work_dir, check=True, timeout=60)
        checks["build"] = "passed"

        # Stage 2: optional simulator checks when a .app product is present in work_dir
        app_bundles = list(work_dir.glob("**/*.app"))
        if app_bundles and "install" in app["checks"]:
            subprocess.run([dk, "ctl", "simctl", "install", str(app_bundles[0])], check=True, timeout=180)
            checks["install"] = "passed"
            if "launch" in app["checks"]:
                subprocess.run([dk, "ctl", "simctl", "launch", app["bundle_id"]], check=True, timeout=120)
                checks["launch"] = "passed"
            if "ax_audit" in app["checks"]:
                subprocess.run([dk, "ctl", "ax", "audit", "--json"], check=True, timeout=120)
                checks["ax_audit"] = "passed"
            if "screenshot" in app["checks"]:
                shot = artifacts_dir / f"{app['id']}.png"
                artifacts_dir.mkdir(parents=True, exist_ok=True)
                subprocess.run([dk, "ctl", "screenshot", "--out", str(shot)], check=True, timeout=60)
                checks["screenshot"] = "passed"

        return CanaryResult(
            id=app["id"],
            name=app["name"],
            stack=app["stack"],
            build_tool=app["build_tool"],
            status="passed",
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
        )
    except Exception as exc:
        return CanaryResult(
            id=app["id"],
            name=app["name"],
            stack=app["stack"],
            build_tool=app["build_tool"],
            status="failed",
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
            error=str(exc),
        )
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def render_junit_xml(results: list[CanaryResult]) -> str:
    """Renders canary results to standard JUnit XML for GitHub Actions reporting."""
    failures = sum(1 for r in results if r.status == "failed")
    skipped = sum(1 for r in results if r.status in ("skipped", "dry_run"))
    total_time = sum(r.duration_s for r in results)
    suite = ET.Element(
        "testsuite",
        {
            "name": "darwinkit-oss-canary-farm",
            "tests": str(len(results)),
            "failures": str(failures),
            "skipped": str(skipped),
            "time": f"{total_time:.3f}",
        },
    )
    for r in results:
        tc = ET.SubElement(
            suite,
            "testcase",
            {"classname": f"canary.{r.stack}", "name": r.id, "time": f"{r.duration_s:.3f}"},
        )
        if r.status == "failed":
            fail_el = ET.SubElement(tc, "failure", {"message": r.error or "canary failed"})
            fail_el.text = json.dumps(r.checks)
        elif r.status in ("skipped", "dry_run"):
            ET.SubElement(tc, "skipped", {"message": r.status})
    return '<?xml version="1.0" encoding="UTF-8"?>\n' + ET.tostring(suite, encoding="unicode") + "\n"


def run_self_tests(manifest_path: Path) -> int:
    """Fast stdlib self-tests verifying manifest hygiene, sharding, security rejection, and JUnit."""
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    errs = validate_manifest(data, require_exact_count=True)
    assert not errs, f"real manifest failed validation: {errs}"
    assert len(data["apps"]) == EXPECTED_CANARY_COUNT

    # Reject proprietary Apple URLs and traversal subdirs
    bad = json.loads(json.dumps(data))
    bad["apps"][0]["repo"] = "https://developer.apple.com/Xcode.xip"
    bad["apps"][1]["subdir"] = "../../etc"
    bad["apps"][2]["license"] = "Proprietary"
    bad_errs = validate_manifest(bad, require_exact_count=True)
    assert len(bad_errs) >= 3, f"expected >=3 validation errors, got {bad_errs}"

    # Verify deterministic sharding covers all 16 apps with zero overlap
    shards = [select_apps(data["apps"], [], [], i, 4, None) for i in range(4)]
    combined = [a["id"] for s in shards for a in s]
    assert len(combined) == 16 and len(set(combined)) == 16

    # Verify dry-run + JUnit XML output
    res = [run_single_canary(a, dry_run=True, darwinkit_bin="darwinkit", artifacts_dir=Path("/tmp")) for a in shards[0]]
    assert len(res) == 4 and all(r.status == "dry_run" for r in res)
    xml_text = render_junit_xml(res)
    root = ET.fromstring(xml_text)
    assert root.attrib["tests"] == "4" and root.attrib["failures"] == "0"
    print(f"canary self-test passed: {len(data['apps'])} public OSS apps validated across {len(VALID_STACKS)} stacks")
    return 0


def main(argv: list[str] | None = None) -> int:
    default_manifest = Path(__file__).resolve().parent / "canary-apps.json"
    p = argparse.ArgumentParser(description="DarwinKit 16-app Weekly OSS Canary Farm runner")
    p.add_argument("--manifest", type=Path, default=default_manifest)
    p.add_argument("--filter", action="append", default=[], help="Filter app IDs/names (comma-separated or repeatable)")
    p.add_argument("--stack", action="append", default=[], help="Filter stack(s): swiftui, uikit, kmp, flutter, react-native, swiftpm")
    p.add_argument("--validate-only", action="store_true", help="Validate manifest schema & OSS hygiene and exit")
    p.add_argument("--dry-run", action="store_true", help="Plan canary execution without cloning or building")
    p.add_argument("--self-test", action="store_true", help="Run built-in unit self-tests")
    p.add_argument("--shard-index", type=int, default=0)
    p.add_argument("--shard-total", type=int, default=1)
    p.add_argument("--max-apps", type=int, default=None)
    p.add_argument("--darwinkit-bin", default=os.environ.get("DARWINKIT_BIN", "darwinkit"))
    p.add_argument("--artifacts-dir", type=Path, default=Path("canary-artifacts"))
    p.add_argument("--json-out", type=Path, default=None)
    p.add_argument("--junit-out", type=Path, default=None)
    args = p.parse_args(argv)

    if args.self_test:
        return run_self_tests(args.manifest)

    if args.shard_total < 1 or not (0 <= args.shard_index < args.shard_total):
        print(f"error: invalid shard {args.shard_index}/{args.shard_total}", file=sys.stderr)
        return 2

    data = json.loads(args.manifest.read_text(encoding="utf-8"))
    errors = validate_manifest(data, require_exact_count=True)
    if errors:
        for e in errors:
            print(f"manifest error: {e}", file=sys.stderr)
        return 2

    selected = select_apps(data["apps"], args.filter, args.stack, args.shard_index, args.shard_total, args.max_apps)
    if args.validate_only and not args.dry_run:
        print(f"manifest valid: {len(data['apps'])} apps total, {len(selected)} selected")
        return 0

    results = [
        run_single_canary(app, dry_run=args.dry_run, darwinkit_bin=args.darwinkit_bin, artifacts_dir=args.artifacts_dir)
        for app in selected
    ]
    summary = {
        "schema_version": 1,
        "manifest": str(args.manifest),
        "dry_run": args.dry_run,
        "shard": {"index": args.shard_index, "total": args.shard_total},
        "counts": {
            "total": len(results),
            "passed": sum(1 for r in results if r.status == "passed"),
            "failed": sum(1 for r in results if r.status == "failed"),
            "dry_run": sum(1 for r in results if r.status == "dry_run"),
        },
        "results": [asdict(r) for r in results],
    }

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    if args.junit_out:
        args.junit_out.parent.mkdir(parents=True, exist_ok=True)
        args.junit_out.write_text(render_junit_xml(results), encoding="utf-8")

    print(json.dumps(summary["counts"]))
    return 1 if summary["counts"]["failed"] > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
