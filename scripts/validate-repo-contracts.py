#!/usr/bin/env python3
"""Validate darwinkit skills, docs, nosdk coverage manifest, and public release contracts."""
from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path
import yaml

EXPECTED_SKILLS = [
    "ios-on-linux-setup",
    "macos-build-on-linux",
    "ios-build-and-run-on-linux",
]
REQUIRED_ISSUE_URL = "https://github.com/ios-linux/darwinkit/issues"
PLACEHOLDERS = ("__XTOOL_APPIMAGE_SHA256__", "__DARWINKIT_TAG__", "__DARWINKIT_APPIMAGE_NAME__", "__DARWINKIT_APPIMAGE_SHA256__")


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
        for ph in PLACEHOLDERS:
            if ph in text:
                errors.append(f"{fp}: unstamped {ph} placeholder")
        if "ios-linux/ios-on-linux/releases/download" in text:
            errors.append(f"{fp}: downloads from the legacy ios-on-linux releases instead of ios-linux/darwinkit")
    for doc in ("README.md", "AGENTS.md", "MIGRATION.md", "docs/CURRENT_STATE_MANIFEST.md"):
        fp = root / doc
        if not fp.is_file():
            errors.append(f"Missing expected file: {fp}")
            continue
        text = fp.read_text(encoding="utf-8")
        for ph in PLACEHOLDERS:
            if ph in text:
                errors.append(f"{doc}: unstamped {ph} placeholder")
    return errors


def validate_release_pin(root: Path) -> list[str]:
    """The darwinkit pin (tag, AppImage name, SHA-256) must be the same everywhere it is written down."""
    errors: list[str] = []
    action = yaml.safe_load((root / "actions" / "setup-toolchain" / "action.yml").read_text(encoding="utf-8"))
    ins = action.get("inputs", {})
    url = str(ins.get("darwinkit_release_url", {}).get("default", ""))
    name = str(ins.get("darwinkit_appimage_name", {}).get("default", ""))
    sha = str(ins.get("darwinkit_sha256", {}).get("default", ""))
    m = re.fullmatch(r"https://github\.com/ios-linux/darwinkit/releases/download/(v[0-9][0-9A-Za-z.\-]*)", url)
    if not m:
        return [f"setup-toolchain darwinkit_release_url is not a darwinkit release: {url!r}"]
    tag = m.group(1)
    if not re.fullmatch(r"darwinkit-[0-9A-Za-z.+\-]+-x86_64\.AppImage", name):
        errors.append(f"setup-toolchain darwinkit_appimage_name is malformed: {name!r}")
    if not re.fullmatch(r"[0-9a-f]{64}", sha):
        errors.append(f"setup-toolchain darwinkit_sha256 is not a SHA-256: {sha!r}")
        return errors
    for doc in ("README.md", "AGENTS.md", "MIGRATION.md", "docs/CURRENT_STATE_MANIFEST.md"):
        fp = root / doc
        if not fp.is_file():
            continue
        text = fp.read_text(encoding="utf-8")
        for what, val in (("tag", tag), ("AppImage", name), ("SHA-256", sha)):
            if val not in text:
                errors.append(f"{doc}: does not state the pinned darwinkit {what} {val}")
    win_name = str(ins.get("darwinkit_windows_zip_name", {}).get("default", ""))
    win_sha = str(ins.get("darwinkit_windows_sha256", {}).get("default", ""))
    sim_name = str(ins.get("darwinkit_simrootfs_name", {}).get("default", ""))
    sim_sha = str(ins.get("darwinkit_simrootfs_sha256", {}).get("default", ""))
    if win_sha:
        if not re.fullmatch(r"darwinkit-[0-9A-Za-z.+\-]+-windows-x86_64\.zip", win_name):
            errors.append(f"setup-toolchain darwinkit_windows_zip_name is malformed: {win_name!r}")
        if not re.fullmatch(r"[0-9a-f]{64}", win_sha):
            errors.append(f"setup-toolchain darwinkit_windows_sha256 is not a SHA-256: {win_sha!r}")
        else:
            for mf in ("scripts/install.ps1", "packaging/winget/ios-linux.darwinkit.yaml", "packaging/scoop/darwinkit.json"):
                mfp = root / mf
                if mfp.is_file():
                    mtext = mfp.read_text(encoding="utf-8")
                    if tag.lstrip("v") not in mtext:
                        errors.append(f"{mf}: does not reference pinned version {tag.lstrip('v')}")
                    if mf.startswith("packaging/") and win_sha not in mtext:
                        errors.append(f"{mf}: does not state pinned Windows zip SHA-256 {win_sha}")
    if sim_sha:
        if not re.fullmatch(r"darwinkit-simrootfs-[0-9A-Za-z.+\-]+-x86_64\.tar\.zst", sim_name):
            errors.append(f"setup-toolchain darwinkit_simrootfs_name is malformed: {sim_name!r}")
        if not re.fullmatch(r"[0-9a-f]{64}", sim_sha):
            errors.append(f"setup-toolchain darwinkit_simrootfs_sha256 is not a SHA-256: {sim_sha!r}")
    # Ensure skill templates, skill references, and actions never drift to stale @v1.0.x tags
    tag_re = re.compile(r"ios-linux/darwinkit/[^\s'\"`]+@(v[0-9]+\.[0-9]+\.[0-9]+)")
    for sub in ("skills", "actions"):
        base = root / sub
        if not base.is_dir():
            continue
        for fp in sorted(list(base.rglob("*.yml")) + list(base.rglob("*.yaml")) + list(base.rglob("*.md"))):
            text = fp.read_text(encoding="utf-8", errors="replace")
            for m_tag in tag_re.finditer(text):
                found_tag = m_tag.group(1)
                if found_tag != tag:
                    errors.append(
                        f"{fp.relative_to(root)}: stale darwinkit tag @{found_tag} (expected @{tag})"
                    )
    return errors


DEV_BRANCH_GUARD_TOKENS = ("feat/windows-support",)


def validate_no_dev_branch_guards_on_main(root: Path, strict_main: bool = False) -> list[str]:
    """Fail closed if temporary development-branch workflow guards ever target or land on main."""
    ref = os.environ.get("GITHUB_REF", "")
    base_ref = os.environ.get("GITHUB_BASE_REF", "")
    if not (strict_main or ref == "refs/heads/main" or base_ref == "main"):
        return []
    errors: list[str] = []
    for sub in (".github/workflows", ".github/actions", "actions"):
        base = root / sub
        if not base.is_dir():
            continue
        for fp in sorted(base.rglob("*.yml")) + sorted(base.rglob("*.yaml")):
            text = fp.read_text(encoding="utf-8", errors="replace")
            for tok in DEV_BRANCH_GUARD_TOKENS:
                if tok in text:
                    errors.append(
                        f"{fp}: temporary development-branch reference {tok!r} is forbidden on main / PRs targeting main"
                    )
    return errors


def main() -> int:
    argv = sys.argv[1:]
    strict_main = False
    if "--strict-main-guards" in argv:
        strict_main = True
        argv = [a for a in argv if a != "--strict-main-guards"]
    root = Path(argv[0]) if argv else Path(".")
    errors = []
    errors.extend(validate_skills(root))
    errors.extend(validate_nosdk_manifest(root))
    errors.extend(validate_no_private_ghcr_defaults(root))
    errors.extend(validate_release_pin(root))
    errors.extend(validate_no_dev_branch_guards_on_main(root, strict_main=strict_main))
    if errors:
        for e in errors:
            print(f"CONTRACT ERROR: {e}", file=sys.stderr)
        return 1
    print(f"Repo contracts OK: {len(EXPECTED_SKILLS)} skills, nosdk-coverage.json, and public zero-auth workflows verified.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
