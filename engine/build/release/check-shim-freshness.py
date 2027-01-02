#!/usr/bin/env python3
"""Guest shim `.src.sha256` freshness gate (Wave O2 / BUG-SHM-1 / #127).

Scans all 4 Apple simulator platform prebuilt shim sets (`ios`, `tvos`, `watchos`, `xros`
under `engine/host/` and `engine/tests/metal/`), computes deterministic SHA-256 digests of
each shim's source files (`*.c`, `*.m`, `*.h`, plus declared `.swift`/`.entitlements`),
and manages `<binary>.src.sha256` sidecars:

  - `--check`: CI freshness gate. Fails loudly (exit 1) if any expected platform binary is
    missing, lacks its `.src.sha256` sidecar, or has a stale sidecar relative to current
    sources.
  - `--stamp`: Writes `<binary>.src.sha256` sidecars for existing built binaries (intended
    for `.github/workflows/build-guest-shims.yml` and `mac-build-arm64-shims.sh` immediately
    after rebuilding shims on Linux CI).
  - `--list`:  Prints the full shim source/output inventory and current freshness state.

Exit codes:
  0  All checked shims are fresh (or stamped cleanly).
  1  One or more shims are stale, missing sidecars, or missing expected binaries.
  2  Invalid CLI usage or configuration error.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import hashlib
import json
from pathlib import Path
import re
import sys
from typing import Iterable


PLATFORMS: dict[str, str] = {
    "ios": "arm64",
    "tvos": "arm64-tvos",
    "watchos": "arm64-watchos",
    "xros": "arm64-xros",
}

ALL_PLATFORMS: tuple[str, ...] = ("ios", "tvos", "watchos", "xros")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
SOURCE_EXTENSIONS: tuple[str, ...] = (".c", ".m", ".h", ".mm", ".cpp", ".hpp", ".swift", ".entitlements")


@dataclass(frozen=True)
class ShimSpec:
    """Declarative mapping between a guest shim's source files and platform binaries."""

    name: str
    base_dir: str
    # Explicit source files or directory globs (repo-relative POSIX paths).
    sources: tuple[str, ...]
    # Relative binary paths inside `<base_dir>/<platform_dir>/`.
    outputs: tuple[str, ...]
    platforms: tuple[str, ...] = ALL_PLATFORMS
    # Additional outputs that exist only on specific platforms (platform -> tuple of relpaths).
    platform_extra_outputs: dict[str, tuple[str, ...]] = field(default_factory=dict)
    # Additional outputs that should be checked when present (or required under --strict-optional).
    optional_outputs: tuple[str, ...] = ()
    # If True, missing binaries are skipped unless --strict-optional is passed (e.g. newly added
    # source-only shims before their first Linux CI build-guest-shims run commits prebuilts).
    prebuilt_optional: bool = False


def default_shim_specs() -> tuple[ShimSpec, ...]:
    """Authoritative shim inventory matching `engine/build/mac-build-arm64-shims.sh`."""
    return (
        ShimSpec(
            name="simshim",
            base_dir="engine/host/simshim",
            sources=(
                "engine/host/simshim/compat/*.c",
                "engine/host/simshim/compat/*.h",
                "engine/host/simshim/compat/*.m",
                "engine/host/simshim/diag/oslogdiag.m",
                "engine/host/simshim/diag/diagpath.h",
                "engine/host/iosurfaced/iosurfaced_shm.h",
            ),
            outputs=("compat/libsimshim.dylib",),
        ),
        ShimSpec(
            name="simnet",
            base_dir="engine/host/simnet",
            sources=("engine/host/simnet/*.c", "engine/host/simnet/*.m", "engine/host/simnet/*.h"),
            outputs=("libsimnet.dylib",),
        ),
        ShimSpec(
            name="simax",
            base_dir="engine/host/simax",
            sources=("engine/host/simax/*.c", "engine/host/simax/*.m", "engine/host/simax/*.h"),
            outputs=("libsimax.dylib",),
        ),
        ShimSpec(
            name="simaudio",
            base_dir="engine/host/simaudio",
            sources=("engine/host/simaudio/*.c", "engine/host/simaudio/*.m", "engine/host/simaudio/*.h"),
            outputs=("libsimaudio.dylib",),
        ),
        ShimSpec(
            name="simfb",
            base_dir="engine/host/simfb",
            sources=("engine/host/simfb/*.c", "engine/host/simfb/*.m", "engine/host/simfb/*.h"),
            outputs=("SimFramebuffer.framework/SimFramebuffer",),
        ),
        ShimSpec(
            name="metalhostd",
            base_dir="engine/host/metalhostd",
            sources=(
                "engine/host/metalhostd/*.c",
                "engine/host/metalhostd/*.m",
                "engine/host/metalhostd/*.h",
                "engine/host/iosurfaced/iosurfaced_shm.h",
            ),
            outputs=("metalhostd",),
            platform_extra_outputs={"ios": ("libvkmtl.dylib",)},
            optional_outputs=("libvkmtl.dylib",),
        ),
        ShimSpec(
            name="iosurfaced",
            base_dir="engine/host/iosurfaced",
            sources=(
                "engine/host/iosurfaced/*.c",
                "engine/host/iosurfaced/*.m",
                "engine/host/iosurfaced/*.h",
                "engine/host/metalhostd/vkmtl_proto.h",
                "engine/host/metalhostd/vkmtl_event_ipc.h",
            ),
            outputs=("iosurfaced",),
        ),
        ShimSpec(
            name="openurl",
            base_dir="engine/host/openurl",
            sources=(
                "engine/host/openurl/*.c",
                "engine/host/openurl/*.m",
                "engine/host/openurl/*.h",
                "engine/host/openurl/openurl.entitlements",
            ),
            outputs=("openurl",),
        ),
        ShimSpec(
            name="netconfig",
            base_dir="engine/host/netconfig",
            sources=("engine/host/netconfig/*.c", "engine/host/netconfig/*.m", "engine/host/netconfig/*.h"),
            outputs=("netconfig",),
        ),
        ShimSpec(
            name="fpsim2host",
            base_dir="engine/host/fpsim2host",
            sources=("engine/host/fpsim2host/*.c", "engine/host/fpsim2host/*.m", "engine/host/fpsim2host/*.h"),
            outputs=("fpsim2host",),
        ),
        ShimSpec(
            name="ideagent",
            base_dir="engine/host/ideagent",
            sources=("engine/host/ideagent/*.c", "engine/host/ideagent/*.m", "engine/host/ideagent/*.h"),
            outputs=("ideagent",),
        ),
        ShimSpec(
            name="nisimhost",
            base_dir="engine/host/nisimhost",
            sources=("engine/host/nisimhost/*.c", "engine/host/nisimhost/*.m", "engine/host/nisimhost/*.h"),
            outputs=("nisimhost",),
        ),
        ShimSpec(
            name="fseventsd",
            base_dir="engine/host/fseventsd",
            sources=("engine/host/fseventsd/*.c", "engine/host/fseventsd/*.m", "engine/host/fseventsd/*.h"),
            outputs=("fseventsd",),
        ),
        ShimSpec(
            name="mmhost",
            base_dir="engine/host/mmhost",
            sources=("engine/host/mmhost/mmhost.c", "engine/host/mmhost/*.h"),
            outputs=("mmhost",),
        ),
        ShimSpec(
            name="indigohid",
            base_dir="engine/host/indigohid",
            sources=(
                "engine/host/indigohid/*.c",
                "engine/host/indigohid/*.m",
                "engine/host/indigohid/*.h",
                "engine/host/indigohid/indigohid.entitlements",
            ),
            outputs=("indigohid",),
            platform_extra_outputs={"ios": ("X86SimHinge.framework/X86SimHinge",)},
        ),
        ShimSpec(
            name="pairsimhost",
            base_dir="engine/host/pairsimhost",
            sources=(
                "engine/host/pairsimhost/*.c",
                "engine/host/pairsimhost/*.m",
                "engine/host/pairsimhost/*.h",
                "engine/host/pairsimhost/pairsimhost.entitlements",
            ),
            outputs=("pairsimhost",),
            platforms=("ios", "watchos"),
        ),
        ShimSpec(
            name="simswt",
            base_dir="engine/host/simswt",
            sources=(
                "engine/host/simswt/*.c",
                "engine/host/simswt/*.m",
                "engine/host/simswt/*.h",
                "engine/host/simswt/*.swift",
                "engine/host/simswt/Testing-SPI.swiftinterface",
                "engine/host/simswt/build.sh",
            ),
            outputs=("libsimswt.dylib",),
        ),
        ShimSpec(
            name="xcrt",
            base_dir="engine/host/xcrt",
            sources=("engine/host/xcrt/*.c", "engine/host/xcrt/*.m", "engine/host/xcrt/*.h"),
            outputs=("libxcrtshim.dylib", "batch"),
        ),
        ShimSpec(
            name="mtlprobe",
            base_dir="engine/tests/metal",
            sources=(
                "engine/tests/metal/mtlprobe.m",
                "engine/tests/metal/shaders/probe_metallib.h",
                "engine/tests/metal/shaders/probe_source.h",
            ),
            outputs=("mtlprobe",),
            platforms=("ios", "tvos", "watchos"),
        ),
        ShimSpec(
            name="simstubd",
            base_dir="engine/host/simstubd",
            sources=("engine/host/simstubd/*.c", "engine/host/simstubd/*.m", "engine/host/simstubd/*.h"),
            outputs=("simstubd",),
            prebuilt_optional=True,
        ),
    )


def discover_unlisted_shims(root: Path, known_specs: Iterable[ShimSpec]) -> list[ShimSpec]:
    """Auto-discover any additional `engine/host/<name>/arm64*` directories not yet in default specs."""
    known_dirs = {spec.base_dir for spec in known_specs}
    host_dir = root / "engine" / "host"
    extra: list[ShimSpec] = []
    if not host_dir.is_dir():
        return extra
    for entry in sorted(host_dir.iterdir()):
        if not entry.is_dir():
            continue
        rel = entry.relative_to(root).as_posix()
        if rel in known_dirs:
            continue
        plat_dirs = [p for p, dname in PLATFORMS.items() if (entry / dname).is_dir()]
        if not plat_dirs:
            continue
        src_patterns = (f"{rel}/*.c", f"{rel}/*.m", f"{rel}/*.h")
        # Collect relative paths of non-sidecar regular files inside the first platform dir.
        first_pdir = entry / PLATFORMS[plat_dirs[0]]
        outs = tuple(
            sorted(
                f.relative_to(first_pdir).as_posix()
                for f in first_pdir.rglob("*")
                if f.is_file() and not f.name.endswith(".src.sha256") and not f.name.endswith(".plist")
            )
        )
        if outs:
            extra.append(
                ShimSpec(
                    name=entry.name,
                    base_dir=rel,
                    sources=src_patterns,
                    outputs=outs,
                    platforms=tuple(plat_dirs),
                )
            )
    return extra


def resolve_source_files(root: Path, patterns: Iterable[str]) -> list[Path]:
    """Resolve source patterns deterministically (sorted POSIX paths, deduplicated)."""
    found: dict[str, Path] = {}
    for pat in patterns:
        if any(ch in pat for ch in "*?[]"):
            for match in root.glob(pat):
                if match.is_file():
                    found[match.relative_to(root).as_posix()] = match
        else:
            p = root / pat
            if p.is_file():
                found[p.relative_to(root).as_posix()] = p
    return [found[k] for k in sorted(found)]


def compute_sources_sha256(root: Path, source_files: Iterable[Path]) -> str:
    """Compute a deterministic, length-delimited SHA-256 digest over source paths and bytes."""
    h = hashlib.sha256()
    paths = sorted((p.relative_to(root).as_posix(), p) for p in source_files)
    if not paths:
        raise ValueError("cannot compute source hash for empty source file list")
    for rel, path in paths:
        data = path.read_bytes()
        header = f"{rel}\0{len(data)}\0".encode("utf-8")
        h.update(header)
        h.update(data)
    return h.hexdigest()


def sidecar_path(binary_path: Path) -> Path:
    return Path(f"{binary_path}.src.sha256")


def read_sidecar(path: Path) -> str | None:
    if not path.is_file():
        return None
    text = path.read_text(encoding="utf-8", errors="replace").strip()
    if not text:
        return None
    token = text.split()[0].lower()
    if not SHA256_RE.fullmatch(token):
        return None
    return token


def write_sidecar(binary_path: Path, digest: str, root: Path, shim_name: str, platform: str) -> Path:
    if not SHA256_RE.fullmatch(digest):
        raise ValueError(f"invalid sha256 digest: {digest!r}")
    sc = sidecar_path(binary_path)
    rel_bin = binary_path.relative_to(root).as_posix()
    tmp = Path(f"{sc}.tmp")
    tmp.write_text(f"{digest}  {shim_name}:{platform}:{rel_bin}\n", encoding="utf-8")
    tmp.replace(sc)
    return sc


@dataclass
class BinaryCheckResult:
    shim: str
    platform: str
    binary: str
    sidecar: str
    expected_sha256: str
    recorded_sha256: str | None
    status: str  # OK | STAMPED | STALE | MISSING_SIDECAR | MISSING_BINARY | SKIPPED_OPTIONAL
    source_count: int


def iter_spec_targets(
    root: Path,
    spec: ShimSpec,
    platforms_filter: set[str] | None,
    strict_optional: bool,
) -> list[tuple[str, Path, bool]]:
    """Return list of `(platform, binary_path, is_optional)` tuples for `spec`."""
    targets: list[tuple[str, Path, bool]] = []
    for plat in spec.platforms:
        if platforms_filter is not None and plat not in platforms_filter:
            continue
        pdir = root / spec.base_dir / PLATFORMS[plat]
        seen_rel: set[str] = set()
        for rel in spec.outputs + spec.platform_extra_outputs.get(plat, ()):
            if rel in seen_rel:
                continue
            seen_rel.add(rel)
            targets.append((plat, pdir / rel, spec.prebuilt_optional and not strict_optional))
        for rel in spec.optional_outputs:
            if rel in seen_rel:
                continue
            seen_rel.add(rel)
            bpath = pdir / rel
            if bpath.exists() or strict_optional:
                targets.append((plat, bpath, not strict_optional))
    return targets


def evaluate_shims(
    root: Path,
    *,
    mode: str,
    shims_filter: set[str] | None = None,
    platforms_filter: set[str] | None = None,
    allow_missing_binaries: bool = False,
    strict_optional: bool = False,
    specs: Iterable[ShimSpec] | None = None,
) -> list[BinaryCheckResult]:
    all_specs = list(specs) if specs is not None else list(default_shim_specs())
    if specs is None:
        all_specs.extend(discover_unlisted_shims(root, all_specs))

    spec_by_name = {s.name: s for s in all_specs}
    if shims_filter is not None:
        unknown = sorted(shims_filter - set(spec_by_name))
        if unknown:
            raise ValueError(f"unknown shim name(s): {', '.join(unknown)}")
        selected = [spec_by_name[n] for n in sorted(shims_filter)]
    else:
        selected = all_specs

    results: list[BinaryCheckResult] = []
    for spec in selected:
        src_files = resolve_source_files(root, spec.sources)
        if not src_files:
            raise ValueError(f"shim {spec.name!r} matched zero source files under {root}")
        expected = compute_sources_sha256(root, src_files)

        for plat, bin_path, is_opt in iter_spec_targets(root, spec, platforms_filter, strict_optional):
            rel_bin = bin_path.relative_to(root).as_posix()
            sc_path = sidecar_path(bin_path)
            rel_sc = sc_path.relative_to(root).as_posix()
            bin_exists = bin_path.is_file() and bin_path.stat().st_size > 0

            if not bin_exists:
                if is_opt or allow_missing_binaries:
                    status = "SKIPPED_OPTIONAL"
                else:
                    status = "MISSING_BINARY"
                results.append(
                    BinaryCheckResult(
                        shim=spec.name,
                        platform=plat,
                        binary=rel_bin,
                        sidecar=rel_sc,
                        expected_sha256=expected,
                        recorded_sha256=read_sidecar(sc_path),
                        status=status,
                        source_count=len(src_files),
                    )
                )
                continue

            if mode == "stamp":
                write_sidecar(bin_path, expected, root, spec.name, plat)
                results.append(
                    BinaryCheckResult(
                        shim=spec.name,
                        platform=plat,
                        binary=rel_bin,
                        sidecar=rel_sc,
                        expected_sha256=expected,
                        recorded_sha256=expected,
                        status="STAMPED",
                        source_count=len(src_files),
                    )
                )
                continue

            recorded = read_sidecar(sc_path)
            if recorded is None:
                status = "MISSING_SIDECAR"
            elif recorded != expected:
                status = "STALE"
            else:
                status = "OK"
            results.append(
                BinaryCheckResult(
                    shim=spec.name,
                    platform=plat,
                    binary=rel_bin,
                    sidecar=rel_sc,
                    expected_sha256=expected,
                    recorded_sha256=recorded,
                    status=status,
                    source_count=len(src_files),
                )
            )
    return results


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Verify or stamp deterministic .src.sha256 freshness sidecars for prebuilt guest shims."
    )
    action = ap.add_mutually_exclusive_group(required=True)
    action.add_argument("--check", action="store_true", help="Fail loudly (exit 1) if any shim binary is stale or missing sidecar.")
    action.add_argument("--stamp", action="store_true", help="Write .src.sha256 sidecars for built binaries.")
    action.add_argument("--list", action="store_true", help="List all tracked shims, platforms, source digests, and status (exit 0).")
    ap.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[3],
        help="Repository root directory (default: auto-detected).",
    )
    ap.add_argument("--shims", nargs="+", default=None, help="Restrict to specific shim name(s).")
    ap.add_argument(
        "--platforms",
        nargs="+",
        choices=ALL_PLATFORMS,
        default=None,
        help="Restrict to specific simulator platform(s).",
    )
    ap.add_argument(
        "--allow-missing-binaries",
        action="store_true",
        help="Skip missing prebuilt binaries instead of failing.",
    )
    ap.add_argument(
        "--strict-optional",
        action="store_true",
        help="Also require optional outputs (e.g. non-iOS libvkmtl.dylib and simstubd prebuilts).",
    )
    ap.add_argument("--json", action="store_true", help="Emit machine-readable JSON report.")
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    mode = "stamp" if args.stamp else ("list" if args.list else "check")
    try:
        results = evaluate_shims(
            args.root.resolve(),
            mode=mode,
            shims_filter=set(args.shims) if args.shims else None,
            platforms_filter=set(args.platforms) if args.platforms else None,
            allow_missing_binaries=args.allow_missing_binaries,
            strict_optional=args.strict_optional,
        )
    except ValueError as exc:
        print(f"check-shim-freshness: error: {exc}", file=sys.stderr)
        return 2

    failures = [r for r in results if r.status in ("STALE", "MISSING_SIDECAR", "MISSING_BINARY")]

    if args.json:
        payload = {
            "mode": mode,
            "ok": len(failures) == 0,
            "total": len(results),
            "failures": len(failures),
            "results": [r.__dict__ for r in results],
        }
        print(json.dumps(payload, indent=2))
    else:
        for r in results:
            rec = r.recorded_sha256[:12] if r.recorded_sha256 else "-"
            exp = r.expected_sha256[:12]
            print(f"{r.status:16s} {r.shim:14s} {r.platform:7s} src={exp} sidecar={rec}  {r.binary}")
        summary = f"check-shim-freshness ({mode}): {len(results)} checked, {len(failures)} failed"
        print(summary, file=sys.stderr if failures and mode == "check" else sys.stdout)

    if mode == "check" and failures:
        print(
            "Rebuild stale shims via .github/workflows/build-guest-shims.yml and stamp with "
            "`python3 engine/build/release/check-shim-freshness.py --stamp`.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
