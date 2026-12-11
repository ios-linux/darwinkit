#!/usr/bin/env python3
"""Validate ios-on-linux skills, docs, nosdk coverage manifest, and public release contracts."""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path
import yaml

EXPECTED_SKILLS = [
    "ios-on-linux-setup",
    "macos-build-on-linux",
    "ios-build-and-run-on-linux",
]
REQUIRED_ISSUE_URL = "https://github.com/ios-linux/ios-on-linux/issues"


def validate_skills(root: Path) -> list[str]:
    errors: list[str] = []
    for skill in EXPECTED_SKILLS:
        sdir = root / "skills" / skill
        sfile = sdir / "SKILL.md"
        if not sfile.is_file():
            errors.append(f"Missing skill file: {sfile}")
            continue
        text = sfile.read_text(encoding="utf-8")
        if not text.startswith("---\n"):
            errors.append(f"{sfile}: missing YAML frontmatter")
            continue
        parts = text.split("\n---\n", 1)
        if len(parts) != 2:
            errors.append(f"{sfile}: malformed YAML frontmatter closing delimiter")
            continue
        meta = yaml.safe_load(parts[0][4:]) or {}
        if meta.get("name") != skill:
            errors.append(f"{sfile}: frontmatter name {meta.get('name')!r} != {skill!r}")
        if not isinstance(meta.get("description"), str) or len(meta["description"]) < 30:
            errors.append(f"{sfile}: missing or too-short frontmatter description")
        body = parts[1]
        if REQUIRED_ISSUE_URL not in body:
            errors.append(f"{sfile}: missing strict issue-reporting URL ({REQUIRED_ISSUE_URL})")
        # Verify relative markdown links resolve
        for m in re.finditer(r"\]\(([^)#]+)\)", body):
            target = m.group(1)
            if target.startswith(("http://", "https://", "mailto:")):
                continue
            resolved = (sdir / target).resolve()
            if not resolved.exists():
                errors.append(f"{sfile}: broken relative link '{target}'")
    return errors


def validate_nosdk_manifest(root: Path) -> list[str]:
    errors: list[str] = []
    mpath = root / "docs" / "nosdk-coverage.json"
    if not mpath.is_file():
        return [f"Missing {mpath}"]
    data = json.loads(mpath.read_text(encoding="utf-8"))
    for key in ("nosdk_supplement_headers", "nosdk_supplement_tbd"):
        for rel in data.get(key, []):
            fp = root / "sysroot" / "nosdk-darwin" / rel
            if not fp.is_file():
                errors.append(f"nosdk-coverage.json lists missing file: {fp}")
    for mode in ("nosdk", "apple-clt", "xcode-archive"):
        if mode not in data.get("modes", {}):
            errors.append(f"nosdk-coverage.json missing mode '{mode}'")
    return errors


def validate_no_private_ghcr_defaults(root: Path) -> list[str]:
    errors: list[str] = []
    # Workflows/actions intended for external callers must never require private GHCR pulls
    check_files = [
        root / "actions" / "setup-toolchain" / "action.yml",
        root / "actions" / "setup-apple-sdk" / "action.yml",
        root / "actions" / "package-macos" / "action.yml",
        root / "actions" / "notarize-macos" / "action.yml",
        root / ".github" / "workflows" / "starter-smoke.yml",
        root / ".github" / "workflows" / "build-ios-linux.yml",
        root / ".github" / "workflows" / "build-macos-linux.yml",
        root / ".github" / "workflows" / "run-ios-x86sim.yml",
    ]
    for fp in check_files:
        if not fp.is_file():
            errors.append(f"Missing expected file: {fp}")
            continue
        text = fp.read_text(encoding="utf-8")
        if "ghcr.io/ios-linux/qualification-xtool-ci" in text:
            errors.append(f"{fp}: references org-private qualification-xtool-ci GHCR image")
        if "oras pull" in text:
            errors.append(f"{fp}: uses oras pull against private GHCR instead of public release assets")
        if "__XTOOL_APPIMAGE_SHA256__" in text:
            errors.append(f"{fp}: unstamped __XTOOL_APPIMAGE_SHA256__ placeholder")
    readme = (root / "README.md").read_text(encoding="utf-8")
    if "__XTOOL_APPIMAGE_SHA256__" in readme:
        errors.append("README.md: unstamped __XTOOL_APPIMAGE_SHA256__ placeholder")
    return errors


def main() -> int:
    root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(".")
    errors = []
    errors.extend(validate_skills(root))
    errors.extend(validate_nosdk_manifest(root))
    errors.extend(validate_no_private_ghcr_defaults(root))
    if errors:
        for e in errors:
            print(f"CONTRACT ERROR: {e}", file=sys.stderr)
        return 1
    print(f"Repo contracts OK: {len(EXPECTED_SKILLS)} skills, nosdk-coverage.json, and public zero-auth workflows verified.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
