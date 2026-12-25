#!/usr/bin/env python3
"""Normalize Apple Xcode 26/27 .tbd sub-architecture tokens (e.g. arm64e.x1-macos) for LLD compatibility.

Writes a versioned, read-only-safe `.darwinkit-tbd-normalized-v1` stamp keyed to SDKSettings.json
so already-normalized / cached SDK trees skip the full 3,000-file walk on repeat runs.
"""
from __future__ import annotations

import concurrent.futures
import json
import os
import re
import stat
import sys

STAMP_NAME = ".darwinkit-tbd-normalized-v1"
STAMP_VERSION = "v1"

PAT_TAIL = re.compile(r",\s*arm64e\.[a-z0-9_]+-[a-z0-9-]+")
PAT_HEAD = re.compile(r"arm64e\.[a-z0-9_]+-[a-z0-9-]+,\s*")
PAT_SOLE = re.compile(r"\[\s*arm64e\.[a-z0-9_]+-([a-z0-9-]+)\s*\]")


def _lp(p: str) -> str:
    if os.name != "nt":
        return p
    ap = os.path.abspath(p)
    if ap.startswith("\\\\?\\"):
        return ap
    if ap.startswith("\\\\"):
        return "\\\\?\\UNC\\" + ap[2:]
    return "\\\\?\\" + ap


def _expected_stamp(sdk_root: str) -> str:
    settings = os.path.join(sdk_root, "SDKSettings.json")
    ident = "unknown"
    try:
        with open(_lp(settings), "r", encoding="utf-8") as fp:
            data = json.load(fp)
        if isinstance(data, dict):
            build = str(data.get("ProductBuildVersion") or "").strip()
            ver = str(data.get("Version") or "").strip()
            canon = str(data.get("CanonicalName") or "").strip()
            ident = f"{canon}:{ver}:{build}"
    except (OSError, ValueError):
        pass
    return f"{STAMP_VERSION}:{ident}\n"


def _patch_tbd(fp: str) -> int:
    try:
        with open(fp, "r", encoding="utf-8", errors="surrogateescape") as inp:
            raw = inp.read()
    except OSError:
        return 0
    if "arm64e." not in raw:
        return 0
    new = PAT_SOLE.sub(r"[ arm64e-\1 ]", PAT_HEAD.sub("", PAT_TAIL.sub("", raw)))
    if new == raw:
        return 0
    # Xcode's SDK files are read-only, and xtool's copy / the archive keep the mode (darwinkit#6)
    try:
        if os.name == "nt":
            os.chmod(fp, stat.S_IWRITE | stat.S_IREAD)
        else:
            mode = os.stat(fp).st_mode
            if not mode & stat.S_IWUSR:
                os.chmod(fp, stat.S_IMODE(mode) | stat.S_IWUSR)
        with open(fp, "w", encoding="utf-8", errors="surrogateescape") as out:
            out.write(new)
        return 1
    except OSError:
        return 0


def normalize_sdk_roots(roots: list[str]) -> tuple[int, int]:
    """Normalize .tbd files across SDK roots. Returns `(patched_files, skipped_roots)`."""
    seen: set[str] = set()
    roots_to_stamp: list[tuple[str, str]] = []
    tbds: list[str] = []
    skipped = 0

    for root in roots:
        if not root or not os.path.isdir(_lp(root)):
            continue
        real = os.path.realpath(_lp(root))
        if real in seen:
            continue
        seen.add(real)
        expected = _expected_stamp(real)
        stamp_path = _lp(os.path.join(real, STAMP_NAME))
        try:
            if os.path.isfile(stamp_path):
                with open(stamp_path, "r", encoding="utf-8") as fp:
                    if fp.read() == expected:
                        skipped += 1
                        continue
        except OSError:
            pass
        roots_to_stamp.append((stamp_path, expected))
        for dirpath, _, filenames in os.walk(_lp(real)):
            for fn in filenames:
                if fn.endswith(".tbd"):
                    fp = os.path.join(dirpath, fn)
                    if not os.path.islink(fp):
                        tbds.append(fp)

    patched = 0
    if tbds:
        workers = min(16, (os.cpu_count() or 4) * 2)
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
            patched = sum(ex.map(_patch_tbd, tbds))

    # Write stamp best-effort (silently ignore OSError on read-only xcode_app mounts).
    for stamp_path, expected in roots_to_stamp:
        try:
            with open(stamp_path, "w", encoding="utf-8") as fp:
                fp.write(expected)
        except OSError:
            pass

    return patched, skipped


def main(argv: list[str] | None = None) -> int:
    roots = list(sys.argv[1:] if argv is None else argv)
    patched, skipped = normalize_sdk_roots(roots)
    if skipped and not patched:
        print(f"Apple .tbd stubs already normalized ({skipped} stamped SDK root(s) skipped).")
    else:
        print(f"Normalized {patched} Apple .tbd stub(s) for lld TAPI compatibility ({skipped} stamped root(s) skipped).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
