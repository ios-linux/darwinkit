#!/usr/bin/env python3
"""Atomic release manifest generator, HTTP-200 post-publish URL verifier, and EROFS/FastCDC delta planner.

Wave P (E18 / FEAT-P-REL / #129):
  - `generate`: Scans a staged release directory and emits atomic `release-manifest.json`
    (schema v1) listing every artifact's filename, platform, kind, size_bytes, SHA-256,
    download URL, SLSA provenance & Cosign OIDC bundle refs, optional `.zsync` linkage, and
    optional FastCDC chunk index (`--with-fastcdc`). Strictly enforces `ios-linux/*` repo
    isolation.
  - `verify-local`: Verifies every artifact referenced by `release-manifest.json` exists
    on disk and matches its exact size_bytes and SHA-256 digest before publishing.
  - `verify-urls`: Post-publish HTTP-200 gate (`verify_release_urls`). Verifies EVERY
    artifact URL in `release-manifest.json` resolves with HTTP 200 over HTTPS (refusing any
    HTTP downgrade, retrying transient CDN propagation 404/5xx with backoff, and verifying
    Content-Length when reported). Exits non-zero on ANY 404/mismatch.
  - `delta-plan`: Computes a real FastCDC (gear-hash content-defined chunking) delta plan
    between an older release artifact (or `.fastcdc.json` chunk index) and a new artifact
    (such as an EROFS image, AppImage, or simrootfs tarball), reporting exact reused bytes,
    transfer bytes, savings percentage, and missing chunk digests.

Exit codes:
  0  Success
  1  Verification failure (checksum mismatch, HTTP != 200, missing artifact, policy violation)
  2  CLI argument / schema error
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any, Callable


SCHEMA_VERSION = 1
DEFAULT_REPO = "ios-linux/darwinkit"
ALLOWED_ORG_PREFIX = "ios-linux/"
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

# Deterministic 256-entry 64-bit FastCDC gear hash table (generated via SHA-256 so every
# Python version & platform produces bit-identical chunk boundaries).
def _build_gear_table() -> tuple[int, ...]:
    table: list[int] = []
    for i in range(256):
        digest = hashlib.sha256(f"darwinkit-fastcdc-gear-v1:{i}".encode("ascii")).digest()
        table.append(int.from_bytes(digest[:8], "little"))
    return tuple(table)


GEAR_TABLE: tuple[int, ...] = _build_gear_table()
DEFAULT_MIN_CHUNK = 16 * 1024
DEFAULT_AVG_CHUNK = 64 * 1024
DEFAULT_MAX_CHUNK = 256 * 1024


def validate_repo(repo: str) -> str:
    if not repo.startswith(ALLOWED_ORG_PREFIX) or len(repo.split("/")) != 2 or not repo.split("/")[1]:
        raise ValueError(f"strict ios-linux/* org isolation violated: repo={repo!r}")
    return repo


def validate_artifact_url(url: str, repo: str) -> str:
    """Enforce strict `https://github.com/<ios-linux/*>/releases/download/` URL policy."""
    validate_repo(repo)
    prefix = f"https://github.com/{repo}/releases/download/"
    lower = url.lower()
    if (
        not url.startswith(prefix)
        or any(c.isspace() or ord(c) < 0x20 for c in url)
        or ".." in url
        or "%2e" in lower
        or "\\" in url
        or "@" in url
        or "?" in url
        or "#" in url
    ):
        raise ValueError(f"unsafe or out-of-policy release URL (expected {prefix}...): {url!r}")
    return url


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


def classify_artifact(filename: str) -> tuple[str, str, str]:
    """Return `(artifact_id, platform, kind)` for a release filename."""
    lower = filename.lower()
    if filename == "SHA256SUMS":
        return "sha256sums", "noarch", "checksums"
    if filename == "release-manifest.json":
        return "release-manifest", "noarch", "manifest"
    if lower.endswith(".appimage.zsync"):
        plat = "linux-arm64" if "arm64" in lower or "aarch64" in lower else "linux-x86_64"
        return f"{plat}-appimage-zsync", plat, "zsync"
    if lower.endswith(".appimage"):
        plat = "linux-arm64" if "arm64" in lower or "aarch64" in lower else "linux-x86_64"
        return f"{plat}-appimage", plat, "appimage"
    if lower.startswith("darwinkit-cli-") and (lower.endswith(".tar.zst") or lower.endswith(".tar.gz")):
        plat = "linux-arm64" if "arm64" in lower or "aarch64" in lower else "linux-x86_64"
        return f"{plat}-cli", plat, "cli-tarball"
    if "simrootfs" in lower and (lower.endswith(".tar.zst") or lower.endswith(".tar.gz") or lower.endswith(".erofs")):
        plat = "windows-arm64" if "arm64" in lower else "windows-x86_64"
        kind = "simrootfs-erofs" if lower.endswith(".erofs") else "simrootfs"
        return f"{plat}-{kind}", plat, kind
    if "windows" in lower and (lower.endswith(".zip") or lower.endswith(".tar.zst")):
        plat = "windows-arm64" if "arm64" in lower else "windows-x86_64"
        return f"{plat}-bundle", plat, "windows-bundle"
    if lower.endswith(".erofs"):
        plat = "linux-arm64" if "arm64" in lower or "aarch64" in lower else "linux-x86_64"
        return f"{plat}-erofs", plat, "erofs-image"
    if lower.endswith(".sbom.json") or lower.endswith(".cdx.json") or lower.endswith(".spdx.json"):
        return f"sbom-{filename}", "noarch", "sbom"
    if lower.endswith(".sigstore.json") or lower.endswith(".bundle"):
        return f"cosign-{filename}", "noarch", "cosign-bundle"
    if lower.endswith(".intoto.jsonl"):
        return f"slsa-{filename}", "noarch", "slsa-provenance"
    stem = re.sub(r"[^a-zA-Z0-9._-]+", "-", filename)
    return stem, "noarch", "other"


def fastcdc_chunk_bytes(
    data: bytes,
    *,
    min_size: int = DEFAULT_MIN_CHUNK,
    avg_size: int = DEFAULT_AVG_CHUNK,
    max_size: int = DEFAULT_MAX_CHUNK,
) -> list[dict[str, Any]]:
    """Split `data` using normalized FastCDC gear hashing into deterministic content-defined chunks."""
    if min_size <= 0 or avg_size < min_size or max_size < avg_size:
        raise ValueError(f"invalid FastCDC bounds: min={min_size}, avg={avg_size}, max={max_size}")
    n = len(data)
    if n == 0:
        return []
    # Scale masks cleanly when callers pass custom avg_size (e.g. small sizes in unit tests).
    bits = max(4, avg_size.bit_length() - 1)
    mask_s = (1 << (bits + 1)) - 1
    mask_l = (1 << max(3, bits - 1)) - 1
    gear = GEAR_TABLE
    u64_mask = (1 << 64) - 1

    chunks: list[dict[str, Any]] = []
    pos = 0
    while pos < n:
        remaining = n - pos
        if remaining <= min_size:
            cut = n
        else:
            limit = pos + min(max_size, remaining)
            mid = pos + min(avg_size, remaining)
            fp = 0
            i = pos + min_size
            cut = limit
            while i < mid:
                fp = ((fp << 1) + gear[data[i]]) & u64_mask
                if (fp & mask_s) == 0:
                    cut = i + 1
                    break
                i += 1
            if cut == limit:
                while i < limit:
                    fp = ((fp << 1) + gear[data[i]]) & u64_mask
                    if (fp & mask_l) == 0:
                        cut = i + 1
                        break
                    i += 1
        chunk_data = data[pos:cut]
        chunks.append(
            {
                "offset": pos,
                "length": cut - pos,
                "sha256": hashlib.sha256(chunk_data).hexdigest(),
            }
        )
        pos = cut
    return chunks


def build_fastcdc_index(
    path: Path,
    *,
    min_size: int = DEFAULT_MIN_CHUNK,
    avg_size: int = DEFAULT_AVG_CHUNK,
    max_size: int = DEFAULT_MAX_CHUNK,
) -> dict[str, Any]:
    raw = path.read_bytes()
    chunks = fastcdc_chunk_bytes(raw, min_size=min_size, avg_size=avg_size, max_size=max_size)
    return {
        "schema_version": 1,
        "algorithm": "fastcdc-gear64-v1",
        "filename": path.name,
        "size_bytes": len(raw),
        "sha256": hashlib.sha256(raw).hexdigest(),
        "params": {"min_size": min_size, "avg_size": avg_size, "max_size": max_size},
        "chunk_count": len(chunks),
        "chunks": chunks,
    }


def plan_fastcdc_delta(
    old_source: Path,
    new_file: Path,
    *,
    min_size: int = DEFAULT_MIN_CHUNK,
    avg_size: int = DEFAULT_AVG_CHUNK,
    max_size: int = DEFAULT_MAX_CHUNK,
) -> dict[str, Any]:
    """Plan a chunked delta transfer from `old_source` (raw file or `.fastcdc.json` index) to `new_file`."""
    if old_source.suffix == ".json" and old_source.name.endswith(".fastcdc.json"):
        old_index = json.loads(old_source.read_text(encoding="utf-8"))
        p = old_index.get("params") or {}
        min_size = int(p.get("min_size", min_size))
        avg_size = int(p.get("avg_size", avg_size))
        max_size = int(p.get("max_size", max_size))
    else:
        old_index = build_fastcdc_index(old_source, min_size=min_size, avg_size=avg_size, max_size=max_size)

    new_index = build_fastcdc_index(new_file, min_size=min_size, avg_size=avg_size, max_size=max_size)
    old_hashes = {c["sha256"] for c in old_index["chunks"]}

    reused_chunks = 0
    reused_bytes = 0
    transfer_bytes = 0
    missing_chunks: list[dict[str, Any]] = []
    seen_missing: set[str] = set()
    for c in new_index["chunks"]:
        h = c["sha256"]
        if h in old_hashes:
            reused_chunks += 1
            reused_bytes += int(c["length"])
        else:
            if h not in seen_missing:
                seen_missing.add(h)
                transfer_bytes += int(c["length"])
                missing_chunks.append(c)

    total_new = int(new_index["size_bytes"])
    savings_pct = round(100.0 * (1.0 - (transfer_bytes / total_new)), 2) if total_new > 0 else 0.0
    return {
        "schema_version": 1,
        "algorithm": "fastcdc-gear64-v1",
        "old_file": old_index["filename"],
        "old_sha256": old_index["sha256"],
        "new_file": new_index["filename"],
        "new_sha256": new_index["sha256"],
        "new_size_bytes": total_new,
        "total_chunks": new_index["chunk_count"],
        "reused_chunks": reused_chunks,
        "new_unique_chunks": len(missing_chunks),
        "reused_bytes": reused_bytes,
        "transfer_bytes": transfer_bytes,
        "savings_pct": savings_pct,
        "missing_chunks": missing_chunks,
    }


def generate_manifest(
    dist_dir: Path,
    *,
    tag: str,
    version: str | None = None,
    repo: str = DEFAULT_REPO,
    commit_sha: str = "",
    run_id: str = "",
    with_fastcdc: bool = False,
    allow_empty: bool = False,
) -> dict[str, Any]:
    validate_repo(repo)
    if not tag.strip():
        raise ValueError("tag must be non-empty")
    clean_version = (version or tag).lstrip("v")
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch and epoch.isdigit():
        built_at = datetime.fromtimestamp(int(epoch), tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    else:
        built_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    base_url = f"https://github.com/{repo}/releases/download/{urllib.parse.quote(tag, safe='')}"
    files = sorted(
        p for p in dist_dir.iterdir()
        if p.is_file()
        and p.name != "release-manifest.json"
        and not p.name.endswith(".tmp")
        and not p.name.endswith(".part")
        and not p.name.endswith(".sha256")
        and not p.name.endswith(".fastcdc.json")
    )
    if not files and not allow_empty:
        raise ValueError(f"no release artifacts found in {dist_dir}")

    file_names = {p.name for p in files}
    artifacts: dict[str, dict[str, Any]] = {}
    for p in files:
        aid, platform, kind = classify_artifact(p.name)
        if aid in artifacts:
            aid = f"{aid}-{p.name}"
        digest = sha256_file(p)
        size = p.stat().st_size
        entry: dict[str, Any] = {
            "filename": p.name,
            "platform": platform,
            "kind": kind,
            "size_bytes": size,
            "sha256": digest,
            "url": f"{base_url}/{urllib.parse.quote(p.name)}",
        }
        zsync_name = f"{p.name}.zsync"
        if zsync_name in file_names:
            entry["zsync_url"] = f"{base_url}/{urllib.parse.quote(zsync_name)}"
        sig_bundle = f"{p.name}.sigstore.json"
        if sig_bundle in file_names:
            entry["cosign_bundle_url"] = f"{base_url}/{urllib.parse.quote(sig_bundle)}"
        slsa_name = f"{p.name}.intoto.jsonl"
        if slsa_name in file_names:
            entry["slsa_provenance_url"] = f"{base_url}/{urllib.parse.quote(slsa_name)}"
        if with_fastcdc and kind in ("appimage", "simrootfs", "simrootfs-erofs", "erofs-image", "cli-tarball"):
            idx = build_fastcdc_index(p)
            idx_path = dist_dir / f"{p.name}.fastcdc.json"
            idx_path.write_text(json.dumps(idx, indent=2) + "\n", encoding="utf-8")
            entry["fastcdc"] = {
                "algorithm": idx["algorithm"],
                "chunk_count": idx["chunk_count"],
                "index_file": idx_path.name,
                "index_sha256": sha256_file(idx_path),
            }
        artifacts[aid] = entry

    attestations: dict[str, Any] = {
        "slsa_level": 3,
        "oidc_issuer": "https://token.actions.githubusercontent.com",
        "signpath_policy": "docs/CODE_SIGNING_POLICY.md",
    }
    if run_id:
        attestations["github_run_id"] = run_id

    out: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "repo": repo,
        "tag": tag,
        "version": clean_version,
        "commit_sha": commit_sha,
        "built_at": built_at,
        "attestations": attestations,
        "artifacts": artifacts,
    }
    if run_id:
        out["run_id"] = run_id
    return out


def verify_local_manifest(manifest: dict[str, Any], dist_dir: Path) -> list[str]:
    """Verify every manifest artifact exists in `dist_dir` with matching size & SHA-256."""
    errors: list[str] = []
    try:
        validate_repo(str(manifest.get("repo", "")))
    except ValueError as exc:
        errors.append(str(exc))
    if manifest.get("schema_version") != SCHEMA_VERSION:
        errors.append(f"unsupported schema_version: {manifest.get('schema_version')!r}")
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, dict) or not artifacts:
        errors.append("manifest contains no artifacts")
        return errors
    for aid, info in artifacts.items():
        fname = info.get("filename", "")
        if not fname or "/" in fname or "\\" in fname or ".." in fname:
            errors.append(f"{aid}: unsafe filename {fname!r}")
            continue
        p = dist_dir / fname
        if not p.is_file():
            errors.append(f"{aid}: missing file {p}")
            continue
        got_size = p.stat().st_size
        want_size = info.get("size_bytes")
        if got_size != want_size:
            errors.append(f"{aid}: size mismatch for {fname} (got {got_size}, want {want_size})")
        want_sha = str(info.get("sha256", "")).lower()
        if not SHA256_RE.fullmatch(want_sha):
            errors.append(f"{aid}: invalid sha256 {want_sha!r}")
            continue
        got_sha = sha256_file(p)
        if got_sha != want_sha:
            errors.append(f"{aid}: sha256 mismatch for {fname} (got {got_sha}, want {want_sha})")
    return errors


class _HttpsOnlyRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse any redirect that downgrades from HTTPS to plaintext HTTP."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        parsed = urllib.parse.urlparse(newurl)
        if parsed.scheme != "https":
            raise urllib.error.URLError(f"refusing non-HTTPS redirect to {newurl!r}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


@dataclass
class UrlProbeResult:
    artifact_id: str
    url: str
    status: int
    content_length: int | None
    expected_size: int | None
    ok: bool
    error: str = ""


def _default_http_probe(url: str, timeout: float) -> tuple[int, int | None]:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https":
        raise ValueError(f"refusing non-HTTPS release URL: {url!r}")
    opener = urllib.request.build_opener(_HttpsOnlyRedirectHandler())
    headers = {"User-Agent": "darwinkit-release-verifier/1.0"}

    def _send(method: str, extra: dict[str, str] | None = None) -> tuple[int, int | None]:
        hdrs = dict(headers)
        if extra:
            hdrs.update(extra)
        req = urllib.request.Request(url, method=method, headers=hdrs)
        with opener.open(req, timeout=timeout) as resp:
            status = int(resp.status)
            cl_hdr = resp.headers.get("Content-Length")
            cr_hdr = resp.headers.get("Content-Range")
            cl: int | None = None
            if method == "GET" and cr_hdr and "/" in cr_hdr:
                total = cr_hdr.rsplit("/", 1)[1].strip()
                if total.isdigit():
                    cl = int(total)
            elif cl_hdr and cl_hdr.strip().isdigit():
                cl = int(cl_hdr.strip())
            return status, cl

    try:
        status, cl = _send("HEAD")
        if status == 200:
            return status, cl
        if status not in (405, 501):
            return status, cl
    except urllib.error.HTTPError as exc:
        if exc.code not in (405, 501):
            return int(exc.code), None
    try:
        status, cl = _send("GET", {"Range": "bytes=0-0"})
        return (200 if status == 206 else status), cl
    except urllib.error.HTTPError as exc:
        return int(exc.code), None


def verify_release_urls(
    manifest: dict[str, Any],
    *,
    retries: int = 5,
    backoff_s: float = 2.0,
    timeout: float = 15.0,
    require_content_length: bool = False,
    probe_fn: Callable[[str, float], tuple[int, int | None]] = _default_http_probe,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> list[UrlProbeResult]:
    """Post-publish HTTP-200 gate verifying zero 404s across every URL in `release-manifest.json`."""
    repo = validate_repo(str(manifest.get("repo", "")))
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, dict) or not artifacts:
        raise ValueError("manifest contains no artifacts to verify")

    checks: list[tuple[str, str, int | None]] = []
    for aid, info in artifacts.items():
        url = validate_artifact_url(str(info.get("url", "")), repo)
        size = info.get("size_bytes")
        checks.append((aid, url, int(size) if isinstance(size, int) else None))
        for extra_key in ("zsync_url", "cosign_bundle_url", "slsa_provenance_url"):
            if info.get(extra_key):
                checks.append((f"{aid}:{extra_key}", validate_artifact_url(str(info[extra_key]), repo), None))

    results: list[UrlProbeResult] = []
    for aid, url, expected_size in checks:
        last_status = 0
        last_cl: int | None = None
        last_err = ""
        ok = False
        for attempt in range(max(1, retries)):
            try:
                status, cl = probe_fn(url, timeout)
                last_status, last_cl = status, cl
                if status == 200:
                    if expected_size is not None and cl is not None and cl != expected_size:
                        last_err = f"Content-Length {cl} != manifest size_bytes {expected_size}"
                    elif expected_size is not None and require_content_length and cl is None:
                        last_err = "missing Content-Length header"
                    else:
                        ok = True
                        last_err = ""
                        break
                else:
                    last_err = f"HTTP {status}"
            except Exception as exc:
                last_status = 0
                last_err = str(exc)
            if attempt + 1 < retries:
                sleep_fn(backoff_s * (attempt + 1))
        results.append(
            UrlProbeResult(
                artifact_id=aid,
                url=url,
                status=last_status,
                content_length=last_cl,
                expected_size=expected_size,
                ok=ok,
                error=last_err,
            )
        )
    return results


SUBCOMMANDS = ("generate", "verify-local", "verify-urls", "delta-plan")


def _normalize_argv(argv: list[str]) -> list[str]:
    """Allow top-level `release-manifest.py --tag ... --dist ... --output ...` as default `generate`."""
    if argv and argv[0] not in SUBCOMMANDS and argv[0] not in ("-h", "--help"):
        return ["generate", *argv]
    return argv


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    raw = list(sys.argv[1:] if argv is None else argv)
    ap = argparse.ArgumentParser(
        description=(
            "DarwinKit atomic release manifest, HTTP-200 verifier & FastCDC delta planner. "
            "Omitting a subcommand defaults to `generate` (accepting --tag, --dir/--dist/--assets-dir, "
            "--out/--output, --commit/--commit-sha, --run-id, --version, --repo, --with-fastcdc)."
        )
    )
    sub = ap.add_subparsers(dest="cmd", required=True)

    g = sub.add_parser("generate", help="Generate atomic release-manifest.json for a staged dist directory.")
    g.add_argument("--tag", required=True, help="Release tag (e.g. v1.2.7).")
    g.add_argument("--dir", "--dist", "--assets-dir", dest="dir", type=Path, required=True, help="Directory containing staged release artifacts.")
    g.add_argument("--out", "--output", dest="out", type=Path, required=True, help="Output path for release-manifest.json.")
    g.add_argument("--version", default=None, help="Override version string (default: tag without leading 'v').")
    g.add_argument("--repo", default=DEFAULT_REPO, help="GitHub repository (must be under ios-linux/*).")
    g.add_argument("--commit-sha", "--commit", dest="commit_sha", default="", help="Git commit SHA being released.")
    g.add_argument("--run-id", default="", help="Optional GitHub Actions run ID recorded in manifest attestations.")
    g.add_argument("--with-fastcdc", action="store_true", help="Emit .fastcdc.json chunk indices for large artifacts.")
    g.add_argument("--allow-empty", action="store_true", help="Allow empty artifact directory (for dry-run tests).")

    vl = sub.add_parser("verify-local", help="Verify staged files on disk match release-manifest.json.")
    vl.add_argument("--manifest", type=Path, required=True)
    vl.add_argument("--dir", "--dist", "--assets-dir", dest="dir", type=Path, required=True)

    vu = sub.add_parser("verify-urls", help="Verify every URL in release-manifest.json returns HTTP 200 (zero 404s).")
    vu.add_argument("--manifest", type=Path, required=True)
    vu.add_argument("--retries", type=int, default=5)
    vu.add_argument("--backoff", type=float, default=2.0)
    vu.add_argument("--timeout", type=float, default=15.0)
    vu.add_argument("--require-content-length", action="store_true")

    dp = sub.add_parser("delta-plan", help="Plan a FastCDC content-defined chunked delta between two artifacts.")
    dp.add_argument("--old", type=Path, required=True, help="Old artifact file or .fastcdc.json chunk index.")
    dp.add_argument("--new", type=Path, required=True, help="New artifact file.")
    dp.add_argument("--out", "--output", dest="out", type=Path, default=None, help="Write delta plan JSON to path (default: stdout).")
    dp.add_argument("--min-size", type=int, default=DEFAULT_MIN_CHUNK)
    dp.add_argument("--avg-size", type=int, default=DEFAULT_AVG_CHUNK)
    dp.add_argument("--max-size", type=int, default=DEFAULT_MAX_CHUNK)

    return ap.parse_args(_normalize_argv(raw))


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if args.cmd == "generate":
            manifest = generate_manifest(
                args.dir.resolve(),
                tag=args.tag,
                version=args.version,
                repo=args.repo,
                commit_sha=args.commit_sha,
                run_id=args.run_id,
                with_fastcdc=args.with_fastcdc,
                allow_empty=args.allow_empty,
            )
            args.out.parent.mkdir(parents=True, exist_ok=True)
            tmp = Path(f"{args.out}.tmp")
            tmp.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
            tmp.replace(args.out)
            print(f"release-manifest: wrote {len(manifest['artifacts'])} artifact(s) to {args.out}")
            return 0

        if args.cmd == "verify-local":
            manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
            errors = verify_local_manifest(manifest, args.dir.resolve())
            if errors:
                for err in errors:
                    print(f"ERROR: {err}", file=sys.stderr)
                return 1
            print(f"release-manifest verify-local OK ({len(manifest['artifacts'])} artifact(s))")
            return 0

        if args.cmd == "verify-urls":
            manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
            results = verify_release_urls(
                manifest,
                retries=args.retries,
                backoff_s=args.backoff,
                timeout=args.timeout,
                require_content_length=args.require_content_length,
            )
            failures = [r for r in results if not r.ok]
            for r in results:
                tag = "OK" if r.ok else "FAIL"
                detail = f" ({r.error})" if r.error else ""
                print(f"{tag:4s} HTTP {r.status:3d} {r.artifact_id:28s} {r.url}{detail}")
            if failures:
                print(f"release-manifest verify-urls FAILED: {len(failures)}/{len(results)} URL(s) failed", file=sys.stderr)
                return 1
            print(f"release-manifest verify-urls OK ({len(results)} URL(s) verified HTTP 200)")
            return 0

        if args.cmd == "delta-plan":
            plan = plan_fastcdc_delta(
                args.old.resolve(),
                args.new.resolve(),
                min_size=args.min_size,
                avg_size=args.avg_size,
                max_size=args.max_size,
            )
            text = json.dumps(plan, indent=2) + "\n"
            if args.out:
                args.out.parent.mkdir(parents=True, exist_ok=True)
                args.out.write_text(text, encoding="utf-8")
                print(
                    f"delta-plan: {plan['reused_chunks']}/{plan['total_chunks']} chunks reused "
                    f"({plan['savings_pct']}% saved; transfer {plan['transfer_bytes']} / {plan['new_size_bytes']} B) -> {args.out}"
                )
            else:
                print(text, end="")
            return 0
    except ValueError as exc:
        print(f"release-manifest: error: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
