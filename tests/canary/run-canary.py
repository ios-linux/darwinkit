#!/usr/bin/env python3
"""DarwinKit 16-app Weekly OSS Canary Farm validator & runner (Wave S / FEAT-S-DX + Seam D).

Strictly public OSS iOS/SwiftUI/UIKit/KMP/Flutter/React Native/SwiftPM applications verified on
free `ubuntu-24.04` GitHub Actions runners. Standard library only (zero external Python deps).

CLI contract aligned with `.github/workflows/canary-farm.yml` (Seam D):
  --tier <smoke|phase1|full>   Cumulative tier selector (smoke=4, phase1=8, full=16)
  --apps / --filter <csv>      Filter app IDs/names
  --timeout <sec>              Override per-app timeout in seconds (30..=1800)
  --out / --output / --json-out <path>  Write structured JSON report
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
TIER_RANK = {"smoke": 0, "phase1": 1, "full": 2}
VALID_TIERS = frozenset(TIER_RANK.keys())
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
    tier: str
    stack: str
    build_tool: str
    status: str  # "passed" | "failed" | "skipped_missing_sdk" | "skipped_missing_toolchain" | "dry_run"
    duration_s: float
    checks: dict[str, str] = field(default_factory=dict)
    error: str | None = None


def has_staged_ios_sdk(env: dict[str, str] | None = None) -> bool:
    """Returns True only when a real iOS / iPhoneSimulator SDK directory is staged on the runner.

    Checks `DARWIN_SDK_BUNDLE` (aligned with `.github/workflows/canary-farm.yml`) as well as
    `DARWINKIT_IOS_SDK`, `IPHONESIMULATOR_SDK`, `IOS_SDK_PATH`, `SDKROOT`, and the default
    SwiftPM Darwin SDK bundle path (`${XDG_CONFIG_HOME:-$HOME/.config}/swiftpm/swift-sdks/darwin.artifactbundle`)
    when inspecting live host environment (`env is None`).
    """
    e = env if env is not None else os.environ
    for key in ("DARWIN_SDK_BUNDLE", "DARWINKIT_IOS_SDK", "IPHONESIMULATOR_SDK", "IOS_SDK_PATH", "SDKROOT"):
        val = (e.get(key) or "").strip()
        if val and Path(val).is_dir():
            return True
    if env is None:
        xdg = (e.get("XDG_CONFIG_HOME") or "").strip() or str(Path.home() / ".config")
        if (Path(xdg) / "swiftpm" / "swift-sdks" / "darwin.artifactbundle").is_dir():
            return True
    return False


def validate_manifest(data: dict[str, Any], require_exact_count: bool = True) -> list[str]:
    """Validates canary-apps.json schema, OSS hygiene, tier, URL safety, and bounded timeouts."""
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

        tier = app.get("tier")
        if tier not in VALID_TIERS:
            errors.append(f"{prefix} ({app_id}): invalid tier {tier!r} (expected one of {sorted(VALID_TIERS)})")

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
    *,
    tier: str = "full",
    filters: list[str] | None = None,
    stacks: list[str] | None = None,
    shard_index: int = 0,
    shard_total: int = 1,
    max_apps: int | None = None,
) -> list[dict[str, Any]]:
    """Filters by cumulative tier (`smoke` <= `phase1` <= `full`), names, stacks, and shards."""
    max_rank = TIER_RANK.get(tier, TIER_RANK["full"])
    selected = [a for a in apps if TIER_RANK.get(a.get("tier", "full"), 2) <= max_rank]
    if filters:
        needles = [f.strip().lower() for item in filters for f in item.split(",") if f.strip()]
        if needles:
            selected = [a for a in selected if any(n in a["id"].lower() or n in a["name"].lower() for n in needles)]
    if stacks:
        want_stacks = {s.strip().lower() for item in stacks for s in item.split(",") if s.strip()}
        if want_stacks:
            selected = [a for a in selected if a["stack"].lower() in want_stacks]
    if shard_total > 1:
        selected = [a for idx, a in enumerate(selected) if idx % shard_total == shard_index]
    if max_apps is not None and max_apps >= 0:
        selected = selected[:max_apps]
    return selected


def plan_real_build_command(
    build_tool: str,
    work_dir: Path,
    *,
    env: dict[str, str] | None = None,
) -> tuple[list[str] | None, str | None]:
    """Resolves a genuine compile/build command for `build_tool`.

    Returns `(cmd, None)` when the required real build toolchain and iOS SDK are available,
    or `(None, skip_reason)` (`skipped_missing_sdk` / `skipped_missing_toolchain`) so the
    runner NEVER fakes `"passed"` using metadata commands (`xcodebuild -list`, `gradlew tasks`,
    `flutter pub get`, or `JSON.parse(package.json)`).
    """
    ios_sdk = has_staged_ios_sdk(env)
    if build_tool == "xtool":
        xtool_bin = shutil.which("xtool")
        if not xtool_bin:
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [xtool_bin, "dev", "build"], None

    if build_tool == "swiftpm":
        swift_bin = shutil.which("swift")
        if not swift_bin:
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [swift_bin, "build", "--build-tests"], None

    if build_tool == "xcodebuild":
        xb = shutil.which("xcodebuild") or shutil.which("xcbuild")
        if not xb:
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [xb, "build", "-destination", "generic/platform=iOS Simulator", "CODE_SIGNING_ALLOWED=NO"], None

    if build_tool == "gradle-kmp":
        gradlew = work_dir / "gradlew"
        if not gradlew.is_file() or not shutil.which("java"):
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [str(gradlew), "compileKotlinIosSimulatorArm64", "--no-daemon"], None

    if build_tool == "flutter":
        fl = shutil.which("flutter")
        if not fl:
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [fl, "build", "ios", "--simulator", "--no-codesign"], None

    if build_tool == "react-native":
        npx = shutil.which("npx")
        if not npx or not (shutil.which("xcodebuild") or shutil.which("xcbuild")):
            return None, "skipped_missing_toolchain"
        if not ios_sdk:
            return None, "skipped_missing_sdk"
        return [npx, "react-native", "build-ios", "--mode", "Debug"], None

    return None, "skipped_missing_toolchain"


def run_single_canary(
    app: dict[str, Any],
    *,
    dry_run: bool,
    darwinkit_bin: str,
    artifacts_dir: Path,
    timeout_override: int | None = None,
) -> CanaryResult:
    """Executes one canary app workflow (or synthesizes its execution plan in --dry-run mode)."""
    t0 = time.monotonic()
    tier = app.get("tier", "full")
    checks: dict[str, str] = {}
    if dry_run:
        for chk in app["checks"]:
            checks[chk] = "planned"
        return CanaryResult(
            id=app["id"],
            name=app["name"],
            tier=tier,
            stack=app["stack"],
            build_tool=app["build_tool"],
            status="dry_run",
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
        )

    timeout_s = max(30, min(1800, int(timeout_override if timeout_override is not None else app["timeout_s"])))

    # Pre-check SDK/toolchain availability BEFORE cloning huge repositories when neither SDK nor
    # build toolchain is staged on this runner, reporting honest skip status (NEVER faking "passed").
    if app["build_tool"] == "gradle-kmp":
        if not shutil.which("java"):
            probe_skip: str | None = "skipped_missing_toolchain"
        elif not has_staged_ios_sdk():
            probe_skip = "skipped_missing_sdk"
        else:
            probe_skip = None
    else:
        _, probe_skip = plan_real_build_command(app["build_tool"], Path("."))
    if probe_skip is not None:
        checks["build"] = probe_skip
        return CanaryResult(
            id=app["id"],
            name=app["name"],
            tier=tier,
            stack=app["stack"],
            build_tool=app["build_tool"],
            status=probe_skip,
            duration_s=round(time.monotonic() - t0, 3),
            checks=checks,
            error=f"cannot compile {app['build_tool']} app on this runner ({probe_skip})",
        )

    tmp_dir = Path(tempfile.mkdtemp(prefix=f"darwinkit-canary-{app['id']}-"))
    try:
        repo_dir = tmp_dir / "src"
        clone_cmd = ["git", "clone", "--depth", "1", "--branch", app["ref"], app["repo"], str(repo_dir)]
        subprocess.run(clone_cmd, check=True, timeout=min(180, timeout_s), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        work_dir = repo_dir / app["subdir"]
        if not work_dir.is_dir():
            raise RuntimeError(f"configured subdir does not exist: {app['subdir']}")

        # Stage 1: genuine compile/build according to build_tool (never fake metadata commands!)
        build_cmd, skip_reason = plan_real_build_command(app["build_tool"], work_dir)
        if skip_reason is not None or build_cmd is None:
            reason = skip_reason or "skipped_missing_toolchain"
            checks["build"] = reason
            return CanaryResult(
                id=app["id"],
                name=app["name"],
                tier=tier,
                stack=app["stack"],
                build_tool=app["build_tool"],
                status=reason,
                duration_s=round(time.monotonic() - t0, 3),
                checks=checks,
                error=f"cannot compile {app['build_tool']} app on this runner ({reason})",
            )

        subprocess.run(build_cmd, cwd=work_dir, check=True, timeout=timeout_s)
        checks["build"] = "passed"

        # Stage 2: genuine x86sim simulator checks when a built .app product and x86sim are present
        sim_bin = shutil.which("x86sim") or shutil.which(darwinkit_bin)
        app_bundles = list(work_dir.glob("**/*.app"))
        if app_bundles and "install" in app["checks"]:
            if not sim_bin:
                checks["install"] = "skipped_missing_simulator"
            else:
                subprocess.run([sim_bin, "install", str(app_bundles[0])], check=True, timeout=180)
                checks["install"] = "passed"
                if "launch" in app["checks"]:
                    subprocess.run([sim_bin, "launch", app["bundle_id"]], check=True, timeout=120)
                    checks["launch"] = "passed"
                if "ax_audit" in app["checks"]:
                    subprocess.run([sim_bin, "ax-audit", "--json"], check=True, timeout=120)
                    checks["ax_audit"] = "passed"
                if "screenshot" in app["checks"]:
                    shot = artifacts_dir / f"{app['id']}.png"
                    artifacts_dir.mkdir(parents=True, exist_ok=True)
                    subprocess.run([sim_bin, "screenshot", str(shot)], check=True, timeout=60)
                    checks["screenshot"] = "passed"

        return CanaryResult(
            id=app["id"],
            name=app["name"],
            tier=tier,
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
            tier=tier,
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
    skipped = sum(1 for r in results if r.status.startswith("skipped") or r.status == "dry_run")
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
        elif r.status.startswith("skipped") or r.status == "dry_run":
            ET.SubElement(tc, "skipped", {"message": r.error or r.status})
    return '<?xml version="1.0" encoding="UTF-8"?>\n' + ET.tostring(suite, encoding="unicode") + "\n"


def run_self_tests(manifest_path: Path) -> int:
    """Fast stdlib self-tests verifying manifest hygiene, Seam D CLI flags, zero-stub skips, and JUnit."""
    data = json.loads(manifest_path.read_text(encoding="utf-8"))
    errs = validate_manifest(data, require_exact_count=True)
    assert not errs, f"real manifest failed validation: {errs}"
    assert len(data["apps"]) == EXPECTED_CANARY_COUNT

    # Reject proprietary Apple URLs, traversal subdirs, invalid license, and invalid tier
    bad = json.loads(json.dumps(data))
    bad["apps"][0]["repo"] = "https://developer.apple.com/Xcode.xip"
    bad["apps"][1]["subdir"] = "../../etc"
    bad["apps"][2]["license"] = "Proprietary"
    bad["apps"][3]["tier"] = "nonexistent"
    bad_errs = validate_manifest(bad, require_exact_count=True)
    assert len(bad_errs) >= 4, f"expected >=4 validation errors, got {bad_errs}"

    # Verify cumulative tier selection (smoke < phase1 < full)
    smoke = select_apps(data["apps"], tier="smoke")
    phase1 = select_apps(data["apps"], tier="phase1")
    full = select_apps(data["apps"], tier="full")
    assert len(smoke) == 4, f"expected 4 smoke apps, got {len(smoke)}"
    assert len(phase1) == 8, f"expected 8 phase1 apps, got {len(phase1)}"
    assert len(full) == 16, f"expected 16 full apps, got {len(full)}"

    # Verify deterministic sharding covers all 16 apps with zero overlap
    shards = [select_apps(data["apps"], tier="full", shard_index=i, shard_total=4) for i in range(4)]
    combined = [a["id"] for s in shards for a in s]
    assert len(combined) == 16 and len(set(combined)) == 16

    # Verify zero-stub policy: without a staged iOS SDK, build planner NEVER returns a fake command
    for tool in sorted(VALID_BUILD_TOOLS):
        cmd, skip = plan_real_build_command(tool, Path("."), env={})
        assert cmd is None and skip in ("skipped_missing_sdk", "skipped_missing_toolchain"), (
            f"expected honest skip for {tool} without SDK, got cmd={cmd!r} skip={skip!r}"
        )
    # Verify DARWIN_SDK_BUNDLE detection matches M8 canary-farm.yml
    with tempfile.TemporaryDirectory(prefix="dk-sdk-bundle-") as sdk_dir:
        assert has_staged_ios_sdk(env={"DARWIN_SDK_BUNDLE": sdk_dir}) is True
        assert has_staged_ios_sdk(env={"DARWIN_SDK_BUNDLE": sdk_dir + "/missing"}) is False

    # Verify Seam D CLI flags (--tier, --apps, --timeout, --out)
    with tempfile.TemporaryDirectory(prefix="dk-canary-selftest-") as td:
        out_json = Path(td) / "report.json"
        rc = main([
            "--manifest", str(manifest_path),
            "--tier", "smoke",
            "--apps", "icecubes-swiftui,darwinkit-xtool-smoke",
            "--timeout", "120",
            "--dry-run",
            "--out", str(out_json),
        ])
        assert rc == 0, f"CLI --tier/--apps/--timeout/--out failed with rc={rc}"
        rep = json.loads(out_json.read_text(encoding="utf-8"))
        assert rep["tier"] == "smoke"
        assert len(rep["results"]) == 2
        assert rep["counts"]["dry_run"] == 2

    # Verify dry-run + JUnit XML output
    res = [run_single_canary(a, dry_run=True, darwinkit_bin="darwinkit", artifacts_dir=Path("/tmp")) for a in smoke]
    assert len(res) == 4 and all(r.status == "dry_run" for r in res)
    xml_text = render_junit_xml(res)
    root = ET.fromstring(xml_text)
    assert root.attrib["tests"] == "4" and root.attrib["failures"] == "0"
    print(f"canary self-test passed: {len(data['apps'])} public OSS apps validated across {len(VALID_STACKS)} stacks and 3 tiers")
    return 0


def main(argv: list[str] | None = None) -> int:
    default_manifest = Path(__file__).resolve().parent / "canary-apps.json"
    p = argparse.ArgumentParser(description="DarwinKit 16-app Weekly OSS Canary Farm runner")
    p.add_argument("--manifest", type=Path, default=default_manifest)
    p.add_argument("--tier", choices=["smoke", "phase1", "full"], default="full", help="Canary suite tier (smoke, phase1, or full)")
    p.add_argument("--apps", "--filter", dest="filter", action="append", default=[], help="Filter app IDs/names (comma-separated or repeatable)")
    p.add_argument("--stack", action="append", default=[], help="Filter stack(s): swiftui, uikit, kmp, flutter, react-native, swiftpm")
    p.add_argument("--timeout", type=int, default=None, help="Per-canary execution timeout override in seconds (30..=1800)")
    p.add_argument("--validate-only", action="store_true", help="Validate manifest schema & OSS hygiene and exit")
    p.add_argument("--dry-run", action="store_true", help="Plan canary execution without cloning or building")
    p.add_argument("--self-test", action="store_true", help="Run built-in unit self-tests")
    p.add_argument("--shard-index", type=int, default=0)
    p.add_argument("--shard-total", type=int, default=1)
    p.add_argument("--max-apps", type=int, default=None)
    p.add_argument("--darwinkit-bin", default=os.environ.get("DARWINKIT_BIN", "darwinkit"))
    p.add_argument("--artifacts-dir", type=Path, default=Path("canary-artifacts"))
    p.add_argument("--out", "--output", "--json-out", dest="json_out", type=Path, default=None, help="Write structured JSON summary report")
    p.add_argument("--junit-out", type=Path, default=None)
    args = p.parse_args(argv)

    if args.self_test:
        return run_self_tests(args.manifest)

    if args.shard_total < 1 or not (0 <= args.shard_index < args.shard_total):
        print(f"error: invalid shard {args.shard_index}/{args.shard_total}", file=sys.stderr)
        return 2

    if args.timeout is not None and not (30 <= args.timeout <= 1800):
        print(f"error: --timeout {args.timeout} out of bounds 30..=1800", file=sys.stderr)
        return 2

    data = json.loads(args.manifest.read_text(encoding="utf-8"))
    errors = validate_manifest(data, require_exact_count=True)
    if errors:
        for e in errors:
            print(f"manifest error: {e}", file=sys.stderr)
        return 2

    selected = select_apps(
        data["apps"],
        tier=args.tier,
        filters=args.filter,
        stacks=args.stack,
        shard_index=args.shard_index,
        shard_total=args.shard_total,
        max_apps=args.max_apps,
    )
    if args.validate_only and not args.dry_run:
        print(f"manifest valid: {len(data['apps'])} apps total, {len(selected)} selected (tier={args.tier})")
        return 0

    results = [
        run_single_canary(
            app,
            dry_run=args.dry_run,
            darwinkit_bin=args.darwinkit_bin,
            artifacts_dir=args.artifacts_dir,
            timeout_override=args.timeout,
        )
        for app in selected
    ]
    summary = {
        "schema_version": 1,
        "manifest": str(args.manifest),
        "tier": args.tier,
        "dry_run": args.dry_run,
        "shard": {"index": args.shard_index, "total": args.shard_total},
        "counts": {
            "total": len(results),
            "passed": sum(1 for r in results if r.status == "passed"),
            "failed": sum(1 for r in results if r.status == "failed"),
            "skipped": sum(1 for r in results if r.status.startswith("skipped")),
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
