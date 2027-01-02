#!/usr/bin/env python3
"""Validate all DarwinKit packaging manifests, templates, SignPath config, and SBOM generation."""
from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path
import yaml


def validate_winget(root: Path) -> list[str]:
    errs: list[str] = []
    for rel, is_tpl in (
        ("packaging/winget/ios-linux.darwinkit.yaml", False),
        ("packaging/winget/ios-linux.darwinkit.template.yaml", True),
    ):
        p = root / rel
        if not p.is_file():
            errs.append(f"Missing {rel}")
            continue
        doc = yaml.safe_load(p.read_text(encoding="utf-8"))
        for req in (
            "PackageIdentifier",
            "PackageVersion",
            "Publisher",
            "PackageName",
            "License",
            "ShortDescription",
            "InstallerType",
            "NestedInstallerFiles",
            "Installers",
            "ManifestType",
            "ManifestVersion",
        ):
            if req not in doc:
                errs.append(f"{rel}: missing required WinGet key '{req}'")
        if doc.get("PackageIdentifier") != "ios-linux.darwinkit":
            errs.append(f"{rel}: unexpected PackageIdentifier {doc.get('PackageIdentifier')!r}")
        if not is_tpl:
            for inst in doc.get("Installers", []):
                sha = str(inst.get("InstallerSha256", ""))
                if not re.fullmatch(r"[0-9a-fA-F]{64}", sha):
                    errs.append(f"{rel}: malformed InstallerSha256 {sha!r}")
    return errs


def validate_scoop(root: Path) -> list[str]:
    errs: list[str] = []
    for rel, is_tpl in (
        ("packaging/scoop/darwinkit.json", False),
        ("packaging/scoop/darwinkit.template.json", True),
    ):
        p = root / rel
        if not p.is_file():
            errs.append(f"Missing {rel}")
            continue
        doc = json.loads(p.read_text(encoding="utf-8"))
        for req in ("version", "description", "homepage", "license", "architecture", "bin", "checkver", "autoupdate"):
            if req not in doc:
                errs.append(f"{rel}: missing required Scoop key '{req}'")
        if not is_tpl:
            h64 = doc.get("architecture", {}).get("64bit", {}).get("hash", "")
            if not re.fullmatch(r"[0-9a-fA-F]{64}", str(h64)):
                errs.append(f"{rel}: malformed 64bit hash {h64!r}")
    return errs


def validate_homebrew(root: Path) -> list[str]:
    errs: list[str] = []
    p = root / "packaging/Formula/darwinkit.rb"
    if not p.is_file():
        return ["Missing packaging/Formula/darwinkit.rb"]
    text = p.read_text(encoding="utf-8")
    for needle in ("class Darwinkit < Formula", "https://github.com/ios-linux/darwinkit", "GPL-3.0-or-later", "sha256 "):
        if needle not in text:
            errs.append(f"packaging/Formula/darwinkit.rb: missing '{needle}'")
    if "rcodesign" in text:
        errs.append("packaging/Formula/darwinkit.rb: must not wrap unsupported AppImage subcommand 'rcodesign'")
    if "darwinkit check" in text:
        errs.append("packaging/Formula/darwinkit.rb: must not reference nonexistent 'darwinkit check'")
    proc = subprocess.run(["ruby", "-c", str(p)], capture_output=True, text=True)
    if proc.returncode != 0:
        errs.append(f"packaging/Formula/darwinkit.rb: ruby -c failed: {proc.stderr.strip()}")
    return errs


def validate_aur(root: Path) -> list[str]:
    errs: list[str] = []
    pkgbuild = root / "packaging/aur/PKGBUILD"
    srcinfo = root / "packaging/aur/.SRCINFO"
    if not pkgbuild.is_file():
        errs.append("Missing packaging/aur/PKGBUILD")
    if not srcinfo.is_file():
        errs.append("Missing packaging/aur/.SRCINFO")
    if errs:
        return errs
    pb_text = pkgbuild.read_text(encoding="utf-8")
    si_text = srcinfo.read_text(encoding="utf-8")
    if "rcodesign" in pb_text:
        errs.append("packaging/aur/PKGBUILD: must not wrap unsupported AppImage subcommand 'rcodesign'")
    proc = subprocess.run(["bash", "-n", str(pkgbuild)], capture_output=True, text=True)
    if proc.returncode != 0:
        errs.append(f"packaging/aur/PKGBUILD: bash -n failed: {proc.stderr.strip()}")
    m_ver = re.search(r"(?m)^pkgver=(.+)$", pb_text)
    m_sha = re.search(r"sha256sums=\('([0-9a-f]{64})'\)", pb_text)
    if not m_ver or f"pkgver = {m_ver.group(1)}" not in si_text:
        errs.append("packaging/aur/.SRCINFO: pkgver out of sync with PKGBUILD")
    if not m_sha or f"sha256sums = {m_sha.group(1)}" not in si_text:
        errs.append("packaging/aur/.SRCINFO: sha256sums out of sync with PKGBUILD")
    return errs


def validate_nix(root: Path) -> list[str]:
    errs: list[str] = []
    p = root / "packaging/nix/flake.nix"
    if not p.is_file():
        return ["Missing packaging/nix/flake.nix"]
    text = p.read_text(encoding="utf-8")
    for needle in ("inputs =", "outputs =", "appimageTools.wrapType2", "https://github.com/ios-linux/darwinkit"):
        if needle not in text:
            errs.append(f"packaging/nix/flake.nix: missing '{needle}'")
    # Verify balanced curly braces and brackets.
    if text.count("{") != text.count("}") or text.count("[") != text.count("]"):
        errs.append("packaging/nix/flake.nix: unbalanced braces/brackets")
    return errs


def validate_signpath(root: Path) -> list[str]:
    errs: list[str] = []
    p = root / "packaging/signpath-submit.json"
    if not p.is_file():
        return ["Missing packaging/signpath-submit.json"]
    doc = json.loads(p.read_text(encoding="utf-8"))
    if doc.get("projectSlug") != "darwinkit":
        errs.append("packaging/signpath-submit.json: projectSlug != 'darwinkit'")
    if doc.get("signingPolicySlug") != "release-signing":
        errs.append("packaging/signpath-submit.json: signingPolicySlug != 'release-signing'")
    if doc.get("branchRestrictions", {}).get("allowPullRequests") is not False:
        errs.append("packaging/signpath-submit.json: allowPullRequests must be false")
    if not doc.get("codeSigningPolicyUrl", "").endswith("/docs/CODE_SIGNING_POLICY.md"):
        errs.append("packaging/signpath-submit.json: codeSigningPolicyUrl must reference docs/CODE_SIGNING_POLICY.md")
    patterns = [a.get("archivePattern", "") for a in doc.get("artifactsToSign", [])]
    if "darwinkit-*-windows-arm64.zip" not in patterns:
        errs.append("packaging/signpath-submit.json: missing canonical darwinkit-*-windows-arm64.zip pattern")
    return errs


def validate_sbom(root: Path) -> list[str]:
    p = root / "packaging/generate-sbom.py"
    if not p.is_file():
        return ["Missing packaging/generate-sbom.py"]
    proc = subprocess.run([sys.executable, str(p), "--repo-root", str(root), "--self-test"], capture_output=True, text=True)
    if proc.returncode != 0:
        return [f"packaging/generate-sbom.py --self-test failed: {proc.stderr.strip()} {proc.stdout.strip()}"]
    return []


def main() -> int:
    root = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else Path(".").resolve()
    errors: list[str] = []
    errors.extend(validate_winget(root))
    errors.extend(validate_scoop(root))
    errors.extend(validate_homebrew(root))
    errors.extend(validate_aur(root))
    errors.extend(validate_nix(root))
    errors.extend(validate_signpath(root))
    errors.extend(validate_sbom(root))
    if errors:
        for e in errors:
            print(f"PACKAGING ERROR: {e}", file=sys.stderr)
        return 1
    print("All packaging manifests (WinGet, Scoop, Homebrew, AUR, Nix, SignPath, SBOM) validated OK.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
