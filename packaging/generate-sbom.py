#!/usr/bin/env python3
"""Deterministic CycloneDX 1.5 + SPDX 2.3 SBOM generator for ios-linux/darwinkit (Wave Q / FEAT-Q-DIST).

Pure Python 3 stdlib (zero third-party dependencies). Scans all Cargo.lock files,
Swift Package.resolved files, and release SHA256SUMS/artifacts to emit:
  - darwinkit-<version>.cdx.json  (CycloneDX 1.5 JSON)
  - darwinkit-<version>.spdx.json (SPDX 2.3 JSON)
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import re
import sys
import tempfile
import uuid
from pathlib import Path


REPO_URL = "https://github.com/ios-linux/darwinkit"
CARGO_LOCK_GLOBS = (
    "engine/tools/launcher/Cargo.lock",
    "engine/tools/pkgtools/Cargo.lock",
    "engine/tools/shim/Cargo.lock",
    "engine/tools/win-tools/Cargo.lock",
    "engine/linux/mtlvk/Cargo.lock",
)
ZERO_DEP_CARGO_TOMLS = (
    "engine/tools/win-tools/Cargo.toml",
)
SWIFT_RESOLVED_GLOBS = (
    "engine/xtool/Package.resolved",
    "engine/tools/dev/actool/Package.resolved",
)


def deterministic_timestamp() -> str:
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch and epoch.isdigit():
        dt = datetime.datetime.fromtimestamp(int(epoch), tz=datetime.timezone.utc)
    else:
        dt = datetime.datetime.now(tz=datetime.timezone.utc).replace(microsecond=0)
    return dt.strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_cargo_lock(path: Path) -> tuple[list[dict[str, object]], list[tuple[str, str]]]:
    """Parse Cargo.lock v3/v4 [[package]] blocks without external TOML dependencies."""
    text = path.read_text(encoding="utf-8", errors="replace")
    packages: list[dict[str, object]] = []
    raw_edges: list[tuple[str, str, str]] = []
    versions_by_name: dict[str, list[str]] = {}

    blocks = re.split(r"(?m)^\[\[package\]\]\s*$", text)[1:]
    for block in blocks:
        m_name = re.search(r'(?m)^name\s*=\s*"([^"]+)"', block)
        m_ver = re.search(r'(?m)^version\s*=\s*"([^"]+)"', block)
        if not (m_name and m_ver):
            continue
        name = m_name.group(1)
        version = m_ver.group(1)
        versions_by_name.setdefault(name, []).append(version)
        m_src = re.search(r'(?m)^source\s*=\s*"([^"]+)"', block)
        m_chk = re.search(r'(?m)^checksum\s*=\s*"([0-9a-fA-F]{64})"', block)
        deps: list[str] = []
        m_deps = re.search(r"(?ms)^dependencies\s*=\s*\[(.*?)\]", block)
        if m_deps:
            deps = re.findall(r'"([^"]+)"', m_deps.group(1))
        ref = f"pkg:cargo/{name}@{version}"
        packages.append(
            {
                "name": name,
                "version": version,
                "ecosystem": "cargo",
                "purl": ref,
                "source": m_src.group(1) if m_src else "workspace",
                "sha256": m_chk.group(1).lower() if m_chk else None,
                "lockfile": path.as_posix(),
            }
        )
        for dep in deps:
            parts = dep.split()
            dep_name = parts[0]
            dep_ver = parts[1] if len(parts) >= 2 and re.match(r"^[0-9]", parts[1]) else ""
            raw_edges.append((ref, dep_name, dep_ver))

    edges: list[tuple[str, str]] = []
    for src_ref, dep_name, dep_ver in raw_edges:
        if dep_ver:
            edges.append((src_ref, f"pkg:cargo/{dep_name}@{dep_ver}"))
        else:
            candidates = versions_by_name.get(dep_name, [])
            if len(candidates) == 1:
                edges.append((src_ref, f"pkg:cargo/{dep_name}@{candidates[0]}"))
            elif candidates:
                for cand in sorted(candidates):
                    edges.append((src_ref, f"pkg:cargo/{dep_name}@{cand}"))
    return packages, edges


def parse_zero_dep_cargo_toml(path: Path) -> dict[str, object] | None:
    """Record a zero-dependency Rust crate (no Cargo.lock required) in the inventory."""
    text = path.read_text(encoding="utf-8", errors="replace")
    m_name = re.search(r'(?m)^name\s*=\s*"([^"]+)"', text)
    m_ver = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
    if not (m_name and m_ver):
        return None
    name, version = m_name.group(1), m_ver.group(1)
    return {
        "name": name,
        "version": version,
        "ecosystem": "cargo",
        "purl": f"pkg:cargo/{name}@{version}",
        "source": "workspace",
        "sha256": None,
        "lockfile": path.as_posix(),
    }


def parse_swift_resolved(path: Path) -> list[dict[str, object]]:
    """Parse SwiftPM Package.resolved v2/v3 JSON."""
    data = json.loads(path.read_text(encoding="utf-8"))
    pins = data.get("pins", [])
    out: list[dict[str, object]] = []
    for pin in pins:
        identity = str(pin.get("identity", "")).strip()
        state = pin.get("state") or {}
        version = str(state.get("version") or state.get("revision") or "unknown").strip()
        if not identity:
            continue
        out.append(
            {
                "name": identity,
                "version": version,
                "ecosystem": "swift",
                "purl": f"pkg:swift/{identity}@{version}",
                "source": str(pin.get("location", "")),
                "sha256": None,
                "lockfile": path.as_posix(),
            }
        )
    return out


def parse_artifacts(artifacts_dir: Path | None) -> list[dict[str, object]]:
    if not artifacts_dir or not artifacts_dir.is_dir():
        return []
    items: list[dict[str, object]] = []
    sums_file = artifacts_dir / "SHA256SUMS"
    if sums_file.is_file():
        for line in sums_file.read_text(encoding="utf-8").splitlines():
            m = re.match(r"^([0-9a-fA-F]{64})\s+\*?(.+)$", line.strip())
            if m:
                sha, fname = m.group(1).lower(), m.group(2).strip()
                items.append(
                    {
                        "name": fname,
                        "sha256": sha,
                        "purl": f"pkg:generic/ios-linux-darwinkit/{fname}",
                    }
                )
        return items
    for p in sorted(artifacts_dir.iterdir()):
        if not p.is_file() or p.name.endswith((".sha256", ".sig", ".pem", ".json")):
            continue
        h = hashlib.sha256()
        with p.open("rb") as fp:
            for chunk in iter(lambda: fp.read(1 << 20), b""):
                h.update(chunk)
        items.append(
            {
                "name": p.name,
                "sha256": h.hexdigest(),
                "purl": f"pkg:generic/ios-linux-darwinkit/{p.name}",
            }
        )
    return items


def collect_inventory(
    repo_root: Path, artifacts_dir: Path | None
) -> tuple[list[dict[str, object]], list[tuple[str, str]], list[dict[str, object]]]:
    by_purl: dict[str, dict[str, object]] = {}
    all_edges: list[tuple[str, str]] = []

    for rel in CARGO_LOCK_GLOBS:
        lp = repo_root / rel
        if lp.is_file():
            pkgs, edges = parse_cargo_lock(lp)
            for pkg in pkgs:
                purl = str(pkg["purl"])
                if purl not in by_purl:
                    by_purl[purl] = pkg
            all_edges.extend(edges)

    for rel in ZERO_DEP_CARGO_TOMLS:
        tp = repo_root / rel
        if tp.is_file():
            pkg = parse_zero_dep_cargo_toml(tp)
            if pkg:
                by_purl.setdefault(str(pkg["purl"]), pkg)

    for rel in SWIFT_RESOLVED_GLOBS:
        sp = repo_root / rel
        if sp.is_file():
            for pkg in parse_swift_resolved(sp):
                purl = str(pkg["purl"])
                if purl not in by_purl:
                    by_purl[purl] = pkg

    components = [by_purl[k] for k in sorted(by_purl.keys())]
    artifacts = parse_artifacts(artifacts_dir)
    return components, all_edges, artifacts


def build_cyclonedx_1_5(
    version: str,
    timestamp: str,
    components: list[dict[str, object]],
    edges: list[tuple[str, str]],
    artifacts: list[dict[str, object]],
) -> dict[str, object]:
    root_ref = f"pkg:github/ios-linux/darwinkit@{version}"
    serial_uuid = uuid.uuid5(uuid.NAMESPACE_URL, f"{REPO_URL}/releases/tag/v{version}")
    cdx_components: list[dict[str, object]] = []
    known_refs = {root_ref}

    for comp in components:
        ref = str(comp["purl"])
        known_refs.add(ref)
        entry: dict[str, object] = {
            "type": "library",
            "bom-ref": ref,
            "name": comp["name"],
            "version": comp["version"],
            "purl": ref,
        }
        if comp.get("sha256"):
            entry["hashes"] = [{"alg": "SHA-256", "content": comp["sha256"]}]
        cdx_components.append(entry)

    for art in artifacts:
        ref = str(art["purl"])
        known_refs.add(ref)
        cdx_components.append(
            {
                "type": "file",
                "bom-ref": ref,
                "name": art["name"],
                "version": version,
                "purl": ref,
                "hashes": [{"alg": "SHA-256", "content": art["sha256"]}],
            }
        )

    dep_map: dict[str, set[str]] = {root_ref: set()}
    for comp in components:
        dep_map[root_ref].add(str(comp["purl"]))
    for art in artifacts:
        dep_map[root_ref].add(str(art["purl"]))
    for src, dst in edges:
        if src in known_refs and dst in known_refs:
            dep_map.setdefault(src, set()).add(dst)

    dependencies = [
        {"ref": k, "dependsOn": sorted(v)} for k, v in sorted(dep_map.items())
    ]

    return {
        "$schema": "http://cyclonedx.org/schema/bom-1.5.schema.json",
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{serial_uuid}",
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "tools": {
                "components": [
                    {
                        "type": "application",
                        "name": "darwinkit-generate-sbom",
                        "version": version,
                    }
                ]
            },
            "component": {
                "type": "application",
                "bom-ref": root_ref,
                "name": "darwinkit",
                "version": version,
                "purl": root_ref,
                "licenses": [{"license": {"id": "GPL-3.0-or-later"}}],
                "externalReferences": [
                    {"type": "vcs", "url": REPO_URL},
                    {"type": "issue-tracker", "url": f"{REPO_URL}/issues"},
                ],
            },
        },
        "components": cdx_components,
        "dependencies": dependencies,
    }


def _spdx_id(prefix: str, raw: str) -> str:
    clean = re.sub(r"[^A-Za-z0-9.-]", "-", raw)
    return f"SPDXRef-{prefix}-{clean}"


def build_spdx_2_3(
    version: str,
    timestamp: str,
    components: list[dict[str, object]],
    artifacts: list[dict[str, object]],
) -> dict[str, object]:
    root_id = "SPDXRef-Package-darwinkit"
    packages: list[dict[str, object]] = [
        {
            "SPDXID": root_id,
            "name": "darwinkit",
            "versionInfo": version,
            "downloadLocation": f"{REPO_URL}/releases/tag/v{version}",
            "filesAnalyzed": False,
            "licenseConcluded": "GPL-3.0-or-later",
            "licenseDeclared": "GPL-3.0-or-later",
            "supplier": "Organization: ios-linux",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": f"pkg:github/ios-linux/darwinkit@{version}",
                }
            ],
        }
    ]
    relationships: list[dict[str, str]] = [
        {
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": root_id,
        }
    ]

    for idx, comp in enumerate(components):
        spdx_id = _spdx_id(f"comp-{idx}", f"{comp['name']}-{comp['version']}")
        pkg: dict[str, object] = {
            "SPDXID": spdx_id,
            "name": comp["name"],
            "versionInfo": comp["version"],
            "downloadLocation": "NOASSERTION",
            "filesAnalyzed": False,
            "licenseConcluded": "NOASSERTION",
            "licenseDeclared": "NOASSERTION",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": comp["purl"],
                }
            ],
        }
        if comp.get("sha256"):
            pkg["checksums"] = [{"algorithm": "SHA256", "checksumValue": comp["sha256"]}]
        packages.append(pkg)
        relationships.append(
            {
                "spdxElementId": root_id,
                "relationshipType": "DEPENDS_ON",
                "relatedSpdxElement": spdx_id,
            }
        )

    for idx, art in enumerate(artifacts):
        spdx_id = _spdx_id(f"art-{idx}", str(art["name"]))
        packages.append(
            {
                "SPDXID": spdx_id,
                "name": art["name"],
                "versionInfo": version,
                "downloadLocation": f"{REPO_URL}/releases/download/v{version}/{art['name']}",
                "filesAnalyzed": False,
                "licenseConcluded": "GPL-3.0-or-later",
                "licenseDeclared": "GPL-3.0-or-later",
                "checksums": [{"algorithm": "SHA256", "checksumValue": art["sha256"]}],
                "externalRefs": [
                    {
                        "referenceCategory": "PACKAGE-MANAGER",
                        "referenceType": "purl",
                        "referenceLocator": art["purl"],
                    }
                ],
            }
        )
        relationships.append(
            {
                "spdxElementId": root_id,
                "relationshipType": "CONTAINS",
                "relatedSpdxElement": spdx_id,
            }
        )

    return {
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": f"darwinkit-{version}",
        "documentNamespace": f"{REPO_URL}/releases/tag/v{version}/sbom.spdx.json",
        "creationInfo": {
            "created": timestamp,
            "creators": [
                "Organization: ios-linux",
                f"Tool: darwinkit-generate-sbom-{version}",
            ],
        },
        "packages": packages,
        "relationships": relationships,
    }


def run_self_test(repo_root: Path) -> int:
    with tempfile.TemporaryDirectory(prefix="darwinkit-sbom-test-") as td:
        out_dir = Path(td)
        ts = "2026-01-01T00:00:00Z"
        components, edges, artifacts = collect_inventory(repo_root, None)
        assert len(components) > 0, "expected Cargo.lock components from repository"
        cdx = build_cyclonedx_1_5("1.2.6", ts, components, edges, artifacts)
        spdx = build_spdx_2_3("1.2.6", ts, components, artifacts)

        assert cdx["bomFormat"] == "CycloneDX"
        assert cdx["specVersion"] == "1.5"
        assert len(cdx["components"]) == len(components)
        transitive_nodes = [
            d for d in cdx["dependencies"] if d["ref"] != f"pkg:github/ios-linux/darwinkit@1.2.6" and d["dependsOn"]
        ]
        assert len(transitive_nodes) > 0, "expected resolved transitive Cargo dependency edges in CycloneDX"
        assert spdx["spdxVersion"] == "SPDX-2.3"
        assert spdx["dataLicense"] == "CC0-1.0"
        assert len(spdx["packages"]) == len(components) + 1

        cdx_path = out_dir / "darwinkit-1.2.6.cdx.json"
        spdx_path = out_dir / "darwinkit-1.2.6.spdx.json"
        cdx_path.write_text(json.dumps(cdx, indent=2) + "\n", encoding="utf-8")
        spdx_path.write_text(json.dumps(spdx, indent=2) + "\n", encoding="utf-8")
        json.loads(cdx_path.read_text(encoding="utf-8"))
        json.loads(spdx_path.read_text(encoding="utf-8"))
    print(f"SBOM self-test OK: {len(components)} components verified in CycloneDX 1.5 + SPDX 2.3.")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Generate CycloneDX 1.5 and SPDX 2.3 SBOMs for darwinkit")
    ap.add_argument("--version", default="1.2.6")
    ap.add_argument("--repo-root", default=".")
    ap.add_argument("--artifacts-dir", default="")
    ap.add_argument("--out-dir", default=".")
    ap.add_argument("--format", choices=("cyclonedx", "spdx", "both"), default="both")
    ap.add_argument("--self-test", action="store_true")
    ns = ap.parse_args(argv)

    repo_root = Path(ns.repo_root).resolve()
    if ns.self_test:
        return run_self_test(repo_root)

    ver = ns.version.lstrip("v")
    ts = deterministic_timestamp()
    artifacts_dir = Path(ns.artifacts_dir).resolve() if ns.artifacts_dir else None
    components, edges, artifacts = collect_inventory(repo_root, artifacts_dir)
    out_dir = Path(ns.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    if ns.format in ("cyclonedx", "both"):
        cdx = build_cyclonedx_1_5(ver, ts, components, edges, artifacts)
        p = out_dir / f"darwinkit-{ver}.cdx.json"
        p.write_text(json.dumps(cdx, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {p} ({len(components)} components, {len(artifacts)} artifacts)")

    if ns.format in ("spdx", "both"):
        spdx = build_spdx_2_3(ver, ts, components, artifacts)
        p = out_dir / f"darwinkit-{ver}.spdx.json"
        p.write_text(json.dumps(spdx, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {p} ({len(components)} components, {len(artifacts)} artifacts)")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
